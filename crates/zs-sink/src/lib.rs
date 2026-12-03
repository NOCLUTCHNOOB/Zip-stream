//! Everything that touches the destination directory. All extractors write through here.

pub mod path;

pub use path::{check_windows_component, sanitize_entry_path, sanitize_entry_path_with, RelPath};
