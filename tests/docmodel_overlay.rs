#![cfg(feature = "docmodel")]

use torcular_docmodel::{
    LayoutBox, Placeholder, PlaceholderKind, Policy, Rect, SourceRef, TaggedText, TransDoc,
    TransUnit, UnitKind, UnitStatus,
};
use torcular_write::docmodel_overlay::{overlays_from_transdoc, UnitPlacement};
use torcular_docmodel::LinePlacement;

fn unit(id: u32, target: Option<TaggedText>, mcid: Option<u32>) -> TransUnit {
    TransUnit {
        id,
        page: 3,
        regions: vec![10],
        node: Some(42),
        kind: UnitKind::Paragraph,
        size: 12.0,
        source: TaggedText::default(),
        target,
        style: Default::default(),
        constraints: LayoutBox {
            rect: Rect::new(10.0, 20.0, 110.0, 80.0),
            ..LayoutBox::default()
        },
        status: UnitStatus::Translated,
        continuation: None,
        policy: Policy::default(),
        provenance: vec![SourceRef {
            mcid,
            ..SourceRef::default()
        }],
        word_slots: Vec::new(),
        cell: None,
        breadcrumbs: Vec::new(),
        token_estimate: Some(2),
    }
}

#[test]
fn translated_units_become_overlay_items_and_placements_override_geometry() {
    let target = TaggedText {
        plain: "AB".into(),
        placeholders: vec![Placeholder {
            id: 1,
            kind: PlaceholderKind::Formula,
            text: "x".into(),
            offset: 1,
            source: SourceRef::default(),
        }],
        ..TaggedText::default()
    };
    let trans = TransDoc {
        units: vec![unit(1, Some(target), Some(7)), unit(2, None, None)],
        grids: Vec::new(),
        pairs: Vec::new(),
        target_language: Some("zh".into()),
    };

    let items = overlays_from_transdoc(&trans, &[]);
    assert_eq!(items.len(), 1, "untranslated units are skipped");
    assert_eq!(items[0].page, 3);
    assert_eq!(items[0].x, 10.0);
    assert_eq!(items[0].y, 80.0 - 12.0);
    assert_eq!(items[0].size, 12.0);
    assert_eq!(items[0].text, "AxB");
    assert_eq!(items[0].mcid, Some(7));

    let placed = overlays_from_transdoc(
        &trans,
        &[UnitPlacement {
            unit: 1,
            page: 4,
            x: 22.0,
            y: 33.0,
            size: 9.0,
            lines: Vec::new(),
        }],
    );
    assert_eq!(placed[0].page, 4);
    assert_eq!(placed[0].x, 22.0);
    assert_eq!(placed[0].y, 33.0);
    assert_eq!(placed[0].size, 9.0);
}

#[test]
fn line_placements_emit_one_overlay_per_line() {
    let trans = TransDoc {
        units: vec![unit(
            1,
            Some(TaggedText {
                plain: "AB".into(),
                ..TaggedText::default()
            }),
            Some(7),
        )],
        grids: Vec::new(),
        pairs: Vec::new(),
        target_language: Some("zh".into()),
    };
    let placed = overlays_from_transdoc(
        &trans,
        &[UnitPlacement {
            unit: 1,
            page: 4,
            x: 0.0,
            y: 0.0,
            size: 9.0,
            lines: vec![
                LinePlacement {
                    text: "A".into(),
                    x: 10.0,
                    y: 30.0,
                    size: 9.0,
                },
                LinePlacement {
                    text: "B".into(),
                    x: 10.0,
                    y: 20.0,
                    size: 9.0,
                },
            ],
        }],
    );
    assert_eq!(placed.len(), 2);
    assert_eq!(placed[0].text, "A");
    assert_eq!(placed[1].text, "B");
    assert_eq!(placed[0].mcid, Some(7));
    assert_eq!(placed[1].mcid, None);
    assert_eq!(placed[1].y, 20.0);
}

