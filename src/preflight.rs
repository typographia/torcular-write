//! Preflight and audit reports (PdfCraft `preflight` surface, `edit` feature).
//!
//! This is a bounded PDF/A-lite preflight plus a structural audit.  It never
//! mutates the document and never decodes page content: the report is built
//! from the parsed object graph, page tree, fonts, metadata streams and action
//! dictionaries.  Findings carry stable `code` strings, a severity, the
//! affected page (1-based) and the indirect object when one is available so a
//! host can present or diff them.
//!
//! The result is intentionally smaller than veraPDF: it targets the
//! actionable checks a reader/editor can fix (encryption, embedded fonts,
//! XMP `pdfaid` identification, JavaScript/Launch actions, LZW filters,
//! embedded files, XFA, `NeedAppearances`, output intent and structural page
//! tree/box consistency).  Unknown conformance details remain documented
//! known differences rather than silent claims of full PDF/A validation.

use std::collections::BTreeSet;

use serde::Serialize;
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId, Stream};
use torcular_syntax::{Document, PdfFile};

use crate::WriteError;

/// Which preflight rule set to apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PreflightProfile {
    /// Structural and security audit without PDF/A claims.
    #[serde(rename = "audit")]
    Audit,
    /// PDF/A-1b-lite checks (PDF 1.4 base, no embedded files, no XFA).
    #[serde(rename = "pdfa-1")]
    PdfA1,
    /// PDF/A-2b-lite checks (PDF 1.7 base, PDF/A-2 rules).
    #[serde(rename = "pdfa-2")]
    PdfA2,
    /// PDF/A-3b-lite checks (PDF/A-2 rules; embedded files are allowed).
    #[serde(rename = "pdfa-3")]
    PdfA3,
}

impl PreflightProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "audit" => Some(Self::Audit),
            "pdfa-1" | "pdfa1" | "PDF/A-1" => Some(Self::PdfA1),
            "pdfa-2" | "pdfa2" | "PDF/A-2" => Some(Self::PdfA2),
            "pdfa-3" | "pdfa3" | "PDF/A-3" => Some(Self::PdfA3),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audit => "audit",
            Self::PdfA1 => "pdfa-1",
            Self::PdfA2 => "pdfa-2",
            Self::PdfA3 => "pdfa-3",
        }
    }

    fn is_pdfa(self) -> bool {
        !matches!(self, Self::Audit)
    }

    fn max_version(self) -> Option<(u32, u32)> {
        match self {
            Self::PdfA1 => Some((1, 4)),
            Self::PdfA2 | Self::PdfA3 => Some((1, 7)),
            Self::Audit => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightFinding {
    /// Stable machine-readable code, e.g. `pdfa.font-not-embedded`.
    pub code: String,
    pub severity: Severity,
    pub message: String,
    /// 1-based page number when the finding is page-scoped.
    pub page: Option<u32>,
    /// Indirect object `[object, generation]` when known.
    pub object: Option<(u32, u16)>,
}

/// Result of one preflight run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub profile: PreflightProfile,
    pub status: String,
    pub version: String,
    pub page_count: usize,
    pub object_count: usize,
    pub file_size: usize,
    pub encrypted: bool,
    pub linearized: bool,
    pub tagged: bool,
    pub has_xfa: bool,
    pub errors: usize,
    pub warnings: usize,
    pub findings: Vec<PreflightFinding>,
}

impl PreflightReport {
    pub fn clean(&self) -> bool {
        self.errors == 0 && self.warnings == 0
    }
}

/// Runs the selected preflight profile over `file`.
pub fn preflight(
    file: &PdfFile,
    profile: PreflightProfile,
) -> Result<PreflightReport, WriteError> {
    let document = file
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let version = file
        .version
        .map(|version| format!("{}.{}", version.major, version.minor))
        .unwrap_or_default();
    let linearized = torcular_syntax::linearization(&file.bytes).is_some();
    Ok(preflight_document(
        &document,
        &version,
        file.bytes.len(),
        linearized,
        profile,
    ))
}

/// Runs preflight over an already parsed graph.  Hosts that dropped the source
/// bytes (for example a read-only wasm handle) pass the header version and
/// known file size so the report remains complete.
pub fn preflight_document(
    document: &Document,
    version: &str,
    file_size: usize,
    linearized: bool,
    profile: PreflightProfile,
) -> PreflightReport {
    let encrypted = document.was_encrypted()
        || document.is_encrypted()
        || document.get_encrypted().is_ok();
    let mut builder = ReportBuilder {
        profile,
        file_size,
        version: version.to_string(),
        linearized,
        encrypted,
        document,
        findings: Vec::new(),
        page_count: 0,
        tagged: false,
        has_xfa: false,
    };
    builder.run();
    builder.finish()
}

struct ReportBuilder<'a> {
    profile: PreflightProfile,
    file_size: usize,
    version: String,
    linearized: bool,
    encrypted: bool,
    document: &'a Document,
    findings: Vec<PreflightFinding>,
    page_count: usize,
    tagged: bool,
    has_xfa: bool,
}

