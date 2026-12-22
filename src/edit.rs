//! One edit transaction and one save pipeline (ARCH-TODO A3).
//!
//! Every writer used to repeat "parse → mutate → serialise" and decide
//! full-vs-incremental on its own.  [`EditTransaction`] owns that sequence:
//! callers describe the mutation as [`Edit`] values, the transaction applies
//! them, invalidates the caches the mutation touched, and serialises through
//! one of the two [`SaveMode`]s.
//!
//! The transaction is deliberately coarse.  It is the scaffolding that later
//! A3 slices (page tree, content kernel, appearance emitter) build on; it does
//! not try to model every object-graph operation yet.

use std::collections::{BTreeMap, BTreeSet};

use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, IncrementalDocument, Object, PdfFile};

use crate::{metadata, WriteError};

/// One ordered mutation against the object graph.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// Replace or insert an indirect object.
    SetObject { id: ObjectId, value: Object },
    /// Remove an indirect object.  Full saves only for now (see
    /// [`IncrementalLimit::ObjectRemoval`]).
    RemoveObject { id: ObjectId },
    /// Set (or, with `None`, remove) a key in the document catalog.
    SetCatalog { key: Vec<u8>, value: Option<Object> },
    /// Set (or remove) a key in a 1-based page's dictionary.
    SetPage {
        page: u32,
        key: Vec<u8>,
        value: Option<Object>,
    },
    /// Append a raw content stream to a page's `/Contents`.
    AppendContent { page: u32, bytes: Vec<u8> },
    /// Set (or remove) a key in the document information dictionary.
    SetInfo { key: Vec<u8>, value: Option<Object> },
}

/// How to serialise the edited document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveMode {
    /// Rewrite the object graph; renumbering and compaction are allowed.
    Full,
    /// Keep the original file bytes as a prefix and append an update.
    Incremental,
}

/// The edit kinds the incremental writer cannot express yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncrementalLimit {
    /// No original bytes were supplied, so a prefix cannot be preserved.
    NoSourceBytes,
    /// The previous revision has no usable xref section to point `/Prev` at.
    ReconstructedXref,
    /// Object removal is not wired through the incremental free list yet.
    ObjectRemoval,
}

/// A typed edit failure.  No variant carries a formatted `String`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// The input is not a PDF.
    NotPdf,
    /// The input is encrypted; write-time crypto is out of scope.
    EncryptedInput,
    /// The requested increment cannot be produced without a full rewrite.
    UnsupportedIncremental(IncrementalLimit),
    /// A 1-based page number does not exist.
    PageNotFound(u32),
    /// The trailer has no `/Root` catalog.
    MissingCatalog,
    /// An object that should exist is absent or has the wrong type.
    ObjectMissing(ObjectId),
    /// A dictionary expected at `id` is not one.
    NotADictionary(ObjectId),
    /// The document could not be parsed before the transaction ran.
    Parse,
    /// The serialiser failed.
    Serialize,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPdf => write!(f, "not a PDF file"),
            Self::EncryptedInput => write!(f, "encrypted input cannot be rewritten"),
            Self::UnsupportedIncremental(limit) => match limit {
                IncrementalLimit::NoSourceBytes => {
                    write!(f, "incremental save needs the original file bytes")
                }
                IncrementalLimit::ReconstructedXref => {
                    write!(
                        f,
                        "incremental save of a reconstructed cross-reference table"
                    )
                }
                IncrementalLimit::ObjectRemoval => {
                    write!(f, "incremental save cannot record object removal yet")
                }
            },
            Self::PageNotFound(page) => write!(f, "page {page} not found"),
            Self::MissingCatalog => write!(f, "document has no catalog"),
            Self::ObjectMissing(id) => write!(f, "object {id:?} is missing"),
            Self::NotADictionary(id) => write!(f, "object {id:?} is not a dictionary"),
            Self::Parse => write!(f, "document parse failed"),
            Self::Serialize => write!(f, "document serialise failed"),
        }
    }
}

impl std::error::Error for EditError {}

impl From<EditError> for WriteError {
    fn from(error: EditError) -> Self {
        match error {
            EditError::NotPdf => WriteError::NotPdf,
            EditError::EncryptedInput => WriteError::EncryptedInput,
            EditError::UnsupportedIncremental(limit) => WriteError::NotImplemented(match limit {
                IncrementalLimit::NoSourceBytes => "incremental save without source bytes",
                IncrementalLimit::ReconstructedXref => {
                    "incremental save of a reconstructed cross-reference table"
                }
                IncrementalLimit::ObjectRemoval => "incremental object removal",
            }),
            other => WriteError::Edit(other.to_string()),
        }
    }
}

