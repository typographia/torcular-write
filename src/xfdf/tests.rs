use super::*;
use torcular_content::forms::{FieldActions, FormField};
use torcular_syntax::lopdf::{dictionary, Document as LopdfDocument, Stream};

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

fn sample_document() -> torcular_syntax::Document {
    let mut doc = LopdfDocument::new();
    let pages_id = doc.new_object_id();
    let page_id = doc.new_object_id();
    let content = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
    doc.objects.insert(
        page_id,
        Object::Dictionary(dictionary! {
            "Type" => Object::Name(b"Page".to_vec().into()),
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content),
        }),
    );
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => Object::Name(b"Pages".to_vec().into()),
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => Object::Integer(1),
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => Object::Name(b"Catalog".to_vec().into()),
        "Pages" => Object::Reference(pages_id),
    });
    doc.trailer.set("Root", catalog_id);
    doc
}

fn sample_annotation(subtype: AnnotSubtype, name: &str) -> ParsedAnnotation {
    let mut annotation = ParsedAnnotation {
        page: 1,
        subtype,
        rect: [10.0, 20.0, 120.0, 80.0],
        name: Some(name.to_string()),
        author: Some("Ada".to_string()),
        subject: Some("Review".to_string()),
        contents: Some("A & B < C".to_string()),
        color: Some([1.0, 0.0, 0.0]),
        opacity: Some(0.5),
        flags: Some(4),
        border_width: Some(1.5),
        border_style: Some("dashed".to_string()),
        ..ParsedAnnotation::default()
    };
    match subtype {
        AnnotSubtype::Highlight | AnnotSubtype::Underline | AnnotSubtype::StrikeOut | AnnotSubtype::Squiggly => {
            annotation.quad_points = vec![
                [10.0, 80.0],
                [120.0, 80.0],
                [10.0, 20.0],
                [120.0, 20.0],
            ];
        }
        AnnotSubtype::Line => {
            annotation.line = Some([10.0, 20.0, 120.0, 80.0]);
            annotation.line_endings = Some(["None".to_string(), "OpenArrow".to_string()]);
        }
        AnnotSubtype::Polygon | AnnotSubtype::PolyLine => {
            annotation.vertices = vec![[10.0, 20.0], [60.0, 80.0], [120.0, 20.0]];
        }
        AnnotSubtype::Ink => {
            annotation.strokes = vec![
                vec![[10.0, 20.0], [40.0, 60.0]],
                vec![[60.0, 20.0], [120.0, 80.0]],
            ];
        }
        AnnotSubtype::Link => {
            annotation.uri = Some("https://example.com/a?b=1&c=2".to_string());
        }
        AnnotSubtype::Text => {
            annotation.icon = Some("Comment".to_string());
        }
        AnnotSubtype::Stamp => {
            annotation.icon = Some("Approved".to_string());
        }
        AnnotSubtype::FreeText => {
            annotation.color = Some([1.0, 1.0, 0.0]);
            annotation.fill_color = Some([1.0, 1.0, 0.0]);
            annotation.border_color = Some([0.0, 0.0, 1.0]);
            annotation.text_color = Some([0.0, 0.0, 0.0]);
            annotation.font_size = Some(14.0);
            annotation.alignment = Some(1);
            annotation.default_appearance = Some("/Helv 14 Tf 0 0 0 rg".to_string());
        }
        _ => {}
    }
    annotation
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

#[test]
fn field_only_document_export_is_byte_identical_to_export() {
    let fields = vec![
        text_field("first", Some("alpha")),
        text_field("second", Some("beta")),
    ];
    let empty: [torcular_content::Annotation; 0] = [];
    assert_eq!(export_document(&fields, &empty), export(&fields));
    assert_eq!(export_document(&fields, &[]), export(&fields));
    assert!(!export_document(&fields, &[]).contains("<annots"));
}

#[test]
fn export_document_emits_fields_and_every_supported_annot_subtype() {
    let fields = vec![text_field("first", Some("alpha"))];
    let subtypes = [
        AnnotSubtype::Text,
        AnnotSubtype::Link,
        AnnotSubtype::Highlight,
        AnnotSubtype::Underline,
        AnnotSubtype::StrikeOut,
        AnnotSubtype::Squiggly,
        AnnotSubtype::Square,
        AnnotSubtype::Circle,
        AnnotSubtype::Line,
        AnnotSubtype::Polygon,
        AnnotSubtype::PolyLine,
        AnnotSubtype::Ink,
        AnnotSubtype::Caret,
        AnnotSubtype::Stamp,
        AnnotSubtype::FreeText,
    ];
    let annotations: Vec<torcular_content::Annotation> = subtypes
        .iter()
        .enumerate()
        .map(|(index, subtype)| sample_annotation(*subtype, &format!("a{index}")).to_content())
        .collect();
    let xml = export_document(&fields, &annotations);
    assert!(xml.contains("<fields>"), "{xml}");
    assert!(xml.contains("<value>alpha</value>"), "{xml}");
    assert!(xml.contains("<annots>"), "{xml}");
    for tag in [
        "<text ",
        "<link ",
        "<highlight ",
        "<underline ",
        "<strikeout ",
        "<squiggly ",
        "<square ",
        "<circle ",
        "<line ",
        "<polygon ",
        "<polyline ",
        "<ink ",
        "<caret ",
        "<stamp ",
        "<freetext ",
    ] {
        assert!(xml.contains(tag), "missing {tag}: {xml}");
    }
    assert!(xml.contains("page=\"0\""), "{xml}");
    assert!(xml.contains("rect=\"10,20,120,80\""), "{xml}");
    assert!(xml.contains("name=\"a0\""), "{xml}");
    assert!(xml.contains("title=\"Ada\""), "{xml}");
    assert!(xml.contains("subject=\"Review\""), "{xml}");
    assert!(xml.contains("contents=\"A &amp; B &lt; C\""), "{xml}");
    assert!(xml.contains("<contents>A &amp; B &lt; C</contents>"), "{xml}");
    assert!(xml.contains("color=\"#ff0000\""), "{xml}");
    assert!(xml.contains("opacity=\"0.5\""), "{xml}");
    assert!(xml.contains("flags=\"4\""), "{xml}");
    assert!(xml.contains("coords=\"10,80,120,80,10,20,120,20\""), "{xml}");
    assert!(xml.contains("quadpoints=\"10,80,120,80,10,20,120,20\""), "{xml}");
    assert!(xml.contains("line=\"10,20,120,80\""), "{xml}");
    assert!(xml.contains("vertices=\"10,20;60,80;120,20\""), "{xml}");
    assert!(xml.contains("<vertices>10,20;60,80;120,20</vertices>"), "{xml}");
    assert!(xml.contains("<inklist>"), "{xml}");
    assert!(xml.contains("<gesture>10,20;40,60</gesture>"), "{xml}");
    assert!(xml.contains("url=\"https://example.com/a?b=1&amp;c=2\""), "{xml}");
    assert!(xml.contains("font-size=\"14\""), "{xml}");
    assert!(xml.contains("alignment=\"1\""), "{xml}");
    assert!(xml.contains("da=\"/Helv 14 Tf 0 0 0 rg\""), "{xml}");
    assert!(xml.contains("<defaultappearance>/Helv 14 Tf 0 0 0 rg</defaultappearance>"), "{xml}");
    let parsed = parse_document(&xml).unwrap();
    assert_eq!(parsed.fields.len(), 1);
    assert_eq!(parsed.annotations.len(), annotations.len());
    for (expected, actual) in annotations.iter().zip(&parsed.annotations) {
        assert_eq!(actual.subtype, expected.subtype);
        assert_eq!(actual.page, 1);
        assert_eq!(actual.name, expected.name);
        assert_eq!(actual.author, expected.author);
        assert_eq!(actual.subject, expected.subject);
        assert_eq!(actual.contents, expected.contents);
        assert_eq!(actual.opacity, expected.opacity);
        assert_eq!(actual.flags, expected.flags);
        assert_eq!(actual.quad_points, expected.quad_points);
        assert_eq!(actual.line, expected.line);
        assert_eq!(actual.vertices, expected.vertices);
        assert_eq!(actual.line_endings, expected.line_endings);
        assert_eq!(actual.strokes, expected.strokes);
        assert_eq!(actual.uri, expected.uri);
        assert_eq!(actual.icon, expected.icon);
        assert_eq!(actual.text_color, expected.text_color);
        assert_eq!(actual.font_size, expected.font_size);
        assert_eq!(actual.alignment, expected.alignment);
        assert_eq!(actual.border_color, expected.border_color);
    }
}

#[test]
fn parse_document_accepts_tolerant_forms_and_ignores_unsupported() {
    let xml = r##"<?xml version="1.0"?>
        <xfdf xmlns="http://ns.adobe.com/xfdf/">
          <fields>
            <field name="nested">
              <value>keep &lt;me&gt;</value>
            </field>
          </fields>
          <annots>
            <highlight page="1" rect="10,20,30,40" coords="10 40, 30 40, 10 20, 30 20"
              color="#f00" opacity="50%" flags="0x2,print" width="2.5" style="D">
              <contents>marked</contents>
            </highlight>
            <line page="0" rect="0,0,50,25" start="1,2" end="3,4" color="255,0,0" flags="true"/>
            <polygon page="0" rect="1,2,5,6" vertices="1,2;3,4;5,6" interior-color="rgb(0,255,0)"/>
            <ink page="0" rect="1,2,5,6" color="0,0,255,0">
              <inklist>
                <gesture>1,2;3,4</gesture>
                <gesture>5,6 7,8</gesture>
              </inklist>
            </ink>
            <freetext page="0" rect="10,10,90,40" defaultappearance="/Helv 14 Tf 1 0 0 rg"
              alignment="1" font-size="14">x</freetext>
            <link page="0" rect="5,5,15,15" url="https://example.com"/>
            <widget page="0" rect="1,1,2,2"/>
          </annots>
        </xfdf>"##;
    let parsed = parse_document(xml).unwrap();
    assert_eq!(
        parsed.fields,
        vec![FieldValue {
            name: "nested".to_string(),
            value: "keep <me>".to_string(),
        }]
    );
    assert_eq!(parsed.annotations.len(), 6);
    let highlight = &parsed.annotations[0];
    assert_eq!(highlight.subtype, "Highlight");
    assert_eq!(highlight.page, 2);
    assert_eq!(
        highlight
            .rect
            .map(|rect| (rect.left, rect.bottom, rect.right, rect.top)),
        Some((10_000_000, 20_000_000, 30_000_000, 40_000_000))
    );
    assert_eq!(highlight.color, Some([1.0, 0.0, 0.0]));
    assert_eq!(highlight.opacity, Some(0.5));
    assert_eq!(highlight.flags, 2 | 4);
    assert_eq!(highlight.border_width, Some(2.5));
    assert_eq!(highlight.border_style.as_deref(), Some("dashed"));
    assert_eq!(highlight.contents.as_deref(), Some("marked"));
    assert_eq!(highlight.quad_points.len(), 4);
    let line = &parsed.annotations[1];
    assert_eq!(line.line, Some([1.0, 2.0, 3.0, 4.0]));
    assert_eq!(line.color, Some([1.0, 0.0, 0.0]));
    assert_eq!(line.flags, 4);
    let polygon = &parsed.annotations[2];
    assert_eq!(polygon.vertices, vec![[1.0, 2.0], [3.0, 4.0], [5.0, 6.0]]);
    assert_eq!(polygon.fill_color, Some([0.0, 1.0, 0.0]));
    let ink = &parsed.annotations[3];
    assert_eq!(
        ink.strokes,
        vec![
            vec![[1.0, 2.0], [3.0, 4.0]],
            vec![[5.0, 6.0], [7.0, 8.0]]
        ]
    );
    let freetext = &parsed.annotations[4];
    assert_eq!(freetext.font_size, Some(14.0));
    assert_eq!(freetext.text_color, Some([1.0, 0.0, 0.0]));
    assert_eq!(freetext.alignment, Some(1));
    assert_eq!(
        parsed.annotations[5].uri.as_deref(),
        Some("https://example.com")
    );
    assert!(parse_document("<xfdf><fields><field name=\"a\"></fields></xfdf>").is_err());
}

#[test]
fn apply_annotations_creates_updates_and_avoids_duplicates_by_name() {
    let mut document = sample_document();
    let annotations: Vec<torcular_content::Annotation> = [
        (AnnotSubtype::Highlight, "hl"),
        (AnnotSubtype::Square, "sq"),
        (AnnotSubtype::Line, "ln"),
        (AnnotSubtype::Polygon, "pg"),
        (AnnotSubtype::PolyLine, "pl"),
        (AnnotSubtype::Ink, "ink"),
        (AnnotSubtype::Caret, "caret"),
        (AnnotSubtype::Stamp, "stamp"),
        (AnnotSubtype::FreeText, "ft"),
        (AnnotSubtype::Link, "link"),
        (AnnotSubtype::Text, "txt"),
    ]
    .into_iter()
    .map(|(subtype, name)| sample_annotation(subtype, name).to_content())
    .collect();
    apply_annotations(&mut document, &annotations).unwrap();
    let stored = torcular_content::document_annotations(&document);
    assert_eq!(stored.len(), annotations.len());
    assert_eq!(
        stored
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some("hl"))
            .unwrap()
            .rect
            .map(|rect| (rect.left, rect.bottom, rect.right, rect.top)),
        Some((10_000_000, 20_000_000, 120_000_000, 80_000_000))
    );
    assert_eq!(
        stored
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some("ln"))
            .unwrap()
            .line,
        Some([10.0, 20.0, 120.0, 80.0])
    );
    assert_eq!(
        stored
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some("pg"))
            .unwrap()
            .vertices,
        vec![[10.0, 20.0], [60.0, 80.0], [120.0, 20.0]]
    );
    assert_eq!(
        stored
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some("ink"))
            .unwrap()
            .strokes,
        vec![
            vec![[10.0, 20.0], [40.0, 60.0]],
            vec![[60.0, 20.0], [120.0, 80.0]]
        ]
    );
    let free = stored
        .iter()
        .find(|annotation| annotation.name.as_deref() == Some("ft"))
        .unwrap();
    assert_eq!(free.font_size, Some(14.0));
    assert_eq!(free.alignment, Some(1));
    assert_eq!(free.contents.as_deref(), Some("A & B < C"));
    assert_eq!(
        stored
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some("link"))
            .unwrap()
            .uri
            .as_deref(),
        Some("https://example.com/a?b=1&c=2")
    );

    // Exporting the document and importing the same XML updates in place.
    let exported = export_document(&[], &stored);
    let parsed = parse_document(&exported).unwrap();
    assert_eq!(parsed.annotations.len(), annotations.len());
    apply_annotations(&mut document, &parsed.annotations).unwrap();
    assert_eq!(
        torcular_content::document_annotations(&document).len(),
        annotations.len()
    );

    // Changing content/geometry updates the matched annotation and its AP.
    let mut changed = parsed.annotations.clone();
    let hl = changed
        .iter_mut()
        .find(|annotation| annotation.name.as_deref() == Some("hl"))
        .unwrap();
    hl.contents = Some("changed".to_string());
    hl.color = Some([0.0, 1.0, 0.0]);
    hl.quad_points = vec![
        [15_000_000, 85_000_000],
        [115_000_000, 85_000_000],
        [15_000_000, 25_000_000],
        [115_000_000, 25_000_000],
    ];
    apply_annotations(&mut document, &changed).unwrap();
    let stored = torcular_content::document_annotations(&document);
    assert_eq!(stored.len(), annotations.len());
    let hl = stored
        .iter()
        .find(|annotation| annotation.name.as_deref() == Some("hl"))
        .unwrap();
    assert_eq!(hl.contents.as_deref(), Some("changed"));
    assert_eq!(hl.color, Some([0.0, 1.0, 0.0]));

    // A supported annotation without /NM cannot be matched: it creates a
    // new annotation on each import (documented limitation).
    let mut unnamed = sample_annotation(AnnotSubtype::Square, "ignored").to_content();
    unnamed.name = None;
    let before = stored.len();
    apply_annotations(&mut document, &[unnamed.clone()]).unwrap();
    apply_annotations(&mut document, &[unnamed]).unwrap();
    assert_eq!(
        torcular_content::document_annotations(&document).len(),
        before + 2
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