impl ReportBuilder<'_> {
    fn add(
        &mut self,
        code: &str,
        severity: Severity,
        message: impl Into<String>,
        page: Option<u32>,
        object: Option<ObjectId>,
    ) {
        self.findings.push(PreflightFinding {
            code: code.to_string(),
            severity,
            message: message.into(),
            page,
            object,
        });
    }

    fn add_profile(
        &mut self,
        code_pdfa: &str,
        code_audit: &str,
        message: impl Into<String>,
        page: Option<u32>,
        object: Option<ObjectId>,
    ) {
        if self.profile.is_pdfa() {
            self.add(code_pdfa, Severity::Error, message, page, object);
        } else {
            self.add(code_audit, Severity::Warning, message, page, object);
        }
    }

    fn run(&mut self) {
        let pdfa = self.profile.is_pdfa();
        if self.version.is_empty() {
            self.add(
                if pdfa { "pdfa.header" } else { "audit.header" },
                Severity::Error,
                "missing %PDF- header version",
                None,
                None,
            );
        } else if let Some(max) = self.profile.max_version() {
            if let Some(actual) = parse_version(&self.version) {
                if actual > max {
                    self.add(
                        "pdfa.version",
                        Severity::Error,
                        format!(
                            "PDF version {} exceeds {} limit {}.{}",
                            self.version,
                            self.profile.as_str(),
                            max.0,
                            max.1
                        ),
                        None,
                        None,
                    );
                }
            }
        }
        if self.encrypted {
            self.add_profile(
                "pdfa.encrypted",
                "audit.encrypted",
                "encrypted PDFs are not allowed for PDF/A; decrypt before saving",
                None,
                None,
            );
        }

        let catalog = match self.document.catalog() {
            Ok(catalog) => catalog,
            Err(error) => {
                self.add(
                    "audit.catalog",
                    Severity::Error,
                    format!("missing or invalid document catalog: {error}"),
                    None,
                    self.document.trailer.get(b"Root").ok().and_then(object_id),
                );
                return;
            }
        };

        self.tagged = catalog_has_structure(catalog);
        self.has_xfa = catalog_has_xfa(self.document, catalog);
        let (pages, page_tree_error) = self.collect_pages(catalog);
        self.page_count = pages.len();
        if let Some(message) = page_tree_error {
            let pages_id = catalog.get(b"Pages").ok().and_then(object_id);
            self.add(
                "audit.page-tree",
                Severity::Error,
                message,
                None,
                pages_id,
            );
        }
        self.check_page_count(catalog, pages.len());

        if pdfa {
            self.check_pdfa(catalog, self.has_xfa);
        }
        self.scan_objects(catalog);
        self.check_pages(&pages);

        self.findings.sort_by(|left, right| {
            (
                left.page.unwrap_or(0),
                left.object,
                left.code.as_str(),
                left.message.as_str(),
            )
                .cmp(&(
                    right.page.unwrap_or(0),
                    right.object,
                    right.code.as_str(),
                    right.message.as_str(),
                ))
        });
        self.findings.dedup();
    }

    fn collect_pages(&mut self, catalog: &Dictionary) -> (Vec<ObjectId>, Option<String>) {
        let mut pages = Vec::new();
        let mut seen = BTreeSet::new();
        let Some(root) = catalog.get(b"Pages").ok() else {
            return (pages, Some("catalog has no /Pages entry".to_string()));
        };
        let Some(root_id) = object_id(root) else {
            return (pages, Some("catalog /Pages is not an indirect reference".to_string()));
        };
        let mut error = None;
        walk_pages(
            self.document,
            root_id,
            &mut pages,
            &mut seen,
            0,
            &mut error,
        );
        (pages, error)
    }

    fn check_page_count(&mut self, catalog: &Dictionary, actual: usize) {
        let Some(root) = catalog.get(b"Pages").ok() else {
            return;
        };
        let Some(root_id) = object_id(root) else {
            return;
        };
        let Ok(dictionary) = self.document.get_dictionary(root_id) else {
            return;
        };
        match dictionary.get(b"Count").and_then(Object::as_i64) {
            Ok(count) if count as usize != actual => {
                self.add(
                    "audit.page-count",
                    Severity::Error,
                    format!(
                        "/Pages /Count is {count} but the page tree resolves to {actual} page(s)"
                    ),
                    None,
                    Some(root_id),
                );
            }
            Ok(_) => {}
            Err(_) => {
                self.add(
                    "audit.page-count",
                    Severity::Warning,
                    "/Pages has no valid /Count entry",
                    None,
                    Some(root_id),
                );
            }
        }
    }

    fn check_pdfa(&mut self, catalog: &Dictionary, has_xfa: bool) {
        if !has_xmp_identifier(self.document, catalog) {
            self.add(
                "pdfa.xmp-missing",
                Severity::Error,
                "catalog has no XMP metadata stream declaring pdfaid:part/conformance",
                None,
                catalog.get(b"Metadata").ok().and_then(object_id),
            );
        }
        if !has_output_intent(self.document, catalog) {
            self.add(
                "pdfa.output-intent-missing",
                Severity::Warning,
                "catalog has no /OutputIntents entry; color-managed PDF/A output may be required",
                None,
                None,
            );
        }
        if !has_info_dictionary(self.document) {
            self.add(
                "pdfa.info-missing",
                Severity::Warning,
                "trailer has no /Info document information dictionary",
                None,
                None,
            );
        }
        if has_embedded_files(self.document, catalog) && !matches!(self.profile, PreflightProfile::PdfA3) {
            self.add(
                "pdfa.embedded-files",
                Severity::Error,
                "embedded files are not allowed by this PDF/A profile",
                None,
                None,
            );
        }
        if has_xfa {
            self.add(
                "pdfa.xfa-present",
                Severity::Warning,
                "document carries an XFA form packet; PDF/A readers render only the AcroForm view",
                None,
                acroform_id(self.document, catalog),
            );
        }
        if has_need_appearances(self.document, catalog) {
            self.add(
                "pdfa.need-appearances",
                Severity::Error,
                "/AcroForm /NeedAppearances is true; regenerate appearances before PDF/A output",
                None,
                acroform_id(self.document, catalog),
            );
        }
    }

    fn scan_objects(&mut self, catalog: &Dictionary) {
        let pdfa = self.profile.is_pdfa();
        if catalog_names_javascript(self.document, catalog) {
            self.add(
                if pdfa { "pdfa.javascript" } else { "audit.javascript" },
                if pdfa { Severity::Error } else { Severity::Warning },
                "document names tree contains JavaScript actions",
                None,
                catalog.get(b"Names").ok().and_then(object_id),
            );
        }
        for (id, object) in &self.document.objects {
            if object_has_javascript(object, 0) {
                self.add(
                    if pdfa { "pdfa.javascript" } else { "audit.javascript" },
                    if pdfa { Severity::Error } else { Severity::Warning },
                    "JavaScript action found in object graph",
                    None,
                    Some(*id),
                );
            }
            if object_has_launch_action(object, 0) {
                self.add(
                    if pdfa { "pdfa.launch-action" } else { "audit.launch-action" },
                    if pdfa { Severity::Error } else { Severity::Warning },
                    "Launch action found in object graph",
                    None,
                    Some(*id),
                );
            }
            if let Object::Stream(stream) = object {
                if has_lzw_filter(&stream.dict) {
                    self.add(
                        if pdfa { "pdfa.lzw-filter" } else { "audit.lzw-filter" },
                        if pdfa { Severity::Error } else { Severity::Warning },
                        "LZWDecode stream filter is not allowed for PDF/A production",
                        None,
                        Some(*id),
                    );
                }
            }
        }
    }

    fn check_pages(&mut self, pages: &[ObjectId]) {
        for (index, page_id) in pages.iter().enumerate() {
            let page = (index + 1) as u32;
            self.check_page_fonts(page, *page_id);
            match inherited_value(self.document, *page_id, b"MediaBox") {
                None => self.add(
                    "audit.media-box",
                    Severity::Error,
                    "page has no /MediaBox",
                    Some(page),
                    Some(*page_id),
                ),
                Some(media_box) if !valid_box(&media_box) => self.add(
                    "audit.media-box",
                    Severity::Error,
                    "page /MediaBox is not a valid non-empty rectangle",
                    Some(page),
                    Some(*page_id),
                ),
                Some(_) => {}
            }
            if let Some(crop_box) = inherited_value(self.document, *page_id, b"CropBox") {
                if !valid_box(&crop_box) {
                    self.add(
                        "audit.crop-box",
                        Severity::Warning,
                        "page /CropBox is not a valid non-empty rectangle",
                        Some(page),
                        Some(*page_id),
                    );
                }
            }
            if let Some(rotate) = inherited_value(self.document, *page_id, b"Rotate") {
                match resolve_number(self.document, &rotate) {
                    Some(value) if (value as i64).rem_euclid(90) == 0 => {}
                    _ => self.add(
                        "audit.page-rotation",
                        Severity::Warning,
                        "page /Rotate is not a multiple of 90 degrees",
                        Some(page),
                        Some(*page_id),
                    ),
                }
            }
        }
    }

    fn check_page_fonts(&mut self, page: u32, page_id: ObjectId) {
        let fonts = match self.document.get_page_fonts(page_id) {
            Ok(fonts) => fonts,
            Err(error) => {
                self.add(
                    "audit.page-resources",
                    Severity::Error,
                    format!("cannot resolve page resources: {error}"),
                    Some(page),
                    Some(page_id),
                );
                return;
            }
        };
        for (resource, font) in fonts {
            let embedded = font_embedding(self.document, font);
            let base = dictionary_text(font, b"BaseFont")
                .or_else(|| dictionary_text(font, b"FontName"))
                .unwrap_or_else(|| String::from_utf8_lossy(&resource).into_owned());
            let object = embedded.descriptor_object.or_else(|| {
                font.get(b"FontDescriptor")
                    .ok()
                    .and_then(object_id)
            });
            if !embedded.embedded {
                self.add_profile(
                    "pdfa.font-not-embedded",
                    "audit.font-not-embedded",
                    format!("font {base:?} ({}) has no embedded font program", embedded.kind),
                    Some(page),
                    object,
                );
            }
            if self.profile.is_pdfa() && !embedded.has_to_unicode && embedded.cid {
                self.add(
                    "pdfa.font-to-unicode",
                    Severity::Warning,
                    format!("CID font {base:?} has no /ToUnicode map"),
                    Some(page),
                    object,
                );
            }
        }
    }

    fn finish(self) -> PreflightReport {
        let errors = self
            .findings
            .iter()
            .filter(|finding| finding.severity == Severity::Error)
            .count();
        let warnings = self
            .findings
            .iter()
            .filter(|finding| finding.severity == Severity::Warning)
            .count();
        let status = if errors > 0 {
            "fail"
        } else if warnings > 0 {
            "warn"
        } else {
            "pass"
        };
        PreflightReport {
            profile: self.profile,
            status: status.to_string(),
            version: self.version,
            page_count: self.page_count,
            object_count: self.document.objects.len(),
            file_size: self.file_size,
            encrypted: self.encrypted,
            linearized: self.linearized,
            tagged: self.tagged,
            has_xfa: self.has_xfa,
            errors,
            warnings,
            findings: self.findings,
        }
    }
}

