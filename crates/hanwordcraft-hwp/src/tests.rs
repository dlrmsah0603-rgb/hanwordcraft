use super::*;
use crate::units::{border_width_pt, char_shade_to_rgb, colorref_to_rgb, hwpunit_to_pt, para_margin_to_pt};
use wordcraft_doc::para::OBJ;
use wordcraft_doc::{Block, Rgb};

fn fixture(rel: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rhwp_original/saved").join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()))
}

fn assert_doc_invariants(doc: &wordcraft_doc::Document) {
    assert!(!doc.body.is_empty(), "document body must be non-empty");
    for block in &doc.body {
        assert_block_invariants(block);
    }
}

fn assert_block_invariants(block: &Block) {
    match block {
        Block::Para(p) => {
            let run_sum: usize = p.runs.iter().map(|r| r.len).sum();
            assert_eq!(run_sum, p.text.len(), "run byte lengths must equal paragraph text length");
            let obj_count = p.text.chars().filter(|&c| c == OBJ).count();
            assert_eq!(obj_count, p.objects.len(), "U+FFFC markers must match inline objects");
        }
        Block::Table(t) => {
            assert!(!t.grid.is_empty(), "table grid must be non-empty");
            for row in &t.rows {
                for cell in &row.cells {
                    assert!(!cell.blocks.is_empty(), "cell blocks must be non-empty");
                    for child in &cell.blocks {
                        assert_block_invariants(child);
                    }
                }
            }
        }
    }
}

#[test]
fn unit_and_color_conversions_are_accurate() {
    assert!((hwpunit_to_pt(1000) - 10.0).abs() < 1e-4);
    assert!((para_margin_to_pt(2000, 5.0) - 10.0).abs() < 1e-4);
    // Odd value = CHAR unit: (1001 - 1) / 2 = 500 chars * 5 HU/char = 2500 HU = 25 pt.
    assert!((para_margin_to_pt(1001, 5.0) - 25.0).abs() < 1e-4);

    assert_eq!(colorref_to_rgb(0x00FF_0010), Some(Rgb(0x10, 0x00, 0xFF)));
    assert_eq!(colorref_to_rgb(0xFF00_0000), None);
    assert_eq!(char_shade_to_rgb(0xFFFF_FFFF), None);
    assert_eq!(char_shade_to_rgb(0x0000_0000), None);
    assert_eq!(char_shade_to_rgb(0x00D8_D8D8), Some(Rgb(0xD8, 0xD8, 0xD8)));
    assert!(border_width_pt(0) > 0.0);
    assert!(border_width_pt(10) > border_width_pt(0));
}

#[test]
fn sample_hwp_and_hwpx_documents_open_cleanly() {
    for name in ["blank2010.hwp", "111exam_social.hwp", "pr360-edward.hwp", "blank_hwpx.hwpx", "s-hwpx-02.hwpx"] {
        let bytes = fixture(name);
        let doc = read(&bytes).unwrap_or_else(|e| panic!("failed to import {name}: {e}"));
        assert_doc_invariants(&doc);
        assert!(doc.last_section.page_w > 100.0 && doc.last_section.page_h > 100.0, "{name}: valid page dimensions");
    }
}

#[test]
fn sample_hwp_extracts_text_and_tables() {
    let bytes = fixture("111exam_social.hwp");
    let doc = read(&bytes).unwrap();
    assert_doc_invariants(&doc);
    let plain = doc.plain_text(wordcraft_doc::StoryRef::Body);
    assert!(!plain.trim().is_empty(), "111exam_social.hwp should contain non-empty text");
}

#[test]
fn hostile_and_truncated_inputs_return_error_without_panicking() {
    let cases: &[&[u8]] = &[
        b"",
        b"not an hwp file at all",
        &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00],
        b"PK\x03\x04truncated-zip",
        b"HWP Document File\x00truncated-hwp3",
        b"\x9b DRMONE protected",
    ];
    for case in cases {
        let res = read(case);
        assert!(res.is_err(), "expected error for invalid input len={}", case.len());
    }
    assert!(matches!(read(b"\x9b DRMONE protected"), Err(HwpImportError::DrmProtected(_))));
}

#[test]
fn bin_data_lookup_uses_one_based_position_before_storage_id() {
    use rhwp::model::bin_data::{BinDataBytes, BinDataContent};

    let contents = vec![
        BinDataContent { id: 0x000C, data: BinDataBytes::Loaded(vec![1]), extension: "png".into() },
        BinDataContent { id: 0x0001, data: BinDataBytes::Loaded(vec![2]), extension: "bmp".into() },
    ];
    let first = crate::convert::find_bin_data_content(&contents, 1).unwrap();
    assert_eq!(first.id, 0x000C, "bin_data_id=1 must resolve to index 0 (storage_id 0x000C)");
    let second = crate::convert::find_bin_data_content(&contents, 2).unwrap();
    assert_eq!(second.id, 0x0001, "bin_data_id=2 must resolve to index 1 (storage_id 0x0001)");
    let sparse = crate::convert::find_bin_data_content(&contents, 0x000C).unwrap();
    assert_eq!(sparse.id, 0x000C, "out-of-range id falls back to matching storage_id");
}

#[cfg(feature = "native-session")]
#[test]
fn hwp_session_opens_and_renders_page_rgba() {
    for name in ["111exam_social.hwp", "s-hwpx-02.hwpx"] {
        let bytes = fixture(name);
        let session = HwpSession::open(&bytes, None, None).unwrap_or_else(|e| panic!("open {name}: {e}"));
        assert!(session.page_count() >= 1, "{name}: page_count >= 1");
        let page = session.render_page_rgba(0, 1.0).unwrap_or_else(|e| panic!("render {name}: {e}"));
        assert!(page.width_px > 0 && page.height_px > 0, "{name}: valid bitmap dims");
        assert_eq!(page.rgba_premul.len(), (page.width_px * page.height_px * 4) as usize);
        let has_non_white = page.rgba_premul.as_chunks::<4>().0.iter().any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
        assert!(has_non_white, "{name}: rendered page should contain visible ink");
    }
}

