//! Sanitization: remove document metadata and optional hidden data (`edit`).
//!
//! This is a full-rewrite scrubber: `/Info` and XMP metadata, embedded files
//! and `/AF` payloads, the XFA packet, JavaScript actions and annotation
//! layers can be removed before unreachable objects are pruned.  It never
//! claims to sanitize page content or images; use redaction for visible
//! content and `optimize` for stream compaction.

use std::collections::BTreeSet;

use serde::Serialize;
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId};
use torcular_syntax::{Document, PdfFile};

use crate::protect::CryptoOptions;
use crate::WriteError;

/// What [`sanitize`] should strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizeOptions {
    /// Remove `/Info`, catalog/page XMP metadata and `/PieceInfo`.
    pub metadata: bool,
    /// Remove `/Names /EmbeddedFiles`, catalog `/AF` and file-attachment
    /// annotations.
    pub embedded_files: bool,
    /// Remove the `/AcroForm /XFA` packet.
    pub xfa: bool,
    /// Remove catalog/page JavaScript actions, the `/Names /JavaScript` name
    /// tree and JavaScript `/A` / `/AA` entries in the object graph.
    pub javascript: bool,
    /// Remove every page `/Annots` array and catalog `/AcroForm`.
    pub annotations: bool,
    /// Remove page `/Thumb` thumbnail streams (default true).
    pub thumbnails: bool,
}

impl Default for SanitizeOptions {
    fn default() -> Self {
        Self {
            metadata: true,
            embedded_files: true,
            xfa: true,
            javascript: true,
            annotations: false,
            thumbnails: true,
        }
    }
}

/// What one [`sanitize`] run removed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizeReport {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub removed_metadata: usize,
    pub removed_embedded_files: usize,
    pub removed_xfa: usize,
    pub removed_javascript: usize,
    pub removed_annotations: usize,
    pub removed_thumbnails: usize,
    pub removed_objects: usize,
    /// The input carried encryption and was decrypted with the supplied
    /// password.
    pub input_encrypted: bool,
    /// The output was encrypted by the requested Standard AES-256 settings.
    pub output_encrypted: bool,
}

/// Sanitizes `file` and returns the rewritten bytes plus a report.
/// Encrypted input is rejected (decrypt it first).
pub fn sanitize(
    file: &PdfFile,
    options: &SanitizeOptions,
) -> Result<(Vec<u8>, SanitizeReport), WriteError> {
    sanitize_with(file, options, &CryptoOptions::default())
}

/// Sanitizes `file`, decrypting protected input with
/// [`CryptoOptions::input_password`] and optionally re-encrypting the rewritten
/// document with [`CryptoOptions::protect`] in one pass.
pub fn sanitize_with(
    file: &PdfFile,
    options: &SanitizeOptions,
    crypto: &CryptoOptions,
) -> Result<(Vec<u8>, SanitizeReport), WriteError> {
    if file.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let input_encrypted = file.was_encrypted().unwrap_or(false);
    if input_encrypted && crypto.input_password.is_none() {
        return Err(WriteError::EncryptedInput);
    }
    let mut document = if input_encrypted {
        file.document_with_password(crypto.input_password.as_deref())
    } else {
        file.document()
    }
    .map_err(|error| WriteError::Parse(error.to_string()))?;
    if document.is_encrypted() || document.get_encrypted().is_ok() {
        return if input_encrypted {
            Err(WriteError::Parse(
                "encrypted input could not be unlocked with the supplied password".to_string(),
            ))
        } else {
            Err(WriteError::EncryptedInput)
        };
    }
    let mut report = SanitizeReport {
        input_bytes: file.bytes.len(),
        input_encrypted,
        ..SanitizeReport::default()
    };
    if options.metadata {
        strip_metadata(&mut document, &mut report);
    }
    if options.xfa {
        strip_xfa(&mut document, &mut report);
    }
    if options.javascript {
        strip_javascript(&mut document, &mut report);
    }
    if options.annotations {
        strip_all_annotations(&mut document, &mut report);
    } else if options.embedded_files {
        strip_file_attachment_annotations(&mut document, &mut report);
    }
    if options.embedded_files {
        strip_embedded_files(&mut document, &mut report);
    }
    if options.thumbnails {
        strip_thumbnails(&mut document, &mut report);
    }
    // Drop unreachable data objects.  XRef/ObjStm streams are structural
    // writer artifacts (the xref stream itself is not referenced from the
    // trailer) and are not reported as sanitized content.
    let structural: BTreeSet<ObjectId> = document
        .objects
        .iter()
        .filter(|(_, object)| {
            object
                .as_stream()
                .ok()
                .and_then(|stream| stream.dict.get(b"Type").ok())
                .and_then(|value| value.as_name().ok())
                .is_some_and(|name| name == b"XRef" || name == b"ObjStm")
        })
        .map(|(id, _)| *id)
        .collect();
    let removed = document.prune_objects();
    report.removed_objects = removed.iter().filter(|id| !structural.contains(id)).count();
    document.max_id = document.objects.keys().map(|id| id.0).max().unwrap_or(0);
    let output = if let Some(protect_options) = &crypto.protect {
        let (bytes, _) =
            crate::protect::protect_document(document, file.bytes.len(), protect_options)
                .map_err(|error| WriteError::Edit(format!("protect failed: {error}")))?;
        report.output_encrypted = true;
        bytes
    } else {
        let mut output = Vec::new();
        document
            .save_to(&mut output)
            .map_err(|error| WriteError::Serialize(error.to_string()))?;
        output
    };
    report.output_bytes = output.len();
    Ok((output, report))
}