/// An ordered set of mutations over one borrowed document.
pub struct EditTransaction<'a> {
    document: &'a mut Document,
    /// Original bytes, kept so incremental mode can preserve the prefix.
    source: Option<Vec<u8>>,
    /// The pre-edit graph, used to compute the appended revision.
    base: Option<Document>,
    was_encrypted: bool,
    removed: Vec<ObjectId>,
    page_versions: BTreeMap<u32, u32>,
    /// Catalog keys touched; drives outline/names invalidation.
    catalog_keys: BTreeSet<Vec<u8>>,
}

impl<'a> EditTransaction<'a> {
    /// Start a transaction over an already parsed document.  It has no source
    /// bytes, so [`SaveMode::Incremental`] reports
    /// [`IncrementalLimit::NoSourceBytes`].
    pub fn new(document: &'a mut Document) -> Self {
        let was_encrypted = document.was_encrypted() || document.is_encrypted();
        Self {
            document,
            source: None,
            base: None,
            was_encrypted,
            removed: Vec::new(),
            page_versions: BTreeMap::new(),
            catalog_keys: BTreeSet::new(),
        }
    }

    /// Start a transaction that can also save incrementally.  The original
    /// bytes are kept and the pre-edit graph is snapshotted for the appended
    /// revision.
    pub fn from_file(document: &'a mut Document, file: &PdfFile) -> Self {
        Self::from_file_with_base(document, file, None)
    }

    /// Like [`Self::from_file`], but the caller supplies the pre-edit graph.
    /// This is for writers that mutate the document before opening the
    /// transaction (their mutation is still the edit to append).
    pub fn from_file_with_base(
        document: &'a mut Document,
        file: &PdfFile,
        base: Option<Document>,
    ) -> Self {
        let was_encrypted = document.was_encrypted() || document.is_encrypted();
        let base = base.unwrap_or_else(|| document.clone());
        Self {
            document,
            source: Some(file.bytes.clone()),
            base: Some(base),
            was_encrypted,
            removed: Vec::new(),
            page_versions: BTreeMap::new(),
            catalog_keys: BTreeSet::new(),
        }
    }

    /// The damage token for a page.  Content and page-dictionary edits bump
    /// it; other edits leave it alone.
    pub fn page_version(&self, page: u32) -> u32 {
        self.page_versions.get(&page).copied().unwrap_or(0)
    }

    /// Finish a writer whose mutation is already applied to `document`.
    ///
    /// This is the graph-mutation form of the transaction: writers such as XFA
    /// replay, form filling and annotation authoring own their walk, while the
    /// transaction owns the encryption check, the incremental-vs-full decision
    /// and serialisation.  Writers that can express their change as [`Edit`]
    /// values enqueue them with [`Self::apply`] instead; both end in
    /// [`Self::save`], so there is exactly one save implementation.
    ///
    /// `base` must be the graph **before** the mutation: the incremental
    /// revision is the diff between it and `document`, so a base cloned
    /// after the edit appends nothing.
    ///
    /// recovered document) silently degrades to a full rewrite instead of
    /// producing an unreadable incremental chain.
    pub fn save_document(
        document: Document,
        file: &PdfFile,
        base: Option<Document>,
    ) -> Result<Vec<u8>, EditError> {
        let mut document = document;
        let mode = if base.is_some() {
            SaveMode::Incremental
        } else {
            SaveMode::Full
        };
        let mode = match (&base, mode) {
            (Some(base), SaveMode::Incremental) if base.xref_start == 0 => SaveMode::Full,
            (_, mode) => mode,
        };
        let transaction = match base {
            Some(base) => EditTransaction::from_file_with_base(&mut document, file, Some(base)),
            None => EditTransaction::new(&mut document),
        };
        transaction.save(mode)
    }

    /// Whether a catalog edit has been applied since the transaction started.
    pub fn catalog_changed(&self) -> bool {
        !self.catalog_keys.is_empty()
    }

    /// Apply one edit.  The edit is recorded so [`Self::finish`] can invalidate
    /// exactly the caches it touched.
    pub fn apply(&mut self, edit: Edit) -> Result<&mut Self, EditError> {
        match edit {
            Edit::SetObject { id, value } => {
                self.document.set_object(id, value);
            }
            Edit::RemoveObject { id } => {
                self.document
                    .remove_object(&id)
                    .map_err(|_| EditError::ObjectMissing(id))?;
                self.removed.push(id);
            }
            Edit::SetCatalog { key, value } => {
                let catalog = self
                    .document
                    .catalog_mut()
                    .map_err(|_| EditError::MissingCatalog)?;
                set_or_remove(catalog, &key, value);
                self.catalog_keys.insert(key);
            }
            Edit::SetPage { page, key, value } => {
                let page_id = self.page_id(page)?;
                let dict = self
                    .document
                    .get_dictionary_mut(page_id)
                    .map_err(|_| EditError::NotADictionary(page_id))?;
                set_or_remove(dict, &key, value);
                self.bump_page(page);
            }
            Edit::AppendContent { page, bytes } => {
                let page_id = self.page_id(page)?;
                self.append_content(page_id, bytes);
                self.bump_page(page);
            }
            Edit::SetInfo { key, value } => {
                let info = metadata::info_dictionary_mut(self.document);
                set_or_remove(info, &key, value);
            }
        }
        Ok(self)
    }

