//! How names and paths are compared; never what is displayed or handed to the system.

/// Comparison form of a name or path: lowercase.
#[cfg(not(target_os = "macos"))]
pub fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// Comparison form of a name or path: lowercase NFC, as the Finder hands out decomposed names.
#[cfg(target_os = "macos")]
pub fn fold(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    text.to_lowercase().nfc().collect()
}
