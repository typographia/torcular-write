//! XFA datasets write-back for `translate --xfa-datasets`.
//!
//! The dataset text lives in the AcroForm `/XFA` packet streams, not in the
//! page stream, so the ordinary overlay writer cannot reach it.  This module
//! applies the edits to a freshly parsed document and serialises it with the
//! same mode/signature rules as every other write path.

use torcular_syntax::PdfFile;
use torcular_xfa::{DatasetEdit, FieldUpdateWrite, XfaFieldValue};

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

/// Applies script-derived field updates to the document's `/XFA` packets
/// (datasets and template values) and serialises the result.
///
/// Returns `Ok(None)` when the document has no `/XFA` entry so callers can
/// report that there was nothing to write.
pub fn write_with_field_updates(
    input: &PdfFile,
    updates: &[XfaFieldValue],
    mode: WriteMode,
) -> Result<Option<(Vec<u8>, FieldUpdateWrite)>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = (mode == WriteMode::Incremental).then(|| document.clone());
    let Some(report) = torcular_xfa::write_field_updates(&mut document, updates)
        .map_err(|error| WriteError::Edit(error.to_string()))?
    else {
        return Ok(None);
    };
    let bytes =
        EditTransaction::save_document(document, input, original).map_err(WriteError::from)?;
    Ok(Some((bytes, report)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document as LopdfDocument, Object, Stream};

    fn xfa_pdf(template: &str, datasets: &str) -> Vec<u8> {
        let mut document = LopdfDocument::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {},
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let template_stream =
            document.add_object(Stream::new(dictionary! {}, template.as_bytes().to_vec()));
        let datasets_stream =
            document.add_object(Stream::new(dictionary! {}, datasets.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Reference(template_stream),
                Object::string_literal(b"datasets".to_vec()),
                Object::Reference(datasets_stream),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn field_updates_serialise_into_the_xfa_packets() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1"><subform name="body">
            <field name="A"><value><text>old A</text></value></field>
            <subform name="Items"><occur initial="2" max="-1"/>
              <field name="V"><value><text>old V</text></value></field>
            </subform>
          </subform></subform>
        </template>"#;
        const DATASETS: &str = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
          <xfa:data><form1><body>
            <A>data A</A>
            <Items><V>one</V></Items><Items><V>two</V></Items>
          </body></form1></xfa:data>
        </xfa:datasets>"#;
        let input = PdfFile::from_bytes(xfa_pdf(TEMPLATE, DATASETS));
        let updates = [
            XfaFieldValue {
                path: "form1.body.A".to_string(),
                value: "saved A".to_string(),
            },
            XfaFieldValue {
                path: "form1.body.Items[1].V".to_string(),
                value: "second".to_string(),
            },
        ];
        let (bytes, report) = write_with_field_updates(&input, &updates, WriteMode::Full)
            .unwrap()
            .expect("xfa document");
        assert_eq!(report.datasets.len(), 2);
        assert_eq!(report.template.len(), 1);
        let output = PdfFile::from_bytes(bytes);
        let document = output.document().unwrap();
        let form = torcular_xfa::XfaForm::from_document(&document)
            .unwrap()
            .unwrap();
        let datasets = form.packet("datasets").unwrap();
        assert!(datasets.contains("<A>saved A</A>"), "{datasets}");
        assert!(datasets.contains("<V>one</V>"), "{datasets}");
        assert!(datasets.contains("<V>second</V>"), "{datasets}");
        let template = form.packet("template").unwrap();
        assert!(template.contains("<text>saved A</text>"), "{template}");
    }
}
