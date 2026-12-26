use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::error::Result;
use crate::linux::{hex_encode, hex_encode_upper};
use crate::url_util;

pub struct ExportAssetDownloader {
    client: Client,
    working_dir: PathBuf,
    reuse: bool,
    locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    previous_paths: Mutex<HashMap<String, PathBuf>>,
}

impl ExportAssetDownloader {
    pub fn new(client: Client, working_dir: PathBuf, reuse: bool) -> Self {
        Self {
            client,
            working_dir,
            reuse,
            locks: Mutex::new(HashMap::new()),
            previous_paths: Mutex::new(HashMap::new()),
        }
    }

    pub async fn download(&self, raw_url: &str) -> Result<PathBuf> {
        let file_name = file_name_from_url(raw_url);
        let file_path = self.working_dir.join(&file_name);

        let path_lock = {
            let mut guard = self.locks.lock().await;
            guard
                .entry(file_path.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _file_guard = path_lock.lock().await;

        if let Some(cached) = self.previous_paths.lock().await.get(raw_url).cloned() {
            return Ok(cached);
        }

        if self.reuse && file_path.exists() {
            self.previous_paths
                .lock()
                .await
                .insert(raw_url.to_string(), file_path.clone());
            return Ok(file_path);
        }

        if self.reuse {
            for legacy_name in legacy_file_names_from_url(raw_url) {
                let legacy_path = self.working_dir.join(&legacy_name);
                if legacy_path.exists() && fs::rename(&legacy_path, &file_path).await.is_ok() {
                    self.previous_paths
                        .lock()
                        .await
                        .insert(raw_url.to_string(), file_path.clone());
                    return Ok(file_path);
                }
            }
        }

        fs::create_dir_all(&self.working_dir).await?;

        let mut last_err = None;
        for attempt in 0..4u32 {
            match self.fetch_to_file(raw_url, &file_path).await {
                Ok(()) => {
                    self.previous_paths
                        .lock()
                        .await
                        .insert(raw_url.to_string(), file_path.clone());
                    return Ok(file_path);
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 3 {
                        tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
                    }
                }
            }
        }

        Err(last_err.unwrap())
    }

    async fn fetch_to_file(&self, raw_url: &str, dest: &Path) -> Result<()> {
        let resp = self.client.get(raw_url).send().await?.error_for_status()?;
        let mut file = fs::File::create(dest).await?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        Ok(())
    }
}

pub fn normalize_url(raw_url: &str) -> String {
    url_util::normalize_url(raw_url)
}

pub fn file_name_from_url(raw_url: &str) -> String {
    let digest = Sha256::digest(normalize_url(raw_url).as_bytes());
    let hash = hex_encode(&digest[..8]);
    format_file_name_with_hash(raw_url, &hash)
}

pub fn legacy_file_names_from_url(raw_url: &str) -> [String; 2] {
    let digest = Sha256::digest(normalize_url(raw_url).as_bytes());
    let lower = hex_encode(&digest[..3]);
    let upper = hex_encode_upper(&digest[..3]);
    [
        format_file_name_with_hash(raw_url, &lower[..5]),
        format_file_name_with_hash(raw_url, &upper[..5]),
    ]
}

fn format_file_name_with_hash(raw_url: &str, hash: &str) -> String {
    let extracted = url_util::path_last_segment(raw_url);
    if extracted.trim().is_empty() {
        return hash.to_string();
    }
    let path = Path::new(extracted);
    let raw_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let (stem, ext) = if raw_ext.len() > 41 {
        (extracted, String::new())
    } else {
        (
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(extracted),
            raw_ext,
        )
    };
    let truncated: String = stem.chars().take(42).collect();
    escape_file_name(&format!("{truncated}-{hash}{ext}"))
}

pub fn escape_file_name(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out.trim_matches('.').to_string()
}

pub fn encode_file_path_for_html(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 16);
    if path.is_absolute() {
        out.push_str("file://");
    }
    for (idx, part) in s.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        for &b in part.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}
