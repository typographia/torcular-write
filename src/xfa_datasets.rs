//! XFA datasets write-back for `translate --xfa-datasets`.
//!
//! The dataset text lives in the AcroForm `/XFA` packet streams, not in the
//! page stream, so the ordinary overlay writer cannot reach it.  This module
//! applies the edits to a freshly parsed document and serialises it with the
//! same mode/signature rules as every other write path.

use torcular_syntax::PdfFile;
use torcular_xfa::DatasetEdit;

use crate::edit::EditTransaction;
use crate::{WriteError, WriteMode};

/// Applies datasets edits and serialises the result.
///
/// `edits` are the rewritten subset chosen by the caller; unmatched paths are
/// reported before this point and must not be passed in.  The document is
/// unchanged when no edit matches.
// The mutation owns its walk; `EditTransaction::save_document` owns the save path (A3).
pub fn write_with_dataset_edits(
    input: &PdfFile,
    edits: &[DatasetEdit],
    mode: WriteMode,
) -> Result<Vec<u8>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = (mode == WriteMode::Incremental).then(|| document.clone());
    torcular_xfa::write_dataset_edits(&mut document, edits)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    EditTransaction::save_document(document, input, original).map_err(WriteError::from)
}
