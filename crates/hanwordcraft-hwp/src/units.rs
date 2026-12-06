//! Unit, color, and border metric conversions between HWP IR (`HWPUNIT`) and WordCraft (`pt`).

use rhwp::model::color as hwp_color;
use rhwp::model::document::DocInfo;
use rhwp::model::style::BORDER_WIDTHS;
use wordcraft_doc::Rgb;

/// 1 inch = 7200 HWPUNIT = 72 pt, so 1 pt = 100 HWPUNIT.
pub(crate) const HWPUNIT_PER_PT: f32 = 100.0;

/// Convert signed HWPUNIT to points, clamping non-finite results to 0.0.
pub(crate) fn hwpunit_to_pt(hu: i32) -> f32 {
    let pt = hu as f32 / HWPUNIT_PER_PT;
    if pt.is_finite() { pt } else { 0.0 }
}

/// Convert unsigned HWPUNIT to points, clamping non-finite results to 0.0.
pub(crate) fn hwpunit_u32_to_pt(hu: u32) -> f32 {
    let pt = hu as f32 / HWPUNIT_PER_PT;
    if pt.is_finite() { pt } else { 0.0 }
}

/// One HWP `CHAR` margin unit in HWPUNIT: `Normal` style base_size / 200 (default 10pt -> 5 HU).
///
/// Mirrors `rhwp::renderer::style_resolver::para_margin_char_unit_hu`.
pub(crate) fn para_margin_char_unit_hu(doc_info: &DocInfo) -> f64 {
    let base_size = doc_info
        .styles
        .first()
        .and_then(|style| doc_info.char_shapes.get(style.char_shape_id as usize))
        .map(|shape| shape.base_size)
        .filter(|&size| size > 0)
        .unwrap_or(1000);
    base_size as f64 / 200.0
}

/// Convert an HWP `ParaShape` stored margin/spacing value (2x HWPUNIT, odd = CHAR unit) to points.
pub(crate) fn para_margin_to_pt(stored: i32, char_unit_hu: f64) -> f32 {
    let hu = if stored % 2 != 0 { ((stored - 1) / 2) as f64 * char_unit_hu } else { (stored / 2) as f64 };
    let pt = (hu / f64::from(HWPUNIT_PER_PT)) as f32;
    if pt.is_finite() { pt } else { 0.0 }
}

/// Convert an HWP `ColorRef` (`0x00BBGGRR`) to RGB when opaque (high byte == 0).
pub(crate) fn colorref_to_rgb(color: u32) -> Option<Rgb> {
    let rgb = hwp_color::opaque_rgb(color)?;
    Some(Rgb((rgb & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, ((rgb >> 16) & 0xFF) as u8))
}

/// Convert an HWP character shade color to RGB, ignoring sentinels (`NONE`, white, zero-unset).
pub(crate) fn char_shade_to_rgb(color: u32) -> Option<Rgb> {
    let rgb = hwp_color::char_shade(color)?;
    Some(Rgb((rgb & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, ((rgb >> 16) & 0xFF) as u8))
}

/// Convert an HWP border width index (`0..16`) from mm to points.
pub(crate) fn border_width_pt(index: u8) -> f32 {
    let mm = BORDER_WIDTHS.get(usize::from(index)).map_or(0.1, |(w, _)| *w);
    ((mm * 72.0 / 25.4) as f32).clamp(0.1, 24.0)
}