fn parse_version(version: &str) -> Option<(u32, u32)> {
    let (major, minor) = version.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn object_id(object: &Object) -> Option<ObjectId> {
    match object {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

fn resolve_object<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..16 {
        match current {
            Object::Reference(id) => current = document.objects.get(id)?,
            _ => return Some(current),
        }
    }
    None
}

fn resolve_array<'a>(document: &'a Document, object: &'a Object) -> Option<&'a [Object]> {
    match resolve_object(document, object)? {
        Object::Array(array) => Some(array),
        _ => None,
    }
}

fn dictionary_of<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Dictionary> {
    match resolve_object(document, object)? {
        Object::Dictionary(dictionary) => Some(dictionary),
        _ => None,
    }
}

fn stream_of<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Stream> {
    match resolve_object(document, object)? {
        Object::Stream(stream) => Some(stream),
        _ => None,
    }
}

fn object_name<'a>(document: &'a Document, object: &'a Object) -> Option<&'a [u8]> {
    match resolve_object(document, object)? {
        Object::Name(name) => Some(name.as_slice()),
        _ => None,
    }
}

fn dictionary_text(dictionary: &Dictionary, key: &[u8]) -> Option<String> {
    let Object::String(value, _) = dictionary.get(key).ok()? else {
        return None;
    };
    Some(String::from_utf8_lossy(value.as_slice()).into_owned())
}

fn resolve_number(document: &Document, object: &Object) -> Option<f64> {
    match resolve_object(document, object)? {
        Object::Integer(value) => Some(*value as f64),
        Object::Real(value) => Some(f64::from(*value)),
        _ => None,
    }
}

fn valid_box(object: &Object) -> bool {
    let Object::Array(values) = object else {
        return false;
    };
    if values.len() != 4 {
        return false;
    }
    let mut coordinates = [0.0_f64; 4];
    for (slot, value) in coordinates.iter_mut().zip(values) {
        match value {
            Object::Integer(number) => *slot = *number as f64,
            Object::Real(number) => *slot = f64::from(*number),
            _ => return false,
        }
    }
    if !coordinates.iter().all(|value| value.is_finite()) {
        return false;
    }
    coordinates[2] > coordinates[0] && coordinates[3] > coordinates[1]
}

fn inherited_value(document: &Document, page_id: ObjectId, key: &[u8]) -> Option<Object> {
    let mut current = Some(page_id);
    let mut seen = BTreeSet::new();
    for _ in 0..64 {
        let id = current?;
        if !seen.insert(id) {
            return None;
        }
        let dictionary = document.get_dictionary(id).ok()?;
        if let Ok(value) = dictionary.get(key) {
            return resolve_object(document, value).cloned();
        }
        current = match dictionary.get(b"Parent").ok() {
            Some(Object::Reference(parent)) => Some(*parent),
            _ => None,
        };
    }
    None
}

fn walk_pages(
    document: &Document,
    node: ObjectId,
    pages: &mut Vec<ObjectId>,
    seen: &mut BTreeSet<ObjectId>,
    depth: usize,
    error: &mut Option<String>,
) {
    if error.is_some() {
        return;
    }
    if depth > 64 {
        *error = Some("page tree exceeds maximum depth".to_string());
        return;
    }
    if !seen.insert(node) {
        *error = Some(format!(
            "page tree references node {}.{} twice",
            node.0, node.1
        ));
        return;
    }
    let Ok(dictionary) = document.get_dictionary(node) else {
        *error = Some(format!("page tree node {}.{} is not a dictionary", node.0, node.1));
        return;
    };
    let Ok(kids) = dictionary.get(b"Kids") else {
        pages.push(node);
        return;
    };
    let Some(array) = resolve_array(document, kids) else {
        *error = Some(format!("page tree node {}.{} has an invalid /Kids", node.0, node.1));
        return;
    };
    for child in array {
        let Some(child_id) = object_id(child) else {
            *error = Some("page tree /Kids contains a non-reference entry".to_string());
            return;
        };
        walk_pages(document, child_id, pages, seen, depth + 1, error);
    }
}

fn catalog_has_structure(catalog: &Dictionary) -> bool {
    if catalog.has(b"StructTreeRoot") {
        return true;
    }
    let Some(mark_info) = catalog.get(b"MarkInfo").ok() else {
        return false;
    };
    let Object::Dictionary(mark_info) = mark_info else {
        return false;
    };
    matches!(mark_info.get(b"Marked").ok(), Some(Object::Boolean(true)))
}

fn catalog_has_xfa(document: &Document, catalog: &Dictionary) -> bool {
    acroform_dictionary(document, catalog)
        .and_then(|acroform| acroform.get(b"XFA").ok())
        .is_some()
}

fn acroform_dictionary<'a>(
    document: &'a Document,
    catalog: &'a Dictionary,
) -> Option<&'a Dictionary> {
    let acroform = catalog.get(b"AcroForm").ok()?;
    dictionary_of(document, acroform)
}

