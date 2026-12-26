use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;

use crate::error::{DceError, Result};

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if (c & 1) != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c = CRC32_TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let s: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(s))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let s: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(s))
}

pub fn read_zip_entry_case_insensitive(path: &Path, target_name: &str) -> Result<Option<Vec<u8>>> {
    let data = fs::read(path)?;
    if data.len() < 22 {
        return Err(DceError::Zip("ZIP archive too small".into()));
    }
    let min_eocd = data.len().saturating_sub(65_557);
    let mut eocd_pos = None;
    let mut pos = data.len() - 22;
    loop {
        if read_u32_le(&data, pos) == Some(0x0605_4b50) {
            eocd_pos = Some(pos);
            break;
        }
        if pos == min_eocd {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| DceError::Zip("Missing ZIP EOCD record".into()))?;
    let total_entries = read_u16_le(&data, eocd + 10)
        .ok_or_else(|| DceError::Zip("Truncated EOCD".into()))? as usize;
    let cd_offset = read_u32_le(&data, eocd + 16)
        .ok_or_else(|| DceError::Zip("Truncated EOCD offset".into()))? as usize;

    let mut cur = cd_offset;
    for _ in 0..total_entries {
        if read_u32_le(&data, cur) != Some(0x0201_4b50) {
            return Err(DceError::Zip("Invalid ZIP central directory signature".into()));
        }
        let method = read_u16_le(&data, cur + 10).unwrap_or(0);
        let comp_size = read_u32_le(&data, cur + 20).unwrap_or(0) as usize;
        let name_len = read_u16_le(&data, cur + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(&data, cur + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(&data, cur + 32).unwrap_or(0) as usize;
        let local_offset = read_u32_le(&data, cur + 42).unwrap_or(0) as usize;
        let name_bytes = data
            .get(cur + 46..cur + 46 + name_len)
            .ok_or_else(|| DceError::Zip("Truncated ZIP entry name".into()))?;
        let entry_name = String::from_utf8_lossy(name_bytes);
        if entry_name.eq_ignore_ascii_case(target_name) {
            if read_u32_le(&data, local_offset) != Some(0x0403_4b50) {
                return Err(DceError::Zip("Invalid ZIP local header signature".into()));
            }
            let l_name = read_u16_le(&data, local_offset + 26).unwrap_or(0) as usize;
            let l_extra = read_u16_le(&data, local_offset + 28).unwrap_or(0) as usize;
            let payload_start = local_offset + 30 + l_name + l_extra;
            let payload = data
                .get(payload_start..payload_start + comp_size)
                .ok_or_else(|| DceError::Zip("Truncated ZIP entry payload".into()))?;
            return match method {
                0 => Ok(Some(payload.to_vec())),
                8 => {
                    let mut dec = DeflateDecoder::new(payload);
                    let mut out = Vec::new();
                    dec.read_to_end(&mut out)?;
                    Ok(Some(out))
                }
                other => Err(DceError::Zip(format!("Unsupported ZIP method {other}"))),
            };
        }
        cur += 46 + name_len + extra_len + comment_len;
    }
    Ok(None)
}

pub fn write_zip_entries(dest: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    let mut file = File::create(dest)?;
    let mut central: Vec<u8> = Vec::new();
    let mut offset = 0u32;

    for &(name, raw) in entries {
        let name_bytes = name.as_bytes();
        let checksum = crc32(raw);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw)?;
        let compressed = enc.finish()?;

        let (method, payload): (u16, &[u8]) = if compressed.len() < raw.len() {
            (8, &compressed)
        } else {
            (0, raw)
        };

        let mut lfh = Vec::with_capacity(30 + name_bytes.len());
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        lfh.extend_from_slice(&20u16.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(&method.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(&checksum.to_le_bytes());
        lfh.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        lfh.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        lfh.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(name_bytes);
        file.write_all(&lfh)?;
        file.write_all(payload)?;

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&checksum.to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);

        offset = offset
            .wrapping_add(lfh.len() as u32)
            .wrapping_add(payload.len() as u32);
    }

    let cd_size = central.len() as u32;
    let cd_offset = offset;
    file.write_all(&central)?;

    let count = entries.len() as u16;
    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&count.to_le_bytes());
    eocd[10..12].copy_from_slice(&count.to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    file.write_all(&eocd)?;
    file.flush()?;
    Ok(())
}

pub fn write_zip_files(dest: &Path, files: &[PathBuf]) -> Result<()> {
    let mut owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
    for p in files {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("export.dat")
            .to_string();
        let data = fs::read(p)?;
        owned.push((name, data));
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    write_zip_entries(dest, &refs)
}
