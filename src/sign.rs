//! Signature creation (ARCH-TODO A12 / T10, PAdES baseline B).
//!
//! The reader-side verifier lives in `torcular_content::signature`; this module
//! produces exactly the shape it accepts: a detached CMS SignedData over a
//! `/ByteRange` that skips the `/Contents` hex string of a `/Sig` field, written
//! as an incremental update through [`EditTransaction`] so the original file
//! bytes stay a prefix of the output.
//!
//! The placeholder is written in the first pass, its offset is located in the
//! serialised update, `/ByteRange` is patched in place, the CMS blob is built
//! over the covered bytes and the hex string is patched in place.  Nothing
//! outside `/Contents` changes after the digest is taken.

use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
use cms::content_info::{CmsVersion, ContentInfo};
use cms::signed_data::{
    CertificateSet, DigestAlgorithmIdentifiers, EncapsulatedContentInfo, SignedData, SignerIdentifier,
    SignerInfo, SignerInfos,
};
use der::asn1::{GeneralizedTime, ObjectIdentifier, OctetString, SetOfVec};
use der::{Any, Decode, Encode, Sequence};
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer};
use sha2::{Digest, Sha256, Sha384};
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId, Stream};
use torcular_syntax::{Document, PdfFile};
use x509_cert::attr::Attribute;
use x509_cert::der::DecodePem;
use x509_cert::spki::AlgorithmIdentifierOwned;
use x509_cert::Certificate;

use crate::edit::{Edit, EditTransaction, SaveMode};

const ID_SHA_256: ObjectIdentifier = const_oid::db::rfc5912::ID_SHA_256;
const ID_SHA_384: ObjectIdentifier = const_oid::db::rfc5912::ID_SHA_384;
const ID_ECDSA_SHA256: ObjectIdentifier = const_oid::db::rfc5912::ECDSA_WITH_SHA_256;
const ID_ECDSA_SHA384: ObjectIdentifier = const_oid::db::rfc5912::ECDSA_WITH_SHA_384;
const ID_RSA_ENCRYPTION: ObjectIdentifier = const_oid::db::rfc5912::RSA_ENCRYPTION;
const ID_DATA: ObjectIdentifier = const_oid::db::rfc5911::ID_DATA;
const ID_SIGNED_DATA: ObjectIdentifier = const_oid::db::rfc5911::ID_SIGNED_DATA;
const ID_CONTENT_TYPE: ObjectIdentifier = const_oid::db::rfc5911::ID_CONTENT_TYPE;
const ID_MESSAGE_DIGEST: ObjectIdentifier = const_oid::db::rfc5911::ID_MESSAGE_DIGEST;
const ID_SIGNING_TIME: ObjectIdentifier = const_oid::db::rfc5911::ID_SIGNING_TIME;
const ID_CT_TST_INFO: ObjectIdentifier = const_oid::db::rfc3161::ID_CT_TST_INFO;
const ID_AA_TIME_STAMP_TOKEN: ObjectIdentifier = const_oid::db::rfc3161::ID_AA_TIME_STAMP_TOKEN;
const TSA_POLICY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.3.4.1");

/// The literal string embedded in the first-pass `/Contents` placeholder.  It
/// is not hex (so it cannot collide with a real CMS blob) and is unique in the
/// update.
const MARKER: &[u8] = b"TORCULAR_SIGNATURE_PLACEHOLDER";
/// First-pass `/Contents` capacity in bytes.  The CMS blob is almost always
/// smaller, so a second pass shrinks the string to the exact size.
const INITIAL_CAPACITY: usize = 8192;
const MIN_CAPACITY: usize = 512;
/// `/ByteRange` placeholder value; ten digits leaves room for any file below
/// 10 GiB and keeps every patched number the same width.
const BYTE_RANGE_PLACEHOLDER: i64 = 9_999_999_999;

/// A signing key in PKCS#8 PEM form.  The variant selects the digest and
/// signature algorithm used in the CMS `SignerInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigningKey {
    RsaPkcs8Pem(String),
    EcdsaP256Pkcs8Pem(String),
    EcdsaP384Pkcs8Pem(String),
}

impl SigningKey {
    /// Detect the key type from its PKCS#8 encoding.  RSA is tried first, then
    /// P-384 and P-256; each parser rejects the other key types by algorithm
    /// identifier.
    pub fn from_pkcs8_pem(pem: &str) -> Result<Self, SignError> {
        if rsa::RsaPrivateKey::from_pkcs8_pem(pem).is_ok() {
            return Ok(Self::RsaPkcs8Pem(pem.to_string()));
        }
        if p384::ecdsa::SigningKey::from_pkcs8_pem(pem).is_ok() {
            return Ok(Self::EcdsaP384Pkcs8Pem(pem.to_string()));
        }
        if p256::ecdsa::SigningKey::from_pkcs8_pem(pem).is_ok() {
            return Ok(Self::EcdsaP256Pkcs8Pem(pem.to_string()));
        }
        Err(SignError::InvalidKey)
    }
}

/// Signing options.  `field` re-uses an existing unsigned `/Sig` field; without
/// it a new field is created (visible when `rect` is set, invisible otherwise).
/// `cert_pem` carries the signer certificate, which a detached CMS needs; the
/// public key in it must match the private key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SignOptions {
    pub reason: Option<String>,
    pub location: Option<String>,
    pub contact: Option<String>,
    /// Name of an existing signature field to fill.
    pub field: Option<String>,
    /// Rectangle for a newly created field.  `None` creates a hidden field.
    pub rect: Option<[f64; 4]>,
    /// Name of the new field and the `/Name` in the signature dictionary.
    pub name: Option<String>,
    /// PEM encoded signer certificate.
    pub cert_pem: Option<String>,
    /// Additional certificate-chain entries (PEM, one or more per string).
    pub chain_pem: Vec<String>,
}

/// A typed signing failure.  No variant carries a formatted `String`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignError {
    NotPdf,
    Parse,
    EncryptedInput,
    MissingCertificate,
    InvalidCertificate,
    InvalidKey,
    NoPages,
    FieldNotFound,
    FieldNotIndirect,
    AlreadySigned,
    PlaceholderMissing,
    ContentsTooLarge,
    Cms,
    NoSignature,
    Signature,
    Edit(crate::edit::EditError),
}

impl std::fmt::Display for SignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPdf => write!(f, "input is not a PDF"),
            Self::Parse => write!(f, "could not parse the document"),
            Self::EncryptedInput => write!(f, "encrypted input cannot be signed"),
            Self::MissingCertificate => write!(f, "a signer certificate is required"),
            Self::InvalidCertificate => write!(f, "could not parse the signer certificate"),
            Self::InvalidKey => write!(f, "could not parse the PKCS#8 private key"),
            Self::NoPages => write!(f, "document has no pages"),
            Self::FieldNotFound => write!(f, "signature field not found"),
            Self::FieldNotIndirect => write!(f, "signature field is not an indirect object"),
            Self::AlreadySigned => write!(f, "signature field is already signed"),
            Self::PlaceholderMissing => write!(f, "signature placeholder is missing"),
            Self::ContentsTooLarge => write!(f, "signature does not fit the /Contents placeholder"),
            Self::Cms => write!(f, "could not encode the CMS SignedData"),
            Self::NoSignature => write!(f, "document has no signed signature to attach validation data to"),
            Self::Signature => write!(f, "could not produce the signature value"),
            Self::Edit(error) => write!(f, "edit failed: {error}"),
        }
    }
}

