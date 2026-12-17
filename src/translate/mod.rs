//! Whole-page translation surgery (M4).
//!
//! The translation model clones every page, strips the text operators from
//! the clone and lays translated text on top; the original page is never
//! modified.  A reader shows the two as a spread — original left, translation
//! right — and every translation page stays traceable to its source page.
//! A later pass can drop the original pages to leave a translated-only
//! document, because the clones are self-contained pages, not overlays.
//!
//! Cloning shares every object the two pages can safely have in common:
//! graphics XObjects, fonts, shadings and untouched content streams keep
//! their original references, so the file grows by roughly one content
//! stream (plus any text-bearing Form XObjects, which are rewritten as new
//! objects so pages still sharing them keep theirs).  Text spans come from
//! [`torcular_content::scan_text_spans`].

use torcular_content::substitute::FontSearch;
use torcular_content::{
    page_fonts, scan_marked_content_spans, scan_text_spans, Font, TextPiece, TextSpans,
};
use torcular_layout::Rect;
use unicode_normalization::UnicodeNormalization;
use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, Object, PdfFile};

use crate::select::ShowSelection;
use crate::{add_font_resource, add_named_font_resource, create_subset_font, win_ansi_code, WriteError};

use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use torcular_content::interp::page_rules;
use torcular_content::{document_info, Interpreter};
use torcular_layout::{
    apply_cell_grids, build_paragraphs, build_paragraphs_full, grid_from_rules_and_text, DocIr,
    PageRules, ParagraphStatus, PerturbationProvider, SemClass, SourceLine, TableGrid,
    TranslationProvider,
};

pub use crate::content_edit::append_content_stream;

/// The stream-dictionary whitelist spliced content keeps: decoded bytes must
/// not travel with a filter claim, and page/content identity stays put.

mod clone;
mod typeset;
mod heuristics;
mod anchor;
mod report;
mod dual;
mod verify;
mod decisions;


pub use clone::*;
pub use typeset::*;
pub use heuristics::*;
pub use anchor::*;
pub use report::*;
pub use dual::*;
pub use verify::*;
pub use decisions::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod pdf_native_tests;
