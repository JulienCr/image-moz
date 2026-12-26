//! How names and paths are compared, never what is displayed or handed to the system; and how
//! a listed file is read.

use std::fs::{DirEntry, Metadata};
use std::io;

/// Comparison form of a name or path: lowercase.
#[cfg(not(target_os = "macos"))]
pub fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// Comparison form of a name or path: lowercase NFC, as the Finder hands out decomposed names.
#[cfg(target_os = "macos")]
pub fn fold(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    // ASCII is already NFC, and nearly every path is ASCII: skip the decomposition.
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.to_lowercase().nfc().collect()
}

/// Metadata of a plain file out of a folder listing.
#[cfg(target_os = "macos")]
pub fn listed_metadata(item: &DirEntry) -> io::Result<Metadata> {
    // Relative to the open folder: no walk down the whole path again.
    item.metadata()
}

/// Metadata of a plain file out of a folder listing.
#[cfg(not(target_os = "macos"))]
pub fn listed_metadata(item: &DirEntry) -> io::Result<Metadata> {
    // NTFS listings can lag behind the file, so ask the file itself.
    item.path().metadata()
}
