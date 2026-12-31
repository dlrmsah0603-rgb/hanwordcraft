//! WordCraft adapter and native editing session for Hangul documents (`.hwp`, `.hwpx`) backed by `rhwp`.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

#[cfg(not(target_arch = "wasm32"))]
mod convert;
#[cfg(not(target_arch = "wasm32"))]
mod export;
#[cfg(all(not(target_arch = "wasm32"), feature = "native-session"))]
mod session;
#[cfg(not(target_arch = "wasm32"))]
mod style;
#[cfg(not(target_arch = "wasm32"))]
mod units;

#[cfg(all(not(target_arch = "wasm32"), feature = "native-session"))]
pub use session::{
    HwpCellPathStep, HwpCellTarget, HwpCharProps, HwpCursor, HwpCursorRect, HwpDirtyBand, HwpEditHint, HwpFindMatch, HwpFormat, HwpPageLayerTree,
    HwpParaProps, HwpPictureHit, HwpPictureTarget, HwpSelectionRect, HwpSession, HwpSkiaRasterizer, HwpTableCellInfo, RenderedHwpBand,
    RenderedHwpPage, SkiaRasterTimings, hwp_perf_enabled, log_hwp_perf, normalize_selection, sniff_image_extension,
};
#[cfg(all(not(target_arch = "wasm32"), feature = "svg-raster"))]
pub use session::{
    HwpFontDb, RasterTimings, rasterize_page_band_svg_timed, rasterize_page_svg, rasterize_page_svg_timed, rasterize_page_svg_with_fontdb_timed,
};

/// Whether `path` has an `.hwp` or `.hwpx` extension (case-insensitive).
pub fn is_hwp_path(path: &std::path::Path) -> bool {
    path.extension().and_then(std::ffi::OsStr::to_str).is_some_and(|e| e.eq_ignore_ascii_case("hwp") || e.eq_ignore_ascii_case("hwpx"))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

use thiserror::Error;

/// Errors returned while importing an `.hwp` or `.hwpx` document.
#[derive(Debug, Error)]
pub enum HwpImportError {
    #[error("password required to open protected Hangul document")]
    PasswordRequired,
    #[error("wrong password for protected Hangul document")]
    WrongPassword,
    #[error("DRM-protected document cannot be opened: {0}")]
    DrmProtected(String),
    #[error("unsupported Hangul document format: {0}")]
    Unsupported(String),
    #[error("failed to parse Hangul document: {0}")]
    Parse(String),
}

/// Whether `bytes` start with an HWP/HWPX/HWPML signature.
#[cfg(not(target_arch = "wasm32"))]
pub fn is_hwp_family(bytes: &[u8]) -> bool {
    !matches!(rhwp::parser::detect_format(bytes), rhwp::parser::FileFormat::Unknown | rhwp::parser::FileFormat::Empty | rhwp::parser::FileFormat::Pdf)
}

#[cfg(target_arch = "wasm32")]
pub fn is_hwp_family(_bytes: &[u8]) -> bool {
    false
}

/// Read an `.hwp` or `.hwpx` document into WordCraft's document model.
pub fn read(bytes: &[u8]) -> Result<wordcraft_doc::Document, HwpImportError> {
    read_with_password(bytes, None)
}

/// Read an `.hwp` or `.hwpx` document, optionally providing a password.
pub fn read_with_password(bytes: &[u8], password: Option<&str>) -> Result<wordcraft_doc::Document, HwpImportError> {
    read_with_password_info(bytes, password).map(|(doc, _)| doc)
}

/// Read an `.hwp` or `.hwpx` document and report whether the source file was password-encrypted.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_with_password_info(bytes: &[u8], password: Option<&str>) -> Result<(wordcraft_doc::Document, bool), HwpImportError> {
    let parsed = match password {
        Some(pw) => rhwp::parse_document_with_password(bytes, pw.as_bytes()),
        None => rhwp::parse_document(bytes),
    }
    .map_err(map_parse_error)?;

    let encrypted = parsed.header.encrypted;
    Ok((convert::convert_document(&parsed), encrypted))
}

#[cfg(target_arch = "wasm32")]
pub fn read_with_password_info(_bytes: &[u8], _password: Option<&str>) -> Result<(wordcraft_doc::Document, bool), HwpImportError> {
    Err(HwpImportError::Unsupported("HWP/HWPX import is not available in WebAssembly builds".into()))
}

/// Write a WordCraft `Document` to `.hwp` bytes.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_hwp(doc: &wordcraft_doc::Document) -> Result<Vec<u8>, HwpImportError> {
    export::write_hwp(doc)
}

/// Write a WordCraft `Document` to `.hwpx` bytes.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_hwpx(doc: &wordcraft_doc::Document) -> Result<Vec<u8>, HwpImportError> {
    export::write_hwpx(doc)
}

#[cfg(target_arch = "wasm32")]
pub fn write_hwp(_doc: &wordcraft_doc::Document) -> Result<Vec<u8>, HwpImportError> {
    Err(HwpImportError::Unsupported("HWP export is not available in WebAssembly builds".into()))
}

#[cfg(target_arch = "wasm32")]
pub fn write_hwpx(_doc: &wordcraft_doc::Document) -> Result<Vec<u8>, HwpImportError> {
    Err(HwpImportError::Unsupported("HWPX export is not available in WebAssembly builds".into()))
}

#[cfg(not(target_arch = "wasm32"))]
fn map_parse_error(err: rhwp::parser::ParseError) -> HwpImportError {
    use rhwp::parser::ParseError;
    use rhwp::parser::crypto::CryptoError;
    use rhwp::parser::hwp3::{Hwp3Error, crypto::Hwp3CryptoError};
    use rhwp::parser::hwpx::HwpxError;

    match err {
        ParseError::EncryptedDocument => HwpImportError::PasswordRequired,
        ParseError::CryptoError(CryptoError::WrongPassword)
        | ParseError::HwpxError(HwpxError::WrongPasswordOrCorruptPayload)
        | ParseError::Hwp3Error(Hwp3Error::CryptoError { source: Hwp3CryptoError::WrongPasswordOrCorruptPayload }) => HwpImportError::WrongPassword,
        ParseError::UnsupportedFormat { code: "DRM_PROTECTED", hint, .. } => HwpImportError::DrmProtected(hint.to_string()),
        ParseError::UnsupportedFormat { format, hint, .. } => HwpImportError::Unsupported(format!("{format}: {hint}")),
        ParseError::CryptoError(CryptoError::UnsupportedScheme { .. }) | ParseError::HwpxError(HwpxError::UnsupportedEncryption(_)) => {
            HwpImportError::Unsupported(err.to_string())
        }
        other => HwpImportError::Parse(other.to_string()),
    }
}
