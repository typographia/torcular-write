//! Write-back bridge for the derived TransDoc and its placements.
//!
//! The bridge is deliberately small: a caller supplies the translated units
//! (with target TaggedText) and any placement overrides produced by the
//! typeset pass.  Units without a target are skipped.  The resulting overlay
//! is written through the existing surgical writer, which keeps page identity,
//! annotations and every non-text operator.

use crate::{OverlayText, PdfWriter, WriteError, WriteMode};
use torcular_docmodel::{TaggedText, TransDoc};
use torcular_syntax::PdfFile;

pub use torcular_docmodel::placement::UnitPlacement;

/// Convert translated units to writer overlay items.
///
/// A missing placement falls back to the unit's source region box: its left
/// edge and its top edge minus the nominal size.  This keeps the bridge
/// useful before the typeset pass supplies exact line positions.
#[must_use]
pub fn overlays_from_transdoc(trans: &TransDoc, placements: &[UnitPlacement]) -> Vec<OverlayText> {
    let mut items = Vec::new();
    for unit in &trans.units {
        let Some(target) = &unit.target else {
            continue;
        };
        if target.plain.trim().is_empty() {
            continue;
        }
        let placement = placements.iter().find(|item| item.unit == unit.id);
        let mcid = unit.provenance.iter().find_map(|source| source.mcid);
        if let Some(placement) = placement {
            if !placement.lines.is_empty() {
                for (index, line) in placement.lines.iter().enumerate() {
                    items.push(OverlayText {
                        page: placement.page,
                        x: line.x,
                        y: line.y,
                        size: line.size,
                        text: line.text.clone(),
                        cover: None,
                        shaped: false,
                        mcid: if index == 0 { mcid } else { None },
                    });
                }
                continue;
            }
        }
        let size = placement
            .map(|item| item.size)
            .filter(|size| *size > 0.0)
            .unwrap_or_else(|| {
                if unit.size > 0.0 {
                    unit.size as f32
                } else {
                    10.0
                }
            });
        let (page, x, y) = placement.map_or_else(
            || {
                (
                    unit.page,
                    unit.constraints.rect.left as f32,
                    (unit.constraints.rect.top - f64::from(size)) as f32,
                )
            },
            |item| (item.page, item.x, item.y),
        );
        items.push(OverlayText {
            page,
            x,
            y,
            size,
            text: render_text(target),
            cover: None,
            shaped: false,
            mcid,
        });
    }
    items
}

fn render_text(target: &TaggedText) -> String {
    if target.placeholders.is_empty() {
        return target.plain.clone();
    }
    let plain: Vec<char> = target.plain.chars().collect();
    let mut placeholders: Vec<_> = target.placeholders.iter().collect();
    placeholders.sort_by_key(|placeholder| placeholder.offset);
    let mut out = String::new();
    let mut cursor = 0usize;
    for placeholder in placeholders {
        let at = (placeholder.offset as usize).min(plain.len());
        while cursor < at {
            out.push(plain[cursor]);
            cursor += 1;
        }
        out.push_str(&placeholder.text);
    }
    while cursor < plain.len() {
        out.push(plain[cursor]);
        cursor += 1;
    }
    out
}

/// Append the translated units to their source pages with the surgical writer.
///
/// font_data is the CJK/Unicode output face; None uses the historical WinAnsi
/// path.  The function returns the rewritten PDF bytes.
pub fn append_transdoc_overlay(
    input: &PdfFile,
    trans: &TransDoc,
    placements: &[UnitPlacement],
    font_data: Option<&[u8]>,
) -> Result<Vec<u8>, WriteError> {
    let items = overlays_from_transdoc(trans, placements);
    if items.is_empty() {
        return Ok(input.bytes.clone());
    }
    let written =
        PdfWriter::append_text_overlay_surgical(input, &items, font_data, WriteMode::Full)?;
    Ok(written.bytes)
}
