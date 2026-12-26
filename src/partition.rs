use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::DceError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartitionLimit {
    #[default]
    Null,
    MessageCount(u64),
    FileSizeBytes(u64),
}

impl PartitionLimit {
    pub fn is_reached(self, messages_written: u64, bytes_written: u64) -> bool {
        match self {
            Self::Null => false,
            Self::MessageCount(limit) => messages_written >= limit,
            Self::FileSizeBytes(limit) => bytes_written >= limit,
        }
    }

    pub fn try_parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Some(Self::Null);
        }
        if let Ok(count) = trimmed.parse::<u64>() {
            return Some(Self::MessageCount(count));
        }
        let lower = trimmed.to_ascii_lowercase();
        let without_b = lower.strip_suffix('b')?;
        let (num_part, mult) = if let Some(n) = without_b.strip_suffix('g') {
            (n, 1_000_000_000.0_f64)
        } else if let Some(n) = without_b.strip_suffix('m') {
            (n, 1_000_000.0_f64)
        } else if let Some(n) = without_b.strip_suffix('k') {
            (n, 1_000.0_f64)
        } else {
            (without_b, 1.0_f64)
        };
        let normalized = num_part.trim().replace(',', ".");
        let value = normalized.parse::<f64>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        Some(Self::FileSizeBytes((value * mult) as u64))
    }
}

impl FromStr for PartitionLimit {
    type Err = DceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_parse(s)
            .ok_or_else(|| DceError::InvalidInput(format!("Invalid partition limit '{s}'")))
    }
}

pub fn partition_file_path(base: &Path, partition_index: usize) -> PathBuf {
    if partition_index == 0 {
        return base.to_path_buf();
    }
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("export");
    let ext = base.extension().and_then(|e| e.to_str());
    let file_name = match ext {
        Some(e) if !e.is_empty() => format!("{stem} [part {}].{e}", partition_index + 1),
        _ => format!("{stem} [part {}]", partition_index + 1),
    };
    match base.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(file_name),
        _ => PathBuf::from(file_name),
    }
}