#[cfg(feature = "native-session")]
#[test]
fn hwp_session_edit_undo_redo_and_export_roundtrip() {
    for (name, fmt) in [("blank2010.hwp", HwpFormat::Hwp), ("s-hwpx-02.hwpx", HwpFormat::Hwpx)] {
        let bytes = fixture(name);
        let mut session = HwpSession::open(&bytes, None, Some(fmt)).unwrap();
        let mut cursor = HwpCursor::default();
        let rev0 = session.revision();

        session.insert_text(&mut cursor, "한글 테스트").unwrap();
        assert!(session.is_dirty());
        assert!(session.can_undo());
        assert!(session.revision() > rev0);
        assert_eq!(cursor.char_offset, 6);

        assert!(session.undo(&mut cursor));
        assert!(session.can_redo());
        assert_eq!(cursor.char_offset, 0);

        assert!(session.redo(&mut cursor));
        assert_eq!(cursor.char_offset, 6);

        let exported = session.export_bytes(Some(fmt)).unwrap();
        let reopened = HwpSession::open(&exported, None, Some(fmt)).unwrap();
        assert!(reopened.page_count() >= 1);
    }
}

#[cfg(feature = "native-session")]
#[test]
fn hwp_session_export_pdf_produces_pdf_header() {
    let bytes = fixture("s-hwpx-02.hwpx");
    let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwpx)).unwrap();
    let pdf = session.export_pdf().unwrap();
    assert!(pdf.starts_with(b"%PDF-"), "expected PDF header");
}

#[cfg(feature = "native-session")]
#[test]
fn failed_mutation_preserves_undo_redo_dirty_and_revision() {
    let bytes = fixture("blank2010.hwp");

    // Clean session stays clean with unchanged revision and empty undo stack.
    let mut clean = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let clean_rev = clean.revision();
    let mut bad_cursor = HwpCursor { section_idx: 999, para_idx: 0, char_offset: 0, cell: None };
    assert!(clean.delete_range_in_current_para(&mut bad_cursor, 0, 2).is_err());
    assert!(!clean.is_dirty());
    assert!(!clean.can_undo());
    assert_eq!(clean.revision(), clean_rev);
    assert_eq!(bad_cursor.char_offset, 0);

    // Session with redo branch keeps redo/undo/revision intact when mutation fails.
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    session.insert_text(&mut cursor, "hello").unwrap();
    assert!(session.undo(&mut cursor));
    assert!(session.can_redo());
    let can_undo_before = session.can_undo();
    let rev_before = session.revision();
    let dirty_before = session.is_dirty();

    let mut invalid = HwpCursor { section_idx: 999, para_idx: 0, char_offset: 3, cell: None };
    assert!(session.delete_range_in_current_para(&mut invalid, 0, 2).is_err());
    assert!(session.can_redo(), "failed mutation must not discard redo stack");
    assert_eq!(session.can_undo(), can_undo_before);
    assert_eq!(session.revision(), rev_before);
    assert_eq!(session.is_dirty(), dirty_before);
    assert_eq!(invalid.char_offset, 3);
}

#[cfg(feature = "svg-raster")]
#[test]
fn render_page_svg_and_rasterize_page_svg_produce_valid_bitmap() {
    let bytes = fixture("111exam_social.hwp");
    let session = HwpSession::open(&bytes, None, None).unwrap();
    let svg = session.render_page_svg(0).unwrap();
    assert!(!svg.is_empty());
    let (page, timings) = rasterize_page_svg_timed(0, &svg, 1.0).unwrap();
    assert!(timings.usvg_parse_ms >= 0.0 && timings.resvg_render_ms >= 0.0);
    assert!(page.width_px > 0 && page.height_px > 0);
    assert_eq!(page.rgba_premul.len(), (page.width_px * page.height_px * 4) as usize);
    let has_non_white = page.rgba_premul.as_chunks::<4>().0.iter().any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
    assert!(has_non_white, "rasterized SVG page should contain visible ink");
}

#[cfg(feature = "native-session")]
#[test]
fn consecutive_typing_and_backspace_coalesce_undo_groups() {
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();

    // Consecutive short inserts coalesce into one undo snapshot.
    session.insert_text(&mut cursor, "a").unwrap();
    session.insert_text(&mut cursor, "b").unwrap();
    session.insert_text(&mut cursor, "c").unwrap();
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "abc");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "");
    assert_eq!(cursor.char_offset, 0);

    // Whitespace closes the word group so the next word starts a new snapshot.
    session.insert_text(&mut cursor, "hi").unwrap();
    session.insert_text(&mut cursor, " ").unwrap();
    session.insert_text(&mut cursor, "yo").unwrap();
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "hi yo");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "hi ");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "");

    // Explicit break_undo_group splits adjacent typing.
    session.insert_text(&mut cursor, "x").unwrap();
    session.break_undo_group();
    session.insert_text(&mut cursor, "y").unwrap();
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "x");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "");

    // Consecutive backspaces coalesce into one undo snapshot.
    session.insert_text(&mut cursor, "abcd").unwrap();
    session.break_undo_group();
    session.delete_backward(&mut cursor).unwrap();
    session.delete_backward(&mut cursor).unwrap();
    session.delete_backward(&mut cursor).unwrap();
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "a");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 32).unwrap_or_default(), "abcd");
}

#[cfg(feature = "native-session")]
#[derive(Default)]
struct BenchSample {
    edit_ms: f64,
    svg_ms: f64,
    svg_bytes: usize,
    hash_ms: f64,
    usvg_ms: f64,
    resvg_ms: f64,
    total_ms: f64,
}

#[cfg(feature = "svg-raster")]
fn bench_hash_svg(svg: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in svg.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(feature = "native-session")]
fn find_first_table_cell(session: &HwpSession) -> Option<(u32, HwpCursor)> {
    let pages = session.page_count().min(3);
    for page in 0..pages {
        for y in (80..1040).step_by(32) {
            for x in (60..740).step_by(40) {
                if let Some((cursor, _)) = session.hit_test(page, x as f32, y as f32)
                    && cursor.cell.is_some()
                {
                    return Some((page, cursor));
                }
            }
        }
    }
    None
}