impl std::error::Error for SignError {}

impl From<crate::edit::EditError> for SignError {
    fn from(error: crate::edit::EditError) -> Self {
        Self::Edit(error)
    }
}

enum KeyMaterial {
    Rsa(rsa::RsaPrivateKey),
    P256(Box<p256::ecdsa::SigningKey>),
    P384(Box<p384::ecdsa::SigningKey>),
}

impl KeyMaterial {
    fn parse(key: &SigningKey) -> Result<Self, SignError> {
        match key {
            SigningKey::RsaPkcs8Pem(pem) => rsa::RsaPrivateKey::from_pkcs8_pem(pem)
                .map(Self::Rsa)
                .map_err(|_| SignError::InvalidKey),
            SigningKey::EcdsaP256Pkcs8Pem(pem) => p256::ecdsa::SigningKey::from_pkcs8_pem(pem)
                .map(|key| Self::P256(Box::new(key)))
                .map_err(|_| SignError::InvalidKey),
            SigningKey::EcdsaP384Pkcs8Pem(pem) => p384::ecdsa::SigningKey::from_pkcs8_pem(pem)
                .map(|key| Self::P384(Box::new(key)))
                .map_err(|_| SignError::InvalidKey),
        }
    }

    fn digest(&self, content: &[u8]) -> Vec<u8> {
        match self {
            Self::P384(_) => Sha384::digest(content).to_vec(),
            _ => Sha256::digest(content).to_vec(),
        }
    }
}

/// Sign `document_bytes` and return the incrementally updated file.  The
/// original bytes are a prefix of the result.
pub fn sign(
    document_bytes: &[u8],
    key: &SigningKey,
    options: &SignOptions,
) -> Result<Vec<u8>, SignError> {
    sign_impl(document_bytes, key, options, None)
}

/// PAdES B-T: signs like [`sign`] and embeds an RFC 3161 signature timestamp
/// in the CMS signer's unsigned attributes, produced locally by the supplied
/// TSA key and certificate (the host remains responsible for trusting the TSA).
pub fn sign_with_timestamp(
    document_bytes: &[u8],
    key: &SigningKey,
    options: &SignOptions,
    timestamp_key: &SigningKey,
    timestamp_cert_pem: &str,
) -> Result<Vec<u8>, SignError> {
    let timestamp_material = KeyMaterial::parse(timestamp_key)?;
    let timestamp_certificate = Certificate::from_pem(timestamp_cert_pem.as_bytes())
        .map_err(|_| SignError::InvalidCertificate)?;
    sign_impl(
        document_bytes,
        key,
        options,
        Some((&timestamp_material, &timestamp_certificate)),
    )
}

fn sign_impl(
    document_bytes: &[u8],
    key: &SigningKey,
    options: &SignOptions,
    timestamp: Option<(&KeyMaterial, &Certificate)>,
) -> Result<Vec<u8>, SignError> {
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    let document = file.document().map_err(|_| SignError::Parse)?;
    if document.is_encrypted() || document.was_encrypted() {
        return Err(SignError::EncryptedInput);
    }
    let certificate = parse_certificate(options)?;
    let chain = parse_certificate_chain(options)?;
    let material = KeyMaterial::parse(key)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| SignError::Cms)?;
    let gen_time = GeneralizedTime::from_unix_duration(now).map_err(|_| SignError::Cms)?;

    let mut capacity = INITIAL_CAPACITY;
    let mut shrunk = false;
    for _ in 0..6 {
        let mut output = write_placeholder(document_bytes, options, capacity)?;
        let (contents_start, contents_end) = locate_contents(&output, capacity)?;
        let range = patch_byte_range(&mut output, contents_start, contents_end)?;
        let mut digest_input = Vec::with_capacity(range[1] as usize + range[3] as usize);
        digest_input.extend_from_slice(&output[range[0] as usize..(range[0] + range[1]) as usize]);
        digest_input.extend_from_slice(&output[range[2] as usize..(range[2] + range[3]) as usize]);
        let digest = material.digest(&digest_input);
        let cms = match timestamp {
            Some((timestamp_material, timestamp_certificate)) => build_cms_with_timestamp(
                &material,
                &certificate,
                &chain,
                &digest,
                &gen_time,
                timestamp_material,
                timestamp_certificate,
            )?,
            None => build_cms(&material, &certificate, &chain, &digest, &gen_time)?,
        };

        if cms.len() > capacity {
            capacity = cms.len();
            continue;
        }
        if cms.len() < capacity && !shrunk && cms.len() >= MIN_CAPACITY {
            capacity = cms.len();
            shrunk = true;
            continue;
        }
        replace_contents(&mut output, contents_start, contents_end, &cms, capacity)?;
        return Ok(output);
    }
    Err(SignError::ContentsTooLarge)
}

/// Adds a PAdES document timestamp (`/Type /DocTimeStamp`,
/// `/SubFilter /ETSI.RFC3161`) signed by the supplied local TSA key/cert as an
/// incremental update over the whole current file.
pub fn add_document_timestamp(
    document_bytes: &[u8],
    timestamp_key: &SigningKey,
    timestamp_cert_pem: &str,
) -> Result<Vec<u8>, SignError> {
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    let document = file.document().map_err(|_| SignError::Parse)?;
    if document.is_encrypted() || document.was_encrypted() {
        return Err(SignError::EncryptedInput);
    }
    let material = KeyMaterial::parse(timestamp_key)?;
    let certificate = Certificate::from_pem(timestamp_cert_pem.as_bytes())
        .map_err(|_| SignError::InvalidCertificate)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| SignError::Cms)?;
    let gen_time = GeneralizedTime::from_unix_duration(now).map_err(|_| SignError::Cms)?;

    let mut capacity = INITIAL_CAPACITY;
    let mut shrunk = false;
    for _ in 0..6 {
        let mut output = write_timestamp_placeholder(document_bytes, capacity)?;
        let (contents_start, contents_end) = locate_contents(&output, capacity)?;
        let range = patch_byte_range(&mut output, contents_start, contents_end)?;
        let mut digest_input = Vec::with_capacity(range[1] as usize + range[3] as usize);
        digest_input.extend_from_slice(&output[range[0] as usize..(range[0] + range[1]) as usize]);
        digest_input.extend_from_slice(&output[range[2] as usize..(range[2] + range[3]) as usize]);
        let imprint = Sha256::digest(&digest_input).to_vec();
        let token = build_timestamp_token(&material, &certificate, imprint, &gen_time)?;
        if token.len() > capacity {
            capacity = token.len();
            continue;
        }
        if token.len() < capacity && !shrunk && token.len() >= MIN_CAPACITY {
            capacity = token.len();
            shrunk = true;
            continue;
        }
        replace_contents(&mut output, contents_start, contents_end, &token, capacity)?;
        return Ok(output);
    }
    Err(SignError::ContentsTooLarge)
}

fn timestamp_dictionary(capacity: usize) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"DocTimeStamp".to_vec().into()));
    dict.set("Filter", Object::Name(b"Adobe.PPKLite".to_vec().into()));
    dict.set("SubFilter", Object::Name(b"ETSI.RFC3161".to_vec().into()));
    dict.set(
        "ByteRange",
        Object::Array(vec![Object::Integer(BYTE_RANGE_PLACEHOLDER); 4]),
    );
    dict.set("Contents", Object::string_literal(placeholder_contents(capacity)));
    dict
}

