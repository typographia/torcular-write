//! W — the PDF writer and editor.
//!
//! The writer edits the object graph and serialises it.  It deliberately does
//! not consume the renderer's display list: incremental updates, signatures,
//! annotations and metadata all need the original object structure.

use torcular_syntax::{PdfFile, PdfVersion};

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
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented(what) => write!(f, "not implemented: {what}"),
            Self::WouldInvalidateSignature => write!(f, "would invalidate a signature"),
            Self::NotPdf => write!(f, "not a PDF file"),
        }
    }
}

impl std::error::Error for WriteError {}

/// The writer facade.  The object graph and edit API are the next slice; this
/// type fixes the mode and error boundary.
pub struct PdfWriter;

impl PdfWriter {
    pub fn write(&self, input: &PdfFile, opts: &WriteOptions) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        match opts.mode {
            WriteMode::Full | WriteMode::Incremental => {
                Err(WriteError::NotImplemented("object serialisation"))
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

    fn file() -> PdfFile {
        PdfFile::from_bytes(b"%PDF-1.7\n".to_vec())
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
    fn serialisation_is_not_yet_implemented() {
        let writer = PdfWriter;
        let err = writer.write(&file(), &WriteOptions::default()).unwrap_err();
        assert_eq!(err, WriteError::NotImplemented("object serialisation"));
    }
}
