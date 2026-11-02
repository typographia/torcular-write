//! W — the PDF writer and editor.
//!
//! The writer edits the object graph and serialises it.  It deliberately does
//! not consume the renderer's display list: incremental updates, signatures,
//! annotations and metadata all need the original object structure.

use torcular_syntax::{Document, IncrementalDocument, PdfFile, PdfVersion, SaveOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMode {
    /// Renumbering and compaction are allowed.
    Full,
    /// The original file prefix is preserved byte-for-byte.
    Incremental,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOptions {
    pub mode: WriteMode,
    pub preserve_signatures: bool,
    pub compress_streams: bool,
    pub object_streams: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            mode: WriteMode::Incremental,
            preserve_signatures: true,
            compress_streams: true,
            object_streams: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The requested operation is not implemented yet.
    NotImplemented(&'static str),
    /// The writer refuses to invalidate a signature.
    WouldInvalidateSignature,
    /// The input is not a PDF.
    NotPdf,
    /// The input could not be parsed.
    Parse(String),
    /// The serialiser failed.
    Serialize(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented(what) => write!(f, "not implemented: {what}"),
            Self::WouldInvalidateSignature => write!(f, "would invalidate a signature"),
            Self::NotPdf => write!(f, "not a PDF file"),
            Self::Parse(message) => write!(f, "parse failed: {message}"),
            Self::Serialize(message) => write!(f, "serialise failed: {message}"),
        }
    }
}

impl std::error::Error for WriteError {}

/// The writer facade.  The object graph and edit API are the next slice; this
/// type fixes the mode and error boundary.
pub struct PdfWriter;

fn has_signature(document: &Document) -> bool {
    document.objects.values().any(|object| match object {
        torcular_syntax::Object::Dictionary(dict) => {
            dict.has(b"ByteRange") || dict.has_type(b"Sig")
        }
        torcular_syntax::Object::Stream(stream) => {
            stream.dict.has(b"ByteRange") || stream.dict.has_type(b"Sig")
        }
        _ => false,
    })
}

impl PdfWriter {
    pub fn write(&self, input: &PdfFile, opts: &WriteOptions) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;

        match opts.mode {
            WriteMode::Full => {
                if opts.preserve_signatures && has_signature(&document) {
                    return Err(WriteError::WouldInvalidateSignature);
                }
                let mut output = Vec::new();
                let save_options = SaveOptions {
                    use_object_streams: opts.object_streams,
                    use_xref_streams: opts.object_streams,
                    ..SaveOptions::default()
                };
                let mut document = document;
                document
                    .save_with_options(&mut output, save_options)
                    .map_err(|error| WriteError::Serialize(error.to_string()))?;
                Ok(output)
            }
            WriteMode::Incremental => {
                let mut document = IncrementalDocument::create_from(input.bytes.clone(), document);
                let mut output = Vec::new();
                document
                    .save_to(&mut output)
                    .map_err(|error| WriteError::Serialize(error.to_string()))?;
                Ok(output)
            }
        }
    }

    /// The header a fresh file would use.  Kept here so the writer owns the
    /// version contract.
    pub fn header(version: PdfVersion) -> String {
        format!("%PDF-{}.{}\n", version.major, version.minor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn sample_pdf() -> Vec<u8> {
        use torcular_syntax::lopdf::dictionary;

        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![torcular_syntax::Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document
            .objects
            .insert(pages_id, torcular_syntax::Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn rejects_non_pdf() {
        let writer = PdfWriter;
        let err = writer
            .write(
                &PdfFile::from_bytes(b"nope".to_vec()),
                &WriteOptions::default(),
            )
            .unwrap_err();
        assert_eq!(err, WriteError::NotPdf);
    }

    #[test]
    fn incremental_is_the_default() {
        assert_eq!(WriteOptions::default().mode, WriteMode::Incremental);
    }

    #[test]
    fn header_is_written_from_the_version() {
        assert_eq!(
            PdfWriter::header(PdfVersion { major: 2, minor: 0 }),
            "%PDF-2.0\n"
        );
    }

    #[test]
    fn full_write_produces_a_readable_pdf() {
        let input = PdfFile::from_bytes(sample_pdf());
        let output = PdfWriter
            .write(
                &input,
                &WriteOptions {
                    mode: WriteMode::Full,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        assert!(output.starts_with(b"%PDF-"));
        let reparsed = Document::load_mem(&output).unwrap();
        assert_eq!(reparsed.get_pages().len(), 1);
    }

    #[test]
    fn full_write_refuses_to_invalidate_a_signature() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        document.add_object(dictionary! {
            "Type" => "Sig",
            "ByteRange" => vec![0.into(), 0.into(), 0.into(), 0.into()],
        });
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let err = PdfWriter
            .write(
                &input,
                &WriteOptions {
                    mode: WriteMode::Full,
                    ..WriteOptions::default()
                },
            )
            .unwrap_err();
        assert_eq!(err, WriteError::WouldInvalidateSignature);
    }

    #[test]
    fn incremental_write_preserves_the_input_prefix() {
        let bytes = sample_pdf();
        let input = PdfFile::from_bytes(bytes.clone());
        let output = PdfWriter.write(&input, &WriteOptions::default()).unwrap();
        assert_eq!(&output[..bytes.len()], &bytes[..]);
        let reparsed = Document::load_mem(&output).unwrap();
        assert_eq!(reparsed.get_pages().len(), 1);
    }
}
