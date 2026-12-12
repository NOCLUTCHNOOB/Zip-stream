//! A password, kept out of logs.

use std::fmt;
use std::sync::Arc;

/// A password for a protected archive. Cheap to clone, and `Debug` never shows it. It has no
/// `Serialize` on purpose, so it cannot end up in a saved file by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(Arc<str>);

impl Password {
    pub fn new(text: impl AsRef<str>) -> Self {
        Self(Arc::from(text.as_ref()))
    }

    /// The password as UTF-8, which is what zip programs use for non-ASCII passwords.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// The password as text, for libraries that take a string (7z, RAR).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(hidden)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_it() {
        let p = Password::new("hunter2");
        assert!(!format!("{p:?}").contains("hunter2"));
        assert!(!format!("{:?}", Some(p.clone())).contains("hunter2"));
        assert_eq!(p.as_bytes(), b"hunter2");
        assert_eq!(p.as_str(), "hunter2");
    }
}