fn strip_metadata(document: &mut Document, report: &mut SanitizeReport) {
    if document.trailer.remove(b"Info").is_some() {
        report.removed_metadata += 1;
    }
    if let Ok(catalog) = document.catalog_mut() {
        for key in [b"Metadata".as_slice(), b"PieceInfo"] {
            if catalog.remove(key).is_some() {
                report.removed_metadata += 1;
            }
        }
    }
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    for page_id in pages {
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            for key in [b"PieceInfo".as_slice(), b"Metadata", b"LastModified"] {
                if page.remove(key).is_some() {
                    report.removed_metadata += 1;
                }
            }
        }
    }
}

fn strip_embedded_files(document: &mut Document, report: &mut SanitizeReport) {
    if remove_names_category(document, b"EmbeddedFiles") {
        report.removed_embedded_files += 1;
    }
    if let Ok(catalog) = document.catalog_mut() {
        if catalog.remove(b"AF").is_some() {
            report.removed_embedded_files += 1;
        }
    }
}

fn strip_thumbnails(document: &mut Document, report: &mut SanitizeReport) {
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    for page_id in pages {
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            if page.remove(b"Thumb").is_some() {
                report.removed_thumbnails += 1;
            }
        }
    }
}

fn strip_xfa(document: &mut Document, report: &mut SanitizeReport) {
    let Some(acroform) = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok().cloned())
    else {
        return;
    };
    match acroform {
        Object::Reference(id) => {
            let mut removed_xfa = false;
            let mut empty = false;
            if let Ok(dict) = document.get_dictionary_mut(id) {
                removed_xfa = dict.remove(b"XFA").is_some();
                empty = removed_xfa && dict.is_empty();
            }
            if removed_xfa {
                report.removed_xfa += 1;
                if empty {
                    if let Ok(catalog) = document.catalog_mut() {
                        catalog.remove(b"AcroForm");
                    }
                }
            }
        }
        Object::Dictionary(mut dict) => {
            if dict.remove(b"XFA").is_some() {
                report.removed_xfa += 1;
                let empty = dict.is_empty();
                if let Ok(catalog) = document.catalog_mut() {
                    if empty {
                        catalog.remove(b"AcroForm");
                    } else {
                        catalog.set("AcroForm", Object::Dictionary(dict));
                    }
                }
            }
        }
        _ => {}
    }
}

fn is_javascript_action_dict(dictionary: &Dictionary) -> bool {
    dictionary
        .get(b"S")
        .ok()
        .and_then(|object| object.as_name().ok())
        == Some(b"JavaScript".as_slice())
}

