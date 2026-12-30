//! Write-time password encryption (PDF 2.0 Standard security handler, AES-256).
//!
//! The reader side supports Standard V1–V5 (RC4/AES-128/AES-256) and Adobe
//! PubSec.  This module is the write half for the common case: a full rewrite
//! encrypted with the Standard handler revision 6 (`/V 5 /R 6`, AES-256 in
//! CBC with a random file key) and a set of advisory permissions.  It is
//! deliberately not an incremental update: encryption touches every string
//! and stream in the object graph, so the complete file is rewritten.
//!
//! Passwords and the random file key are kept in memory only for the call.
//! The key buffer is scrubbed after `Document::encrypt` consumes it; the
//! encryption dictionary and trailer `/ID` are written by the vendored lopdf
//! writer.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use torcular_syntax::lopdf::encryption::crypt_filters::{Aes256CryptFilter, CryptFilter};
use torcular_syntax::lopdf::{
    Document, EncryptionState, EncryptionVersion, Object, Permissions, StringFormat,
};
use torcular_syntax::PdfFile;

/// Advisory viewer permissions stored in the `/Encrypt` dictionary.
///
/// These flags are a signal to cooperating viewers, not an access-control
/// guarantee: a PDF password protects content only as far as the viewer
/// enforces it, and the file key is recoverable with the user or owner
/// password.  The PDF 2.0 accessibility bit is always kept set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtectPermissions {
    pub allow_printing: bool,
    pub allow_high_quality_printing: bool,
    pub allow_copying: bool,
    pub allow_modifying: bool,
    pub allow_annotations: bool,
    pub allow_form_filling: bool,
    pub allow_document_assembly: bool,
}

impl Default for ProtectPermissions {
    fn default() -> Self {
        Self {
            allow_printing: true,
            allow_high_quality_printing: true,
            allow_copying: true,
            allow_modifying: true,
            allow_annotations: true,
            allow_form_filling: true,
            allow_document_assembly: true,
        }
    }
}

impl ProtectPermissions {
    /// Every permission granted (the default).
    pub fn all() -> Self {
        Self::default()
    }

    /// No viewer permission granted except the mandatory accessibility bit.
    pub fn none() -> Self {
        Self {
            allow_printing: false,
            allow_high_quality_printing: false,
            allow_copying: false,
            allow_modifying: false,
            allow_annotations: false,
            allow_form_filling: false,
            allow_document_assembly: false,
        }
    }

    fn to_lopdf(self) -> Permissions {
        let mut permissions = Permissions::COPYABLE_FOR_ACCESSIBILITY;
        if self.allow_printing {
            permissions.insert(Permissions::PRINTABLE);
            if self.allow_high_quality_printing {
                permissions.insert(Permissions::PRINTABLE_IN_HIGH_QUALITY);
            }
        }
        if self.allow_copying {
            permissions.insert(Permissions::COPYABLE);
        }
        if self.allow_modifying {
            permissions.insert(Permissions::MODIFIABLE);
        }
        if self.allow_annotations {
            permissions.insert(Permissions::ANNOTABLE);
        }
        if self.allow_form_filling {
            permissions.insert(Permissions::FILLABLE);
        }
        if self.allow_document_assembly {
            permissions.insert(Permissions::ASSEMBLABLE);
        }
        permissions
    }
}

/// Options for [`protect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectOptions {
    /// Password required to open the document with user permissions.  May be
    /// empty only when `owner_password` is set (the document then opens
    /// without a password but the permission flags still apply).
    pub user_password: String,
    /// Password that unlocks full permissions.  Defaults to `user_password`
    /// when absent or empty.
    pub owner_password: Option<String>,
    /// Advisory permission flags.
    pub permissions: ProtectPermissions,
    /// Encrypt the document metadata stream as well (default true).
    pub encrypt_metadata: bool,
}

impl Default for ProtectOptions {
    fn default() -> Self {
        Self {
            user_password: String::new(),
            owner_password: None,
            permissions: ProtectPermissions::default(),
            encrypt_metadata: true,
        }
    }
}