fn write_timestamp_placeholder(
    document_bytes: &[u8],
    capacity: usize,
) -> Result<Vec<u8>, SignError> {
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    let mut document = file.document().map_err(|_| SignError::Parse)?;
    let taken: Vec<String> = torcular_content::document_form_fields(&document)
        .into_iter()
        .map(|field| field.name)
        .collect();
    let name = (1..)
        .map(|index| format!("DocumentTimestamp{index}"))
        .find(|candidate| !taken.iter().any(|existing| existing == candidate))
        .ok_or(SignError::Cms)?;
    let options = SignOptions {
        name: Some(name),
        ..SignOptions::default()
    };
    let signature_id = document.new_object_id();
    let mut edits = vec![Edit::SetObject {
        id: signature_id,
        value: Object::Dictionary(timestamp_dictionary(capacity)),
    }];
    edits.extend(field_edits(&mut document, &options, signature_id)?);
    let mut transaction = EditTransaction::from_file(&mut document, &file);
    for edit in edits {
        transaction.apply(edit)?;
    }
    transaction
        .save(SaveMode::Incremental)
        .map_err(SignError::Edit)
}

fn parse_certificate(options: &SignOptions) -> Result<Certificate, SignError> {
    let pem = options.cert_pem.as_deref().ok_or(SignError::MissingCertificate)?;
    Certificate::from_pem(pem.as_bytes()).map_err(|_| SignError::InvalidCertificate)
}

fn parse_certificate_chain(options: &SignOptions) -> Result<Vec<Certificate>, SignError> {
    let mut chain = Vec::new();
    for pem in &options.chain_pem {
        let mut certificates =
            Certificate::load_pem_chain(pem.as_bytes()).map_err(|_| SignError::InvalidCertificate)?;
        chain.append(&mut certificates);
    }
    Ok(chain)
}

fn write_placeholder(
    document_bytes: &[u8],
    options: &SignOptions,
    capacity: usize,
) -> Result<Vec<u8>, SignError> {
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    let mut document = file.document().map_err(|_| SignError::Parse)?;

    let signature_id = document.new_object_id();
    let mut edits = vec![Edit::SetObject {
        id: signature_id,
        value: Object::Dictionary(signature_dictionary(options, capacity)),
    }];
    edits.extend(field_edits(&mut document, options, signature_id)?);

    let mut transaction = EditTransaction::from_file(&mut document, &file);
    for edit in edits {
        transaction.apply(edit)?;
    }
    transaction
        .save(SaveMode::Incremental)
        .map_err(SignError::Edit)
}

fn signature_dictionary(options: &SignOptions, capacity: usize) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"Sig".to_vec().into()));
    dict.set("Filter", Object::Name(b"Adobe.PPKLite".to_vec().into()));
    dict.set(
        "SubFilter",
        Object::Name(b"ETSI.CAdES.detached".to_vec().into()),
    );
    dict.set(
        "ByteRange",
        Object::Array(vec![Object::Integer(BYTE_RANGE_PLACEHOLDER); 4]),
    );
    dict.set("Contents", Object::string_literal(placeholder_contents(capacity)));
    if let Some(name) = &options.name {
        dict.set("Name", Object::string_literal(name.as_bytes().to_vec()));
    }
    if let Some(reason) = &options.reason {
        dict.set("Reason", Object::string_literal(reason.as_bytes().to_vec()));
    }
    if let Some(location) = &options.location {
        dict.set(
            "Location",
            Object::string_literal(location.as_bytes().to_vec()),
        );
    }
    if let Some(contact) = &options.contact {
        dict.set(
            "ContactInfo",
            Object::string_literal(contact.as_bytes().to_vec()),
        );
    }
    dict
}

fn placeholder_contents(capacity: usize) -> Vec<u8> {
    let length = capacity.saturating_mul(2).max(MARKER.len());
    let mut contents = Vec::with_capacity(length);
    contents.extend_from_slice(MARKER);
    contents.resize(length, b'0');
    contents
}

fn field_edits(
    document: &mut Document,
    options: &SignOptions,
    signature_id: ObjectId,
) -> Result<Vec<Edit>, SignError> {
    if let Some(field_name) = &options.field {
        let field = torcular_content::document_form_fields(document)
            .into_iter()
            .find(|field| {
                field.field_type == torcular_content::FieldType::Signature
                    && field.name == *field_name
            })
            .ok_or(SignError::FieldNotFound)?;
        let id = field.object_id.ok_or(SignError::FieldNotIndirect)?;
        let mut dict = document
            .get_dictionary(id)
            .map_err(|_| SignError::FieldNotIndirect)?
            .clone();
        if !matches!(dict.get(b"V"), Ok(Object::Null) | Err(_)) {
            return Err(SignError::AlreadySigned);
        }
        dict.set("FT", Object::Name(b"Sig".to_vec().into()));
        dict.set("V", Object::Reference(signature_id));
        return Ok(vec![Edit::SetObject {
            id,
            value: Object::Dictionary(dict),
        }]);
    }

    let pages = document.get_pages();
    let page_id = *pages.get(&1).ok_or(SignError::NoPages)?;
    let field_id = document.new_object_id();
    let name = options
        .name
        .clone()
        .unwrap_or_else(|| unique_field_name(document));
    let mut field = Dictionary::new();
    field.set("Type", Object::Name(b"Annot".to_vec().into()));
    field.set("Subtype", Object::Name(b"Widget".to_vec().into()));
    field.set("FT", Object::Name(b"Sig".to_vec().into()));
    field.set("T", Object::string_literal(name.into_bytes()));
    field.set("Ff", Object::Integer(1));
    field.set("P", Object::Reference(page_id));
    field.set("V", Object::Reference(signature_id));
    match options.rect {
        Some(rect) => {
            field.set(
                "Rect",
                Object::Array(rect.iter().map(|value| Object::Real(*value as f32)).collect()),
            );
            field.set("F", Object::Integer(4));
        }
        None => {
            field.set(
                "Rect",
                Object::Array(vec![Object::Integer(0); 4]),
            );
            field.set("F", Object::Integer(2));
        }
    }
    let mut edits = vec![Edit::SetObject {
        id: field_id,
        value: Object::Dictionary(field),
    }];

    let mut annots = {
        let page = document
            .get_dictionary(page_id)
            .map_err(|_| SignError::Parse)?;
        page.get_deref(b"Annots", document)
            .ok()
            .and_then(|object| object.as_array().ok())
            .cloned()
            .unwrap_or_default()
    };
    annots.push(Object::Reference(field_id));
    edits.push(Edit::SetPage {
        page: 1,
        key: b"Annots".to_vec(),
        value: Some(Object::Array(annots)),
    });

    edits.extend(acroform_edits(document, field_id));
    Ok(edits)
}

fn acroform_edits(document: &mut Document, field_id: ObjectId) -> Vec<Edit> {
    let acroform = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok().cloned());
    match acroform {
        Some(Object::Reference(id)) => {
            let mut acroform = document
                .get_dictionary(id)
                .map(|dict| dict.clone())
                .unwrap_or_default();
            add_field_entry(&mut acroform, document, field_id);
            vec![Edit::SetObject {
                id,
                value: Object::Dictionary(acroform),
            }]
        }
        Some(Object::Dictionary(mut acroform)) => {
            add_field_entry(&mut acroform, document, field_id);
            vec![Edit::SetCatalog {
                key: b"AcroForm".to_vec(),
                value: Some(Object::Dictionary(acroform)),
            }]
        }
        _ => {
            let id = document.new_object_id();
            let mut acroform = Dictionary::new();
            acroform.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
            vec![
                Edit::SetObject {
                    id,
                    value: Object::Dictionary(acroform),
                },
                Edit::SetCatalog {
                    key: b"AcroForm".to_vec(),
                    value: Some(Object::Reference(id)),
                },
            ]
        }
    }
}

