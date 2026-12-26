//! XFDF form-data import/export.
//!
//! XFDF is the XML form of an AcroForm value set (Adobe's XML Forms Data
//! Format).  The reader can export every field it knows and re-import a value
//! set into a copy of the document; the actual filling, appearance generation
//! and flattening stay in [`crate::formfill`].

use quick_xml::Reader;
use quick_xml::events::Event;
use torcular_content::forms::{FieldType, FormField};

use crate::formfill::FieldValue;

/// Serialises the field values as XFDF.  Fields without a value (and buttons
/// with no current appearance state) are omitted; read-only fields are kept
/// because the value is still part of the document state.
pub fn export(fields: &[FormField]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">\n<fields>\n",
    );
    for field in fields {
        let values = field_values(field);
        if values.is_empty() {
            continue;
        }
        out.push_str("<field name=\"");
        escape_attr(&mut out, &field.name);
        out.push_str("\">");
        for value in values {
            out.push_str("<value>");
            escape_text(&mut out, value);
            out.push_str("</value>");
        }
        out.push_str("</field>\n");
    }
    out.push_str("</fields>\n</xfdf>\n");
    out
}

fn field_values(field: &FormField) -> Vec<&str> {
    if field.field_type == FieldType::Choice && field.choice_is_multi {
        let selected: Vec<&str> = field
            .selected_indices
            .iter()
            .filter_map(|index| field.options.get(*index).map(String::as_str))
            .collect();
        if !selected.is_empty() {
            return selected;
        }
    }
    if let Some(value) = field.value.as_deref() {
        return vec![value];
    }
    if field.field_type == FieldType::Button {
        // A radio group has one widget per choice: prefer the checked one,
        // not whichever widget happens to be first.
        let checked = field.widgets.iter().find_map(|widget| {
            widget
                .current_state
                .as_deref()
                .filter(|state| *state != "Off")
        });
        if let Some(state) = checked {
            return vec![state];
        }
        return field
            .widgets
            .iter()
            .find_map(|widget| widget.current_state.as_deref())
            .into_iter()
            .collect();
    }
    Vec::new()
}