#[cfg(feature = "native-session")]
fn bench_summarize(label: &str, samples: &[BenchSample]) {
    if samples.is_empty() {
        println!("{label}: (no samples)");
        return;
    }
    let n = samples.len() as f64;
    let avg = |f: fn(&BenchSample) -> f64| samples.iter().map(f).sum::<f64>() / n;
    let mut totals: Vec<f64> = samples.iter().map(|s| s.total_ms).collect();
    totals.sort_by(f64::total_cmp);
    let p95_idx = ((samples.len() as f64 * 0.95).ceil() as usize).saturating_sub(1).min(samples.len() - 1);
    let avg_bytes = samples.iter().map(|s| s.svg_bytes).sum::<usize>() / samples.len();
    println!(
        "{label:<36} | edit={:6.2}ms svg={:6.2}ms ({:7}B) hash={:5.2}ms usvg={:6.2}ms resvg={:6.2}ms | total avg={:6.2}ms p95={:6.2}ms max={:6.2}ms",
        avg(|s| s.edit_ms),
        avg(|s| s.svg_ms),
        avg_bytes,
        avg(|s| s.hash_ms),
        avg(|s| s.usvg_ms),
        avg(|s| s.resvg_ms),
        avg(|s| s.total_ms),
        totals[p95_idx],
        totals[samples.len() - 1],
    );
}

#[cfg(feature = "native-session")]
#[derive(Clone, Copy)]
enum BenchMode {
    #[cfg(feature = "svg-raster")]
    FastPath,
    SkiaFull,
    SkiaPatch,
}

#[cfg(feature = "native-session")]
fn run_typing_scenario(label: &str, fixture_name: &str, fmt: HwpFormat, in_cell: bool, scale: f32, mode: BenchMode) {
    let bytes = fixture(fixture_name);
    let mut session = HwpSession::open(&bytes, None, Some(fmt)).unwrap();
    let (target_page, mut cursor) = if in_cell {
        let Some(found) = find_first_table_cell(&session) else {
            println!("{label:<42} | skipped (no table cell found)");
            return;
        };
        found
    } else {
        (0u32, HwpCursor::default())
    };
    let page_idx = session.cursor_rect(&cursor).map_or(target_page, |r| r.page_index);
    #[cfg(feature = "svg-raster")]
    let fontdb = session.fontdb();
    let skia = matches!(mode, BenchMode::SkiaFull | BenchMode::SkiaPatch).then(|| HwpSkiaRasterizer::new(&session.embedded_font_data()).unwrap());
    let warmup = 2usize;
    let measure = 10usize;
    let chars = ["가", "나", "다", "라", "마", "바", "사", "아", "자", "차", "카", "타"];
    let mut samples = Vec::with_capacity(measure);

    for i in 0..(warmup + measure) {
        let ch = chars[i % chars.len()];
        let t0 = std::time::Instant::now();
        session.insert_text(&mut cursor, ch).unwrap();
        let hint = session.take_last_edit_hint();
        let t1 = std::time::Instant::now();

        let (svg_len, svg_t2, hash_t3, usvg_parse_ms, resvg_render_ms, end_t4) = match mode {
            #[cfg(feature = "svg-raster")]
            BenchMode::FastPath => {
                let band = hint.dirty_band.filter(|b| b.page_index == page_idx).map(|b| (b.y_min, b.y_max));
                let svg = session.render_page_svg_desktop(page_idx, band).unwrap();
                let t2 = std::time::Instant::now();
                let t3 = if band.is_some() {
                    t2
                } else {
                    let _h = std::hint::black_box(bench_hash_svg(&svg));
                    std::time::Instant::now()
                };
                let timings = if let Some((y_min, y_max)) = band {
                    rasterize_page_band_svg_timed(page_idx, &svg, scale, y_min, y_max, std::sync::Arc::clone(&fontdb)).unwrap().1
                } else {
                    rasterize_page_svg_with_fontdb_timed(page_idx, &svg, scale, std::sync::Arc::clone(&fontdb)).unwrap().1
                };
                let t4 = std::time::Instant::now();
                (svg.len(), t2, t3, timings.usvg_parse_ms, timings.resvg_render_ms, t4)
            }
            BenchMode::SkiaFull => {
                let tree = session.build_page_layer_tree(page_idx).unwrap();
                let t2 = std::time::Instant::now();
                let rasterizer = skia.as_ref().expect("skia initialized");
                let (_page, st) = rasterizer.render_page_timed(page_idx, &tree, scale).unwrap();
                let t4 = std::time::Instant::now();
                (0, t2, t2, 0.0, st.raster_ms, t4)
            }
            BenchMode::SkiaPatch => {
                let band = hint.dirty_band.filter(|b| b.page_index == page_idx).map(|b| (b.y_min, b.y_max));
                let tree = session.build_page_layer_tree(page_idx).unwrap();
                let t2 = std::time::Instant::now();
                let rasterizer = skia.as_ref().expect("skia initialized");
                let st = if let Some((y_min, y_max)) = band {
                    rasterizer.render_band_timed(page_idx, &tree, scale, y_min, y_max).unwrap().1
                } else {
                    rasterizer.render_page_timed(page_idx, &tree, scale).unwrap().1
                };
                let t4 = std::time::Instant::now();
                (0, t2, t2, 0.0, st.raster_ms, t4)
            }
        };

        if i >= warmup {
            samples.push(BenchSample {
                edit_ms: t1.saturating_duration_since(t0).as_secs_f64() * 1000.0,
                svg_ms: svg_t2.saturating_duration_since(t1).as_secs_f64() * 1000.0,
                svg_bytes: svg_len,
                hash_ms: hash_t3.saturating_duration_since(svg_t2).as_secs_f64() * 1000.0,
                usvg_ms: usvg_parse_ms,
                resvg_ms: resvg_render_ms,
                total_ms: end_t4.saturating_duration_since(t0).as_secs_f64() * 1000.0,
            });
        }
    }
    bench_summarize(label, &samples);
}

