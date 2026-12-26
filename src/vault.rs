use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::error::{DceError, Result};
use crate::linux::{fill_random, hex_decode, hex_encode, xdg_config_dir};
use crate::time::Timestamp;

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedEntry {
    salt_hex: String,
    nonce_hex: String,
    ciphertext_hex: String,
    added_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    #[serde(default)]
    default_account: Option<String>,
    accounts: BTreeMap<String, EncryptedEntry>,
}

pub struct AccountVault {
    path: PathBuf,
    master_secret: Vec<u8>,
}

impl AccountVault {
    pub fn default_path() -> PathBuf {
        xdg_config_dir().join("dce").join("vault.json")
    }

    pub fn open(path: PathBuf, master_secret: Option<String>) -> Result<Self> {
        let secret = match master_secret {
            Some(s) if !s.is_empty() => s.into_bytes(),
            _ => load_or_create_machine_key(&path)?,
        };
        Ok(Self {
            path,
            master_secret: secret,
        })
    }

    pub fn add_account(&self, alias: &str, token: &str) -> Result<()> {
        let clean_alias = alias.trim();
        let clean_token = token.trim();
        if clean_alias.is_empty() || clean_token.is_empty() {
            return Err(DceError::Vault("Alias and token must be non-empty".into()));
        }
        let mut vault = self.load_file()?;
        vault.version = 1;
        let entry = encrypt_secret(&self.master_secret, clean_token.as_bytes())?;
        vault.accounts.insert(clean_alias.to_string(), entry);
        if vault.default_account.is_none() {
            vault.default_account = Some(clean_alias.to_string());
        }
        self.save_file(&vault)
    }

    pub fn set_default(&self, alias: &str) -> Result<()> {
        let clean = alias.trim();
        let mut vault = self.load_file()?;
        if !vault.accounts.contains_key(clean) {
            return Err(DceError::Vault(format!("Account alias '{clean}' not found")));
        }
        vault.default_account = Some(clean.to_string());
        self.save_file(&vault)
    }

    pub fn get_default_alias(&self) -> Result<Option<String>> {
        let vault = self.load_file()?;
        if let Some(ref def) = vault.default_account
            && vault.accounts.contains_key(def)
        {
            return Ok(Some(def.clone()));
        }
        Ok(vault.accounts.keys().next().cloned())
    }

    pub fn get_token(&self, alias: &str) -> Result<String> {
        let vault = self.load_file()?;
        let entry = vault
            .accounts
            .get(alias)
            .ok_or_else(|| DceError::Vault(format!("Account alias '{alias}' not found")))?;
        let plain = decrypt_secret(&self.master_secret, entry)?;
        String::from_utf8(plain).map_err(|_| DceError::Vault("Decrypted token is not UTF-8".into()))
    }

    pub fn remove_account(&self, alias: &str) -> Result<bool> {
        let mut vault = self.load_file()?;
        let removed = vault.accounts.remove(alias).is_some();
        if removed {
            if vault.default_account.as_deref() == Some(alias) {
                vault.default_account = vault.accounts.keys().next().cloned();
            }
            self.save_file(&vault)?;
        }
        Ok(removed)
    }

    pub fn list_aliases(&self) -> Result<Vec<(String, String)>> {
        let vault = self.load_file()?;
        Ok(vault
            .accounts
            .into_iter()
            .map(|(alias, e)| (alias, e.added_at))
            .collect())
    }

    fn load_file(&self) -> Result<VaultFile> {
        if !self.path.exists() {
            return Ok(VaultFile {
                version: 1,
                default_account: None,
                accounts: BTreeMap::new(),
            });
        }
        let raw = fs::read_to_string(&self.path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    fn save_file(&self, vault: &VaultFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(vault)?;
        fs::write(&self.path, data)?;
        fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

fn load_or_create_machine_key(vault_path: &Path) -> Result<Vec<u8>> {
    let key_path = vault_path.with_extension("key");
    if key_path.exists() {
        let bytes = fs::read(&key_path)?;
        if bytes.len() >= 32 {
            return Ok(bytes);
        }
    }
    if let Some(parent) = key_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut key = vec![0u8; 32];
    fill_random(&mut key)?;
    fs::write(&key_path, &key)?;
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
    Ok(key)
}

fn derive_key(master: &[u8], salt: &[u8]) -> Result<[u8; 32]> {
    let params = Params::new(19_456, 2, 1, Some(32))
        .map_err(|e| DceError::Vault(format!("Argon2 params error: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    argon2
        .hash_password_into(master, salt, &mut key)
        .map_err(|e| DceError::Vault(format!("Argon2 KDF error: {e}")))?;
    Ok(key)
}

fn encrypt_secret(master: &[u8], plaintext: &[u8]) -> Result<EncryptedEntry> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    fill_random(&mut salt)?;
    fill_random(&mut nonce_bytes)?;

    let key = derive_key(master, &salt)?;
    let cipher = XChaCha20Poly1305::new((&key).into());
    let nonce = XNonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| DceError::Vault("AEAD encryption failed".into()))?;

    Ok(EncryptedEntry {
        salt_hex: hex_encode(&salt),
        nonce_hex: hex_encode(&nonce_bytes),
        ciphertext_hex: hex_encode(&ciphertext),
        added_at: Timestamp::now().to_rfc3339_utc(),
    })
}

fn decrypt_secret(master: &[u8], entry: &EncryptedEntry) -> Result<Vec<u8>> {
    let salt = hex_decode(&entry.salt_hex)
        .ok_or_else(|| DceError::Vault("Invalid salt hex".into()))?;
    let nonce_bytes = hex_decode(&entry.nonce_hex)
        .ok_or_else(|| DceError::Vault("Invalid nonce hex".into()))?;
    let ciphertext = hex_decode(&entry.ciphertext_hex)
        .ok_or_else(|| DceError::Vault("Invalid ciphertext hex".into()))?;
    if nonce_bytes.len() != NONCE_LEN {
        return Err(DceError::Vault("Invalid nonce length".into()));
    }
    let key = derive_key(master, &salt)?;
    let cipher = XChaCha20Poly1305::new((&key).into());
    let nonce = XNonce::from_slice(&nonce_bytes);
    cipher
        .decrypt(nonce, ciphertext.as_ref())
        .map_err(|_| DceError::Vault("AEAD decryption failed (wrong key or tampered vault)".into()))
}