/// Parses an XFDF field set.  Nested field names use the XFDF `name`
/// attribute verbatim; the first value of a multi-valued field wins because
/// the writer's choice fill takes one export value.
pub fn parse(xml: &str) -> Result<Vec<FieldValue>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut values = Vec::new();
    let mut field_name: Option<String> = None;
    let mut value: Option<String> = None;
    let mut in_value = false;
    loop {
        match reader.read_event().map_err(|error| error.to_string())? {
            Event::Start(event) => match event.local_name().as_ref() {
                "field" => {
                    field_name = attribute(&event, "name")?;
                    value = None;
                    in_value = false;
                }
                "value" => {
                    in_value = true;
                    value.get_or_insert_with(String::new);
                }
                _ => {}
            },
            Event::Text(event) => {
                if in_value {
                    let raw = event.into_inner();
                    let text =
                        quick_xml::escape::unescape(&raw).map_err(|error| error.to_string())?;
                    value.get_or_insert_with(String::new).push_str(&text);
                }
            }
            Event::CData(event) => {
                if in_value {
                    let text = event.into_inner();
                    value.get_or_insert_with(String::new).push_str(&text);
                }
            }
            Event::GeneralRef(event) => {
                if in_value {
                    let reference = event.into_inner();
                    if let Some(text) = resolve_reference(&reference) {
                        value.get_or_insert_with(String::new).push_str(&text);
                    }
                }
            }
            Event::End(event) => match event.local_name().as_ref() {
                "value" => in_value = false,
                "field" => {
                    if let (Some(name), Some(text)) = (field_name.take(), value.take()) {
                        if !name.is_empty() {
                            values.push(FieldValue { name, value: text });
                        }
                    }
                    in_value = false;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(values)
}

fn attribute(
    event: &quick_xml::events::BytesStart<'_>,
    wanted: &str,
) -> Result<Option<String>, String> {
    for attribute in event.attributes() {
        let attribute = attribute.map_err(|error| error.to_string())?;
        if attribute.key.local_name().as_ref() == wanted {
            return attribute
                .unescape_value()
                .map(|value| Some(value.into_owned()))
                .map_err(|error| error.to_string());
        }
    }
    Ok(None)
}

fn resolve_reference(reference: &str) -> Option<String> {
    match reference {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        _ => {
            let digits = reference.strip_prefix('#')?;
            let code = if let Some(hex) = digits.strip_prefix('x') {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse().ok()?
            };
            char::from_u32(code).map(|ch| ch.to_string())
        }
    }
}

fn escape_text(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_content::forms::{FieldActions, FieldType, FormField};

    fn text_field(name: &str, value: Option<&str>) -> FormField {
        FormField {
            name: name.to_string(),
            field_type: FieldType::Text,
            user_name: None,
            submit_name: None,
            border_width: None,
            border_style: None,
            text_color: None,
            fill_color: None,
            border_color: None,
            value: value.map(str::to_string),
            default_value: None,
            rich_text: None,
            options: Vec::new(),
            option_labels: Vec::new(),
            selected_indices: Vec::new(),
            top_index: 0,
            choice_is_combo: false,
            choice_is_multi: false,
            rect: None,
            page: None,
            widgets: Vec::new(),
            flags: 0,
            read_only: false,
            required: false,
            actions: FieldActions::default(),
            activate_action: None,
            object_id: None,
            default_appearance: None,
            alignment: None,
            max_len: None,
        }
    }

    #[test]
    fn export_escapes_and_parse_round_trips() {
        let fields = vec![text_field("name<&\"", Some("A & B < C"))];
        let xml = export(&fields);
        assert!(xml.contains("<field name=\"name&lt;&amp;&quot;\">"));
        assert!(xml.contains("<value>A &amp; B &lt; C</value>"));
        let parsed = parse(&xml).unwrap();
        assert_eq!(
            parsed,
            vec![FieldValue {
                name: "name<&\"".to_string(),
                value: "A & B < C".to_string(),
            }]
        );
    }

    #[test]
    #[ignore = "needs a corpus form; set TORCULAR_FORM_PDF"]
    fn form_fixture_round_trips_through_xfdf() {
        let path = std::env::var("TORCULAR_FORM_PDF").expect("set TORCULAR_FORM_PDF");
        let bytes = std::fs::read(path).expect("read form");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document().expect("parse form");
        let fields = torcular_content::document_form_fields(&document);
        let xml = export(&fields);
        let mut values = parse(&xml).expect("parse xfdf");
        assert!(!values.is_empty());
        let target = values
            .iter_mut()
            .find(|value| value.name == "T0")
            .expect("T0 field");
        target.value = "XFDF Test & More".to_string();
        let filled =
            crate::formfill::write_with_filled_form(&file, &values, false, false).expect("fill");
        let reopened = torcular_syntax::PdfFile::from_bytes(filled);
        let fields =
            torcular_content::document_form_fields(&reopened.document().expect("reparse form"));
        let t0 = fields
            .iter()
            .find(|field| field.name == "T0")
            .expect("T0 after fill");
        assert_eq!(t0.value.as_deref(), Some("XFDF Test & More"));
    }

    #[test]
    fn parse_reads_empty_values_as_clears_and_reads_entities() {
        let xml = r#"<?xml version="1.0"?>
            <xfdf xmlns="http://ns.adobe.com/xfdf/">
              <fields>
                <field name="empty"><value></value></field>
                <field name="a"><value>x &amp; y</value></field>
                <field name="b"><value>Yes</value></field>
              </fields>
            </xfdf>"#;
        let parsed = parse(xml).unwrap();
        assert_eq!(
            parsed,
            vec![
                FieldValue {
                    name: "empty".to_string(),
                    value: String::new()
                },
                FieldValue {
                    name: "a".to_string(),
                    value: "x & y".to_string()
                },
                FieldValue {
                    name: "b".to_string(),
                    value: "Yes".to_string()
                },
            ]
        );
    }
}
