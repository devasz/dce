use std::fmt;

#[derive(Debug)]
pub enum DceError {
    Domain { message: String, is_fatal: bool },
    ChannelEmpty(String),
    Http(reqwest::Error),
    Io(std::io::Error),
    Json(serde_json::Error),
    Sqlite(String),
    Zip(String),
    Vault(String),
    Ai(String),
    Gateway(String),
    InvalidInput(String),
}

impl DceError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self::Domain {
            message: message.into(),
            is_fatal: true,
        }
    }

    pub fn non_fatal(message: impl Into<String>) -> Self {
        Self::Domain {
            message: message.into(),
            is_fatal: false,
        }
    }

    pub fn is_fatal(&self) -> bool {
        match self {
            Self::Domain { is_fatal, .. } => *is_fatal,
            Self::ChannelEmpty(_) => false,
            _ => true,
        }
    }
}

impl fmt::Display for DceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain { message, .. } => f.write_str(message),
            Self::ChannelEmpty(msg) => f.write_str(msg),
            Self::Http(err) => write!(f, "HTTP error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
            Self::Sqlite(msg) => write!(f, "SQLite error: {msg}"),
            Self::Zip(msg) => write!(f, "ZIP error: {msg}"),
            Self::Vault(msg) => write!(f, "Vault error: {msg}"),
            Self::Ai(msg) => write!(f, "AI CLI error: {msg}"),
            Self::Gateway(msg) => write!(f, "Gateway error: {msg}"),
            Self::InvalidInput(msg) => write!(f, "Invalid input: {msg}"),
        }
    }
}

impl std::error::Error for DceError {}

impl From<reqwest::Error> for DceError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

impl From<std::io::Error> for DceError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for DceError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type Result<T> = std::result::Result<T, DceError>;
