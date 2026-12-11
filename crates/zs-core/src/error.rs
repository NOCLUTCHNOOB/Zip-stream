//! Error type shared by every crate.

/// Result alias used across the workspace.
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("http status {0}")]
    HttpStatus(u16),
    #[error("server does not support ranges")]
    RangeUnsupported,
    #[error("remote file changed during transfer")]
    RemoteChanged,
    #[error("network: {0}")]
    Network(String),
    #[error("corrupt archive: {0}")]
    Corrupt(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("unsafe path: {0}")]
    UnsafePath(String),
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
    /// The archive has protected files and no password was given.
    #[error("a password is needed")]
    PasswordRequired,
    #[error("wrong password")]
    WrongPassword,
    #[error("crc mismatch: {path}")]
    CrcMismatch { path: String },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    /// True only for transient failures worth retrying: HTTP 429/500/502/503/504 and
    /// network errors (which include timeouts).
    pub fn is_retryable(&self) -> bool {
        match self {
            Error::HttpStatus(code) => matches!(code, 429 | 500 | 502 | 503 | 504),
            Error::Network(_) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_statuses() {
        for code in [429u16, 500, 502, 503, 504] {
            assert!(Error::HttpStatus(code).is_retryable(), "{code}");
        }
        for code in [400u16, 403, 404, 416] {
            assert!(!Error::HttpStatus(code).is_retryable(), "{code}");
        }
    }

    #[test]
    fn retryable_kinds() {
        assert!(Error::Network("reset".into()).is_retryable());
        assert!(!Error::Corrupt("x".into()).is_retryable());
        assert!(!Error::RemoteChanged.is_retryable());
        assert!(!Error::UnsafePath("x".into()).is_retryable());
        assert!(!Error::Cancelled.is_retryable());
        assert!(!Error::RangeUnsupported.is_retryable());
        assert!(!Error::Unsupported("x".into()).is_retryable());
        assert!(!Error::LimitExceeded("x".into()).is_retryable());
        assert!(!Error::CrcMismatch { path: "a".into() }.is_retryable());
    }

    #[test]
    fn io_error_converts() {
        let e: Error = std::io::Error::other("boom").into();
        assert!(matches!(e, Error::Io(_)));
        assert!(!e.is_retryable());
    }
}
