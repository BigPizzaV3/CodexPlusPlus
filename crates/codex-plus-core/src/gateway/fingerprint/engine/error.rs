// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline scoring only.
use std::fmt;

/// An lmfpd error. The message is the same in every lmfpd SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    #[allow(dead_code)]
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
