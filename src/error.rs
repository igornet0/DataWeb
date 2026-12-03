//! Error type shared by DataWeb internals.

use datacode_abi::DatacodeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Value,
    Type,
    Io,
    Runtime,
    Permission,
    Key,
}

#[derive(Debug, Clone)]
pub struct WebError {
    pub kind: Kind,
    pub message: String,
}

impl WebError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Value,
            message: format!("ValueError: {}", msg.into()),
        }
    }

    pub fn type_err(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Type,
            message: format!("TypeError: {}", msg.into()),
        }
    }

    pub fn io(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Io,
            message: format!("IOError: {}", msg.into()),
        }
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Runtime,
            message: format!("RuntimeError: {}", msg.into()),
        }
    }

    /// Permission denial using the historical `web` wording (`permission denied: KEY`).
    pub fn denied(key: &str) -> Self {
        Self {
            kind: Kind::Permission,
            message: format!("permission denied: {}", key),
        }
    }

    /// Missing attribute / key.
    pub fn key(msg: impl Into<String>) -> Self {
        Self {
            kind: Kind::Key,
            message: format!("KeyError: {}", msg.into()),
        }
    }

    pub fn code(&self) -> DatacodeError {
        match self.kind {
            Kind::Type => DatacodeError::TypeError,
            Kind::Value => DatacodeError::ValueError,
            Kind::Io => DatacodeError::IOError,
            Kind::Runtime => DatacodeError::RuntimeError,
            Kind::Permission => DatacodeError::PermissionError,
            Kind::Key => DatacodeError::KeyError,
        }
    }
}

impl std::fmt::Display for WebError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for WebError {}
