//! HEIC/HEIF and AVIF, decoded by the codecs of the OS.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::{decode, dimensions};
#[cfg(target_os = "macos")]
pub(crate) use self::macos::to_rgba;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use self::windows::ComGuard;
#[cfg(windows)]
pub use self::windows::{decode, dimensions};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    Heif,
    Avif,
}

impl Codec {
    /// Codec family from the `ftyp` box at the start of an ISO base media file.
    pub fn sniff(head: &[u8]) -> Option<Codec> {
        if head.get(4..8) != Some(b"ftyp") {
            return None;
        }
        Some(match head.get(8..12) {
            Some(b"avif" | b"avis") => Codec::Avif,
            _ => Codec::Heif,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_the_codec_family() {
        assert_eq!(Codec::sniff(b"\0\0\0\x1cftypavif\0\0\0\0"), Some(Codec::Avif));
        assert_eq!(Codec::sniff(b"\0\0\0\x18ftypheic\0\0\0\0"), Some(Codec::Heif));
        assert_eq!(Codec::sniff(b"\0\0\0\x18ftypmif1\0\0\0\0"), Some(Codec::Heif));
        assert_eq!(Codec::sniff(b"RIFF....WEBPVP8X"), None);
    }
}