fn strip_javascript(document: &mut Document, report: &mut SanitizeReport) {
    let mut action_ids = BTreeSet::new();
    for (id, object) in &document.objects {
        let dictionary = match object {
            Object::Dictionary(dictionary) => Some(dictionary),
            Object::Stream(stream) => Some(&stream.dict),
            _ => None,
        };
        if dictionary.is_some_and(is_javascript_action_dict) {
            action_ids.insert(*id);
        }
    }

    let mut removed = 0;
    if remove_names_category(document, b"JavaScript") {
        removed += 1;
    }
    let catalog = document.catalog().ok().cloned();
    if let Some(catalog) = catalog {
        let mut remove_keys: Vec<&'static [u8]> = Vec::new();
        if catalog.has(b"AA") {
            remove_keys.push(b"AA");
        }
        if catalog
            .get(b"OpenAction")
            .ok()
            .is_some_and(|action| value_is_javascript(document, action, &action_ids, 0))
        {
            remove_keys.push(b"OpenAction");
        }
        if !remove_keys.is_empty() {
            if let Ok(catalog) = document.catalog_mut() {
                for key in remove_keys {
                    if catalog.remove(key).is_some() {
                        removed += 1;
                    }
                }
            }
        }
    }

    let mut removals: Vec<(ObjectId, &'static [u8])> = Vec::new();
    for (id, object) in &document.objects {
        let Some(dictionary) = object_dictionary(object) else {
            continue;
        };
        if dictionary.has(b"AA") {
            removals.push((*id, b"AA"));
        }
        if dictionary
            .get(b"A")
            .ok()
            .is_some_and(|action| value_is_javascript(document, action, &action_ids, 0))
        {
            removals.push((*id, b"A"));
        }
        if dictionary
            .get(b"OpenAction")
            .ok()
            .is_some_and(|action| value_is_javascript(document, action, &action_ids, 0))
        {
            removals.push((*id, b"OpenAction"));
        }
    }
    for (id, key) in removals {
        if let Ok(object) = document.get_object_mut(id) {
            let dictionary = match object {
                Object::Dictionary(dictionary) => Some(dictionary),
                Object::Stream(stream) => Some(&mut stream.dict),
                _ => None,
            };
            if let Some(dictionary) = dictionary {
                if dictionary.remove(key).is_some() {
                    removed += 1;
                }
            }
        }
    }
    report.removed_javascript += removed;
}

fn object_dictionary(object: &Object) -> Option<&Dictionary> {
    match object {
        Object::Dictionary(dictionary) => Some(dictionary),
        Object::Stream(stream) => Some(&stream.dict),
        _ => None,
    }
}

fn value_is_javascript(
    document: &Document,
    value: &Object,
    action_ids: &BTreeSet<ObjectId>,
    depth: u8,
) -> bool {
    if depth > 8 {
        return false;
    }
    match value {
        Object::Reference(id) => {
            if action_ids.contains(id) {
                return true;
            }
            document
                .get_object(*id)
                .ok()
                .is_some_and(|object| value_is_javascript(document, object, action_ids, depth + 1))
        }
        Object::Dictionary(dictionary) => is_javascript_action_dict(dictionary),
        Object::Array(entries) => entries
            .iter()
            .any(|entry| value_is_javascript(document, entry, action_ids, depth + 1)),
        _ => false,
    }
}

fn remove_names_category(document: &mut Document, key: &[u8]) -> bool {
    let Some(names) = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Names").ok().cloned())
    else {
        return false;
    };
    match names {
        Object::Reference(id) => {
            let mut removed = false;
            let mut empty = false;
            if let Ok(dictionary) = document.get_dictionary_mut(id) {
                removed = dictionary.remove(key).is_some();
                empty = removed && dictionary.is_empty();
            }
            if removed && empty {
                if let Ok(catalog) = document.catalog_mut() {
                    catalog.remove(b"Names");
                }
            }
            removed
        }
        Object::Dictionary(mut dictionary) => {
            let removed = dictionary.remove(key).is_some();
            if removed {
                if dictionary.is_empty() {
                    if let Ok(catalog) = document.catalog_mut() {
                        catalog.remove(b"Names");
                    }
                } else if let Ok(catalog) = document.catalog_mut() {
                    catalog.set("Names", Object::Dictionary(dictionary));
                }
            }
            removed
        }
        _ => false,
    }
}

fn strip_all_annotations(document: &mut Document, report: &mut SanitizeReport) {
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    for page_id in pages {
        let annots = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Annots").ok().cloned());
        let Some(annots) = annots else {
            continue;
        };
        let count = match &annots {
            Object::Array(entries) => entries.len(),
            Object::Reference(id) => document
                .get_object(*id)
                .ok()
                .and_then(|object| object.as_array().ok())
                .map(Vec::len)
                .unwrap_or(0),
            _ => 0,
        };
        report.removed_annotations += count;
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            page.remove(b"Annots");
        }
    }
    if let Ok(catalog) = document.catalog_mut() {
        catalog.remove(b"AcroForm");
    }
}

