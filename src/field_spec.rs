//! Shared JSON form-field edit spec (`fields` mutations + `values`).
//!
//! Schema follows the QuickJS action mutation records so a host can reuse the
//! same payload:
//!
//! ```json
//! {
//!   "fields": [
//!     { "name": "fresh", "add_field": { "field_type": "text", "page": 0,
//!       "rect": [20, 40, 220, 70] }, "flags": 0 },
//!     { "name": "note", "flags": 1, "rich_value": ["<b>new</b>"] },
//!     { "name": "old", "remove_field": true }
//!   ],
//!   "values": { "note": "new" }
//! }
//! ```
//!
//! `add_field.page` is zero-based, matching `doc.addField`.  A top-level array
//! is accepted as `fields` only.

use serde_json::Value;
use torcular_js::parse_mutation;
use torcular_syntax::PdfFile;

use crate::formfill::FieldValue;
use crate::WriteError;

/// Summary of a form-spec write.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FormEditReport {
    /// Field mutation entries applied.
    pub fields: usize,
    /// New fields created through `add_field`.
    pub added: usize,
    /// Fields removed through `remove_field`.
    pub removed: usize,
    /// Field value assignments applied.
    pub values: usize,
    /// Names of the fields touched by mutations, in spec order.
    pub names: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct FormSpec {
    pub values: Vec<FieldValue>,
    pub mutations: Vec<torcular_js::FieldMutation>,
    pub report: FormEditReport,
}

/// Parses the shared JSON form edit spec.
pub fn parse_form_spec(spec: &Value) -> Result<FormSpec, String> {
    let entries: Vec<&Value> = if let Some(array) = spec.as_array() {
        array.iter().collect()
    } else if let Some(object) = spec.as_object() {
        match object.get("fields") {
            Some(Value::Array(array)) => array.iter().collect(),
            Some(_) => return Err("fields must be an array".to_string()),
            None => Vec::new(),
        }
    } else {
        return Err("form edit spec must be an object or array".to_string());
    };
    let values = match spec.get("values") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let object = item
                    .as_object()
                    .ok_or_else(|| format!("values[{index}] must be an object"))?;
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| format!("values[{index}] needs a field name"))?;
                let value = object
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("values[{index}] needs a string value"))?;
                values.push(FieldValue {
                    name: name.to_string(),
                    value: value.to_string(),
                });
            }
            values
        }
        Some(Value::Object(map)) => {
            let mut values = Vec::with_capacity(map.len());
            for (name, value) in map {
                let value = value
                    .as_str()
                    .ok_or_else(|| format!("value for {name:?} must be a string"))?;
                values.push(FieldValue {
                    name: name.clone(),
                    value: value.to_string(),
                });
            }
            values
        }
        Some(_) => return Err("values must be an object or array".to_string()),
    };
    if entries.is_empty() && values.is_empty() && !spec.is_array() {
        return Err("form edit spec needs a fields array or values".to_string());
    }
    let mut mutations = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("fields[{index}] needs a field name"))?;
        let mutation = parse_mutation(entry)
            .ok_or_else(|| format!("fields[{index}] ({name}) is not a valid field mutation"))?;
        mutations.push(mutation);
    }
    let report = FormEditReport {
        fields: mutations.len(),
        added: mutations
            .iter()
            .filter(|mutation| mutation.add_field.is_some())
            .count(),
        removed: mutations
            .iter()
            .filter(|mutation| mutation.remove_field)
            .count(),
        values: values.len(),
        names: mutations
            .iter()
            .map(|mutation| mutation.name.clone())
            .collect(),
    };
    Ok(FormSpec {
        values,
        mutations,
        report,
    })
}

/// Applies the form edit spec and saves incrementally or fully, baking widget
/// appearances in the same transaction.
pub fn write_with_form_spec(
    input: &PdfFile,
    spec: &Value,
    flatten: bool,
    incremental: bool,
) -> Result<(Vec<u8>, FormEditReport), WriteError> {
    let parsed = parse_form_spec(spec).map_err(WriteError::Edit)?;
    let bytes = crate::form_mutate::write_with_form_state(
        input,
        &parsed.values,
        &parsed.mutations,
        flatten,
        incremental,
    )?;
    Ok((bytes, parsed.report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn form_fixture() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let field = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal("note"),
            "V" => Object::string_literal("old"),
            "Rect" => vec![10.into(), 10.into(), 110.into(), 30.into()],
            "P" => Object::Reference(pages_id),
        });
        let content = document.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content),
            "Annots" => vec![Object::Reference(field)],
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page)],
                "Count" => 1,
            }),
        );
        let acro = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field)],
            "DA" => Object::string_literal("/Helv 12 Tf 0 g"),
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acro),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("fixture");
        bytes
    }

    #[test]
    fn parses_fields_and_values_and_writes_them() {
        let bytes = form_fixture();
        let file = PdfFile::from_bytes(bytes);
        let spec = json!({
            "fields": [
                {"name": "note", "flags": 0, "user_name": "Note", "text_color": [1, 0, 0]},
                {"name": "fresh", "add_field": {"field_type": "text", "page": 0,
                    "rect": [20, 40, 220, 70]}, "flags": 0}
            ],
            "values": {"note": "updated"}
        });
        let (saved, report) = write_with_form_spec(&file, &spec, false, true).expect("write");
        assert_eq!(report.fields, 2);
        assert_eq!(report.added, 1);
        assert_eq!(report.removed, 0);
        assert_eq!(report.values, 1);
        assert_eq!(report.names, vec!["note".to_string(), "fresh".to_string()]);
        assert!(saved.starts_with(&file.bytes));
        let reopened = PdfFile::from_bytes(saved).document().expect("reopen");
        let fields = torcular_content::document_form_fields(&reopened);
        let note = fields.iter().find(|field| field.name == "note").unwrap();
        assert_eq!(note.value.as_deref(), Some("updated"));
        let fresh = fields.iter().find(|field| field.name == "fresh").unwrap();
        assert_eq!(fresh.field_type, torcular_content::forms::FieldType::Text);
    }

    #[test]
    fn rejects_malformed_specs_and_removes_fields() {
        let bytes = form_fixture();
        let file = PdfFile::from_bytes(bytes);
        let bad = json!({"fields": [{"flags": 1}]});
        assert!(parse_form_spec(&bad).is_err());
        assert!(parse_form_spec(&json!({"fields": "nope"})).is_err());
        assert!(parse_form_spec(&json!({"values": {"note": 1}})).is_err());

        let spec = json!([{"name": "note", "remove_field": true}]);
        let (saved, report) = write_with_form_spec(&file, &spec, false, false).expect("remove");
        assert_eq!(report.removed, 1);
        let reopened = PdfFile::from_bytes(saved).document().expect("reopen");
        assert!(torcular_content::document_form_fields(&reopened).is_empty());
    }
}
