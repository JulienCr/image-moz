//! Audio and video through Windows Media Foundation.
//!
//! Files are always opened through a shared-read stream, so tools can keep rewriting a render
//! that is being previewed.

pub mod player;
pub mod reader;

use std::path::Path;
use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFByteStream, MF_BYTESTREAM_ORIGIN_NAME, MF_VERSION, MFCreateMFByteStreamOnStream,
    MFSTARTUP_LITE, MFStartup,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, STGM_READ, STGM_SHARE_DENY_NONE};
use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;
use windows::core::{HSTRING, PCWSTR};

pub use player::{Phase, Player, Status, Volume};

use crate::wic::ComGuard;

/// The calling thread's membership of COM, with Media Foundation running.
///
/// Media Foundation and the multithreaded apartment are never shut down: a reader may be
/// released on another thread after the one that created it has left COM.
pub(crate) struct MfSession {
    _com: ComGuard,
}

impl MfSession {
    pub(crate) fn new() -> windows::core::Result<Self> {
        static RUNTIME: OnceLock<windows::core::Result<()>> = OnceLock::new();
        let start = || unsafe {
            CoIncrementMTAUsage()?;
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
        };
        RUNTIME.get_or_init(start).clone()?;
        Ok(Self { _com: ComGuard::new() })
    }
}

/// Byte stream over `path` that does not lock the file against writers or renames.
pub(crate) fn open_byte_stream(path: &Path) -> windows::core::Result<IMFByteStream> {
    let name = HSTRING::from(path.as_os_str());
    let stream = unsafe {
        SHCreateStreamOnFileEx(&name, (STGM_READ | STGM_SHARE_DENY_NONE).0, 0, false, None)?
    };
    let bytes = unsafe { MFCreateMFByteStreamOnStream(&stream)? };
    // Without the name, the container is guessed from the content only.
    let attributes: IMFAttributes = windows::core::Interface::cast(&bytes)?;
    unsafe { attributes.SetString(&MF_BYTESTREAM_ORIGIN_NAME, PCWSTR(name.as_ptr()))? };
    Ok(bytes)
}

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media").join(name)
}