    /// Invalidate the caches the recorded edits touched.
    ///
    /// Page versions are kept by the transaction itself.  A catalog edit
    /// drops the in-memory outline cache (`Document::bookmarks` /
    /// `bookmark_table`); names are read fresh from the catalog, so only the
    /// catalog-key set has to be marked.  Object and `/Info` edits drop
    /// nothing else.
    pub fn finish(mut self) -> Result<(), EditError> {
        self.invalidate();
        Ok(())
    }

    /// Save the edited document.  [`SaveMode::Incremental`] preserves the
    /// original bytes as a prefix; when that is impossible it returns
    /// [`EditError::UnsupportedIncremental`] instead of silently rewriting.
    pub fn save(mut self, mode: SaveMode) -> Result<Vec<u8>, EditError> {
        self.invalidate();
        if self.was_encrypted {
            return Err(EditError::EncryptedInput);
        }
        match mode {
            SaveMode::Full => {
                let mut output = Vec::new();
                self.document
                    .save_to(&mut output)
                    .map_err(|_| EditError::Serialize)?;
                Ok(output)
            }
            SaveMode::Incremental => {
                let Some(source) = self.source.take() else {
                    return Err(EditError::UnsupportedIncremental(
                        IncrementalLimit::NoSourceBytes,
                    ));
                };
                if !self.removed.is_empty() {
                    return Err(EditError::UnsupportedIncremental(
                        IncrementalLimit::ObjectRemoval,
                    ));
                }
                let base = self.base.take().expect("source and base are set together");
                if base.xref_start == 0 {
                    return Err(EditError::UnsupportedIncremental(
                        IncrementalLimit::ReconstructedXref,
                    ));
                }
                // `create_from` writes `/Prev` into the new trailer.  Only
                // replace the trailer when the edit touched it (e.g. `/Info`),
                // and keep `/Prev` in that case so the chain stays readable.
                let trailer_changed = base.trailer != self.document.trailer;
                let mut incremental = IncrementalDocument::create_from(source, base);
                if trailer_changed {
                    let prev = incremental.new_document.trailer.get(b"Prev").ok().cloned();
                    incremental.new_document.trailer = self.document.trailer.clone();
                    if let Some(prev) = prev {
                        incremental.new_document.trailer.set("Prev", prev);
                    }
                }
                for (id, object) in &self.document.objects {
                    if incremental.get_prev_documents().objects.get(id) != Some(object) {
                        incremental.new_document.objects.insert(*id, object.clone());
                    }
                }
                incremental.new_document.max_id = self.document.max_id;
                let mut output = Vec::new();
                incremental
                    .save_to(&mut output)
                    .map_err(|_| EditError::Serialize)?;
                Ok(output)
            }
        }
    }

    fn invalidate(&mut self) {
        if self.catalog_keys.is_empty() {
            return;
        }
        // The outline cache is built from programmatic bookmarks; a catalog
        // change (Names, Outlines, AcroForm, …) can invalidate it.  Names have
        // no separate cache: readers resolve `/Names` through the catalog.
        self.document.bookmarks.clear();
        self.document.bookmark_table.clear();
    }

    fn page_id(&self, page: u32) -> Result<ObjectId, EditError> {
        self.document
            .get_pages()
            .get(&page)
            .copied()
            .ok_or(EditError::PageNotFound(page))
    }

    fn bump_page(&mut self, page: u32) {
        *self.page_versions.entry(page).or_insert(0) += 1;
    }

    fn append_content(&mut self, page_id: ObjectId, bytes: Vec<u8>) {
        // Same shape as `translate::append_content_stream`: a new stream
        // object, then append its reference to the page's `/Contents`.
        let stream_id = self.document.add_object(Stream::new(dictionary! {}, bytes));
        let page = self
            .document
            .get_dictionary_mut(page_id)
            .expect("page id came from get_pages()");
        let existing = page.get(b"Contents").ok().cloned();
        let contents = match existing {
            Some(Object::Array(mut array)) => {
                array.push(Object::Reference(stream_id));
                Object::Array(array)
            }
            Some(single) => Object::Array(vec![single, Object::Reference(stream_id)]),
            None => Object::Reference(stream_id),
        };
        page.set("Contents", contents);
    }
}