/// Decrypt/re-encrypt settings shared by rewriting operations that can run
/// on protected input in one call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CryptoOptions {
    /// Password or owner password for decrypting an encrypted input.  Without
    /// it encrypted inputs are rejected.
    pub input_password: Option<String>,
    /// Re-encrypt the output with Standard AES-256; `None` writes plaintext
    /// bytes when the input was decrypted.
    pub protect: Option<ProtectOptions>,
}

/// What one [`protect`] call produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtectReport {
    pub input_bytes: usize,
    pub output_bytes: usize,
    /// Standard security handler version (`5` for PDF 2.0 AES-256).
    pub version: i64,
    /// Standard security handler revision (`6`).
    pub revision: i64,
    pub key_bits: usize,
    pub algorithm: String,
    pub encrypt_metadata: bool,
    pub permissions: ProtectPermissions,
}

/// A typed encryption failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtectError {
    NotPdf,
    Parse(String),
    /// The input was already encrypted (unlock it first if it has a password).
    AlreadyEncrypted,
    /// Both passwords were empty.
    MissingPassword,
    Random(String),
    Encrypt(String),
    Serialize(String),
}

impl std::fmt::Display for ProtectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPdf => write!(f, "not a PDF file"),
            Self::Parse(message) => write!(f, "parse failed: {message}"),
            Self::AlreadyEncrypted => write!(f, "input is already encrypted"),
            Self::MissingPassword => write!(f, "a user or owner password is required"),
            Self::Random(message) => write!(f, "random generator failed: {message}"),
            Self::Encrypt(message) => write!(f, "encryption failed: {message}"),
            Self::Serialize(message) => write!(f, "serialise failed: {message}"),
        }
    }
}

impl std::error::Error for ProtectError {}

/// Encrypts `file` with the PDF 2.0 Standard security handler (AES-256) and
/// returns the rewritten bytes plus a report.  Encrypted input is rejected;
/// the caller can decrypt and rewrite first if they need to change passwords.
pub fn protect(
    file: &PdfFile,
    options: &ProtectOptions,
) -> Result<(Vec<u8>, ProtectReport), ProtectError> {
    if file.version.is_none() {
        return Err(ProtectError::NotPdf);
    }
    if file.was_encrypted().unwrap_or(false) {
        return Err(ProtectError::AlreadyEncrypted);
    }
    let document = file.document().map_err(|error| {
        let message = error.to_string();
        if message.to_ascii_lowercase().contains("password") {
            ProtectError::AlreadyEncrypted
        } else {
            ProtectError::Parse(message)
        }
    })?;
    if document.is_encrypted() || document.was_encrypted() {
        return Err(ProtectError::AlreadyEncrypted);
    }
    protect_document(document, file.bytes.len(), options)
}