#[cfg(feature = "svg-raster")]
#[test]
fn desktop_svg_omits_embedded_font_style_and_matches_band_pixels() {
    for (name, fmt, in_cell) in [
        ("111exam_social.hwp", HwpFormat::Hwp, false),
        ("111exam_social.hwp", HwpFormat::Hwp, true),
        ("pr360-edward.hwp", HwpFormat::Hwp, false),
        ("s-hwpx-02.hwpx", HwpFormat::Hwpx, false),
    ] {
        let bytes = fixture(name);
        let session = HwpSession::open(&bytes, None, Some(fmt)).unwrap();
        let desktop_full_svg = session.render_page_svg_desktop(0, None).unwrap();
        assert!(!desktop_full_svg.contains("data:font"), "{name}: desktop SVG must omit base64 @font-face");
        let fontdb = session.fontdb();
        let (full_page, _) = rasterize_page_svg_with_fontdb_timed(0, &desktop_full_svg, 1.0, std::sync::Arc::clone(&fontdb)).unwrap();

        let (page_idx, cursor) =
            if in_cell { find_first_table_cell(&session).expect("fixture should have table cell") } else { (0u32, HwpCursor::default()) };
        let rect = session.cursor_rect(&cursor).expect("cursor rect");
        let y_min = (rect.y - 24.0).max(0.0);
        let y_max = (rect.y + rect.height + 24.0).min(full_page.logical_height);

        let band_svg = session.render_page_svg_desktop(page_idx, Some((y_min, y_max))).unwrap();
        if page_idx != 0 {
            continue;
        }
        let (band, _) = rasterize_page_band_svg_timed(0, &band_svg, 1.0, y_min, y_max, fontdb).unwrap();
        assert_eq!(band.full_width_px, full_page.width_px, "{name} cell={in_cell}: width mismatch");
        assert_eq!(band.full_height_px, full_page.height_px, "{name} cell={in_cell}: height mismatch");

        let row_bytes = (full_page.width_px * 4) as usize;
        let start = band.band_y_px as usize * row_bytes;
        let end = start + band.band_height_px as usize * row_bytes;
        let expected_slice = &full_page.rgba_premul[start..end];
        let mut diff_pixels = 0usize;
        let mut max_channel_diff = 0u8;
        for (a, b) in band.rgba_premul.as_chunks::<4>().0.iter().zip(expected_slice.as_chunks::<4>().0) {
            let d = a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3]));
            // Allow ±1/255 channel rounding from tiny_skia's translated band transform.
            if d > 1 {
                diff_pixels += 1;
                max_channel_diff = max_channel_diff.max(d);
            }
        }
        assert_eq!(
            diff_pixels,
            0,
            "{name} cell={in_cell}: culled band differed from full raster in {diff_pixels} pixels (max_diff={max_channel_diff}, y={y_min:.1}..{y_max:.1}, full_svg={}B, band_svg={}B)",
            desktop_full_svg.len(),
            band_svg.len()
        );
    }
}

#[cfg(feature = "native-session")]
#[test]
fn skia_renders_full_page_and_patch_band_cleanly() {
    for (name, fmt, in_cell) in [
        ("111exam_social.hwp", HwpFormat::Hwp, false),
        ("111exam_social.hwp", HwpFormat::Hwp, true),
        ("pr360-edward.hwp", HwpFormat::Hwp, false),
        ("s-hwpx-02.hwpx", HwpFormat::Hwpx, false),
    ] {
        let bytes = fixture(name);
        let session = HwpSession::open(&bytes, None, Some(fmt)).unwrap();
        let rasterizer = HwpSkiaRasterizer::new(&session.embedded_font_data()).unwrap();
        let (page_idx, cursor) =
            if in_cell { find_first_table_cell(&session).expect("fixture should have table cell") } else { (0u32, HwpCursor::default()) };
        let tree = session.build_page_layer_tree(page_idx).unwrap();
        let (full, _) = rasterizer.render_page_timed(page_idx, &tree, 1.0).unwrap();
        assert!(full.width_px > 0 && full.height_px > 0);
        assert_eq!(full.rgba_premul.len(), (full.width_px * full.height_px * 4) as usize);
        let has_ink = full.rgba_premul.as_chunks::<4>().0.iter().any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
        assert!(has_ink, "{name} cell={in_cell}: Skia full page must contain visible ink");

        let rect = session.cursor_rect(&cursor).expect("cursor rect");
        let y_min = (rect.y - 24.0).max(0.0);
        let y_max = (rect.y + rect.height + 24.0).min(full.logical_height);
        let (band, _) = rasterizer.render_band_timed(page_idx, &tree, 1.0, y_min, y_max).unwrap();
        assert_eq!(band.full_width_px, full.width_px);
        assert_eq!(band.full_height_px, full.height_px);
        assert_eq!(band.width_px, full.width_px);
        assert!(band.band_height_px > 0 && band.band_y_px + band.band_height_px <= full.height_px);
        assert_eq!(band.rgba_premul.len(), (band.width_px * band.band_height_px * 4) as usize);

        let row_bytes = (full.width_px * 4) as usize;
        let start = band.band_y_px as usize * row_bytes;
        let end = start + band.band_height_px as usize * row_bytes;
        let expected_slice = &full.rgba_premul[start..end];
        let total_px = (band.width_px * band.band_height_px) as usize;
        let mut matched_px = 0usize;
        let mut full_ink_px = 0usize;
        let mut band_ink_px = 0usize;
        for (a, b) in band.rgba_premul.as_chunks::<4>().0.iter().zip(expected_slice.as_chunks::<4>().0) {
            if a[0] < 245 || a[1] < 245 || a[2] < 245 {
                band_ink_px += 1;
            }
            if b[0] < 245 || b[1] < 245 || b[2] < 245 {
                full_ink_px += 1;
            }
            let d = a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3]));
            if d <= 8 {
                matched_px += 1;
            }
        }
        let match_ratio = matched_px as f64 / total_px.max(1) as f64;
        assert!(
            match_ratio >= 0.995,
            "{name} cell={in_cell}: Skia patch match ratio too low: {match_ratio:.4} (full_ink={full_ink_px}, band_ink={band_ink_px})"
        );
        let ink_diff = band_ink_px.abs_diff(full_ink_px);
        let ink_tol = (full_ink_px / 50).max(16);
        assert!(
            ink_diff <= ink_tol,
            "{name} cell={in_cell}: Skia patch ink count diverged (full_ink={full_ink_px}, band_ink={band_ink_px}, tol={ink_tol})"
        );
    }
}

