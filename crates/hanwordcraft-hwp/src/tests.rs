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