fn set_or_remove(dict: &mut Dictionary, key: &[u8], value: Option<Object>) {
    match value {
        Some(value) => dict.set(key, value),
        None => {
            dict.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn sample_file() -> PdfFile {
        let mut document = Document::new();
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(Vec::new()),
            "Count" => 0,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn sample_with_page() -> (PdfFile, ObjectId) {
        let mut document = Document::new();
        let pages = document.new_object_id();
        let page = document.new_object_id();
        document.objects.insert(
            page,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages),
            }),
        );
        document.objects.insert(
            pages,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => Object::Array(vec![Object::Reference(page)]),
                "Count" => 1,
            }),
        );
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        (PdfFile::from_bytes(bytes), page)
    }

    #[test]
    fn incremental_metadata_edit_keeps_the_original_prefix() {
        let file = sample_file();
        let mut document = file.document().unwrap();
        let mut transaction = EditTransaction::from_file(&mut document, &file);
        transaction
            .apply(Edit::SetInfo {
                key: b"Title".to_vec(),
                value: Some(Object::string_literal(b"Transaction title".to_vec())),
            })
            .unwrap();
        let output = transaction.save(SaveMode::Incremental).unwrap();
        assert!(output.starts_with(&file.bytes));
        assert!(output.len() > file.bytes.len());
    }

    #[test]
    fn incremental_annotation_edit_keeps_the_original_prefix() {
        let (file, page) = sample_with_page();
        let mut document = file.document().unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        assert_eq!(page_id, page);
        let annotation = document.new_object_id();
        let mut transaction = EditTransaction::from_file(&mut document, &file);
        transaction
            .apply(Edit::SetObject {
                id: annotation,
                value: Object::Dictionary(dictionary! {
                    "Type" => "Annot",
                    "Subtype" => "Text",
                    "Rect" => Object::Array(vec![
                        10.into(),
                        10.into(),
                        40.into(),
                        40.into(),
                    ]),
                }),
            })
            .unwrap()
            .apply(Edit::SetPage {
                page: 1,
                key: b"Annots".to_vec(),
                value: Some(Object::Array(vec![Object::Reference(annotation)])),
            })
            .unwrap();
        let output = transaction.save(SaveMode::Incremental).unwrap();
        assert!(output.starts_with(&file.bytes));
    }

    #[test]
    fn object_removal_refuses_incremental_instead_of_rewriting() {
        let file = sample_file();
        let mut document = file.document().unwrap();
        let doomed = document.new_object_id();
        document.set_object(doomed, Object::Integer(1));
        let mut transaction = EditTransaction::from_file(&mut document, &file);
        transaction
            .apply(Edit::RemoveObject { id: doomed })
            .unwrap();
        let error = transaction.save(SaveMode::Incremental).unwrap_err();
        assert_eq!(
            error,
            EditError::UnsupportedIncremental(IncrementalLimit::ObjectRemoval)
        );
    }

    #[test]
    fn a_transaction_without_source_bytes_cannot_save_incrementally() {
        let file = sample_file();
        let mut document = file.document().unwrap();
        let transaction = EditTransaction::new(&mut document);
        let error = transaction.save(SaveMode::Incremental).unwrap_err();
        assert_eq!(
            error,
            EditError::UnsupportedIncremental(IncrementalLimit::NoSourceBytes)
        );
    }

    #[test]
    fn page_and_catalog_edits_invalidate_only_what_they_touch() {
        let (file, _) = sample_with_page();
        let mut document = file.document().unwrap();
        document.bookmarks.push(7);
        let mut transaction = EditTransaction::from_file(&mut document, &file);
        assert_eq!(transaction.page_version(1), 0);

        transaction
            .apply(Edit::SetPage {
                page: 1,
                key: b"Rotate".to_vec(),
                value: Some(Object::Integer(90)),
            })
            .unwrap();
        assert_eq!(transaction.page_version(1), 1);
        assert!(!transaction.catalog_changed());

        transaction
            .apply(Edit::SetCatalog {
                key: b"Names".to_vec(),
                value: None,
            })
            .unwrap();
        assert!(transaction.catalog_changed());
        transaction.finish().unwrap();
        assert!(document.bookmarks.is_empty());
        assert!(document.bookmark_table.is_empty());
    }

    #[test]
    fn append_content_bumps_the_page_version_and_adds_a_stream() {
        let (file, _) = sample_with_page();
        let mut document = file.document().unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let mut transaction = EditTransaction::from_file(&mut document, &file);
        transaction
            .apply(Edit::AppendContent {
                page: 1,
                bytes: b"q Q".to_vec(),
            })
            .unwrap();
        assert_eq!(transaction.page_version(1), 1);
        transaction.finish().unwrap();
        let contents = document.get_page_contents(page_id);
        assert_eq!(contents.len(), 1);
    }
}