#[cfg(feature = "native-session")]
#[test]
fn local_body_edit_produces_dirty_band_and_preserves_undo_redo() {
    for (name, fmt) in [("blank2010.hwp", HwpFormat::Hwp), ("pr360-edward.hwp", HwpFormat::Hwp)] {
        let bytes = fixture(name);
        let mut session = HwpSession::open(&bytes, None, Some(fmt)).unwrap();
        let mut cursor = HwpCursor::default();
        let before_text = session.get_text_in_current_para(&cursor, 0, 200).unwrap_or_default();

        session.insert_text(&mut cursor, "가").unwrap();
        let hint = session.take_last_edit_hint();
        assert!(hint.dirty_band.is_some(), "{name}: short body insert should produce dirty_band");
        assert!(!hint.flow_changed, "{name}: short body insert should not mark flow_changed");

        session.delete_backward(&mut cursor).unwrap();
        let del_hint = session.take_last_edit_hint();
        assert!(del_hint.dirty_band.is_some(), "{name}: single-char body delete should produce dirty_band");
        assert_eq!(session.get_text_in_current_para(&cursor, 0, 200).unwrap_or_default(), before_text);

        session.break_undo_group();
        session.insert_text(&mut cursor, "나").unwrap();
        assert!(session.undo(&mut cursor));
        let undo_hint = session.take_last_edit_hint();
        assert!(undo_hint.flow_changed, "{name}: undo must trigger full-page refresh");
        assert_eq!(session.get_text_in_current_para(&cursor, 0, 200).unwrap_or_default(), before_text);

        assert!(session.redo(&mut cursor));
        let redo_hint = session.take_last_edit_hint();
        assert!(redo_hint.flow_changed, "{name}: redo must trigger full-page refresh");
    }
}

#[cfg(feature = "native-session")]
#[test]
fn local_edit_in_multiline_paragraph_updates_dirty_band_for_target_and_reflowed_lines() {
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    let text = "가나다라마바사아자차카타파하 ".repeat(18);
    session.insert_text(&mut cursor, &text).unwrap();
    let _ = session.take_last_edit_hint();

    let start_cur = HwpCursor { section_idx: 0, para_idx: 0, char_offset: 0, cell: None };
    let end_cur = HwpCursor { section_idx: 0, para_idx: 0, char_offset: session.current_para_len(&start_cur), cell: None };
    let start_rect = session.cursor_rect(&start_cur).expect("start rect");
    let end_rect = session.cursor_rect(&end_cur).expect("end rect");
    assert!(end_rect.y > start_rect.y + start_rect.height, "expected wrapped multi-line paragraph: start={start_rect:?} end={end_rect:?}");

    // Seed last_known_cursor_rect on line 1.
    cursor = start_cur.clone();
    session.insert_text(&mut cursor, "A").unwrap();
    let _ = session.take_last_edit_hint();

    // Jump to the final line of the same paragraph and edit.
    let tail_offset = session.current_para_len(&start_cur);
    cursor = HwpCursor { section_idx: 0, para_idx: 0, char_offset: tail_offset, cell: None };
    let target_rect = session.cursor_rect(&cursor).expect("tail rect");
    session.insert_text(&mut cursor, "Z").unwrap();
    let tail_hint = session.take_last_edit_hint();
    if let Some(band) = tail_hint.dirty_band {
        assert_eq!(band.page_index, target_rect.page_index);
        assert!(
            band.y_min <= target_rect.y && band.y_max >= target_rect.y + target_rect.height,
            "tail dirty band {band:?} must cover edited line {target_rect:?}"
        );
    }

    // Jump back to line 1 and edit: band must cover through the last reflowed line.
    cursor = HwpCursor { section_idx: 0, para_idx: 0, char_offset: 2, cell: None };
    session.insert_text(&mut cursor, "W").unwrap();
    let head_hint = session.take_last_edit_hint();
    if let Some(band) = head_hint.dirty_band {
        let new_end_cur = HwpCursor { section_idx: 0, para_idx: 0, char_offset: session.current_para_len(&start_cur), cell: None };
        let new_end_rect = session.cursor_rect(&new_end_cur).expect("updated end rect");
        assert!(
            band.y_min <= start_rect.y && band.y_max >= new_end_rect.y + new_end_rect.height,
            "head dirty band {band:?} must span from line 1 ({start_rect:?}) to end ({new_end_rect:?})"
        );
    }
}

