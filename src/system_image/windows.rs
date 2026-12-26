//! HEIC/HEIF and AVIF through the Windows Imaging Component.
//!
//! WIC only decodes them when the matching Microsoft Store codec is installed.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use image::RgbaImage;
use windows::Win32::Foundation::{E_OUTOFMEMORY, GENERIC_READ};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapFrameDecode,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::PCWSTR;

use super::Codec;
use crate::formats::DecodeError;

const MAX_PIXELS: u64 = 1 << 28;
const HEIF_EXTENSIONS: &str = "Extensions d'image HEIF (et Extensions vidéo HEVC)";
const AVIF_EXTENSIONS: &str = "Extension vidéo AV1 (ou Extensions d'image AVIF)";

/// WIC reports these when no installed codec claims the file.
const MISSING_CODEC_HRESULTS: [u32; 3] = [
    0x8898_2F50, // WINCODEC_ERR_COMPONENTNOTFOUND
    0x8898_2F07, // WINCODEC_ERR_UNKNOWNIMAGEFORMAT
    0xC00D_5212, // MF_E_TOPO_CODEC_NOT_FOUND
];

impl Codec {
    fn store_extension(self) -> &'static str {
        match self {
            Codec::Heif => HEIF_EXTENSIONS,
            Codec::Avif => AVIF_EXTENSIONS,
        }
    }
}

/// Initialises COM on the calling thread and undoes it on drop.
pub(crate) struct ComGuard(bool);

impl ComGuard {
    pub(crate) fn new() -> Self {
        // S_OK and S_FALSE both need a matching uninitialize; a conflicting apartment model does not.
        ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn system_error(cause: impl std::fmt::Display) -> DecodeError {
    DecodeError::SystemImage(format!("wic error: {cause}"))
}

fn with_frame<T>(
    path: &Path,
    codec: Codec,
    f: impl FnOnce(&IWICImagingFactory, &IWICBitmapFrameDecode) -> windows::core::Result<T>,
) -> Result<T, DecodeError> {
    // Declared first so every COM object below is released before `CoUninitialize`.
    let _com = ComGuard::new();
    let run = || {
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?
        };
        let frame = unsafe { decoder.GetFrame(0)? };
        f(&factory, &frame)
    };
    run().map_err(|e| {
        if MISSING_CODEC_HRESULTS.contains(&(e.code().0 as u32)) {
            DecodeError::MissingCodec(codec.store_extension())
        } else {
            system_error(e)
        }
    })
}

fn size(frame: &IWICBitmapFrameDecode) -> windows::core::Result<(u32, u32)> {
    let (mut w, mut h) = (0, 0);
    unsafe { frame.GetSize(&mut w, &mut h)? };
    Ok((w, h))
}

pub fn dimensions(path: &Path, codec: Codec) -> Result<(u32, u32), DecodeError> {
    with_frame(path, codec, |_, frame| size(frame))
}

pub fn decode(path: &Path, codec: Codec) -> Result<RgbaImage, DecodeError> {
    let (w, h, raw) = with_frame(path, codec, |factory, frame| {
        let (w, h) = size(frame)?;
        if u64::from(w) * u64::from(h) > MAX_PIXELS {
            return Err(E_OUTOFMEMORY.into());
        }
        let converter = unsafe { factory.CreateFormatConverter()? };
        unsafe {
            converter.Initialize(
                frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
        }
        let mut raw = vec![0u8; w as usize * h as usize * 4];
        unsafe { converter.CopyPixels(std::ptr::null(), w * 4, &mut raw)? };
        Ok((w, h, raw))
    })?;
    RgbaImage::from_raw(w, h, raw).ok_or_else(|| system_error("bad pixel buffer"))
}
