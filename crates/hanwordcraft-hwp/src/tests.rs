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

#[test]
fn hwp_session_opens_and_renders_page_rgba() {
    for name in ["111exam_social.hwp", "s-hwpx-02.hwpx"] {
        let bytes = fixture(name);
        let session = HwpSession::open(&bytes, None, None).unwrap_or_else(|e| panic!("open {name}: {e}"));
        assert!(session.page_count() >= 1, "{name}: page_count >= 1");
        let page = session.render_page_rgba(0, 1.0).unwrap_or_else(|e| panic!("render {name}: {e}"));
        assert!(page.width_px > 0 && page.height_px > 0, "{name}: valid bitmap dims");
        assert_eq!(page.rgba_premul.len(), (page.width_px * page.height_px * 4) as usize);
        let has_non_white = page.rgba_premul.chunks_exact(4).any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
        assert!(has_non_white, "{name}: rendered page should contain visible ink");
    }
}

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

#[test]
fn hwp_session_export_pdf_produces_pdf_header() {
    let bytes = fixture("s-hwpx-02.hwpx");
    let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwpx)).unwrap();
    let pdf = session.export_pdf().unwrap();
    assert!(pdf.starts_with(b"%PDF-"), "expected PDF header");
}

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
    let has_non_white = page.rgba_premul.chunks_exact(4).any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
    assert!(has_non_white, "rasterized SVG page should contain visible ink");
}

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

fn bench_hash_svg(svg: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in svg.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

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

#[derive(Clone, Copy)]
enum BenchMode {
    FastPath,
    SkiaFull,
    SkiaPatch,
}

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

        let (svg_len, svg_t2, hash_t3, timings, end_t4) = match mode {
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
                (svg.len(), t2, t3, timings, t4)
            }
            BenchMode::SkiaFull => {
                let tree = session.build_page_layer_tree(page_idx).unwrap();
                let t2 = std::time::Instant::now();
                let rasterizer = skia.as_ref().expect("skia initialized");
                let (_page, st) = rasterizer.render_page_timed(page_idx, &tree, scale).unwrap();
                let t4 = std::time::Instant::now();
                (0, t2, t2, RasterTimings { usvg_parse_ms: 0.0, resvg_render_ms: st.raster_ms }, t4)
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
                (0, t2, t2, RasterTimings { usvg_parse_ms: 0.0, resvg_render_ms: st.raster_ms }, t4)
            }
        };

        if i >= warmup {
            samples.push(BenchSample {
                edit_ms: t1.saturating_duration_since(t0).as_secs_f64() * 1000.0,
                svg_ms: svg_t2.saturating_duration_since(t1).as_secs_f64() * 1000.0,
                svg_bytes: svg_len,
                hash_ms: hash_t3.saturating_duration_since(svg_t2).as_secs_f64() * 1000.0,
                usvg_ms: timings.usvg_parse_ms,
                resvg_ms: timings.resvg_render_ms,
                total_ms: end_t4.saturating_duration_since(t0).as_secs_f64() * 1000.0,
            });
        }
    }
    bench_summarize(label, &samples);
}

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
        for (a, b) in band.rgba_premul.chunks_exact(4).zip(expected_slice.chunks_exact(4)) {
            let d = a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3]));
            if d > 0 {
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
        let has_ink = full.rgba_premul.chunks_exact(4).any(|px| px[0] < 250 || px[1] < 250 || px[2] < 250);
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
        for (a, b) in band.rgba_premul.chunks_exact(4).zip(expected_slice.chunks_exact(4)) {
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

#[test]
#[ignore = "performance benchmark; run with --release -- --ignored --nocapture"]
fn hwp_perf_benchmark_suite() {
    for (mode_name, mode) in [("FAST_PATH_SVG", BenchMode::FastPath), ("SKIA_FULL", BenchMode::SkiaFull), ("SKIA_PATCH", BenchMode::SkiaPatch)] {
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