fn strip_file_attachment_annotations(document: &mut Document, report: &mut SanitizeReport) {
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    for page_id in pages {
        let Some(annots) = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Annots").ok().cloned())
        else {
            continue;
        };
        let (entries, reference_id) = match &annots {
            Object::Array(entries) => (entries.clone(), None),
            Object::Reference(id) => (
                document
                    .get_object(*id)
                    .ok()
                    .and_then(|object| object.as_array().ok())
                    .cloned()
                    .unwrap_or_default(),
                Some(*id),
            ),
            _ => continue,
        };
        let mut kept = Vec::with_capacity(entries.len());
        let mut removed = 0usize;
        for entry in entries {
            let is_attachment = resolve_dictionary(document, &entry)
                .and_then(|dictionary| dictionary.get(b"Subtype").ok())
                .and_then(|value| value.as_name().ok())
                == Some(b"FileAttachment".as_slice());
            if is_attachment {
                removed += 1;
            } else {
                kept.push(entry);
            }
        }
        if removed == 0 {
            continue;
        }
        report.removed_embedded_files += removed;
        if let Some(id) = reference_id {
            if let Ok(object) = document.get_object_mut(id) {
                *object = Object::Array(kept);
            }
        } else if let Ok(page) = document.get_dictionary_mut(page_id) {
            if kept.is_empty() {
                page.remove(b"Annots");
            } else {
                page.set("Annots", Object::Array(kept));
            }
        }
    }
}

