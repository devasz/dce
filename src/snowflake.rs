use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::DceError;
use crate::time::Timestamp;

pub const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Snowflake(pub u64);

impl Snowflake {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub fn to_timestamp(self) -> Timestamp {
        let millis = ((self.0 >> 22) as i64).saturating_add(DISCORD_EPOCH_MS);
        Timestamp::from_millis(millis)
    }

    #[inline]
    pub fn from_timestamp(ts: Timestamp) -> Self {
        let delta = ts.timestamp_millis().saturating_sub(DISCORD_EPOCH_MS);
        if delta <= 0 {
            Self::ZERO
        } else {
            Self((delta as u64) << 22)
        }
    }

    pub fn try_parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(num) = trimmed.parse::<u64>() {
            return Some(Self(num));
        }
        Timestamp::parse_rfc3339(trimmed).map(Self::from_timestamp)
    }
}

impl fmt::Display for Snowflake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Snowflake {
    type Err = DceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_parse(s).ok_or_else(|| DceError::InvalidInput(format!("Invalid snowflake '{s}'")))
    }
}

impl Serialize for Snowflake {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut buf = Vec::with_capacity(20);
        crate::fast_writer::write_u64_into(self.0, &mut buf);
        let s = unsafe { std::str::from_utf8_unchecked(&buf) };
        serializer.serialize_str(s)
    }
}

impl<'de> Deserialize<'de> for Snowflake {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Str(String),
            Num(u64),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Str(s) => s
                .parse::<u64>()
                .map(Self)
                .map_err(serde::de::Error::custom),
            Raw::Num(n) => Ok(Self(n)),
        }
    }
}