fn add_field_entry(acroform: &mut Dictionary, document: &Document, field_id: ObjectId) {
    let mut fields = acroform
        .get_deref(b"Fields", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .cloned()
        .unwrap_or_default();
    fields.push(Object::Reference(field_id));
    acroform.set("Fields", Object::Array(fields));
}

fn unique_field_name(document: &Document) -> String {
    let taken: Vec<String> = torcular_content::document_form_fields(document)
        .into_iter()
        .map(|field| field.name)
        .collect();
    for index in 1.. {
        let name = format!("Signature{index}");
        if !taken.iter().any(|existing| existing == &name) {
            return name;
        }
    }
    "Signature".to_string()
}

fn locate_contents(output: &[u8], capacity: usize) -> Result<(usize, usize), SignError> {
    let position = find_bytes(output, MARKER).ok_or(SignError::PlaceholderMissing)?;
    if position == 0 || output[position - 1] != b'(' {
        return Err(SignError::PlaceholderMissing);
    }
    let start = position - 1;
    let end = start
        .checked_add(capacity.saturating_mul(2) + 2)
        .ok_or(SignError::PlaceholderMissing)?;
    if end > output.len() || output[end - 1] != b')' {
        return Err(SignError::PlaceholderMissing);
    }
    Ok((start, end))
}

fn patch_byte_range(
    output: &mut [u8],
    contents_start: usize,
    contents_end: usize,
) -> Result<[i64; 4], SignError> {
    let key = b"/ByteRange";
    let position = find_last_bytes(&output[..contents_start], key)
        .ok_or(SignError::PlaceholderMissing)?;
    let mut cursor = position + key.len();
    while cursor < output.len() && output[cursor] != b'[' {
        cursor += 1;
    }
    if cursor == output.len() {
        return Err(SignError::PlaceholderMissing);
    }
    cursor += 1;
    let range = [
        0,
        contents_start as i64,
        contents_end as i64,
        (output.len() - contents_end) as i64,
    ];
    for value in range {
        while cursor < output.len() && output[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let token_start = cursor;
        while cursor < output.len() && output[cursor].is_ascii_digit() {
            cursor += 1;
        }
        let width = cursor - token_start;
        let formatted = format!("{value:0width$}");
        if width == 0 || formatted.len() != width {
            return Err(SignError::ContentsTooLarge);
        }
        output[token_start..cursor].copy_from_slice(formatted.as_bytes());
    }
    Ok(range)
}

fn replace_contents(
    output: &mut [u8],
    start: usize,
    end: usize,
    cms: &[u8],
    capacity: usize,
) -> Result<(), SignError> {
    let target = capacity.saturating_mul(2) + 2;
    if end - start != target || cms.len() > capacity {
        return Err(SignError::ContentsTooLarge);
    }
    let mut replacement = Vec::with_capacity(target);
    replacement.push(b'<');
    for byte in cms {
        replacement.push(hex_digit(byte >> 4));
        replacement.push(hex_digit(byte & 0x0f));
    }
    while replacement.len() < target - 1 {
        replacement.push(b'0');
    }
    replacement.push(b'>');
    output[start..end].copy_from_slice(&replacement);
    Ok(())
}

fn hex_digit(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'a' + (value - 10),
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_last_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

#[derive(Clone, Debug, Sequence)]
struct MessageImprint {
    hash_algorithm: AlgorithmIdentifierOwned,
    hashed_message: OctetString,
}

#[derive(Clone, Debug, Sequence)]
struct TstInfo {
    version: u32,
    policy: ObjectIdentifier,
    message_imprint: MessageImprint,
    serial_number: u32,
    gen_time: GeneralizedTime,
}

struct SignedParts {
    digest_alg: AlgorithmIdentifierOwned,
    signature_alg: AlgorithmIdentifierOwned,
    signature: Vec<u8>,
    signed_attrs: SetOfVec<Attribute>,
}

fn signer_parts(
    material: &KeyMaterial,
    content_type: ObjectIdentifier,
    digest: &[u8],
    gen_time: &GeneralizedTime,
) -> Result<SignedParts, SignError> {
    let (digest_oid, signature_oid, rsa) = match material {
        KeyMaterial::Rsa(_) => (ID_SHA_256, ID_RSA_ENCRYPTION, true),
        KeyMaterial::P256(_) => (ID_SHA_256, ID_ECDSA_SHA256, false),
        KeyMaterial::P384(_) => (ID_SHA_384, ID_ECDSA_SHA384, false),
    };
    let digest_alg = AlgorithmIdentifierOwned {
        oid: digest_oid,
        parameters: Some(Any::null()),
    };
    let signature_alg = AlgorithmIdentifierOwned {
        oid: signature_oid,
        parameters: rsa.then(Any::null),
    };

    let mut attributes = SetOfVec::<Attribute>::default();
    attributes
        .insert(Attribute {
            oid: ID_CONTENT_TYPE,
            values: single_value(Any::encode_from(&content_type).map_err(|_| SignError::Cms)?)?,
        })
        .map_err(|_| SignError::Cms)?;
    attributes
        .insert(Attribute {
            oid: ID_MESSAGE_DIGEST,
            values: single_value(
                Any::encode_from(&OctetString::new(digest.to_vec()).map_err(|_| SignError::Cms)?)
                    .map_err(|_| SignError::Cms)?,
            )?,
        })
        .map_err(|_| SignError::Cms)?;
    attributes
        .insert(Attribute {
            oid: ID_SIGNING_TIME,
            values: single_value(Any::encode_from(gen_time).map_err(|_| SignError::Cms)?)?,
        })
        .map_err(|_| SignError::Cms)?;
    let signed_attrs = attributes.to_der().map_err(|_| SignError::Cms)?;
    let signature = sign_attributes(material, &signed_attrs)?;
    Ok(SignedParts {
        digest_alg,
        signature_alg,
        signature,
        signed_attrs: attributes,
    })
}

fn assemble_cms(
    certificate: &Certificate,
    chain: &[Certificate],
    content_type: ObjectIdentifier,
    econtent_der: Option<&[u8]>,
    parts: SignedParts,
    unsigned_attrs: Option<SetOfVec<Attribute>>,
) -> Result<Vec<u8>, SignError> {
    let mut digest_algorithms = SetOfVec::<AlgorithmIdentifierOwned>::default();
    digest_algorithms
        .insert(parts.digest_alg.clone())
        .map_err(|_| SignError::Cms)?;

    let mut certificate_set = SetOfVec::<CertificateChoices>::default();
    certificate_set
        .insert(CertificateChoices::Certificate(certificate.clone()))
        .map_err(|_| SignError::Cms)?;
    for link in chain {
        if link == certificate {
            continue;
        }
        certificate_set
            .insert(CertificateChoices::Certificate(link.clone()))
            .map_err(|_| SignError::Cms)?;
    }

    let signer = SignerInfo {
        version: CmsVersion::V1,
        sid: SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
            issuer: certificate.tbs_certificate().issuer().clone(),
            serial_number: certificate.tbs_certificate().serial_number().clone(),
        }),
        digest_alg: parts.digest_alg,
        signed_attrs: Some(parts.signed_attrs),
        signature_algorithm: parts.signature_alg,
        signature: OctetString::new(parts.signature).map_err(|_| SignError::Cms)?,
        unsigned_attrs,
    };
    let mut signer_infos = SetOfVec::<SignerInfo>::default();
    signer_infos.insert(signer).map_err(|_| SignError::Cms)?;

    let econtent = match econtent_der {
        Some(der) => Some(
            Any::encode_from(&OctetString::new(der.to_vec()).map_err(|_| SignError::Cms)?)
                .map_err(|_| SignError::Cms)?,
        ),
        None => None,
    };
    let signed_data = SignedData {
        version: CmsVersion::V1,
        digest_algorithms,
        encap_content_info: EncapsulatedContentInfo {
            econtent_type: content_type,
            econtent,
        },
        certificates: Some(CertificateSet(certificate_set)),
        crls: None,
        signer_infos: SignerInfos(signer_infos),
    };
    let content = Any::encode_from(&signed_data).map_err(|_| SignError::Cms)?;
    let info = ContentInfo {
        content_type: ID_SIGNED_DATA,
        content,
    };
    info.to_der().map_err(|_| SignError::Cms)
}

fn build_cms(
    material: &KeyMaterial,
    certificate: &Certificate,
    chain: &[Certificate],
    digest: &[u8],
    gen_time: &GeneralizedTime,
) -> Result<Vec<u8>, SignError> {
    let parts = signer_parts(material, ID_DATA, digest, gen_time)?;
    assemble_cms(certificate, chain, ID_DATA, None, parts, None)
}

fn build_cms_with_timestamp(
    material: &KeyMaterial,
    certificate: &Certificate,
    chain: &[Certificate],
    digest: &[u8],
    gen_time: &GeneralizedTime,
    timestamp_material: &KeyMaterial,
    timestamp_certificate: &Certificate,
) -> Result<Vec<u8>, SignError> {
    let parts = signer_parts(material, ID_DATA, digest, gen_time)?;
    let token = build_timestamp_token(
        timestamp_material,
        timestamp_certificate,
        Sha256::digest(&parts.signature).to_vec(),
        gen_time,
    )?;
    let mut unsigned = SetOfVec::<Attribute>::default();
    unsigned
        .insert(Attribute {
            oid: ID_AA_TIME_STAMP_TOKEN,
            values: single_value(Any::from_der(&token).map_err(|_| SignError::Cms)?)?,
        })
        .map_err(|_| SignError::Cms)?;
    assemble_cms(certificate, chain, ID_DATA, None, parts, Some(unsigned))
}

fn build_timestamp_token(
    material: &KeyMaterial,
    certificate: &Certificate,
    imprint_digest: Vec<u8>,
    gen_time: &GeneralizedTime,
) -> Result<Vec<u8>, SignError> {
    let message_imprint = MessageImprint {
        hash_algorithm: AlgorithmIdentifierOwned {
            oid: ID_SHA_256,
            parameters: Some(Any::null()),
        },
        hashed_message: OctetString::new(imprint_digest).map_err(|_| SignError::Cms)?,
    };
    let tst_info = TstInfo {
        version: 1,
        policy: TSA_POLICY,
        message_imprint,
        serial_number: 1,
        gen_time: gen_time.clone(),
    };
    let tst_der = tst_info.to_der().map_err(|_| SignError::Cms)?;
    let digest = material.digest(&tst_der);
    let parts = signer_parts(material, ID_CT_TST_INFO, &digest, gen_time)?;
    assemble_cms(certificate, &[], ID_CT_TST_INFO, Some(&tst_der), parts, None)
}

/// Validation data embedded in a PDF `/DSS` store for PAdES B-LT.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationData {
    /// DER-encoded certificates.
    pub certs: Vec<Vec<u8>>,
    /// DER-encoded OCSP responses.
    pub ocsps: Vec<Vec<u8>>,
    /// DER-encoded CRLs.
    pub crls: Vec<Vec<u8>>,
}