fn acroform_id(document: &Document, catalog: &Dictionary) -> Option<ObjectId> {
    catalog
        .get(b"AcroForm")
        .ok()
        .and_then(object_id)
        .filter(|id| document.objects.contains_key(id))
}

fn has_need_appearances(document: &Document, catalog: &Dictionary) -> bool {
    acroform_dictionary(document, catalog)
        .and_then(|acroform| acroform.get(b"NeedAppearances").ok())
        .and_then(|value| match resolve_object(document, value) {
            Some(Object::Boolean(flag)) => Some(*flag),
            _ => None,
        })
        .unwrap_or(false)
}

fn has_xmp_identifier(document: &Document, catalog: &Dictionary) -> bool {
    let Some(stream) = catalog
        .get(b"Metadata")
        .ok()
        .and_then(|object| stream_of(document, object))
    else {
        return false;
    };
    let Ok(bytes) = stream.decompressed_content_with_limit(4 * 1024 * 1024) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    text.contains("pdfaid:part") && text.contains("pdfaid:conformance")
}

fn has_output_intent(document: &Document, catalog: &Dictionary) -> bool {
    let Some(object) = catalog.get(b"OutputIntents").ok() else {
        return false;
    };
    match resolve_object(document, object) {
        Some(Object::Array(entries)) => !entries.is_empty(),
        Some(Object::Dictionary(_)) => true,
        _ => false,
    }
}

