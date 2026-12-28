//! Layer errors convert into the engine boundary type (ARCH-TODO A1).
//!
//! The writer keeps its per-feature enums (`WriteError`, `PageError`,
//! `AnnotError`, `SignError`, `RedactionError`) as implementation detail; a
//! host sees [`torcular_syntax::EngineError`] with a stable
//! [`torcular_syntax::ErrorKind`] and the original error as its source.

use torcular_syntax::{EngineError, ErrorKind};

#[cfg(feature = "edit")]
use crate::annot_model::AnnotError;
use crate::edit::EditError;
#[cfg(feature = "edit")]
use crate::pages::PageError;
#[cfg(feature = "edit")]
use crate::redact::RedactionError;
#[cfg(feature = "edit")]
use crate::sign::SignError;
use crate::WriteError;

impl From<WriteError> for EngineError {
    fn from(error: WriteError) -> Self {
        let kind = match &error {
            WriteError::NotPdf | WriteError::Parse(_) => ErrorKind::Parse,
            WriteError::EncryptedInput => ErrorKind::Encryption,
            WriteError::NotImplemented(_) | WriteError::WouldInvalidateSignature => {
                ErrorKind::Unsupported
            }
            WriteError::Serialize(_) => ErrorKind::Io,
            WriteError::Edit(_) => ErrorKind::Edit,
        };
        EngineError::new(kind)
            .with_context("pdf write")
            .with_source(error)
    }
}

impl From<EditError> for EngineError {
    fn from(error: EditError) -> Self {
        let kind = match &error {
            EditError::NotPdf | EditError::Parse => ErrorKind::Parse,
            EditError::EncryptedInput => ErrorKind::Encryption,
            EditError::UnsupportedIncremental(_) => ErrorKind::Unsupported,
            EditError::PageNotFound(_)
            | EditError::MissingCatalog
            | EditError::ObjectMissing(_) => ErrorKind::NotFound,
            EditError::NotADictionary(_) => ErrorKind::Edit,
            EditError::Serialize => ErrorKind::Io,
        };
        EngineError::new(kind)
            .with_context("pdf edit")
            .with_source(error)
    }
}

#[cfg(feature = "edit")]
impl From<PageError> for EngineError {
    fn from(error: PageError) -> Self {
        let kind = match &error {
            PageError::MissingCatalog
            | PageError::MissingPageTree
            | PageError::PageOutOfRange(_) => ErrorKind::NotFound,
            PageError::InvalidRotation(_)
            | PageError::InvalidTabOrder(_)
            | PageError::NoDocuments => ErrorKind::InvalidInput,
            PageError::ObjectIdOverflow => ErrorKind::Limit,
            PageError::Edit(_) => ErrorKind::Edit,
        };
        EngineError::new(kind)
            .with_context("page operation")
            .with_source(error)
    }
}

#[cfg(feature = "edit")]
impl From<AnnotError> for EngineError {
    fn from(error: AnnotError) -> Self {
        let kind = match &error {
            AnnotError::NotFound(_) | AnnotError::MissingSubtype(_) => ErrorKind::NotFound,
            AnnotError::InvalidRect | AnnotError::InvalidGeometry(_) => ErrorKind::InvalidInput,
            AnnotError::Unsupported(_) => ErrorKind::Unsupported,
            AnnotError::Page(_) => ErrorKind::Edit,
        };
        EngineError::new(kind)
            .with_context("annotation")
            .with_source(error)
    }
}

#[cfg(feature = "edit")]
impl From<SignError> for EngineError {
    fn from(error: SignError) -> Self {
        let kind = match &error {
            SignError::NotPdf | SignError::Parse => ErrorKind::Parse,
            SignError::EncryptedInput => ErrorKind::Encryption,
            SignError::MissingCertificate
            | SignError::InvalidCertificate
            | SignError::InvalidKey => ErrorKind::InvalidInput,
            SignError::NoPages | SignError::FieldNotFound | SignError::NoSignature => ErrorKind::NotFound,
            SignError::AlreadySigned => ErrorKind::Unsupported,
            SignError::ContentsTooLarge => ErrorKind::Limit,
            SignError::FieldNotIndirect
            | SignError::PlaceholderMissing
            | SignError::Cms
            | SignError::Signature => ErrorKind::Edit,
            SignError::Edit(error) => return error.clone().into(),
        };
        EngineError::new(kind)
            .with_context("signature")
            .with_source(error)
    }
}

#[cfg(feature = "edit")]
impl From<RedactionError> for EngineError {
    fn from(error: RedactionError) -> Self {
        let kind = match &error {
            RedactionError::NotPdf | RedactionError::Parse => ErrorKind::Parse,
            RedactionError::EncryptedInput => ErrorKind::Encryption,
            RedactionError::PageNotFound(_) | RedactionError::MissingCatalog => ErrorKind::NotFound,
            RedactionError::Write(_) | RedactionError::Transaction(_) => ErrorKind::Edit,
        };
        EngineError::new(kind)
            .with_context("redaction")
            .with_source(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_errors_keep_their_kind() {
        assert_eq!(
            EngineError::from(WriteError::NotPdf).kind(),
            ErrorKind::Parse
        );
        assert_eq!(
            EngineError::from(WriteError::EncryptedInput).kind(),
            ErrorKind::Encryption
        );
        assert_eq!(
            EngineError::from(WriteError::NotImplemented("x")).kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            EngineError::from(WriteError::Edit("bad".into())).kind(),
            ErrorKind::Edit
        );
    }

    #[cfg(feature = "edit")]
    #[test]
    fn page_and_annotation_errors_map_to_input_kinds() {
        assert_eq!(
            EngineError::from(PageError::InvalidRotation(45)).kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            EngineError::from(PageError::PageOutOfRange(9)).kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            EngineError::from(AnnotError::InvalidRect).kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            EngineError::from(AnnotError::Unsupported("popup".into())).kind(),
            ErrorKind::Unsupported
        );
    }

    #[cfg(feature = "edit")]
    #[test]
    fn signature_errors_delegate_the_edit_kind() {
        assert_eq!(
            EngineError::from(SignError::AlreadySigned).kind(),
            ErrorKind::Unsupported
        );
        let edit = EngineError::from(SignError::Edit(EditError::EncryptedInput));
        assert_eq!(edit.kind(), ErrorKind::Encryption);
        assert_eq!(edit.context(), Some("pdf edit"));
    }
}