/// Embeds host-supplied revocation/validation data in the catalog `/DSS`
/// (plus `/VRI` keyed by the last signature's SHA-1 value) as an incremental
/// update, preserving every signed byte range.
pub fn embed_validation_data(
    document_bytes: &[u8],
    data: &ValidationData,
) -> Result<Vec<u8>, SignError> {
    if data.certs.is_empty() && data.ocsps.is_empty() && data.crls.is_empty() {
        return Ok(document_bytes.to_vec());
    }
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    let mut document = file.document().map_err(|_| SignError::Parse)?;
    if document.is_encrypted() || document.was_encrypted() {
        return Err(SignError::EncryptedInput);
    }
    let signature = last_signature(&document).ok_or(SignError::NoSignature)?;
    let vri_key = sha1_vri_key(&signature);
    let certs: Vec<Vec<u8>> = data
        .certs
        .iter()
        .map(|bytes| normalize_certificate(bytes))
        .collect::<Result<_, _>>()?;
    let crls: Vec<Vec<u8>> = data
        .crls
        .iter()
        .map(|bytes| normalize_crl(bytes))
        .collect::<Result<_, _>>()?;
    let mut edits: Vec<Edit> = Vec::new();
    let cert_refs: Vec<Object> = certs
        .iter()
        .map(|bytes| {
            let id = document.new_object_id();
            edits.push(Edit::SetObject {
                id,
                value: Object::Stream(Stream::new(Dictionary::new(), bytes.clone())),
            });
            Object::Reference(id)
        })
        .collect();
    let ocsp_refs: Vec<Object> = data
        .ocsps
        .iter()
        .map(|bytes| {
            let id = document.new_object_id();
            edits.push(Edit::SetObject {
                id,
                value: Object::Stream(Stream::new(Dictionary::new(), bytes.clone())),
            });
            Object::Reference(id)
        })
        .collect();
    let crl_refs: Vec<Object> = crls
        .iter()
        .map(|bytes| {
            let id = document.new_object_id();
            edits.push(Edit::SetObject {
                id,
                value: Object::Stream(Stream::new(Dictionary::new(), bytes.clone())),
            });
            Object::Reference(id)
        })
        .collect();
    let existing = existing_dss_entries(&document, b"Certs");
    let existing_ocsp = existing_dss_entries(&document, b"OCSPs");
    let existing_crl = existing_dss_entries(&document, b"CRLs");
    let mut dss = Dictionary::new();
    let mut certs = existing;
    certs.extend(cert_refs.iter().cloned());
    if !certs.is_empty() {
        dss.set("Certs", Object::Array(certs));
    }
    let mut ocsps = existing_ocsp;
    ocsps.extend(ocsp_refs.iter().cloned());
    if !ocsps.is_empty() {
        dss.set("OCSPs", Object::Array(ocsps));
    }
    let mut crls = existing_crl;
    crls.extend(crl_refs.iter().cloned());
    if !crls.is_empty() {
        dss.set("CRLs", Object::Array(crls));
    }
    let mut vri_entry = Dictionary::new();
    if !cert_refs.is_empty() {
        vri_entry.set("Cert", Object::Array(cert_refs));
    }
    if !ocsp_refs.is_empty() {
        vri_entry.set("OCSP", Object::Array(ocsp_refs));
    }
    if !crl_refs.is_empty() {
        vri_entry.set("CRL", Object::Array(crl_refs));
    }
    if !vri_entry.is_empty() {
        let mut vri = existing_vri(&document);
        vri.set(vri_key, Object::Dictionary(vri_entry));
        dss.set("VRI", Object::Dictionary(vri));
    }
    let dss_id = document.new_object_id();
    edits.push(Edit::SetObject {
        id: dss_id,
        value: Object::Dictionary(dss),
    });
    edits.push(Edit::SetCatalog {
        key: b"DSS".to_vec(),
        value: Some(Object::Reference(dss_id)),
    });
    let mut transaction = EditTransaction::from_file(&mut document, &file);
    for edit in edits {
        transaction.apply(edit)?;
    }
    transaction
        .save(SaveMode::Incremental)
        .map_err(SignError::Edit)
}

