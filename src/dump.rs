use std::path::Path;

use serde_json::Value;

use crate::error::{DceError, Result};
use crate::snowflake::Snowflake;
use crate::zip_io::read_zip_entry_case_insensitive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDumpChannel {
    pub id: Snowflake,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDump {
    pub channels: Vec<DataDumpChannel>,
}

impl DataDump {
    pub fn parse_index(json: &Value) -> Result<Self> {
        let obj = json.as_object().ok_or_else(|| {
            DceError::InvalidInput("Expected JSON object in messages/index.json".into())
        })?;
        let mut channels = Vec::with_capacity(obj.len());
        for (k, v) in obj {
            let Some(name) = v.as_str() else {
                continue;
            };
            let id = k.parse::<Snowflake>()?;
            channels.push(DataDumpChannel {
                id,
                name: name.to_string(),
            });
        }
        Ok(Self { channels })
    }

    pub fn load_zip(path: &Path) -> Result<Self> {
        let raw = read_zip_entry_case_insensitive(path, "messages/index.json")?.ok_or_else(|| {
            DceError::InvalidInput(
                "Failed to locate messages/index.json inside the data package.".into(),
            )
        })?;
        let json: Value = serde_json::from_slice(&raw)?;
        Self::parse_index(&json)
    }
}