fn resolve_dictionary<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Dictionary> {
    match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dictionary) => Some(dictionary),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Object, Stream, StringFormat};

    fn annotated_fixture() -> Vec<u8> {
        let mut document = Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let metadata_id = document.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta/>".to_vec(),
        ));
        let info_id = document.add_object(dictionary! {
            "Title" => Object::String(b"Secret title".to_vec().into(), StringFormat::Literal),
        });
        let action_id = document.add_object(dictionary! {
            "Type" => "Action",
            "S" => "JavaScript",
            "JS" => Object::String(b"app.alert('secret')".to_vec().into(), StringFormat::Literal),
        });
        let xfa_id = document.add_object(Stream::new(dictionary! {}, b"<xdp:xdp/>".to_vec()));
        let acro_id = document.add_object(dictionary! {
            "XFA" => Object::Reference(xfa_id),
            "Fields" => Vec::<Object>::new(),
        });
        let attachment_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FileAttachment",
            "Rect" => vec![0.into(), 0.into(), 20.into(), 20.into()],
        });
        let note_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![0.into(), 0.into(), 20.into(), 20.into()],
        });
        let names_id = document.add_object(dictionary! {
            "EmbeddedFiles" => Object::Dictionary(dictionary! {}),
            "JavaScript" => Object::Dictionary(dictionary! {}),
            "Dests" => Object::Dictionary(dictionary! {}),
        });
        let thumb_id = document.add_object(Stream::new(dictionary! {}, b"thumb".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => Object::Array(vec![
                Object::Reference(attachment_id),
                Object::Reference(note_id),
            ]),
            "AA" => Object::Dictionary(dictionary! { "O" => Object::Reference(action_id) }),
            "Thumb" => Object::Reference(thumb_id),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "Metadata" => Object::Reference(metadata_id),
            "AcroForm" => Object::Reference(acro_id),
            "Names" => Object::Reference(names_id),
            "OpenAction" => Object::Reference(action_id),
            "AF" => Object::Array(vec![]),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        document.trailer.set("Info", Object::Reference(info_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("serialise fixture");
        bytes
    }

    #[test]
    fn default_sanitize_strips_metadata_hidden_data_and_keeps_notes() {
        let input = annotated_fixture();
        let file = PdfFile::from_bytes(input.clone());
        let (output, report) = sanitize(&file, &SanitizeOptions::default()).expect("sanitize");
        assert_eq!(report.input_bytes, input.len());
        assert_eq!(report.output_bytes, output.len());
        assert!(report.removed_metadata >= 2, "{report:?}");
        assert!(report.removed_embedded_files >= 2, "{report:?}");
        assert_eq!(report.removed_xfa, 1, "{report:?}");
        assert!(report.removed_javascript >= 2, "{report:?}");
        assert_eq!(report.removed_annotations, 0, "{report:?}");
        assert_eq!(report.removed_thumbnails, 1, "{report:?}");
        assert!(report.removed_objects >= 4, "{report:?}");

        let parsed = PdfFile::from_bytes(output).document().expect("parses");
        assert!(parsed.trailer.get(b"Info").is_err());
        let catalog = parsed.catalog().expect("catalog");
        assert!(catalog.get(b"Metadata").is_err());
        let xfa_removed = catalog
            .get_deref(b"AcroForm", &parsed)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .is_none_or(|acroform| acroform.get(b"XFA").is_err());
        assert!(xfa_removed);
        assert!(catalog.get(b"OpenAction").is_err());
        assert!(catalog.get(b"AF").is_err());
        let names = catalog
            .get_deref(b"Names", &parsed)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .expect("names dictionary");
        assert!(names.get(b"EmbeddedFiles").is_err());
        assert!(names.get(b"JavaScript").is_err());
        assert!(names.get(b"Dests").is_ok());
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let page = parsed.get_dictionary(page_id).unwrap();
        assert!(page.get(b"AA").is_err());
        assert!(page.get(b"Thumb").is_err());
        let annots = page.get(b"Annots").unwrap().as_array().unwrap();
        assert_eq!(annots.len(), 1);
        let note = parsed
            .get_object(annots[0].as_reference().unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(note.get(b"Subtype").unwrap().as_name().unwrap(), b"Text");
    }

    #[test]
    fn annotations_option_removes_every_annotation_and_acroform() {
        let input = annotated_fixture();
        let file = PdfFile::from_bytes(input);
        let options = SanitizeOptions {
            metadata: false,
            embedded_files: false,
            xfa: false,
            javascript: false,
            annotations: true,
            thumbnails: false,
        };
        let (output, report) = sanitize(&file, &options).expect("sanitize annotations");
        assert_eq!(report.removed_metadata, 0);
        assert_eq!(report.removed_annotations, 2);
        assert_eq!(report.removed_xfa, 0);
        let parsed = PdfFile::from_bytes(output).document().expect("parses");
        let catalog = parsed.catalog().unwrap();
        assert!(catalog.get(b"AcroForm").is_err());
        assert!(catalog.get(b"Metadata").is_ok());
        let page_id = *parsed.get_pages().get(&1).unwrap();
        assert!(parsed
            .get_dictionary(page_id)
            .unwrap()
            .get(b"Annots")
            .is_err());
        // The JavaScript action and XFA/embedded-file payloads stay reachable.
        assert!(parsed.objects.values().any(|object| {
            object
                .as_dict()
                .ok()
                .and_then(|d| d.get(b"S").ok())
                .and_then(|v| v.as_name().ok())
                == Some(b"JavaScript")
        }));
    }

    #[test]
    fn all_options_disabled_still_prunes_nothing_reachable() {
        let input = annotated_fixture();
        let file = PdfFile::from_bytes(input.clone());
        let options = SanitizeOptions {
            metadata: false,
            embedded_files: false,
            xfa: false,
            javascript: false,
            annotations: false,
            thumbnails: false,
        };
        let (output, report) = sanitize(&file, &options).expect("sanitize no-op");
        assert_eq!(report.removed_metadata, 0);
        assert_eq!(report.removed_embedded_files, 0);
        assert_eq!(report.removed_xfa, 0);
        assert_eq!(report.removed_javascript, 0);
        assert_eq!(report.removed_annotations, 0);
        assert_eq!(report.removed_objects, 0);
        assert!(PdfFile::from_bytes(output).document().is_ok());
    }
    #[test]
    fn sanitize_with_crypto_decrypts_and_reencrypts_in_one_call() {
        use crate::protect::{protect, ProtectOptions};
        let protected = protect(
            &PdfFile::from_bytes(annotated_fixture()),
            &ProtectOptions {
                user_password: "old".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect("protect fixture")
        .0;
        let file = PdfFile::from_bytes(protected);
        let error = sanitize(&file, &SanitizeOptions::default()).unwrap_err();
        assert!(matches!(error, WriteError::EncryptedInput), "{error}");
        let crypto = CryptoOptions {
            input_password: Some("old".to_string()),
            protect: Some(ProtectOptions {
                user_password: "new".to_string(),
                ..ProtectOptions::default()
            }),
        };
        let (output, report) =
            sanitize_with(&file, &SanitizeOptions::default(), &crypto).expect("sanitize");
        assert!(report.input_encrypted);
        assert!(report.output_encrypted);
        assert_eq!(report.output_bytes, output.len());
        let out_file = PdfFile::from_bytes(output);
        assert!(out_file.document_with_password(Some("old")).is_err());
        let opened = out_file
            .document_with_password(Some("new"))
            .expect("new password");
        let info = opened.trailer.get(b"Info");
        assert!(info.is_err(), "metadata should be stripped");
    }
}
