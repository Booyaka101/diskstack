use std::fmt;

#[derive(Debug, Clone)]
pub struct DiskStackError(pub String);

impl DiskStackError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for DiskStackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiskStackError {}

pub type Result<T> = std::result::Result<T, DiskStackError>;
