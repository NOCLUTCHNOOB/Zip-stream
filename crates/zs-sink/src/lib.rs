//! Everything that touches the destination directory. All extractors write through here.

pub mod journal;
pub mod limits;
pub mod path;
pub mod perm;
pub mod space;
pub mod writer;

pub use journal::{
    check_header, Checkpoint, Journal, JournalEntry, JournalHeader, Loaded, CACHE_SUFFIX,
    JOURNAL_DIR, PARTIAL_SUFFIX,
};
pub use limits::LimitTracker;
pub use path::{check_windows_component, sanitize_entry_path, sanitize_entry_path_with, RelPath};
pub use perm::{dos_to_system_time, symlink_target_is_safe};
pub use space::{available_space, ensure_space, preallocate, Prealloc};
pub use writer::{DestRoot, EntryWriter, OpenMode, SinkOptions};
