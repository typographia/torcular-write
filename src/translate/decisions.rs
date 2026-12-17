//! The per-paragraph translation decision log (`translate_decisions.jsonl`).
//!
//! One line per paragraph in reading order, recording what the policy did
//! with it: role, box, action, both hashes and whether XY-Cut re-ordered the
//! page.  The log is the artifact QA and the staged chain diff against, so
//! every field is derived from the IR alone and the output is stable across
//! runs (sorted keys, fixed-precision boxes, FNV-1a hashes).

use serde::Serialize;
use torcular_layout::{DocIr, Paragraph, ParagraphStatus};

/// FNV-1a 64 over the UTF-8 bytes: stable, dependency-free and enough to
/// detect a changed source or target in a log diff.
pub fn fnv1a_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[derive(Serialize)]
struct Decision<'a> {
    page: u32,
    block: usize,
    order: usize,
    id: u32,
    role: &'a str,
    class: &'a str,
    bbox: [f64; 4],
    action: &'a str,
    status: &'a str,
    src_hash: String,
    dst_hash: String,
    layout: &'a str,
    reordered: bool,
    merged: bool,
}

fn points(coord: f64) -> f64 {
    (coord / 1_000_000.0 * 1000.0).round() / 1000.0
}

fn class_name(paragraph: &Paragraph) -> &'static str {
    match paragraph.class {
        torcular_layout::SemClass::Body => "body",
        torcular_layout::SemClass::Heading => "heading",
        torcular_layout::SemClass::Caption => "caption",
        torcular_layout::SemClass::Footnote => "footnote",
        torcular_layout::SemClass::Header => "header",
        torcular_layout::SemClass::Footer => "footer",
        torcular_layout::SemClass::Formula => "formula",
        torcular_layout::SemClass::Table => "table",
        torcular_layout::SemClass::ListItem => "list_item",
        torcular_layout::SemClass::Abandon => "abandon",
        torcular_layout::SemClass::Reference => "reference",
        torcular_layout::SemClass::Code => "code",
    }
}

fn role_name(paragraph: &Paragraph) -> &'static str {
    if paragraph.cell {
        return "cell";
    }
    class_name(paragraph)
}

fn status_name(status: ParagraphStatus) -> &'static str {
    match status {
        ParagraphStatus::Pending => "pending",
        ParagraphStatus::Translated => "translated",
        ParagraphStatus::OverflowContinued => "overflow_continued",
        ParagraphStatus::Untranslated => "untranslated",
    }
}

/// The paragraph's `L1..L4` verdict: `L1` translated by the provider, `L2`
/// kept by the class policy, `L3` skipped because the source is empty, `L4`
/// left untranslated (the provider returned nothing or the pair is missing).
fn action_name(paragraph: &Paragraph) -> &'static str {
    if !paragraph.is_translatable() {
        return "skip_policy";
    }
    if paragraph.text.translatable_text().trim().is_empty() {
        return "skip_empty";
    }
    match paragraph.status {
        ParagraphStatus::Translated if paragraph.merged => "translate_merged",
        ParagraphStatus::Translated => "translate",
        ParagraphStatus::OverflowContinued => "translate_continued",
        ParagraphStatus::Untranslated => "skip_provider",
        ParagraphStatus::Pending => "pending",
    }
}

