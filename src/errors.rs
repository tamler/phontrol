use serde_json::Value;
use thiserror::Error;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_TIMEOUT: i32 = 3;
pub const EXIT_DEVICE: i32 = 4;

#[derive(Debug, Error)]
#[error("{message}")]
pub struct PhontrolError {
    pub code: String,
    pub message: String,
    pub exit_code: i32,
    pub last_state: Option<Value>,
    pub data: Option<Value>,
}

impl PhontrolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code: EXIT_ERROR,
            last_state: None,
            data: None,
        }
    }

    pub fn with_exit(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
            last_state: None,
            data: None,
        }
    }

    pub fn validation(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::with_exit(code, message, EXIT_USAGE)
    }

    pub fn stale_ref(message: impl Into<String>) -> Self {
        Self::with_exit("stale_ref", message, EXIT_USAGE)
    }

    pub fn device(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::with_exit(code, message, EXIT_DEVICE)
    }

    pub fn timeout(message: impl Into<String>, last_state: Option<Value>) -> Self {
        Self {
            code: "timeout".to_string(),
            message: message.into(),
            exit_code: EXIT_TIMEOUT,
            last_state,
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

pub type Result<T> = std::result::Result<T, PhontrolError>;