#[cfg(feature = "native-session")]
#[test]
fn table_cell_deferred_pagination_flushes_cleanly_and_roundtrips() {
    let bytes = fixture("111exam_social.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let (_, mut cursor) = find_first_table_cell(&session).expect("111exam_social should have a table cell");

    session.insert_text(&mut cursor, "X").unwrap();
    let hint = session.take_last_edit_hint();
    if hint.deferred_pagination {
        assert!(session.has_deferred_pagination());
        assert!(session.flush_deferred_pagination());
        assert!(!session.has_deferred_pagination());
        let flush_hint = session.take_last_edit_hint();
        assert!(flush_hint.flow_changed);
    }

    let exported = session.export_bytes(Some(HwpFormat::Hwp)).unwrap();
    let reopened = HwpSession::open(&exported, None, Some(HwpFormat::Hwp)).unwrap();
    assert!(reopened.page_count() >= 1);
}

/// Minimal valid 2x2 PNG image (or custom dimensions header for scaling tests).
#[cfg(feature = "native-session")]
fn make_test_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::from([
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR len + type
    ]);
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type RGB, comp, filter, interlace
    bytes.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder (not validated by header parser or rhwp embed)
    bytes.extend_from_slice(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
    bytes
}

#[cfg(feature = "native-session")]
#[test]
fn multi_paragraph_selection_copy_format_delete_and_undo() {
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    session.insert_text(&mut cursor, "First line").unwrap();
    session.split_paragraph(&mut cursor).unwrap();
    session.insert_text(&mut cursor, "Second line").unwrap();
    session.split_paragraph(&mut cursor).unwrap();
    session.insert_text(&mut cursor, "Third line").unwrap();

    let (all_start, all_end) = session.select_all_range(&cursor).expect("non-empty body selects all");
    assert_eq!(all_start.para_idx, 0);
    assert_eq!(all_end.para_idx, 2);
    assert_eq!(session.get_text_in_selection(&all_start, &all_end).as_deref(), Some("First line\nSecond line\nThird line"));

    let rects = session.selection_rects(&all_start, &all_end);
    assert!(rects.len() >= 3, "multi-paragraph selection should produce rects for each line, got {}", rects.len());

    // Partial cross-paragraph selection: "line\nSecond line\nThi"
    let s = HwpCursor { section_idx: 0, para_idx: 0, char_offset: 6, cell: None };
    let e = HwpCursor { section_idx: 0, para_idx: 2, char_offset: 3, cell: None };
    assert_eq!(session.get_text_in_selection(&s, &e).as_deref(), Some("line\nSecond line\nThi"));

    // Format across multiple paragraphs in one undo step.
    session.apply_char_format_selection(&s, &e, &serde_json::json!({"bold": true})).unwrap();
    assert!(session.char_props_at(&HwpCursor { section_idx: 0, para_idx: 1, char_offset: 0, cell: None }).bold);
    assert!(session.undo(&mut cursor));
    assert!(!session.char_props_at(&HwpCursor { section_idx: 0, para_idx: 1, char_offset: 0, cell: None }).bold);

    // Delete across multiple paragraphs in one undo step.
    session.delete_selection(&mut cursor, &s, &e).unwrap();
    assert_eq!(session.get_text_in_current_para(&cursor, 0, 64).as_deref(), Some("First rd line"));
    assert!(session.undo(&mut cursor));
    let (all_start2, all_end2) = session.select_all_range(&cursor).unwrap();
    assert_eq!(session.get_text_in_selection(&all_start2, &all_end2).as_deref(), Some("First line\nSecond line\nThird line"));
}

#[cfg(feature = "native-session")]
#[test]
fn same_cell_multi_paragraph_selection_and_delete() {
    let bytes = fixture("111exam_social.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let (_, mut cursor) = find_first_table_cell(&session).expect("fixture should have a table cell");
    // Insert a fresh 2-paragraph span inside the cell (avoiding pre-existing fields/objects).
    session.move_end(&mut cursor);
    let start_pos = cursor.clone();
    session.insert_text(&mut cursor, "Alpha").unwrap();
    session.split_paragraph(&mut cursor).unwrap();
    session.insert_text(&mut cursor, "Beta").unwrap();
    let end_pos = cursor.clone();

    assert!(start_pos.same_container(&end_pos));
    let text = session.get_text_in_selection(&start_pos, &end_pos).unwrap_or_default();
    assert_eq!(text, "Alpha\nBeta");

    // Partial selection inside the newly inserted two paragraphs.
    let mut del_s = start_pos.clone();
    del_s.char_offset += 2; // "pha\nBe"
    let mut del_e = end_pos.clone();
    del_e.char_offset = 2;
    assert_eq!(session.get_text_in_selection(&del_s, &del_e).as_deref(), Some("pha\nBe"));

    session.delete_selection(&mut cursor, &del_s, &del_e).unwrap();
    let after = session.get_text_in_current_para(&cursor, start_pos.char_offset, start_pos.char_offset + 16).unwrap_or_default();
    assert_eq!(after, "Alta");
    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_selection(&start_pos, &end_pos).as_deref(), Some("Alpha\nBeta"));
}

#[cfg(feature = "native-session")]
#[test]
fn table_row_and_column_insert_delete_and_undo() {
    let bytes = fixture("111exam_social.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let (_, mut cursor) = find_first_table_cell(&session).expect("fixture should have a table cell");
    let initial = session.table_cell_info(&cursor).expect("cursor inside table cell");

    session.insert_table_row(&mut cursor, true).unwrap();
    let after_row_ins = session.table_cell_info(&cursor).unwrap();
    assert_eq!(after_row_ins.row_count, initial.row_count + 1);

    session.insert_table_column(&mut cursor, true).unwrap();
    let after_col_ins = session.table_cell_info(&cursor).unwrap();
    assert_eq!(after_col_ins.col_count, initial.col_count + 1);

    session.delete_table_column(&mut cursor).unwrap();
    let after_col_del = session.table_cell_info(&cursor).unwrap();
    assert_eq!(after_col_del.col_count, initial.col_count);

    session.delete_table_row(&mut cursor).unwrap();
    let after_row_del = session.table_cell_info(&cursor).unwrap();
    assert_eq!(after_row_del.row_count, initial.row_count);

    assert!(session.undo(&mut cursor));
    assert_eq!(session.table_cell_info(&cursor).unwrap().row_count, initial.row_count + 1);

    // Refuse deleting the last remaining row/column.
    while session.table_cell_info(&cursor).is_some_and(|i| i.row_count > 1) {
        session.delete_table_row(&mut cursor).unwrap();
    }
    assert!(session.delete_table_row(&mut cursor).is_err(), "last row deletion must be rejected");
    while session.table_cell_info(&cursor).is_some_and(|i| i.col_count > 1) {
        session.delete_table_column(&mut cursor).unwrap();
    }
    assert!(session.delete_table_column(&mut cursor).is_err(), "last column deletion must be rejected");
}

#[cfg(feature = "native-session")]
#[test]
fn insert_picture_scales_oversized_image_and_supports_cell_and_undo() {
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    let big_png = make_test_png(2000, 1000);
    assert_eq!(sniff_image_extension(&big_png), Some("png"));
    let (w_hu, h_hu) = session.insert_picture(&mut cursor, &big_png, "png", "test").unwrap();
    assert!(w_hu < 2000 * 75, "oversized body image should scale down to fit page width, got {w_hu}");
    assert_eq!(w_hu / 2, h_hu, "aspect ratio 2:1 must be preserved ({w_hu}x{h_hu})");
    assert!(session.undo(&mut cursor));

    // Also test inside a table cell.
    let cell_bytes = fixture("111exam_social.hwp");
    let mut cell_session = HwpSession::open(&cell_bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let (_, mut cell_cursor) = find_first_table_cell(&cell_session).expect("fixture should have a table cell");
    let (cw_hu, ch_hu) = cell_session.insert_picture(&mut cell_cursor, &big_png, "png", "cell-test").unwrap();
    assert!(cw_hu < 2000 * 75, "oversized cell image should scale down to fit cell width, got {cw_hu}");
    assert!((cw_hu / 2).abs_diff(ch_hu) <= 1, "cell image aspect ratio 2:1 must be preserved ({cw_hu}x{ch_hu})");
    assert!(ch_hu > 0);
}

#[cfg(feature = "native-session")]
#[test]
fn picture_hit_test_resize_delete_and_undo() {
    let find_pic = |session: &HwpSession, want_cell: bool, page_hint: u32| -> Option<HwpPictureHit> {
        let pages = std::iter::once(page_hint).chain((0..session.page_count().min(3)).filter(|&p| p != page_hint));
        for page in pages {
            for y in (40..1080).step_by(20) {
                for x in (40..760).step_by(20) {
                    if let Some(hit) = session.hit_test_picture(page, x as f32, y as f32)
                        && (!want_cell || !hit.target.cell_path.is_empty())
                        && (want_cell || hit.target.cell_path.is_empty())
                    {
                        return Some(hit);
                    }
                }
            }
        }
        None
    };

    // Body picture: hit-test, resize, undo resize, delete, undo delete.
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    let png = make_test_png(240, 120);
    let (w0, h0) = session.insert_picture(&mut cursor, &png, "png", "body-pic").unwrap();
    let hit = find_pic(&session, false, 0).expect("inserted body picture must be hit-testable");
    assert_eq!(hit.width_hu, w0);
    assert_eq!(hit.height_hu, h0);

    session.set_picture_geometry(&mut cursor, &hit.target, w0 / 2, h0 / 2, None, None).unwrap();
    let resized = session.picture_bounds(&hit.target, Some(hit.page_index)).expect("resized body picture still found");
    assert!(resized.width_hu < hit.width_hu && resized.height_hu < hit.height_hu, "picture dimensions should shrink after resize");

    assert!(session.undo(&mut cursor));
    let restored = session.picture_bounds(&hit.target, Some(hit.page_index)).expect("undone resize still found");
    assert_eq!(restored.width_hu, w0);
    assert_eq!(restored.height_hu, h0);

    session.delete_picture(&mut cursor, &hit.target).unwrap();
    assert!(session.picture_bounds(&hit.target, Some(hit.page_index)).is_none(), "deleted body picture must disappear");
    assert!(session.undo(&mut cursor));
    assert!(session.picture_bounds(&hit.target, Some(hit.page_index)).is_some(), "undo must restore deleted body picture");

    // Table cell picture: hit-test, resize, delete, undo delete.
    let cell_bytes = fixture("111exam_social.hwp");
    let mut cell_session = HwpSession::open(&cell_bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let (cell_page, mut cell_cursor) = find_first_table_cell(&cell_session).expect("fixture should have a table cell");
    let cell_png = make_test_png(120, 80);
    let (cw0, ch0) = cell_session.insert_picture(&mut cell_cursor, &cell_png, "png", "cell-pic").unwrap();
    let cell_hit = find_pic(&cell_session, true, cell_page).expect("inserted cell picture must be hit-testable with cell_path");
    assert!(cell_hit.width_hu > 0 && cell_hit.height_hu > 0);
    assert_eq!(cell_hit.width_hu, cw0);

    cell_session.set_picture_geometry(&mut cell_cursor, &cell_hit.target, cw0 / 2, ch0 / 2, None, None).unwrap();
    let cell_resized = cell_session.picture_bounds(&cell_hit.target, Some(cell_hit.page_index)).expect("resized cell picture still found");
    assert!(cell_resized.width_hu < cell_hit.width_hu, "cell picture width should shrink after resize");

    cell_session.delete_picture(&mut cell_cursor, &cell_hit.target).unwrap();
    assert!(cell_session.picture_bounds(&cell_hit.target, Some(cell_hit.page_index)).is_none(), "deleted cell picture must disappear");
    assert!(cell_session.undo(&mut cell_cursor));
    assert!(cell_session.picture_bounds(&cell_hit.target, Some(cell_hit.page_index)).is_some(), "undo must restore deleted cell picture");
}

#[cfg(feature = "native-session")]
#[test]
fn find_and_replace_across_body_and_table_cells() {
    let bytes = fixture("blank2010.hwp");
    let mut session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
    let mut cursor = HwpCursor::default();
    session.insert_text(&mut cursor, "Hello world hello HELLO").unwrap();

    let origin = HwpCursor::default();
    let m1 = session.find_text(&origin, "hello", true, false).unwrap().expect("case-insensitive match");
    assert_eq!(m1.total_matches, 3);
    assert_eq!(m1.match_index, 0);
    assert!(!m1.wrapped);

    let m_cs = session.find_text(&origin, "HELLO", true, true).unwrap().expect("case-sensitive match");
    assert_eq!(m_cs.total_matches, 1);
    assert_eq!(m_cs.start.char_offset, 18);

    // Replace one selected match.
    let after = session.replace_selection_match(&mut cursor, &m1.start, &m1.end, "Hi").unwrap();
    assert_eq!(after.char_offset, 2);
    assert_eq!(session.get_text_in_current_para(&origin, 0, 64).as_deref(), Some("Hi world hello HELLO"));

    // Replace all remaining matches.
    let count = session.replace_all_text(&mut cursor, "hello", "Hey", false).unwrap();
    assert_eq!(count, 2);
    assert_eq!(session.get_text_in_current_para(&origin, 0, 64).as_deref(), Some("Hi world Hey Hey"));

    assert!(session.undo(&mut cursor));
    assert_eq!(session.get_text_in_current_para(&origin, 0, 64).as_deref(), Some("Hi world hello HELLO"));
}

#[test]
fn wordcraft_doc_exports_to_hwp_and_hwpx_and_roundtrips() {
    use std::sync::Arc;
    use wordcraft_doc::para::{InlineObject, OBJ};
    use wordcraft_doc::props::{Align, CharProps, ParaProps, TextColor};
    use wordcraft_doc::table::{Cell, Row, Table};
    use wordcraft_doc::{Block, Document, Paragraph, Rgb, Run, para_block};

    // Minimal valid 1x1 PNG.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF,
        0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let mut doc = Document::new();
    doc.media.insert("img1.png".to_string(), Arc::new(PNG_1X1.to_vec()));

    let mut p1 = Paragraph::new();
    p1.props = ParaProps { align: Some(Align::Center), ..ParaProps::default() };
    p1.text = "안녕하세요 Word to HWP".to_string();
    p1.runs = vec![
        Run {
            len: "안녕하세요 ".len(),
            props: CharProps { bold: Some(true), size: Some(14.0), color: Some(TextColor::Rgb(Rgb(0x11, 0x22, 0x33))), ..CharProps::default() },
        },
        Run { len: "Word to HWP".len(), props: CharProps::default() },
    ];

    let mut p_img = Paragraph::new();
    p_img.text = OBJ.to_string();
    p_img.objects = vec![InlineObject::Image {
        media: "img1.png".to_string(),
        w: 48.0,
        h: 48.0,
        alt: String::new(),
        float: Default::default(),
        crop: [0.0; 4],
        fx: Default::default(),
        ole: None,
    }];

    let cell_a = Cell { blocks: vec![para_block(Paragraph::with_text("Cell A", CharProps::default()))], ..Cell::default() };
    let cell_b = Cell { blocks: vec![para_block(Paragraph::with_text("Cell B", CharProps::default()))], ..Cell::default() };
    let row = Row { cells: vec![cell_a, cell_b], ..Row::default() };
    let tbl = Table { grid: vec![120.0, 120.0], rows: vec![row], ..Table::default() };

    doc.body = vec![para_block(p1), para_block(p_img), Arc::new(Block::Table(tbl))];
    doc.last_section.landscape = false;

    // Also verify style resolution (Title 28pt), list numbering, and table styles survive export.
    let mut styled_doc = Document::new();
    let num_id = std::sync::Arc::make_mut(&mut styled_doc.numbering).add_list(wordcraft_doc::numbering::ListKind::Bullet);
    let mut p_title = Paragraph::with_text("Studio Title", CharProps::default());
    p_title.props.style = Some("Title".to_string());
    let mut p_item = Paragraph::with_text("First item", CharProps::default());
    p_item.props.numbering = Some(wordcraft_doc::props::NumRef { num: num_id, level: 0 });
    styled_doc.parts.insert(
        1,
        wordcraft_doc::Part {
            kind: wordcraft_doc::PartKind::Header,
            blocks: vec![para_block(Paragraph::with_text("Running Header", CharProps::default()))],
            body: Default::default(),
        },
    );
    styled_doc.last_section.headers.default = Some(1);
    styled_doc.body = vec![para_block(p_title), para_block(p_item)];

    for (label, bytes) in [("hwp", crate::write_hwp(&styled_doc).unwrap()), ("hwpx", crate::write_hwpx(&styled_doc).unwrap())] {
        let reopened = crate::read(&bytes).unwrap_or_else(|e| panic!("failed to re-read styled {label}: {e}"));
        let text = reopened.plain_text(wordcraft_doc::StoryRef::Body);
        assert!(text.contains("Studio Title"), "{label} must not truncate first paragraph when header is attached, got: {text:?}");
        assert!(text.contains("• First item"), "{label} must emit resolved list label, got: {text:?}");
        let max_size = reopened
            .body
            .iter()
            .filter_map(|b| match b.as_ref() {
                Block::Para(p) => p.runs.iter().filter_map(|r| r.props.size).reduce(f32::max),
                _ => None,
            })
            .fold(0.0_f32, f32::max);
        assert!(max_size >= 20.0, "{label} must preserve resolved Title font size (>= 20pt), got: {max_size}");
    }

    // Repeated Word → HWPX → Word round-trips must not drift line spacing or add blocks.
    let mut rt = Document::new();
    let mut p_spaced = Paragraph::with_text("Line spacing stability test", CharProps::default());
    p_spaced.props.line_spacing = Some(wordcraft_doc::props::LineSpacing::Multiple(1.15));
    p_spaced.props.space_after = Some(8.0);
    rt.body = vec![para_block(p_spaced)];
    let mut cur = rt;
    for step in 0..3 {
        let hwpx = crate::write_hwpx(&cur).unwrap();
        cur = crate::read(&hwpx).unwrap();
        assert_eq!(cur.body.len(), 1, "round-trip {step} must not add extra blocks");
        if let Block::Para(p) = cur.body[0].as_ref() {
            match p.props.line_spacing {
                Some(wordcraft_doc::props::LineSpacing::Multiple(m)) => {
                    assert!((m - 1.15).abs() < 0.02, "round-trip {step} drifted line spacing to {m}");
                }
                other => panic!("round-trip {step} unexpected line_spacing: {other:?}"),
            }
            assert!((p.props.space_after.unwrap_or(0.0) - 8.0).abs() < 0.5, "round-trip {step} drifted space_after: {:?}", p.props.space_after);
        } else {
            panic!("expected paragraph");
        }
    }

    for (label, bytes) in [("hwp", crate::write_hwp(&doc).unwrap()), ("hwpx", crate::write_hwpx(&doc).unwrap())] {
        assert!(!bytes.is_empty(), "{label} output must not be empty");
        assert!(crate::is_hwp_family(&bytes), "{label} output must have valid HWP/HWPX signature");
        let reopened = crate::read(&bytes).unwrap_or_else(|e| panic!("failed to re-read exported {label}: {e}"));
        let text = reopened.plain_text(wordcraft_doc::StoryRef::Body);
        assert!(text.contains("안녕하세요"), "{label} must preserve Korean text, got: {text:?}");
        assert!(text.contains("Word to HWP"), "{label} must preserve ASCII text, got: {text:?}");
        assert!(text.contains("Cell A") && text.contains("Cell B"), "{label} must preserve table cells, got: {text:?}");
        assert!(
            !reopened.media.is_empty(),
            "{label} must preserve embedded image (missing={:?}, body_objs={:?})",
            reopened.missing_pictures,
            reopened
                .body
                .iter()
                .filter_map(|b| match b.as_ref() {
                    Block::Para(p) => Some((p.text.clone(), p.objects.len())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        );
        let has_bold = reopened.body.iter().any(|b| match b.as_ref() {
            Block::Para(p) => p.runs.iter().any(|r| r.props.bold == Some(true)),
            _ => false,
        });
        assert!(has_bold, "{label} must preserve bold formatting");
    }
}

#[cfg(feature = "native-session")]
#[test]
#[ignore = "performance benchmark; run with --release -- --ignored --nocapture"]
fn hwp_perf_benchmark_suite() {
    let modes = [
        #[cfg(feature = "svg-raster")]
        ("FAST_PATH_SVG", BenchMode::FastPath),
        ("SKIA_FULL", BenchMode::SkiaFull),
        ("SKIA_PATCH", BenchMode::SkiaPatch),
    ];
    for (mode_name, mode) in modes {
        println!("=== HWP PERF BENCHMARK ({mode_name}) ===");
        for scale in [1.0_f32, 2.0_f32] {
            run_typing_scenario(&format!("blank2010 body s={scale:.1}"), "blank2010.hwp", HwpFormat::Hwp, false, scale, mode);
            run_typing_scenario(&format!("111exam_social body s={scale:.1}"), "111exam_social.hwp", HwpFormat::Hwp, false, scale, mode);
            run_typing_scenario(&format!("111exam_social cell s={scale:.1}"), "111exam_social.hwp", HwpFormat::Hwp, true, scale, mode);
            run_typing_scenario(&format!("pr360-edward body s={scale:.1}"), "pr360-edward.hwp", HwpFormat::Hwp, false, scale, mode);
            run_typing_scenario(&format!("s-hwpx-02 body s={scale:.1}"), "s-hwpx-02.hwpx", HwpFormat::Hwpx, false, scale, mode);
        }
    }
}