/// One JSON line per paragraph.  `reordered_pages` is aligned with
/// `ir.pages` and says whether XY-Cut changed that page's order; a page
/// beyond the slice counts as not reordered.
pub fn translate_decisions_jsonl(ir: &DocIr, layout: &str, reordered_pages: &[bool]) -> String {
    let mut out = String::new();
    for (page_slot, page) in ir.pages.iter().enumerate() {
        let reordered = reordered_pages.get(page_slot).copied().unwrap_or(false);
        for (order, paragraph) in page.paragraphs.iter().enumerate() {
            let source = paragraph.text.translatable_text();
            let target = paragraph
                .translation
                .as_ref()
                .map(|translation| translation.translatable_text())
                .unwrap_or_default();
            let decision = Decision {
                page: page.index,
                block: order,
                order,
                id: paragraph.id,
                role: role_name(paragraph),
                class: class_name(paragraph),
                bbox: [
                    points(paragraph.region.left as f64),
                    points(paragraph.region.bottom as f64),
                    points(paragraph.region.right as f64),
                    points(paragraph.region.top as f64),
                ],
                action: action_name(paragraph),
                status: status_name(paragraph.status),
                src_hash: fnv1a_hex(&source),
                dst_hash: fnv1a_hex(&target),
                layout,
                reordered,
                merged: paragraph.merged,
            };
            out.push_str(&serde_json::to_string(&decision).unwrap_or_default());
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_layout::{DocIr, Paragraph, ParagraphStatus, Rect, SegText, SemClass, SemPage};

    fn paragraph(id: u32, class: SemClass, text: &str) -> Paragraph {
        Paragraph {
            id,
            src_page: 1,
            blocks: vec![0],
            region: Rect::new(72_000_000, 700_000_000, 500_000_000, 720_000_000),
            size_pt: 10.0,
            style_id: 0,
            class,
            text: SegText::plain(text.to_string()),
            translation: None,
            fit: None,
            status: ParagraphStatus::Untranslated,
            line_anchored: false,
            has_vertical_line: false,
            cell: false,
            merged: false,
        }
    }

    fn ir_with(paragraphs: Vec<Paragraph>) -> DocIr {
        DocIr {
            pages: vec![SemPage {
                index: 1,
                size: [612_000_000, 792_000_000],
                paragraphs,
            }],
            styles: Vec::new(),
        }
    }

    #[test]
    fn decisions_record_role_action_and_hashes() {
        let mut body = paragraph(1, SemClass::Body, "Hello");
        body.translation = Some(SegText::plain("Bonjour".to_string()));
        body.status = ParagraphStatus::Translated;
        let header = paragraph(2, SemClass::Header, "Page 1");
        let empty = paragraph(3, SemClass::Body, "   ");
        let ir = ir_with(vec![body, header, empty]);
        let log = translate_decisions_jsonl(&ir, "native", &[false]);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 3);
        let first: serde_json::Value = serde_json::from_str(lines[0]).expect("json");
        assert_eq!(first["action"], "translate");
        assert_eq!(first["role"], "body");
        assert_eq!(first["status"], "translated");
        assert_eq!(first["src_hash"], fnv1a_hex("Hello"));
        assert_eq!(first["dst_hash"], fnv1a_hex("Bonjour"));
        assert_eq!(first["bbox"][0], 72.0);
        let second: serde_json::Value = serde_json::from_str(lines[1]).expect("json");
        assert_eq!(second["action"], "skip_policy");
        let third: serde_json::Value = serde_json::from_str(lines[2]).expect("json");
        assert_eq!(third["action"], "skip_empty");
    }

    #[test]
    fn decisions_are_byte_identical_across_runs() {
        let mut body = paragraph(1, SemClass::Body, "Hello");
        body.translation = Some(SegText::plain("Bonjour".to_string()));
        body.status = ParagraphStatus::Translated;
        let ir = ir_with(vec![body, paragraph(2, SemClass::Header, "Page 1")]);
        let first = translate_decisions_jsonl(&ir, "xycut", &[true]);
        let second = translate_decisions_jsonl(&ir, "xycut", &[true]);
        assert_eq!(first, second);
        let line: serde_json::Value =
            serde_json::from_str(first.lines().next().expect("line")).expect("json");
        assert_eq!(line["layout"], "xycut");
        assert_eq!(line["reordered"], true);
    }

    #[test]
    fn a_cell_is_translatable_even_when_classed_table() {
        let mut cell = paragraph(1, SemClass::Table, "42");
        cell.cell = true;
        let ir = ir_with(vec![cell]);
        let log = translate_decisions_jsonl(&ir, "native", &[]);
        let line: serde_json::Value =
            serde_json::from_str(log.lines().next().expect("line")).expect("json");
        assert_eq!(line["role"], "cell");
        assert_eq!(line["action"], "skip_provider");
        assert_eq!(line["reordered"], false);
    }
}