/// Encrypts an already-decrypted document graph.  Used by hosts that opened
/// an encrypted file with a password/key and want to re-protect it with new
/// passwords or permissions without writing an intermediate clear PDF.
pub fn protect_document(
    mut document: Document,
    input_bytes: usize,
    options: &ProtectOptions,
) -> Result<(Vec<u8>, ProtectReport), ProtectError> {
    if document.is_encrypted() {
        return Err(ProtectError::AlreadyEncrypted);
    }
    let owner_password = options
        .owner_password
        .as_deref()
        .filter(|password| !password.is_empty())
        .unwrap_or(&options.user_password);
    if options.user_password.is_empty() && owner_password.is_empty() {
        return Err(ProtectError::MissingPassword);
    }

    let mut file_key = [0u8; 32];
    getrandom::fill(&mut file_key).map_err(|error| ProtectError::Random(error.to_string()))?;
    if !document.trailer.has(b"ID") {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|error| ProtectError::Random(error.to_string()))?;
        let object = Object::String(id.to_vec().into(), StringFormat::Hexadecimal);
        document
            .trailer
            .set("ID", Object::Array(vec![object.clone(), object]));
    }

    let mut crypt_filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::new();
    crypt_filters.insert(b"StdCF".to_vec(), Arc::new(Aes256CryptFilter));
    let state = EncryptionState::try_from(EncryptionVersion::V5 {
        encrypt_metadata: options.encrypt_metadata,
        crypt_filters,
        file_encryption_key: &file_key,
        stream_filter: b"StdCF".to_vec(),
        string_filter: b"StdCF".to_vec(),
        owner_password,
        user_password: &options.user_password,
        permissions: options.permissions.to_lopdf(),
    })
    .map_err(|error| ProtectError::Encrypt(error.to_string()))?;
    let version = state.version();
    let revision = state.revision();
    let key_bits = state.key_length().unwrap_or(256);

    document.version = "2.0".to_string();
    document
        .encrypt(&state)
        .map_err(|error| ProtectError::Encrypt(error.to_string()))?;
    file_key.fill(0);
    std::hint::black_box(&file_key);

    let mut output = Vec::new();
    document
        .save_to(&mut output)
        .map_err(|error| ProtectError::Serialize(error.to_string()))?;
    let report = ProtectReport {
        input_bytes,
        output_bytes: output.len(),
        version,
        revision,
        key_bits,
        algorithm: "AES-256".to_string(),
        encrypt_metadata: options.encrypt_metadata,
        permissions: options.permissions,
    };
    Ok((output, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Stream};

    fn plain_fixture() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT 12 Tf 72 720 Td (secret text) Tj ET".to_vec(),
        ));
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
        let info_id = document.add_object(dictionary! {
            "Title" => Object::String(
                b"Encrypted title".to_vec().into(),
                StringFormat::Literal,
            ),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        document.trailer.set("Info", Object::Reference(info_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("serialise fixture");
        bytes
    }

    #[test]
    fn default_permissions_match_all_lopdf_bits() {
        assert_eq!(ProtectPermissions::default().to_lopdf(), Permissions::all());
        assert_eq!(ProtectPermissions::all(), ProtectPermissions::default());
    }

    #[test]
    fn high_quality_printing_requires_printing() {
        let permissions = ProtectPermissions {
            allow_printing: false,
            allow_high_quality_printing: true,
            ..ProtectPermissions::default()
        };
        let flags = permissions.to_lopdf();
        assert!(!flags.contains(Permissions::PRINTABLE));
        assert!(!flags.contains(Permissions::PRINTABLE_IN_HIGH_QUALITY));
        assert!(flags.contains(Permissions::COPYABLE_FOR_ACCESSIBILITY));
    }

    #[test]
    fn protect_round_trips_with_user_password_and_permissions() {
        let input = plain_fixture();
        let file = PdfFile::from_bytes(input.clone());
        let options = ProtectOptions {
            user_password: "user-secret".to_string(),
            owner_password: Some("owner-secret".to_string()),
            permissions: ProtectPermissions {
                allow_printing: true,
                allow_high_quality_printing: false,
                allow_copying: false,
                allow_modifying: false,
                allow_annotations: false,
                allow_form_filling: true,
                allow_document_assembly: false,
            },
            encrypt_metadata: true,
        };
        let (output, report) = protect(&file, &options).expect("protect");
        assert_eq!(report.input_bytes, input.len());
        assert_eq!(report.output_bytes, output.len());
        assert_eq!(report.version, 5);
        assert_eq!(report.revision, 6);
        assert_eq!(report.key_bits, 256);
        assert_eq!(report.algorithm, "AES-256");
        assert!(report.encrypt_metadata);
        assert_eq!(report.permissions, options.permissions);
        assert_ne!(output, input);

        let protected = PdfFile::from_bytes(output.clone());
        assert!(protected.was_encrypted().expect("inspect encryption"));
        assert!(protected.is_encrypted().expect("inspect encryption"));
        assert!(protected.document_with_password(None).is_err());
        let unlocked = protected
            .document_with_password(Some("user-secret"))
            .expect("user password decrypts");
        assert!(unlocked.was_encrypted());
        let state = unlocked.encryption_state.as_ref().expect("state kept");
        assert_eq!(state.version(), 5);
        assert_eq!(state.revision(), 6);
        assert_eq!(state.key_length(), Some(256));
        assert!(state.permissions().contains(Permissions::PRINTABLE));
        assert!(!state
            .permissions()
            .contains(Permissions::PRINTABLE_IN_HIGH_QUALITY));
        assert!(!state.permissions().contains(Permissions::COPYABLE));
        assert!(state.permissions().contains(Permissions::FILLABLE));
        assert_eq!(unlocked.get_pages().len(), 1);
        let page_id = *unlocked.get_pages().get(&1).unwrap();
        assert!(unlocked
            .get_page_content(page_id)
            .starts_with(b"BT 12 Tf 72 720 Td (secret text) Tj ET"));
        let info = unlocked
            .trailer
            .get(b"Info")
            .ok()
            .and_then(|object| object.as_reference().ok())
            .and_then(|id| unlocked.get_object(id).ok())
            .and_then(|object| object.as_dict().ok())
            .expect("info dictionary");
        assert_eq!(
            torcular_syntax::lopdf::decode_text_string(info.get(b"Title").unwrap()).expect("title"),
            "Encrypted title"
        );

        let owner_unlocked = protected
            .document_with_password(Some("owner-secret"))
            .expect("owner password decrypts");
        assert!(owner_unlocked
            .encryption_state
            .as_ref()
            .unwrap()
            .is_owner_authenticated());
    }

    #[test]
    fn empty_user_password_with_owner_password_opens_without_a_password() {
        let input = plain_fixture();
        let file = PdfFile::from_bytes(input);
        let options = ProtectOptions {
            user_password: String::new(),
            owner_password: Some("owner-only".to_string()),
            permissions: ProtectPermissions::none(),
            encrypt_metadata: false,
        };
        let (output, _) = protect(&file, &options).expect("protect");
        let protected = PdfFile::from_bytes(output);
        assert!(protected.was_encrypted().expect("encrypted"));
        let unlocked = protected.document().expect("empty user password");
        assert!(unlocked.was_encrypted());
        let state = unlocked.encryption_state.as_ref().unwrap();
        assert!(!state.encrypt_metadata());
        assert!(!state.permissions().contains(Permissions::PRINTABLE));
        assert!(!state.permissions().contains(Permissions::FILLABLE));
        assert!(state
            .permissions()
            .contains(Permissions::COPYABLE_FOR_ACCESSIBILITY));
    }

    #[test]
    fn missing_passwords_and_encrypted_input_are_rejected() {
        let input = plain_fixture();
        let file = PdfFile::from_bytes(input.clone());
        let error = protect(&file, &ProtectOptions::default()).expect_err("no password");
        assert_eq!(error, ProtectError::MissingPassword);

        let (protected, _) = protect(
            &file,
            &ProtectOptions {
                user_password: "pw".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect("protect");
        let protected_file = PdfFile::from_bytes(protected);
        let error = protect(
            &protected_file,
            &ProtectOptions {
                user_password: "pw".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect_err("already encrypted");
        assert_eq!(error, ProtectError::AlreadyEncrypted);
    }
    #[test]
    fn decrypt_then_protect_changes_the_password() {
        let input = plain_fixture();
        let first = ProtectOptions {
            user_password: "old-user".to_string(),
            owner_password: Some("old-owner".to_string()),
            ..ProtectOptions::default()
        };
        let (encrypted, _) =
            protect(&PdfFile::from_bytes(input.clone()), &first).expect("first protect");
        let unlocked = PdfFile::from_bytes(encrypted.clone())
            .document_with_password(Some("old-user"))
            .expect("decrypt old");
        assert!(!unlocked.is_encrypted());
        let second = ProtectOptions {
            user_password: "new-user".to_string(),
            owner_password: Some("new-owner".to_string()),
            permissions: ProtectPermissions {
                allow_printing: false,
                allow_copying: false,
                ..ProtectPermissions::default()
            },
            encrypt_metadata: true,
        };
        let (reprotected, report) =
            protect_document(unlocked, encrypted.len(), &second).expect("re-protect");
        assert_eq!(report.input_bytes, encrypted.len());
        let reopened = PdfFile::from_bytes(reprotected);
        assert!(reopened.was_encrypted().unwrap());
        assert!(reopened.document_with_password(Some("old-user")).is_err());
        let new_unlocked = reopened
            .document_with_password(Some("new-user"))
            .expect("new user password");
        let state = new_unlocked.encryption_state.as_ref().expect("state");
        assert!(!state.permissions().contains(Permissions::PRINTABLE));
        assert!(!state.permissions().contains(Permissions::COPYABLE));
        let page_id = *new_unlocked.get_pages().get(&1).unwrap();
        assert!(new_unlocked
            .get_page_content(page_id)
            .starts_with(b"BT 12 Tf 72 720 Td (secret text) Tj ET"));
    }

}
