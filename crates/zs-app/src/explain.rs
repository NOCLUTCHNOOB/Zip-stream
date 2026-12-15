//! Errors in words a person can act on.

use std::io::ErrorKind;

use serde::Serialize;
use zs_engine::{scrub, Error};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub message: String,
    /// The technical text, without secrets from the link.
    pub detail: String,
    /// The user pressed Stop; this is not an error.
    pub stopped: bool,
    /// Something was left that running again would continue.
    pub can_resume: bool,
    /// A big file that was only partly written and will be continued, not started again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<Kept>,
    /// The password is missing or wrong: the window asks for it and tries again.
    pub password: bool,
}

/// A half-written file inside an archive, and how much of it is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Kept {
    pub name: String,
    pub bytes: u64,
    /// A position is saved: false means the file is only partly written and starts again.
    pub saved: bool,
}

impl Failure {
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: String::new(),
            stopped: false,
            can_resume: false,
            kept: None,
            password: false,
        }
    }
}

const REPLACE: &str = "turn on \u{201c}Replace files that are already there\u{201d}";

pub fn explain(e: &Error) -> Failure {
    let detail = scrub(&e.to_string());
    let lower = detail.to_lowercase();
    let message = match e {
        Error::Cancelled => "Stopped.".to_string(),
        Error::PasswordRequired => {
            "This archive is password-protected. Enter the password and try again.".into()
        }
        Error::WrongPassword => "That password doesn't match. Check it and try again.".into(),
        // Garbage that slipped past the quick password check looks like damage.
        Error::Corrupt(_) if may_be_the_password(&lower) => {
            "The data didn't check out: the file is damaged, or the password is wrong.".into()
        }
        // Only the errors that really say "unsupported encryption": a file or link whose name
        // happens to contain "password" or "encrypted" must not be mistaken for one.
        Error::Unsupported(m) if m == "encrypted" || m.to_lowercase().contains("encryption") => {
            "This archive is protected in a way ZipStream can't open yet.".into()
        }
        Error::HttpStatus(401 | 403) => {
            "The server refused the link. It may have expired: copy a fresh one.".into()
        }
        Error::HttpStatus(404 | 410) => "The server has no file at that link.".into(),
        Error::HttpStatus(code) => format!("The server answered with error {code}."),
        Error::Network(_) => {
            "Couldn't reach the server. Check your connection and try again.".into()
        }
        Error::RemoteChanged => format!(
            "The file changed since the unfinished run here. Choose another place, or {REPLACE}."
        ),
        Error::Corrupt(_) | Error::CrcMismatch { .. } => format!("The file is damaged ({detail})."),
        Error::Io(io) => {
            match io.kind() {
                ErrorKind::AlreadyExists => {
                    let text = io.to_string();
                    let name = text.split(" already exists").next().unwrap_or(&text);
                    format!("\u{201c}{name}\u{201d} is already there. Choose another place, or {REPLACE}.")
                }
                ErrorKind::PermissionDenied => {
                    "Not allowed to read or write there. Choose another folder.".into()
                }
                ErrorKind::StorageFull => "The disk is full.".into(),
                ErrorKind::NotFound => detail.trim_start_matches("io: ").to_string(),
                _ => detail.clone(),
            }
        }
        Error::LimitExceeded(m) if m.contains("disk space") => {
            "There isn't enough free disk space.".into()
        }
        Error::Unsupported(m) => capitalized(m),
        _ => detail.clone(),
    };
    Failure {
        message,
        detail,
        stopped: matches!(e, Error::Cancelled),
        can_resume: false,
        kept: None,
        // A checksum failure that may be a wrong password asks for the password again.
        password: matches!(e, Error::PasswordRequired | Error::WrongPassword)
            || matches!(e, Error::Corrupt(_) if may_be_the_password(&lower)),
    }
}

/// The checksum messages that cannot tell a wrong password from damaged data.
fn may_be_the_password(lower: &str) -> bool {
    lower.contains("password is wrong") || lower.contains("wrong password or damaged")
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}.",
            first.to_uppercase(),
            chars.as_str().trim_end_matches('.')
        ),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_errors_say_what_to_do() {
        let m = |e: Error| explain(&e).message;
        assert!(m(Error::PasswordRequired).contains("Enter the password"));
        assert!(m(Error::WrongPassword).contains("doesn't match"));
        assert!(m(Error::Corrupt(
            "x (the data is damaged or the password is wrong)".into()
        ))
        .contains("or the password is wrong"));
        assert!(
            m(Error::Unsupported("strong (certificate) encryption".into()))
                .contains("can't open yet")
        );
        assert!(m(Error::HttpStatus(403)).contains("expired"));
        let exists = std::io::Error::new(
            ErrorKind::AlreadyExists,
            "keep.txt already exists in the destination; choose another folder, or restart",
        );
        let got = m(Error::Io(exists));
        assert!(
            got.starts_with("\u{201c}keep.txt\u{201d} is already there"),
            "{got}"
        );
        assert!(explain(&Error::Cancelled).stopped);
        // A RAR checksum failure may be the password: say so and ask for it again.
        let rar = explain(&Error::Corrupt(
            "RAR: checksum mismatch (wrong password or damaged data)".into(),
        ));
        assert!(
            rar.message.contains("or the password is wrong"),
            "{}",
            rar.message
        );
        assert!(rar.password);
        // Plain damage in a file that merely has "password" in its name stays plain damage.
        let named = explain(&Error::CrcMismatch {
            path: "backup/passwords.txt".into(),
        });
        assert!(
            named.message.starts_with("The file is damaged"),
            "{}",
            named.message
        );
        assert!(!named.password);
        // A link with "encrypted" in it, failing on the network, is still a network error.
        let net = explain(&Error::Network(
            "GET http://h/encrypted/f.zip failed".into(),
        ));
        assert!(
            net.message.contains("Couldn't reach the server"),
            "{}",
            net.message
        );
        // The "download the file first" advice for a protected RAR is kept, not replaced.
        let range = explain(&Error::Unsupported(
            "a password-protected RAR archive needs a server that supports range requests; \
             download the file first, then extract the saved file"
                .into(),
        ));
        assert!(
            range.message.contains("download the file first"),
            "{}",
            range.message
        );
        let f = explain(&Error::Network("GET http://h/f?token=SECRET failed".into()));
        assert!(!f.detail.contains("SECRET") && !f.message.contains("SECRET"));
    }
}