fn has_info_dictionary(document: &Document) -> bool {
    let Ok(info) = document.trailer.get(b"Info") else {
        return false;
    };
    matches!(resolve_object(document, info), Some(Object::Dictionary(_)))
}

fn has_embedded_files(document: &Document, catalog: &Dictionary) -> bool {
    if catalog.has(b"AF") {
        return true;
    }
    let Some(names) = catalog
        .get(b"Names")
        .ok()
        .and_then(|value| dictionary_of(document, value))
    else {
        return false;
    };
    if !names.has(b"EmbeddedFiles") {
        return false;
    }
    true
}

fn catalog_names_javascript(document: &Document, catalog: &Dictionary) -> bool {
    let Some(names) = catalog.get(b"Names").ok() else {
        return false;
    };
    dictionary_of(document, names).is_some_and(|dictionary| dictionary.has(b"JavaScript"))
}

struct FontEmbedding {
    embedded: bool,
    cid: bool,
    has_to_unicode: bool,
    kind: String,
    descriptor_object: Option<ObjectId>,
}

fn font_embedding(document: &Document, font: &Dictionary) -> FontEmbedding {
    let subtype = font
        .get(b"Subtype")
        .ok()
        .and_then(|value| object_name(document, value))
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    let has_to_unicode = font.has(b"ToUnicode");
    let cid = subtype == "Type0";
    let descriptor = |dictionary: &Dictionary| -> (bool, Option<ObjectId>) {
        let Some(object) = dictionary.get(b"FontDescriptor").ok() else {
            return (false, None);
        };
        let id = object_id(object);
        let Some(descriptor) = dictionary_of(document, object) else {
            return (false, id);
        };
        let embedded = [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
            .iter()
            .any(|key| descriptor.has(*key));
        (embedded, id)
    };

    if subtype == "Type3" {
        return FontEmbedding {
            embedded: font.has(b"CharProcs"),
            cid,
            has_to_unicode,
            kind: subtype,
            descriptor_object: None,
        };
    }
    if subtype == "Type0" {
        let descendant = font
            .get(b"DescendantFonts")
            .ok()
            .and_then(|value| resolve_array(document, value))
            .and_then(|array| array.first())
            .and_then(|value| dictionary_of(document, value));
        let Some(descendant) = descendant else {
            return FontEmbedding {
                embedded: false,
                cid,
                has_to_unicode,
                kind: subtype,
                descriptor_object: None,
            };
        };
        let (embedded, descriptor_object) = descriptor(descendant);
        return FontEmbedding {
            embedded,
            cid,
            has_to_unicode,
            kind: subtype,
            descriptor_object,
        };
    }
    let (embedded, descriptor_object) = descriptor(font);
    FontEmbedding {
        embedded,
        cid,
        has_to_unicode,
        kind: subtype,
        descriptor_object,
    }
}

fn object_has_javascript(object: &Object, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    match object {
        Object::Dictionary(dictionary) => dictionary_has_action(dictionary, depth, b"JavaScript"),
        Object::Stream(stream) => dictionary_has_action(&stream.dict, depth, b"JavaScript"),
        Object::Array(array) => array
            .iter()
            .any(|item| object_has_javascript(item, depth + 1)),
        _ => false,
    }
}

fn object_has_launch_action(object: &Object, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    match object {
        Object::Dictionary(dictionary) => dictionary_has_action(dictionary, depth, b"Launch"),
        Object::Stream(stream) => dictionary_has_action(&stream.dict, depth, b"Launch"),
        Object::Array(array) => array
            .iter()
            .any(|item| object_has_launch_action(item, depth + 1)),
        _ => false,
    }
}

fn dictionary_has_action(dictionary: &Dictionary, depth: usize, action: &[u8]) -> bool {
    if let Ok(Object::Name(name)) = dictionary.get(b"S") {
        if name.as_slice() == action {
            return true;
        }
    }
    if dictionary.has(b"JS") && action == b"JavaScript" {
        return true;
    }
    for (_, value) in dictionary.iter() {
        let hit = match value {
            Object::Dictionary(child) => dictionary_has_action(child, depth + 1, action),
            Object::Array(array) => array.iter().any(|item| match item {
                Object::Dictionary(child) => dictionary_has_action(child, depth + 1, action),
                _ => false,
            }),
            _ => false,
        };
        if hit {
            return true;
        }
    }
    false
}

fn has_lzw_filter(dictionary: &Dictionary) -> bool {
    let Ok(filter) = dictionary.get(b"Filter") else {
        return false;
    };
    match filter {
        Object::Name(name) => name.as_slice() == b"LZWDecode",
        Object::Array(filters) => filters.iter().any(|filter| match filter {
            Object::Name(name) => name.as_slice() == b"LZWDecode",
            _ => false,
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn minimal_document() -> Document {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(dictionary! {}, b"q Q".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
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
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        document
    }

    fn bytes_of(document: &mut Document) -> Vec<u8> {
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        bytes
    }

    fn audit(bytes: Vec<u8>) -> PreflightReport {
        preflight(&PdfFile::from_bytes(bytes), PreflightProfile::Audit).expect("preflight")
    }

    fn pdfa(bytes: Vec<u8>, profile: PreflightProfile) -> PreflightReport {
        preflight(&PdfFile::from_bytes(bytes), profile).expect("preflight")
    }

    fn codes(report: &PreflightReport) -> Vec<&str> {
        report.findings.iter().map(|finding| finding.code.as_str()).collect()
    }

    fn add_pdfa_metadata(document: &mut Document) {
        let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/" pdfaid:part="2" pdfaid:conformance="B"/></rdf:RDF></x:xmpmeta>"#;
        let metadata_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "Metadata",
                "Subtype" => "XML",
            },
            xmp.to_vec(),
        ));
        let catalog = document.catalog_mut().unwrap();
        catalog.set("Metadata", Object::Reference(metadata_id));
        catalog.set(
            "OutputIntents",
            Object::Array(vec![Object::Dictionary(dictionary! {
                "S" => "GTS_PDFA1",
                "OutputConditionIdentifier" => Object::string_literal("sRGB"),
            })]),
        );
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal("Fixture"),
            "Producer" => Object::string_literal("Torcular tests"),
        });
        document.trailer.set("Info", Object::Reference(info_id));
    }

    #[test]
    fn audit_profile_passes_a_minimal_pdf() {
        let report = audit(bytes_of(&mut minimal_document()));
        assert_eq!(report.profile, PreflightProfile::Audit);
        assert_eq!(report.status, "pass");
        assert!(report.clean());
        assert_eq!(report.page_count, 1);
        assert_eq!(report.version, "1.5");
        assert!(!report.encrypted);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn pdfa_profile_requires_xmp_output_intent_and_info() {
        let report = pdfa(bytes_of(&mut minimal_document()), PreflightProfile::PdfA2);
        assert_eq!(report.status, "fail");
        assert!(codes(&report).contains(&"pdfa.xmp-missing"));
        assert!(codes(&report).contains(&"pdfa.output-intent-missing"));
        assert!(codes(&report).contains(&"pdfa.info-missing"));
        let xmp = report
            .findings
            .iter()
            .find(|finding| finding.code == "pdfa.xmp-missing")
            .unwrap();
        assert_eq!(xmp.severity, Severity::Error);
    }

    #[test]
    fn pdfa_profile_accepts_a_lite_compliant_fixture() {
        let mut document = minimal_document();
        add_pdfa_metadata(&mut document);
        let report = pdfa(bytes_of(&mut document), PreflightProfile::PdfA2);
        assert_eq!(report.status, "pass", "{:?}", report.findings);
        assert!(report.clean());
    }

    #[test]
    fn unembedded_fonts_are_errors_for_pdfa_and_warnings_for_audit() {
        let mut document = minimal_document();
        add_pdfa_metadata(&mut document);
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let _ = font_id;
        let page_id = *document.get_pages().get(&1).unwrap();
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set(
                "Resources",
                Object::Dictionary(dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                }),
            );
        let pdfa_report = pdfa(bytes_of(&mut document), PreflightProfile::PdfA2);
        let finding = pdfa_report
            .findings
            .iter()
            .find(|finding| finding.code == "pdfa.font-not-embedded")
            .expect("font finding");
        assert_eq!(finding.severity, Severity::Error);
        assert_eq!(finding.page, Some(1));
        assert_eq!(finding.object, None);

        let audit_report = audit(bytes_of(&mut document));
        let finding = audit_report
            .findings
            .iter()
            .find(|finding| finding.code == "audit.font-not-embedded")
            .expect("audit font warning");
        assert_eq!(finding.severity, Severity::Warning);
    }

    #[test]
    fn embedded_font_programs_pass_the_font_check() {
        let mut document = minimal_document();
        let font_file = document.add_object(Stream::new(
            dictionary! { "Length1" => 4 },
            b"font".to_vec(),
        ));
        let descriptor = document.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "Embedded",
            "Flags" => 4,
            "FontFile" => Object::Reference(font_file),
        });
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Embedded",
            "FontDescriptor" => Object::Reference(descriptor),
        });
        let page_id = *document.get_pages().get(&1).unwrap();
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set(
                "Resources",
                Object::Dictionary(dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                }),
            );
        let report = audit(bytes_of(&mut document));
        assert!(!codes(&report).contains(&"audit.font-not-embedded"), "{:?}", report.findings);
    }

    #[test]
    fn actions_filters_xfa_and_embedded_files_are_reported() {
        let mut document = minimal_document();
        let catalog = document.catalog_mut().unwrap();
        catalog.set(
            "OpenAction",
            Object::Dictionary(dictionary! {
                "S" => "JavaScript",
                "JS" => Object::string_literal("app.alert(1)"),
            }),
        );
        let names_id = document.add_object(dictionary! {
            "JavaScript" => Object::Dictionary(dictionary! {
                "Names" => vec![Object::string_literal("init").into(), Object::Dictionary(dictionary! { "S" => "JavaScript" }).into()],
            }),
        });
        let names = dictionary! {
            "JavaScript" => Object::Reference(names_id),
            "EmbeddedFiles" => Object::Dictionary(Dictionary::new()),
        };
        document
            .catalog_mut()
            .unwrap()
            .set("Names", Object::Dictionary(names));
        let acroform = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "NeedAppearances" => true,
            "XFA" => Object::string_literal("xfa"),
        });
        document
            .catalog_mut()
            .unwrap()
            .set("AcroForm", Object::Reference(acroform));
        let lzw_id = document.add_object(Stream::new(
            dictionary! { "Filter" => "LZWDecode" },
            b"data".to_vec(),
        ));
        let page_id = *document.get_pages().get(&1).unwrap();
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", Object::Array(vec![Object::Reference(lzw_id)]));

        let report = pdfa(bytes_of(&mut document), PreflightProfile::PdfA1);
        let found = codes(&report);
        for code in [
            "pdfa.javascript",
            "pdfa.lzw-filter",
            "pdfa.embedded-files",
            "pdfa.xfa-present",
            "pdfa.need-appearances",
        ] {
            assert!(found.contains(&code), "missing {code}: {found:?}");
        }
        assert_eq!(report.errors, report.findings.iter().filter(|f| f.severity == Severity::Error).count());
        assert_eq!(report.warnings, report.findings.iter().filter(|f| f.severity == Severity::Warning).count());

        let audit_report = audit(bytes_of(&mut document));
        let audit_codes = codes(&audit_report);
        assert!(audit_codes.contains(&"audit.javascript"));
        assert!(audit_codes.contains(&"audit.lzw-filter"));
        assert!(!audit_codes.contains(&"pdfa.embedded-files"));

        let pdfa3 = pdfa(bytes_of(&mut document), PreflightProfile::PdfA3);
        assert!(!codes(&pdfa3).contains(&"pdfa.embedded-files"));
    }

    #[test]
    fn structural_page_errors_are_reported() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "Rotate" => 45,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 3,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let report = audit(bytes_of(&mut document));
        let found = codes(&report);
        assert!(found.contains(&"audit.media-box"), "{found:?}");
        assert!(found.contains(&"audit.page-count"), "{found:?}");
        assert!(found.contains(&"audit.page-rotation"), "{found:?}");
    }

    #[test]
    fn profile_parsing_accepts_cli_aliases() {
        assert_eq!(PreflightProfile::parse("audit"), Some(PreflightProfile::Audit));
        assert_eq!(PreflightProfile::parse("pdfa-1"), Some(PreflightProfile::PdfA1));
        assert_eq!(PreflightProfile::parse("pdfa2"), Some(PreflightProfile::PdfA2));
        assert_eq!(PreflightProfile::parse("PDF/A-3"), Some(PreflightProfile::PdfA3));
        assert_eq!(PreflightProfile::parse("nope"), None);
        assert_eq!(PreflightProfile::PdfA2.as_str(), "pdfa-2");
    }
}