fn normalize_certificate(bytes: &[u8]) -> Result<Vec<u8>, SignError> {
    if bytes.starts_with(b"-----BEGIN") {
        let certificate =
            Certificate::from_pem(bytes).map_err(|_| SignError::InvalidCertificate)?;
        certificate.to_der().map_err(|_| SignError::Cms)
    } else {
        Ok(bytes.to_vec())
    }
}

fn normalize_crl(bytes: &[u8]) -> Result<Vec<u8>, SignError> {
    if bytes.starts_with(b"-----BEGIN") {
        let crl: x509_cert::crl::CertificateList =
            x509_cert::crl::CertificateList::from_pem(bytes)
                .map_err(|_| SignError::InvalidCertificate)?;
        crl.to_der().map_err(|_| SignError::Cms)
    } else {
        Ok(bytes.to_vec())
    }
}

fn last_signature(document: &Document) -> Option<Vec<u8>> {
    let signatures = torcular_content::document_signatures(document);
    let signature = signatures.iter().rev().find(|signature| signature.signed)?;
    let mut bytes = signature.contents.clone();
    if bytes.len() % 2 == 0
        && !bytes.is_empty()
        && bytes.iter().all(|byte| byte.is_ascii_hexdigit())
    {
        let mut decoded = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks_exact(2) {
            let text = std::str::from_utf8(pair).ok()?;
            decoded.push(u8::from_str_radix(text, 16).ok()?);
        }
        bytes = decoded;
    }
    let mut reader = der::SliceReader::new(&bytes).ok()?;
    let info = ContentInfo::decode(&mut reader).ok()?;
    if info.content_type != ID_SIGNED_DATA {
        return None;
    }
    let encoded = info.content.to_der().ok()?;
    let signed_data = SignedData::from_der(&encoded).ok()?;
    let signer = signed_data.signer_infos.0.iter().next()?;
    Some(signer.signature.as_bytes().to_vec())
}

fn sha1_vri_key(signature: &[u8]) -> Vec<u8> {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(signature);
    let mut out = Vec::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(hex_upper(byte >> 4));
        out.push(hex_upper(byte & 0x0f));
    }
    out
}

fn hex_upper(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'A' + (value - 10),
    }
}

fn existing_dss_entries(document: &Document, key: &[u8]) -> Vec<Object> {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"DSS", document).ok())
        .and_then(|dss| dss.as_dict().ok())
        .and_then(|dss| dss.get_deref(key, document).ok())
        .and_then(|value| value.as_array().ok())
        .cloned()
        .unwrap_or_default()
}

fn existing_vri(document: &Document) -> Dictionary {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"DSS", document).ok())
        .and_then(|dss| dss.as_dict().ok())
        .and_then(|dss| dss.get_deref(b"VRI", document).ok())
        .and_then(|vri| vri.as_dict().ok())
        .cloned()
        .unwrap_or_default()
}

fn single_value(value: Any) -> Result<SetOfVec<Any>, SignError> {
    let mut set = SetOfVec::<Any>::default();
    set.insert(value).map_err(|_| SignError::Cms)?;
    Ok(set)
}

fn sign_attributes(material: &KeyMaterial, message: &[u8]) -> Result<Vec<u8>, SignError> {
    match material {
        KeyMaterial::Rsa(key) => {
            let signing_key = rsa::pkcs1v15::SigningKey::<Sha256>::new(key.clone());
            Ok(signing_key.sign(message).to_vec())
        }
        KeyMaterial::P256(key) => {
            use p256::ecdsa::signature::hazmat::PrehashSigner;

            let digest = Sha256::digest(message);
            let signature: p256::ecdsa::Signature = key
                .sign_prehash(digest.as_slice())
                .map_err(|_| SignError::Signature)?;
            Ok(signature.to_der().as_bytes().to_vec())
        }
        KeyMaterial::P384(key) => {
            use p384::ecdsa::signature::hazmat::PrehashSigner;

            let digest = Sha384::digest(message);
            let signature: p384::ecdsa::Signature = key
                .sign_prehash(digest.as_slice())
                .map_err(|_| SignError::Signature)?;
            Ok(signature.to_der().as_bytes().to_vec())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use der::Decode;
    use torcular_content::document_signatures;

    const RSA_KEY: &str = include_str!("../tests/fixtures/sign_rsa_key.pem");
    const RSA_CERT: &str = include_str!("../tests/fixtures/sign_rsa_cert.pem");
    const EC256_KEY: &str = include_str!("../tests/fixtures/sign_ec256_key.pem");
    const EC256_CERT: &str = include_str!("../tests/fixtures/sign_ec256_cert.pem");
    const EC384_KEY: &str = include_str!("../tests/fixtures/sign_ec384_key.pem");
    const EC384_CERT: &str = include_str!("../tests/fixtures/sign_ec384_cert.pem");

    fn sample_pdf() -> Vec<u8> {
        use torcular_syntax::lopdf::dictionary;
        let mut document = Document::new();
        let pages = document.new_object_id();
        let page = document.new_object_id();
        document.objects.insert(
            page,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages),
                "MediaBox" => Object::Array(vec![0.into(), 0.into(), 595.into(), 842.into()]),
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
        bytes
    }

    fn options(cert: &str, reason: &str) -> SignOptions {
        SignOptions {
            reason: Some(reason.to_string()),
            location: Some("Test Lab".to_string()),
            contact: Some("test@example.com".to_string()),
            field: None,
            rect: None,
            name: Some("Approval".to_string()),
            cert_pem: Some(cert.to_string()),
            chain_pem: Vec::new(),
        }
    }

    fn verify_round_trip(key: SigningKey, cert: &str, subject: &str) {
        let original = sample_pdf();
        let output = sign(&original, &key, &options(cert, "reviewed")).expect("sign");
        assert!(output.starts_with(&original), "incremental prefix changed");

        let document = PdfFile::from_bytes(output.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        let signature = &signatures[0];
        assert!(signature.signed);
        assert_eq!(signature.name, "Approval");
        assert_eq!(signature.reason.as_deref(), Some("reviewed"));
        assert_eq!(signature.location.as_deref(), Some("Test Lab"));
        assert_eq!(signature.byte_range.len(), 4);
        assert!(torcular_content::byte_range_covers_document(
            &signature.byte_range,
            output.len() as u64
        ));
        let result = signature.verify(&output);
        assert!(result.verified, "{:?}", result.error);
        assert_eq!(result.status, "verified");
        assert_eq!(result.signature_timestamp_verified, None);
        assert!(result.signer_subject.as_deref().unwrap_or_default().contains(subject));

        // Recompute the digest over the two ranges and compare it with the
        // CMS messageDigest signed attribute.
        let mut covered = Vec::new();
        covered.extend_from_slice(
            &output[signature.byte_range[0] as usize
                ..(signature.byte_range[0] + signature.byte_range[1]) as usize],
        );
        covered.extend_from_slice(
            &output[signature.byte_range[2] as usize
                ..(signature.byte_range[2] + signature.byte_range[3]) as usize],
        );
        let expected = match key {
            SigningKey::EcdsaP384Pkcs8Pem(_) => Sha384::digest(&covered).to_vec(),
            _ => Sha256::digest(&covered).to_vec(),
        };
        let cms_digest = message_digest(&signature.contents);
        assert_eq!(cms_digest, expected);

        // A byte inside a covered range breaks verification.
        let mut tampered = output.clone();
        tampered[10] ^= 1;
        assert!(!signature.verify(&tampered).verified);

        // A byte inside /Contents only is reported as failed, never a panic.
        let mut tampered = output.clone();
        let gap = signature.byte_range[2] as usize + 2;
        tampered[gap] = if tampered[gap] == b'0' { b'1' } else { b'0' };
        let result = signature.verify(&tampered);
        assert!(!result.verified);
    }

    struct ChainCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl torcular_content::SignatureTrustProvider for ChainCounter {
        fn evaluate(
            &self,
            _signer: &Certificate,
            chain: &[Certificate],
        ) -> torcular_content::TrustDecision {
            self.0
                .store(chain.len(), std::sync::atomic::Ordering::SeqCst);
            torcular_content::TrustDecision::trusted()
        }
    }

    #[test]
    fn pkcs12_identity_and_chain_sign_a_document() {
        const PFX: &[u8] =
            include_bytes!("../../torcular-content/tests/fixtures/pubsec/recipient-modern.pfx");
        let recipient =
            torcular_content::pubsec::PubSecRecipient::from_bundle_with_password(
                PFX,
                Some("testpass"),
            )
            .expect("PKCS#12 fixture");
        let identity = recipient.signing_identity_pem().expect("signing identity");
        let key = SigningKey::from_pkcs8_pem(&identity.key_pkcs8_pem).expect("PKCS#8 PEM key");
        let mut sign_options = options(&identity.cert_pem, "pkcs12");
        sign_options.chain_pem = identity.chain_pem.clone();
        sign_options.chain_pem.push(EC256_CERT.to_string());
        let output = sign(&sample_pdf(), &key, &sign_options).expect("sign from PKCS#12");
        let document = PdfFile::from_bytes(output.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let result = signatures[0].verify_with_trust(&output, &ChainCounter(count.clone()));
        assert!(result.verified, "{:?}", result.error);
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            identity.chain_pem.len() + 2
        );
    }

    #[test]
    fn signature_timestamp_token_is_embedded_and_verifies() {
        let original = sample_pdf();
        let key = SigningKey::from_pkcs8_pem(RSA_KEY).expect("signer key");
        let tsa_key = SigningKey::from_pkcs8_pem(EC256_KEY).expect("TSA key");
        let output = sign_with_timestamp(
            &original,
            &key,
            &options(RSA_CERT, "timestamped"),
            &tsa_key,
            EC256_CERT,
        )
        .expect("sign with timestamp");
        assert!(output.starts_with(&original), "incremental prefix changed");

        let document = PdfFile::from_bytes(output.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        let signature = &signatures[0];
        let verification = signature.verify(&output);
        assert!(verification.verified);
        assert_eq!(verification.signature_timestamp_verified, Some(true), "{verification:?}");
        assert!(verification.signature_timestamp_error.is_none());
        assert!(verification.signature_timestamp_signer_sha256.is_some());

        let mut reader = der::SliceReader::new(&signature.contents).expect("reader");
        let info = cms::content_info::ContentInfo::decode(&mut reader).expect("CMS");
        let encoded = info.content.to_der().expect("content DER");
        let signed_data = cms::signed_data::SignedData::from_der(&encoded).expect("SignedData");
        let signer = signed_data.signer_infos.0.iter().next().expect("signer");
        let unsigned = signer.unsigned_attrs.as_ref().expect("unsigned attrs");
        let attribute = unsigned
            .iter()
            .find(|attribute| attribute.oid == ID_AA_TIME_STAMP_TOKEN)
            .expect("signature timestamp attribute");
        let value = attribute.values.iter().next().expect("timestamp value");
        let token = value.to_der().expect("token DER");
        let signature_value = signer.signature.as_bytes().to_vec();

        let field = torcular_content::SignatureField {
            name: "Timestamp".to_string(),
            signed: true,
            sub_filter: Some("ETSI.RFC3161".to_string()),
            byte_range: vec![
                0,
                signature_value.len() as i64,
                signature_value.len() as i64,
                0,
            ],
            contents_len: token.len(),
            contents: token,
            ..torcular_content::SignatureField::default()
        };
        let verified = field.verify(&signature_value);
        assert!(verified.verified, "{:?}", verified.error);
        let mut tampered = signature_value.clone();
        tampered[0] ^= 1;
        assert!(!field.verify(&tampered).verified);
    }

    #[test]
    fn validation_data_embeds_dss_and_preserves_signature() {
        let original = sample_pdf();
        let key = SigningKey::from_pkcs8_pem(RSA_KEY).expect("signer key");
        let tsa_key = SigningKey::from_pkcs8_pem(EC256_KEY).expect("TSA key");
        let signed = sign_with_timestamp(
            &original,
            &key,
            &options(RSA_CERT, "ltv"),
            &tsa_key,
            EC256_CERT,
        )
        .expect("sign with timestamp");
        let tsa_der = Certificate::from_pem(EC256_CERT.as_bytes())
            .expect("TSA cert")
            .to_der()
            .expect("TSA DER");
        let data = ValidationData {
            certs: vec![tsa_der],
            ocsps: vec![vec![1, 2, 3, 4]],
            crls: vec![vec![5, 6, 7]],
        };
        let extended = embed_validation_data(&signed, &data).expect("embed DSS");
        assert!(extended.starts_with(&signed), "DSS update must be incremental");

        let document = PdfFile::from_bytes(extended.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        assert!(signatures[0].verify(&extended).verified);

        let catalog = document.catalog().unwrap();
        let dss = catalog.get_deref(b"DSS", &document).unwrap().as_dict().unwrap();
        assert_eq!(dss.get_deref(b"Certs", &document).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(dss.get_deref(b"OCSPs", &document).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(dss.get_deref(b"CRLs", &document).unwrap().as_array().unwrap().len(), 1);
        let vri = dss.get_deref(b"VRI", &document).unwrap().as_dict().unwrap();
        let signature = &signatures[0];
        let mut reader = der::SliceReader::new(&signature.contents).expect("reader");
        let info = cms::content_info::ContentInfo::decode(&mut reader).expect("CMS");
        let encoded = info.content.to_der().expect("content DER");
        let signed_data = cms::signed_data::SignedData::from_der(&encoded).expect("SignedData");
        let signer = signed_data.signer_infos.0.iter().next().expect("signer");
        let key = sha1_vri_key(signer.signature.as_bytes());
        let entry = vri.get_deref(&key, &document).unwrap().as_dict().unwrap();
        assert_eq!(entry.get_deref(b"Cert", &document).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(entry.get_deref(b"OCSP", &document).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(entry.get_deref(b"CRL", &document).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn document_timestamp_is_verifiable_and_detects_tampering() {
        let original = sample_pdf();
        let tsa_key = SigningKey::from_pkcs8_pem(EC256_KEY).expect("TSA key");
        let timestamped = add_document_timestamp(&original, &tsa_key, EC256_CERT)
            .expect("document timestamp");
        assert!(
            timestamped.starts_with(&original),
            "timestamp must be an incremental update"
        );
        let document = PdfFile::from_bytes(timestamped.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        assert_eq!(signatures[0].name, "DocumentTimestamp1");
        assert_eq!(signatures[0].sub_filter.as_deref(), Some("ETSI.RFC3161"));
        let verified = signatures[0].verify(&timestamped);
        assert!(verified.verified, "{:?}", verified.error);
        let mut tampered = timestamped.clone();
        tampered[10] ^= 1;
        assert!(!signatures[0].verify(&tampered).verified);

        let signed = sign_with_timestamp(
            &original,
            &SigningKey::from_pkcs8_pem(RSA_KEY).expect("signer key"),
            &options(RSA_CERT, "lta"),
            &tsa_key,
            EC256_CERT,
        )
        .expect("sign");
        let stamped = add_document_timestamp(&signed, &tsa_key, EC256_CERT).expect("stamp");
        let stamped_twice =
            add_document_timestamp(&stamped, &tsa_key, EC256_CERT).expect("second stamp");
        let document = PdfFile::from_bytes(stamped_twice.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 3);
        for signature in &signatures {
            let verified = signature.verify(&stamped_twice);
            assert!(
                verified.verified,
                "{}: {:?}",
                signature.name, verified.error
            );
        }
        let chain = torcular_content::archive_timestamp_chain(
            &document,
            &stamped_twice,
            &torcular_content::NoTrust,
        );
        assert!(chain.valid, "{:?}", chain.error);
        assert_eq!(chain.timestamps.len(), 2);
        assert!(chain.timestamps[0].coverage_end < chain.timestamps[1].coverage_end);
        assert!(chain.timestamps[0].time.is_some());
    }

    fn message_digest(contents: &[u8]) -> Vec<u8> {
        let mut reader = der::SliceReader::new(contents).expect("reader");
        let info = cms::content_info::ContentInfo::decode(&mut reader).expect("CMS");
        let encoded = info.content.to_der().expect("content DER");
        let signed_data =
            cms::signed_data::SignedData::from_der(&encoded).expect("SignedData");
        let signer = signed_data.signer_infos.0.iter().next().expect("signer");
        let attributes = signer.signed_attrs.as_ref().expect("attrs");
        for attribute in attributes.iter() {
            if attribute.oid == ID_MESSAGE_DIGEST {
                let value = attribute.values.iter().next().unwrap();
                let digest: OctetString = value.decode_as().unwrap();
                return digest.as_bytes().to_vec();
            }
        }
        panic!("no messageDigest");
    }

    #[test]
    fn rsa_signature_round_trips_and_tampering_is_detected() {
        verify_round_trip(
            SigningKey::RsaPkcs8Pem(RSA_KEY.to_string()),
            RSA_CERT,
            "Torcular Test Signer",
        );
    }

    #[test]
    fn ecdsa_p256_signature_round_trips() {
        verify_round_trip(
            SigningKey::EcdsaP256Pkcs8Pem(EC256_KEY.to_string()),
            EC256_CERT,
            "Torcular EC Test Signer",
        );
    }

    #[test]
    fn ecdsa_p384_signature_round_trips() {
        verify_round_trip(
            SigningKey::EcdsaP384Pkcs8Pem(EC384_KEY.to_string()),
            EC384_CERT,
            "Torcular EC384 Test Signer",
        );
    }

    fn sample_pdf_with_blank_signature() -> Vec<u8> {
        use torcular_syntax::lopdf::dictionary;
        let mut document = Document::new();
        let pages = document.new_object_id();
        let page = document.new_object_id();
        let field = document.new_object_id();
        document.objects.insert(
            page,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages),
                "MediaBox" => Object::Array(vec![0.into(), 0.into(), 595.into(), 842.into()]),
                "Annots" => Object::Array(vec![Object::Reference(field)]),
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
        document.objects.insert(
            field,
            Object::Dictionary(dictionary! {
                "Type" => "Annot",
                "Subtype" => "Widget",
                "FT" => "Sig",
                "T" => Object::string_literal(b"Existing".to_vec()),
                "Rect" => Object::Array(vec![0.into(), 0.into(), 100.into(), 40.into()]),
                "P" => Object::Reference(page),
            }),
        );
        let acroform = document.add_object(dictionary! {
            "Fields" => Object::Array(vec![Object::Reference(field)]),
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
            "AcroForm" => Object::Reference(acroform),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn reuses_an_existing_signature_field() {
        let original = sample_pdf_with_blank_signature();
        let second_options = SignOptions {
            field: Some("Existing".to_string()),
            ..options(RSA_CERT, "second")
        };
        let signed = sign(
            &original,
            &SigningKey::RsaPkcs8Pem(RSA_KEY.to_string()),
            &second_options,
        )
        .unwrap();
        let document = PdfFile::from_bytes(signed.clone()).document().unwrap();
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        assert_eq!(signatures[0].name, "Existing");
        assert_eq!(signatures[0].reason.as_deref(), Some("second"));
        assert!(signatures[0].verify(&signed).verified);

        // A second signature over the same field is refused instead of
        // silently overwriting it.
        let error = sign(
            &signed,
            &SigningKey::RsaPkcs8Pem(RSA_KEY.to_string()),
            &second_options,
        )
        .unwrap_err();
        assert_eq!(error, SignError::AlreadySigned);
    }

    #[test]
    fn visible_rect_creates_a_widget() {
        let original = sample_pdf();
        let mut opts = options(RSA_CERT, "visible");
        opts.rect = Some([10.0, 10.0, 110.0, 50.0]);
        let output = sign(
            &original,
            &SigningKey::RsaPkcs8Pem(RSA_KEY.to_string()),
            &opts,
        )
        .unwrap();
        let document = PdfFile::from_bytes(output.clone()).document().unwrap();
        let fields = torcular_content::document_form_fields(&document);
        let field = fields
            .iter()
            .find(|field| field.field_type == torcular_content::FieldType::Signature)
            .unwrap();
        assert!(field.rect.is_some());
        assert!(document_signatures(&document)[0].verify(&output).verified);
    }

    #[test]
    fn malformed_key_and_missing_certificate_are_typed_errors() {
        let original = sample_pdf();
        let error = sign(
            &original,
            &SigningKey::RsaPkcs8Pem("not a key".to_string()),
            &options(RSA_CERT, "bad"),
        )
        .unwrap_err();
        assert_eq!(error, SignError::InvalidKey);

        let mut opts = options(RSA_CERT, "no cert");
        opts.cert_pem = None;
        let error = sign(
            &original,
            &SigningKey::RsaPkcs8Pem(RSA_KEY.to_string()),
            &opts,
        )
        .unwrap_err();
        assert_eq!(error, SignError::MissingCertificate);

        assert_eq!(
            SigningKey::from_pkcs8_pem("garbage").unwrap_err(),
            SignError::InvalidKey
        );
    }
}
