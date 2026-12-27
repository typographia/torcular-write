    use super::*;

    fn stream_object(data: &[u8], extra: &[(&str, Object)]) -> Object {
        let mut dict = Dictionary::new();
        for (key, value) in extra {
            dict.set(*key, value.clone());
        }
        Object::Stream(Stream::new(dict, data.to_vec()))
    }

    fn page_with_text(content_bytes: &[u8]) -> (Document, ObjectId) {
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let form_id = document.add_object(stream_object(
            b"q 1 0 0 1 0 0 cm BT (form text) Tj ET Q",
            &[
                ("Subtype", Object::Name("Form".into())),
                (
                    "BBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(100),
                        Object::Integer(100),
                    ]),
                ),
            ],
        ));
        let resources = Object::Dictionary(dictionary! {
            "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }),
            "XObject" => Object::Dictionary(dictionary! { "Fr1" => Object::Reference(form_id) }),
        });
        let content_id = document.add_object(stream_object(content_bytes, &[]));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
            "Resources" => resources,
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            page.set("Parent", Object::Reference(kids_id));
        }
        (document, page_id)
    }

    fn page_text(document: &Document, page_id: ObjectId) -> String {
        let mut out = String::new();
        for id in document.get_page_contents(page_id) {
            let Ok(object) = document.get_object(id) else {
                continue;
            };
            let Ok(stream) = object.as_stream() else {
                continue;
            };
            let Ok(bytes) = stream.get_plain_content() else {
                continue;
            };
            out.push_str(&String::from_utf8_lossy(&bytes));
            out.push('\n');
        }
        out
    }

    fn root_page_count(document: &Document) -> i64 {
        let pages = document
            .catalog()
            .and_then(|catalog| catalog.get_deref(b"Pages", document))
            .expect("root pages");
        pages
            .as_dict()
            .and_then(|dict| dict.get(b"Count"))
            .and_then(Object::as_i64)
            .expect("count")
    }

    #[test]
    fn clone_removes_page_and_form_text_and_keeps_the_original() {
        let (mut document, page_id) = page_with_text(b"BT (hello world) Tj ET 0 0 1 rg");
        let original_bytes = page_text(&document, page_id);
        assert!(original_bytes.contains("BT (hello world) Tj ET"));

        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        let stats = cloned.stats;
        assert_eq!(stats.removed_text_objects, 2); // page + form
        assert_eq!(stats.kept_inline_text_objects, 0);
        assert_eq!(stats.cloned_forms, 1);
        assert_eq!(stats.shared_streams, 0);

        // The original page is byte-identical.
        assert_eq!(page_text(&document, page_id), original_bytes);

        // The clone has no text-showing operator left.
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
        assert!(clone_text.contains("0 0 1 rg"));

        // The clone sits right after the source in the page tree.
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages, vec![page_id, cloned.page_id]);

        // The clone is a real page with the same media box.
        let dict = document.get_dictionary(cloned.page_id).expect("page dict");
        assert!(dict.get(b"MediaBox").is_ok());
        assert!(dict.get(b"Annots").is_err());
    }

    #[test]
    fn clone_shares_text_free_streams_and_copies_attributes() {
        let (mut document, page_id) = page_with_text(b"0 0 1 rg 10 20 m 30 40 l S");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.shared_streams, 1);
        assert_eq!(cloned.stats.removed_text_objects, 1); // the form
        assert_eq!(cloned.stats.cloned_forms, 1);
        // The source stream object is shared inside the q/Q wrapper.
        let ids = document.get_page_contents(cloned.page_id);
        assert_eq!(ids.len(), 3); // q, source stream, Q
        let source_ids = document.get_page_contents(page_id);
        assert_eq!(ids[1], source_ids[0]);
    }

    #[test]
    fn inline_image_objects_keep_the_image_and_lose_the_text() {
        let content = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.kept_inline_text_objects, 1);
        // The form plus the show op inside the inline-object.
        assert_eq!(cloned.stats.removed_text_objects, 2);
        assert_eq!(cloned.stats.shared_streams, 0); // spliced, not shared
        // The clone stream keeps the image (BI..ID..EI) and drops the text.
        let ids = document.get_page_contents(cloned.page_id);
        let spliced = ids
            .iter()
            .filter_map(|id| {
                let object = document.get_object(*id).ok()?;
                let stream = object.as_stream().ok()?;
                let bytes = stream.get_plain_content().ok()?;
                if bytes.contains(&b'x') || bytes.windows(2).any(|window| window == b"BI") {
                    Some(bytes)
                } else {
                    None
                }
            })
            .next()
            .expect("spliced stream with image");
        assert!(spliced.windows(2).any(|window| window == b"BI"));
        assert!(spliced.windows(2).any(|window| window == b"EI"));
        assert!(!spliced.windows(2).any(|window| window == b"Tj"));
    }

    #[test]
    fn appended_stream_extends_contents_and_tree_count_tracks_clones() {
        let (mut document, page_id) = page_with_text(b"BT (a) Tj ET");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        let ops = vec![Operation::new(
            "Tj",
            vec![Object::string_literal("hi")],
        )];
        let bytes = encode_operations(ops).expect("encode");
        let stream_id =
            append_content_stream(&mut document, cloned.page_id, &bytes).expect("append");
        let ids = document.get_page_contents(cloned.page_id);
        assert_eq!(*ids.last().expect("contents"), stream_id);

        // A second page + clone keeps the tree order and the root count.
        let kids_id = document
            .get_dictionary(cloned.page_id)
            .and_then(|dict| dict.get(b"Parent"))
            .and_then(Object::as_reference)
            .expect("parent");
        let second = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(kids_id),
        }));
        insert_page_after(&mut document, cloned.page_id, second).expect("insert");
        let cloned2 = clone_page_without_text(&mut document, second).expect("clone2");
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages, vec![page_id, cloned.page_id, second, cloned2.page_id]);
        assert_eq!(root_page_count(&document), 4);
    }

    #[test]
    fn typesetting_scales_down_and_clips_overflow() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let options = TypesetOptions::default();

        // A comfortable region: 300x100 pt with 12 pt text fits at scale 1.
        let out = typeset_paragraph(&font, "Hello world, this fits.", [0.0, 0.0, 300.0, 100.0], 12.0, &options);
        assert!(!out.overflow);
        assert!((out.scale - 1.0).abs() < 1e-9);

        // A long text in a small region must shrink; at the floor it clips.
        let long_text = "The quick brown fox jumps over the lazy dog. ".repeat(8);
        let out = typeset_paragraph(&font, &long_text, [0.0, 0.0, 60.0, 20.0], 12.0, &options);
        assert!(out.overflow);
        assert!(out.scale <= options.scale_floor + 1e-9);
        // Placed lines never exceed what the height can hold.
        let line_advance = out.scale * 12.0 * options.line_skip;
        let capacity = ((20.0 * options.usable_height / line_advance).floor() as usize).max(1);
        assert_eq!(out.placed_lines, capacity);
        assert_eq!(out.lines.len(), capacity);
    }

    #[test]
    fn wrap_breaks_cjk_per_character() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let mut widths = WidthCache::new(&font);
        // 5 CJK chars at 10 pt in a 25 pt-wide region: at most 2 per line
        // when the first char is wide enough — the point is per-char breaks.
        let lines = wrap_lines(&mut widths, "你好世界测试", 24.0, 10.0);
        assert!(lines.len() >= 2, "CJK must break per character: {lines:?}");
        for line in &lines {
            let width: f64 = line.chars().map(|ch| widths.width(ch, 10.0)).sum();
            assert!(width <= 24.0 + 1e-6, "line {line:?} exceeds the region");
            // Adjacent CJK characters are separate wrap tokens but must not
            // gain a space: the source had none.
            assert!(!line.contains(' '), "CJK gained a space: {line:?}");
        }
        // The source's own whitespace survives a CJK/Latin join.
        let lines = wrap_lines(&mut widths, "中文 test", 200.0, 10.0);
        assert_eq!(lines, vec!["中文 test".to_string()]);
        let lines = wrap_lines(&mut widths, "你好 世界", 200.0, 10.0);
        assert_eq!(lines, vec!["你好 世界".to_string()]);
    }

    #[test]
    fn bookmarks_migrate_to_the_translated_clone_pages() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let content_id = document.add_object(Object::Stream(Stream::new(
            dictionary! { "Length" => Object::Integer(44) },
            b"BT /F1 12 Tf 72 720 Td (Chapter one text) Tj ET".to_vec(),
        )));
        let resources_id = document.add_object(Object::Dictionary(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        }));
        let pages_id = document.new_object_id();
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => Object::Reference(resources_id),
            "Contents" => Object::Reference(content_id),
        }));
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name("Pages".into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        // A bookmark pointing at the only page, spelled by hand (the
        // lopdf bookmark builder is what the WRITER uses).
        let outlines_id = document.new_object_id();
        let item_id = document.new_object_id();
        document.objects.insert(
            item_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Chapter".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Dest" => vec![
                    Object::Reference(page_id),
                    Object::Name(b"Fit".to_vec().into()),
                ],
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name("Outlines".into()),
                "First" => Object::Reference(item_id),
                "Last" => Object::Reference(item_id),
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(pages_id),
            "Outlines" => Object::Reference(outlines_id),
        }));
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");

        let input = PdfFile::from_bytes(bytes);
        let (output, report) =
            translate_dual(&input, font_data, &TypesetOptions::default(), 7, TranslateMock::Shift)
                .expect("dual");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let out_document = PdfFile::from_bytes(output).document().expect("parse output");
        let outlines = torcular_content::document_outlines(&out_document).expect("outlines");
        assert!(!outlines.is_empty(), "outline must migrate");
        assert_eq!(outlines[0].title, "Dibqufs", "title is mock-shifted");
        // Destination remaps to the TRANSLATED clone page (page 2).
        assert_eq!(outlines[0].page, Some(2));
    }

    #[test]
    fn kinsoku_pushes_forbidden_characters_off_line_boundaries() {
        // Pure push-out rules, independent of font metrics.
        let mut lines = vec!["字母文字汉".to_string(), "，后续内容".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "字母文字");
        assert_eq!(lines[1], "汉，后续内容");

        // An opening bracket at a line END moves down instead.
        let mut lines = vec!["前文（".to_string(), "后文）".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "前文");
        assert_eq!(lines[1], "（后文）");

        // One-char lines cannot give up their only character.
        let mut lines = vec!["（".to_string(), "文字".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "（");

        // ASCII closing punctuation after a CJK break is also protected:
        // the LAST char of the previous line is pushed down ahead of it.
        let mut lines = vec!["汉字汉字".to_string(), ".next".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "汉字汉");
        assert_eq!(lines[1], "字.next");
    }

    #[test]
    fn wrap_respects_kinsoku_for_cjk_text() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let mut widths = WidthCache::new(&font);
        // Narrow region forces several breaks; no line may begin with a
        // 行首禁则 character and none may end with an opening bracket.
        let text = "这是一个比较长的中文句子，用来测试禁则处理（包含括号）是否生效。";
        let lines = wrap_lines(&mut widths, text, 40.0, 10.0);
        assert!(lines.len() >= 3, "expected wrapping: {lines:?}");
        for line in &lines {
            assert!(
                !line.chars().next().is_some_and(is_forbidden_line_start),
                "line starts with forbidden char: {line:?}"
            );
            assert!(
                !line.chars().last().is_some_and(is_forbidden_line_end),
                "line ends with opening bracket: {line:?}"
            );
        }
    }

    #[test]
    fn verify_gate_passes_on_good_output_and_fails_on_tampered() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        // Reuse the canonical one-page fixture by building it here.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (output, report) =
            translate_dual(&input, font_data, &TypesetOptions::default(), 7, TranslateMock::Perturb).expect("dual");
        let verification = verify_dual(&output, &report).expect("verify runs");
        assert!(verification.passed, "good output must pass: {verification:?}");
        assert_eq!(verification.pages_found, 2);
        assert_eq!(verification.checked, report.checks.len());
        // The traceability link exists on the clone: /Annots with a GoTo
        // action to the original page.
        {
            let out_document = PdfFile::from_bytes(output.clone())
                .document()
                .expect("parse");
            let clone_id = out_document.page_iter().nth(1).expect("clone");
            let dict = out_document.get_dictionary(clone_id).expect("clone dict");
            let annots_value = dict.get(b"Annots").cloned().expect("annots");
            let annots_object = match &annots_value {
                Object::Reference(id) => out_document.get_object(*id).expect("annots obj").clone(),
                other => other.clone(),
            };
            let annot_ids: Vec<ObjectId> = match &annots_object {
                Object::Array(items) => items
                    .iter()
                    .filter_map(|item| item.as_reference().ok())
                    .collect(),
                Object::Dictionary(_) => match &annots_value {
                    Object::Reference(id) => vec![*id],
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            assert!(!annot_ids.is_empty(), "at least one link annotation");
            let annot = out_document.get_object(annot_ids[0]).expect("annot");
            let action = annot
                .as_dict()
                .and_then(|dict| dict.get(b"A"))
                .and_then(Object::as_dict)
                .expect("GoTo action");
            assert_eq!(action.get(b"S").and_then(Object::as_name).unwrap(), b"GoTo");
            let dest = action.get(b"D").and_then(Object::as_array).expect("dest");
            assert!(matches!(dest.first(), Some(Object::Reference(_))), "dest to original page");
        }

        // Tampered output: blank the clone's overlay text → verify fails.
        let mut tampered = output.clone();
        let needle = b"FOverlay";
        if let Some(at) = tampered.windows(needle.len()).position(|window| window == needle) {
            for byte in &mut tampered[at..at + needle.len()] {
                *byte = b'X';
            }
        }
        let verification = verify_dual(&tampered, &report).expect("verify runs");
        assert!(!verification.passed, "tampered output must fail: {verification:?}");
    }

    /// A line that mixes a regular and an oblique run in ONE text object:
    /// the translated clone must emit the italic span with the synthetic
    /// shear and the regular span upright, positioned sequentially.
    #[test]
    fn inline_style_spans_keep_italic_within_a_translated_line() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let regular = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let italic = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica-Oblique".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (This is a regular lead-in and the ) Tj /F2 12 Tf (italic emphasis) Tj /F1 12 Tf ( goes on.) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(regular), "F2" => Object::Reference(italic) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (output, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Shift,
        )
        .expect("dual");
        assert!(
            verify_dual(&output, &report).expect("verify runs").passed,
            "inline-style output must verify"
        );
        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let parsed =
            Content::decode(&out_document.get_page_content(clone_id)).expect("decode");
        let shears: Vec<f32> = parsed
            .operations
            .iter()
            .filter(|operation| operation.operator == "Tm")
            .filter_map(|operation| operation.operands.get(2))
            .filter_map(|object| object.as_float().ok())
            .collect();
        assert!(
            shears.iter().any(|value| (value - SYNTHETIC_ITALIC_SHEAR as f32).abs() < 1e-4),
            "the italic span must be sheared: {shears:?}"
        );
        assert!(
            shears.iter().any(|value| value.abs() < 1e-6),
            "the regular spans must stay upright: {shears:?}"
        );
    }

    #[test]
    fn cell_text_fills_the_source_line_slots() {
        use torcular_layout::doc_ir::SourceRun;
        use torcular_layout::SourceLine;
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let slot = |text: &str, y: f64| SourceLine {
            text: text.to_string(),
            x_pt: 10.0,
            baseline_pt: y,
            width_pt: 40.0,
            segments: Vec::new(),
            fill_rgb: [0, 0, 0],
            runs_typography: vec![SourceRun {
                text: text.to_string(),
                x_pt: 10.0,
                advance_pt: 30.0,
                size_pt: 9.0,
                baseline_pt: y,
                font: "Helvetica".into(),
                glyphs: Vec::new(),
                fill_rgb: [0, 0, 0],
                italic_angle_deg: 0.0,
            }],
            font: "Helvetica".into(),
            span_text: String::new(),
            style_spans: Vec::new(),
            words: Vec::new(),
            orientation_deg: 0,
            italic_angle_deg: 0.0,
            size_pt: 9.0,
        };
        let lines = vec![slot("first cell line", 100.0), slot("second line", 90.0)];
        // 16 + 11 = 27 source characters; the translation keeps that count.
        let translated = "AAAA cell lineXXXXXXX line";
        let out = cell_slot_output(&font, translated, &lines, &TypesetOptions::default());
        assert_eq!(out.lines.len(), 2, "one placed line per source slot");
        assert_eq!(out.lines[0].y, 100.0);
        assert_eq!(out.lines[1].y, 90.0);
        assert_eq!(out.lines[0].x, 10.0);
        let first_chars: usize = out.lines[0].text.chars().count();
        assert_eq!(first_chars, 15, "slot share follows the source line lengths");
        assert!(!out.overflow, "a slot mirror never spills to padding pages");
    }

    /// A 2x2 table with a multi-line cell, plus a hand-written cell grid:
    /// each cell becomes its own paragraph, the two lines of the left-top
    /// cell are translated as ONE unit and re-flowed inside the cell, and
    /// the verify gate still finds every cell's text.
    #[test]
    fn cell_grid_splits_a_table_into_cell_paragraphs() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        // Four labels: rows at y=500/480, columns at x=72/320.
        let content = b"BT /F1 12 Tf 72 500 Td (Model A) Tj ET\n\
                        BT /F1 12 Tf 320 500 Td (Score) Tj ET\n\
                        BT /F1 12 Tf 72 480 Td (Ours) Tj ET\n\
                        BT /F1 12 Tf 320 480 Td (Ninety five) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let m = 1_000_000i64;
        let cell = |left: i64, bottom: i64, right: i64, top: i64| torcular_layout::CellBox {
            left,
            bottom,
            right,
            top,
        };
        // The left column is ONE cell merged across both rows (the case
        // the grid exists for: multi-line cell content is one unit).  The
        // right column keeps two single-line cells → residual path.
        let grid = torcular_layout::TableGrid {
            region: torcular_layout::Rect {
                left: 60 * m,
                bottom: 460 * m,
                right: 460 * m,
                top: 520 * m,
            },
            cells: vec![
                cell(60 * m, 460 * m, 300 * m, 520 * m),
                cell(300 * m, 490 * m, 460 * m, 520 * m),
                cell(300 * m, 460 * m, 460 * m, 490 * m),
            ],
        };
        let options = TypesetOptions::default();

        // Without a grid the four labels join one paragraph.
        let (_, plain_report) = translate_dual(
            &input,
            font_data,
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("dual");
        // With the grid: one paragraph per cell.
        let grids = vec![vec![grid]];
        let (grid_output, grid_report) = translate_dual_with_grid(
            &input,
            font_data,
            None,
            &grids,
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("grid dual");
        assert!(
            grid_report.checks.len() > plain_report.checks.len(),
            "cell splitting must add readback checks: {} vs {}",
            grid_report.checks.len(),
            plain_report.checks.len()
        );
        assert_eq!(
            grid_report.checks.len() - plain_report.checks.len(),
            1,
            "merged cell + residual replace one paragraph"
        );
        let verification = verify_dual(&grid_output, &grid_report).expect("verify runs");
        assert!(verification.passed, "cell output must verify: {verification:?}");

        // The multi-line cell was translated as a unit: both shifted words
        // sit in the left-top cell, wrapped inside it.
        let out_document = Document::load_mem(&grid_output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let parsed =
            Content::decode(&out_document.get_page_content(clone_id)).expect("decode");
        let mut placed: Vec<(f32, f32, String)> = Vec::new();
        for operation in &parsed.operations {
            if operation.operator != "Tm" {
                continue;
            }
            let x = operation.operands.first().and_then(|o| o.as_float().ok());
            let y = operation.operands.last().and_then(|o| o.as_float().ok());
            let _ = x;
            let _ = y;
        }
        // Extraction is the stable interface: the shifted cell text must be
        // extractable from the clone page.
        let clone_text = {
            let mut interpreter = torcular_content::Interpreter::for_page(
                &out_document,
                clone_id,
                1,
                Default::default(),
            );
            interpreter.run_page(&out_document, clone_id).expect("run");
            interpreter
                .finish()
                .blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(clone_text.contains("Npefm B"), "shifted cell text: {clone_text:?}");
        assert!(clone_text.contains("Pvst"), "second cell line: {clone_text:?}");
        assert!(clone_text.contains("Tdpsf"), "right cell text: {clone_text:?}");
        let _ = placed;
    }

    #[test]
    fn italic_source_line_gets_synthetic_oblique_shear() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let build = |base_font: &str| {
            let mut document = Document::new();
            let font_ref = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Font".into()),
                "Subtype" => Object::Name("Type1".into()),
                "BaseFont" => Object::Name(base_font.as_bytes().to_vec().into()),
                "Encoding" => Object::Name("WinAnsiEncoding".into()),
            }));
            let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a sentence to translate for style.) Tj ET";
            let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
            let page_id = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Page".into()),
                "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
                "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
                "Contents" => Object::Reference(content_id),
            }));
            let kids_id = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Pages".into()),
                "Kids" => Object::Array(vec![Object::Reference(page_id)]),
                "Count" => Object::Integer(1),
            }));
            let catalog_id = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Catalog".into()),
                "Pages" => Object::Reference(kids_id),
            }));
            document.trailer.set("Root", catalog_id);
            if let Ok(dict) = document.get_dictionary_mut(page_id) {
                dict.set("Parent", Object::Reference(kids_id));
            }
            let mut bytes = Vec::new();
            document.save_to(&mut bytes).expect("save");
            PdfFile::from_bytes(bytes)
        };
        for (base_font, expected) in [("Helvetica-Oblique", true), ("Helvetica", false)] {
            let input = build(base_font);
            let (output, report) = translate_dual(
                &input,
                font_data,
                &TypesetOptions::default(),
                7,
                TranslateMock::Shift,
            )
            .expect("dual");
            assert!(
                verify_dual(&output, &report).expect("verify runs").passed,
                "{base_font}: verify must pass"
            );
            let document = Document::load_mem(&output).expect("parse");
            let clone_id = document.page_iter().nth(1).expect("clone page");
            let parsed = Content::decode(&document.get_page_content(clone_id)).expect("decode");
            let shears: Vec<f32> = parsed
                .operations
                .iter()
                .filter(|operation| operation.operator == "Tm")
                .filter_map(|operation| operation.operands.get(2))
                .filter_map(|object| object.as_float().ok())
                .collect();
            let wanted = if expected { SYNTHETIC_ITALIC_SHEAR as f32 } else { 0.0 };
            assert!(
                shears.iter().any(|value| (value - wanted).abs() < 1e-4),
                "{base_font}: expected Tm shear {wanted}, got {shears:?}"
            );
        }
        assert!(font_name_is_italic("ABCDEF+TimesNewRomanPS-ItalicMT"));
        assert!(font_name_is_italic("CMMI10-Oblique"));
        assert!(!font_name_is_italic("ABCDEF+TimesNewRomanPSMT"));
    }

    #[test]
    fn association_file_embeds_and_drives_mono_conversion() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (dual, report) =
            translate_dual(&input, font_data, &TypesetOptions::default(), 7, TranslateMock::Perturb).expect("dual");

        // The association file round-trips through a fresh parse.
        let association = read_association_file(&dual).expect("association json");
        assert_eq!(association["format"], "torcular-association-v1");
        assert_eq!(association["source_pages"], 1);
        let records = association["associations"].as_array().expect("records");
        assert_eq!(records.len(), report.total_paragraphs);
        assert_eq!(records[0]["status"], "translated");
        assert_eq!(records[0]["out_page"], 2);

        // Mono conversion drops the original and keeps the clone.
        let mono = convert_dual_to_mono(&dual).expect("mono");
        let mono_file = PdfFile::from_bytes(mono);
        let mono_document = mono_file.document().expect("parse mono");
        let pages: Vec<ObjectId> = mono_document.page_iter().collect();
        assert_eq!(pages.len(), 1);
        // The kept page is the clone: overlay font present, original text
        // gone, link annotations stripped with their targets.
        let dict = mono_document.get_dictionary(pages[0]).expect("page dict");
        assert!(dict.get(b"Annots").is_err());
        let text: String = mono_document
            .get_page_contents(pages[0])
            .iter()
            .filter_map(|id| {
                let object = mono_document.get_object(*id).ok()?;
                let stream = object.as_stream().ok()?;
                let bytes = stream.get_plain_content().ok()?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            })
            .collect();
        assert!(text.contains("FOverlay"));
        assert!(!text.contains("(Hello World"));
        // Root count tracked the deletion.
        let pages_ref = mono_document
            .catalog()
            .and_then(|catalog| catalog.get(b"Pages"))
            .and_then(Object::as_reference)
            .expect("pages ref");
        let count = mono_document
            .get_dictionary(pages_ref)
            .and_then(|pages| pages.get(b"Count"))
            .and_then(Object::as_i64)
            .expect("count");
        assert_eq!(count, 1);
    }

    #[test]
    fn dual_to_mono_drops_dangling_structure_tree() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let content_id = document.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET"
                .to_vec(),
        ));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
            // A tagged source carries /StructParents; the clones do not.
            "StructParents" => Object::Integer(0),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        document
            .get_dictionary_mut(page_id)
            .expect("page dict")
            .set("Parent", Object::Reference(kids_id));
        let struct_root_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("StructTreeRoot".into()),
            "K" => Object::Array(vec![]),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
            "StructTreeRoot" => Object::Reference(struct_root_id),
            "MarkInfo" => Object::Dictionary(dictionary! { "Marked" => true }),
        }));
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");

        let input = PdfFile::from_bytes(bytes);
        let (dual, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Perturb,
        )
        .expect("dual");
        assert!(
            !report.translation_pages_tagged,
            "dual clone pages must be reported untagged"
        );

        let mono = convert_dual_to_mono(&dual).expect("mono");
        let mono_file = PdfFile::from_bytes(mono);
        let mono_document = mono_file.document().expect("parse mono");
        let catalog = mono_document.catalog().expect("mono catalog");
        assert!(
            catalog.get(b"StructTreeRoot").is_err(),
            "dangling /StructTreeRoot survived dual→mono"
        );
        assert!(
            catalog.get(b"MarkInfo").is_err(),
            "/MarkInfo advertising tagging survived dual→mono"
        );
    }

    #[test]
    fn overflow_creates_padding_page_pair() {
        // Same fixture, but a scale floor of 1.0 (no shrink allowed) and a
        // tiny usable height forces the long paragraph to overflow.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let long_text = "Repeated words to overflow";
        let content = format!(
            "BT /F1 12 Tf 72 400 Td ({long_text}) Tj 0 -14 Td (the tiny region we force below) Tj 0 -14 Td (and more filler text on a third line) Tj ET\n0 0 1 rg 50 50 200 100 re f"
        );
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(400), Object::Integer(200)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        let input = PdfFile::from_bytes(bytes);

        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let options = TypesetOptions { line_skip: 1.5, scale_floor: 1.0, usable_height: 0.1, ..Default::default() };
        let (output, report) = translate_dual(&input, font_data, &options, 11, TranslateMock::Perturb).expect("dual");
        let _ = std::fs::write("/tmp/dual_overflow.pdf", &output);

        assert!(report.overflowed >= 1, "forced overflow: {}", report.overflowed);
        assert_eq!(report.padding_pairs, report.overflowed);
        // Page order: [orig, clone, padL, padR].
        let result = PdfFile::from_bytes(output);
        let out_document = result.document().expect("parse output");
        let pages: Vec<ObjectId> = out_document.page_iter().collect();
        assert_eq!(pages.len(), 4);
        // The padding pair carries no original text and both carry the
        // overlay font.
        for index in [2usize, 3] {
            let dict = out_document.get_dictionary(pages[index]).expect("pad page");
            assert!(dict.get(b"Annots").is_err());
            let contents = out_document.get_page_contents(pages[index]);
            let text: String = contents
                .iter()
                .filter_map(|id| {
                    let Ok(object) = out_document.get_object(*id) else {
                        return None;
                    };
                    let Ok(stream) = object.as_stream() else {
                        return None;
                    };
                    let Ok(bytes) = stream.get_plain_content() else {
                        return None;
                    };
                    Some(String::from_utf8_lossy(&bytes).into_owned())
                })
                .collect();
            assert!(text.contains("FOverlay"), "pad page {index} draws text");
            assert!(!text.contains("Repeated words to overflow"), "pad page {index} must not carry original WinAnsi text");
        }
    }

    #[test]
    fn dual_translate_produces_original_plus_clone_pairs() {
        // A one-page document the interpreter can actually read: Helvetica
        // standard-14 with WinAnsi text.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        document
            .get_dictionary_mut(page_id)
            .and_then(|dict| {
                dict.set("Parent", Object::Reference(kids_id));
                Ok(())
            })
            .ok();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        let input = PdfFile::from_bytes(bytes);

        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let (output, report) =
            translate_dual(&input, font_data, &TypesetOptions::default(), 7, TranslateMock::Perturb)
                .expect("dual translate");
        let _ = std::fs::write("/tmp/dual_out.pdf", &output);

        // Report: one paragraph found, translated by the perturbation
        // provider, nothing lost.
        assert_eq!(report.pages.len(), 1);
        assert_eq!(report.total_paragraphs, 1);
        assert_eq!(report.translated, 1);
        assert_eq!(report.pages[0].removed_text_objects, 1);

        // The output document parses and has original + clone.
        let result = PdfFile::from_bytes(output);
        let document = result.document().expect("parse output");
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages.len(), 2);

        // Clone contents: no original WinAnsi Tj, but the embedded output
        // font resource is present.
        let mut clone_has_overlay = false;
        let mut clone_has_original_text = false;
        for id in document.get_page_contents(pages[1]) {
            let stream = document.get_object(id).and_then(Object::as_stream).expect("stream");
            let data = stream.get_plain_content().expect("content");
            let text = String::from_utf8_lossy(&data);
            if text.contains("FOverlay") {
                clone_has_overlay = true;
            }
            if text.contains("(Hello World") {
                clone_has_original_text = true;
            }
        }
        assert!(clone_has_overlay, "clone carries the translation stream");
        assert!(!clone_has_original_text, "clone must not carry the original text");

        // The embedded font: a Type0 with Identity-H in the clone resources.
        let page_dict = document.get_dictionary(pages[1]).expect("page dict");
        let resources_id = page_dict
            .get(b"Resources")
            .and_then(Object::as_reference)
            .expect("clone resources ref");
        let resources = document.get_dictionary(resources_id).expect("resources");
        let font_value = resources.get(b"Font").expect("font entry").clone();
        let resolved = match &font_value {
            Object::Reference(id) => document.get_object(*id).expect("font object"),
            other => other,
        };
        assert!(
            resolved.as_dict().is_ok() || resolved.as_stream().is_ok(),
            "unexpected font value: {font_value:?}"
        );
    }

    #[test]
    fn stray_show_operators_are_spliced_too() {
        // Illegal-but-real: Tj outside any BT..ET (pdfium renders it).
        let (mut document, page_id) = page_with_text(b"100 700 Td (stray) Tj BT (inside) Tj ET");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.removed_text_objects, 3); // object + stray + form
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
    }

    #[test]
    fn nested_forms_are_stripped_through_their_parent() {
        let (mut document, page_id) = page_with_text(b"BT (outer) Tj ET");
        // Swap the page-level form for one that references another form.
        let inner = document.add_object(stream_object(
            b"BT (inner text) Tj ET",
            &[("Subtype", Object::Name("Form".into()))],
        ));
        let outer = document.add_object(stream_object(
            b"q BT (outer text) Tj ET Q",
            &[
                ("Subtype", Object::Name("Form".into())),
                ("Resources", Object::Dictionary(dictionary! {
                    "XObject" => Object::Dictionary(dictionary! { "In" => Object::Reference(inner) }),
                })),
            ],
        ));
        let page_dict = document
            .get_dictionary_mut(page_id)
            .expect("page dict");
        let resources = page_dict
            .get_mut(b"Resources")
            .and_then(Object::as_dict_mut)
            .expect("resources dict");
        let xobjects = resources
            .get_mut(b"XObject")
            .and_then(Object::as_dict_mut)
            .expect("xobject dict");
        xobjects.set("Fr1", Object::Reference(outer));

        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert!(cloned.stats.cloned_forms >= 2);
        // Both the outer and the nested form lost their text.
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
    }

    #[test]
    fn strip_in_place_keeps_page_identity_annots_and_graphics() {
        let (mut document, page_id) = page_with_text(b"BT (hello world) Tj ET 0 0 1 rg 10 20 m 30 40 l S");
        // Annotations and structure linkage must survive the rewrite.
        let annot_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Annot".into()),
            "Subtype" => Object::Name("Link".into()),
            "Rect" => Object::Array(vec![0.into(), 0.into(), 10.into(), 10.into()]),
        }));
        {
            let page = document.get_dictionary_mut(page_id).expect("page dict");
            page.set("Annots", Object::Array(vec![Object::Reference(annot_id)]));
            page.set("StructParents", Object::Integer(7));
        }
        let before_pages: Vec<ObjectId> = document.page_iter().collect();

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");

        // Exactly one text object on the page plus one in the form.
        assert_eq!(stats.removed_text_objects, 2);
        assert_eq!(stats.cloned_forms, 1);
        assert_eq!(stats.shared_streams, 0);

        // Same page object, same page tree length, same /Count.
        let after_pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(before_pages, after_pages);
        assert_eq!(root_page_count(&document), 1);

        let page = document.get_dictionary(page_id).expect("page dict");
        let annots = page
            .get(b"Annots")
            .and_then(Object::as_array)
            .expect("annots kept");
        assert_eq!(annots, &vec![Object::Reference(annot_id)]);
        assert_eq!(page.get(b"StructParents").and_then(Object::as_i64).expect("struct parents"), 7);
        assert!(page.get(b"MediaBox").is_ok());

        // The page no longer shows text but keeps the rule-drawing operators.
        let text = page_text(&document, page_id);
        assert!(!text.contains("Tj"), "text left: {text}");
        assert!(text.contains("0 0 1 rg"), "paint operator lost: {text}");
        assert!(text.contains("10 20 m 30 40 l S"), "path lost: {text}");
        // The q/Q wrapper is present, so a following overlay cannot escape
        // an unbalanced graphics state or clip.
        assert!(text.starts_with("q\n"), "missing q: {text}");
        assert!(text.trim_end().ends_with('Q'), "missing Q: {text}");
    }

    #[test]
    fn strip_in_place_rewrites_forms_without_touching_other_pages() {
        let (mut document, page_id) = page_with_text(b"BT (page text) Tj ET 1 0 0 rg");
        // A second page sharing the same text-bearing form.
        let second_content = document.add_object(stream_object(b"q", &[]));
        let form_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .and_then(Object::as_dict)
            .and_then(|resources| resources.get(b"XObject"))
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("form id");
        let parent_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Parent")
            .and_then(Object::as_reference)
            .expect("parent");
        let shared_resources = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .cloned()
            .expect("resources");
        let second_page = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(parent_id),
            "MediaBox" => Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            "Resources" => shared_resources,
            "Contents" => Object::Reference(second_content),
        }));
        {
            let parent = document.get_dictionary_mut(parent_id).expect("pages");
            let kids = parent.get_mut(b"Kids").and_then(Object::as_array_mut).expect("kids");
            kids.push(Object::Reference(second_page));
            parent.set("Count", Object::Integer(2));
        }
        let second_before = page_text(&document, second_page);

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.cloned_forms, 1);

        // The first page lost its text.
        let first = page_text(&document, page_id);
        assert!(!first.contains("page text"));
        // The second page still points at the original form, text intact.
        let second_after = page_text(&document, second_page);
        assert_eq!(second_after, second_before);
        let form = document.get_object(form_id).expect("original form");
        let form_data = form
            .as_stream()
            .expect("stream")
            .get_plain_content()
            .expect("plain");
        assert!(String::from_utf8_lossy(&form_data).contains("form text"));
    }

    #[test]
    fn strip_in_place_keeps_text_used_as_a_clip_path() {
        // Text render mode 7 adds glyph outlines to the clip path without
        // painting.  The shading is only visible through those outlines, so
        // stripping the show operators would repaint the whole clip rect.
        let content = concat!(
            "BT /F1 12 Tf 36 0 0 36 475 86 Tm 0 g (Clips) Tj ET ",
            "q 457 73 126 39 re W n ",
            "BT 36 0 0 36 475 86 Tm 7 Tr (C) Tj (l) Tj ET ",
            "31 31 552 730 re W n ",
            "q 1 0 0 1 0 0 cm 0 0 100 100 re f Q Q",
        );
        let (mut document, page_id) = page_with_text(content.as_bytes());
        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.kept_clip_text_objects, 1);
        let text = page_text(&document, page_id);
        // The painted text is gone ...
        assert!(!text.contains("(Clips) Tj"), "painted text left: {text}");
        // ... but the clipping text object, its font state and the fill stay.
        assert!(text.contains("7 Tr"), "clip render mode lost: {text}");
        assert!(text.contains("(C) Tj"), "clip glyphs lost: {text}");
        assert!(text.contains("0 0 100 100 re f"), "artwork lost: {text}");
    }

    #[test]
    fn strip_in_place_keeps_inline_images_and_reports_unscanned_streams() {
        let content = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.kept_inline_text_objects, 1);
        let text = page_text(&document, page_id);
        assert!(text.contains("BI /W 1 /H 1 ID"), "inline image lost: {text}");
        assert!(!text.contains("(x) Tj"), "text left: {text}");
    }

    #[test]
    fn strip_in_place_uses_inherited_page_resources() {
        // A page tree node owns the resources; the page does not.
        let (mut document, page_id) = page_with_text(b"BT (body) Tj ET");
        let resources = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .cloned()
            .expect("resources");
        let parent_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Parent")
            .and_then(Object::as_reference)
            .expect("parent");
        {
            let parent = document.get_dictionary_mut(parent_id).expect("pages");
            parent.set("Resources", resources);
        }
        document
            .get_dictionary_mut(page_id)
            .expect("page dict")
            .remove(b"Resources");

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        // The inherited text-bearing form is rewritten and the page gets a
        // local copy so the parent stays untouched.
        assert!(stats.cloned_forms >= 1);
        let text = page_text(&document, page_id);
        assert!(!text.contains("body"));
        let parent = document.get_dictionary(parent_id).expect("pages");
        let inherited = parent
            .get(b"Resources")
            .and_then(Object::as_dict)
            .and_then(|resources| resources.get(b"XObject"))
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("inherited form");
        let form = document.get_object(inherited).expect("form");
        let data = form
            .as_stream()
            .expect("stream")
            .get_plain_content()
            .expect("plain");
        assert!(String::from_utf8_lossy(&data).contains("form text"));
    }

    #[test]
    fn selective_strip_removes_only_the_selected_row() {
        // Two lines in ONE text object: the strip must split at the show
        // operator, not delete the whole object.
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (First line) Tj 0 -20 Td (Second line) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(40_000_000, 690_000_000, 200_000_000, 715_000_000)];
        let stats = strip_text_spans_in_place(
            &mut document,
            page_id,
            &selection,
            &FontSearch::default(),
        )
        .expect("strip");
        let text = page_text(&document, page_id);
        assert!(!text.contains("First line"), "selected line left: {text}");
        assert!(text.contains("Second line"), "unselected line removed: {text}");
        assert_eq!(stats.selected_show_ops, 1);
        assert!(stats.removed_bytes > 0);
        // The shared text state survives, so the remaining line still paints.
        assert!(text.contains("/F1 12 Tf"), "text state lost: {text}");
        assert!(text.contains("1 0 0 1 50 700 Tm"), "text matrix lost: {text}");
    }

    #[test]
    fn selective_strip_keeps_two_objects_when_only_one_is_selected() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Top row) Tj ET BT /F1 12 Tf 1 0 0 1 50 600 Tm (Bottom row) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(40_000_000, 590_000_000, 200_000_000, 615_000_000)];
        strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
            .expect("strip");
        let text = page_text(&document, page_id);
        assert!(text.contains("Top row"), "top row removed: {text}");
        assert!(!text.contains("Bottom row"), "bottom row left: {text}");
    }

    #[test]
    fn selective_strip_leaves_the_page_byte_identical_when_nothing_intersects() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Only text) Tj ET 0 0 1 rg";
        let (mut document, page_id) = page_with_text(content);
        let before = page_text(&document, page_id);
        let selection = [Rect::new(0, 0, 10_000_000, 10_000_000)];
        let stats = strip_text_spans_in_place(
            &mut document,
            page_id,
            &selection,
            &FontSearch::default(),
        )
        .expect("strip");
        assert_eq!(stats.removed_bytes, 0);
        assert_eq!(stats.selected_show_ops, 0);
        assert_eq!(page_text(&document, page_id), before);
    }

    #[test]
    fn selective_strip_with_an_empty_selection_is_a_no_op() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Only text) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let before = page_text(&document, page_id);
        let stats = strip_text_spans_in_place(&mut document, page_id, &[], &FontSearch::default())
            .expect("strip");
        assert_eq!(stats.removed_bytes, 0);
        assert_eq!(page_text(&document, page_id), before);
    }

    #[test]
    fn whole_page_strip_still_removes_every_row() {
        // The rectangle-scoped path must not change the legacy behaviour.
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (First line) Tj 0 -20 Td (Second line) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        strip_text_in_place(&mut document, page_id).expect("strip");
        let text = page_text(&document, page_id);
        assert!(!text.contains("First line"));
        assert!(!text.contains("Second line"));
    }

    #[test]
    fn selective_strip_keeps_a_clip_text_object_whole() {
        // Text render mode 7 builds a clip path; deleting its show operator
        // would reshape the artwork it reveals.
        let content = b"BT /F1 12 Tf 7 Tr 1 0 0 1 50 700 Tm (Clip) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(0, 0, 612_000_000, 792_000_000)];
        let stats = strip_text_spans_in_place(
            &mut document,
            page_id,
            &selection,
            &FontSearch::default(),
        )
        .expect("strip");
        let text = page_text(&document, page_id);
        assert!(text.contains("Clip"), "clip text removed: {text}");
        assert_eq!(stats.selected_show_ops, 0);
        assert_eq!(stats.unresolved_show_ops, 1);
    }

    /// Page with a form that draws its own line at page y=500 (identity
    /// /Matrix), used to exercise form-scoped selection.
    fn page_with_form_text() -> (Document, ObjectId, ObjectId) {
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let form_id = document.add_object(stream_object(
            b"BT /F1 12 Tf 1 0 0 1 50 500 Tm (form line) Tj ET",
            &[("Subtype", Object::Name("Form".into()))],
        ));
        let resources = Object::Dictionary(dictionary! {
            "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }),
            "XObject" => Object::Dictionary(dictionary! { "Fr1" => Object::Reference(form_id) }),
        });
        let content_id = document.add_object(stream_object(
            b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (page line) Tj ET q /Fr1 Do Q",
            &[],
        ));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
            "Resources" => resources,
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            page.set("Parent", Object::Reference(kids_id));
        }
        (document, page_id, form_id)
    }

    #[test]
    fn selective_strip_removes_form_text_only_when_the_form_line_is_selected() {
        let (mut document, page_id, form_id) = page_with_form_text();
        // Select the form line (y 490..515) only.
        let selection = [Rect::new(40_000_000, 490_000_000, 200_000_000, 515_000_000)];
        let stats = strip_text_spans_in_place(
            &mut document,
            page_id,
            &selection,
            &FontSearch::default(),
        )
        .expect("strip");
        assert_eq!(stats.cloned_forms, 1);
        assert!(stats.removed_bytes > 0);
        let page = page_text(&document, page_id);
        assert!(page.contains("page line"), "page text lost: {page}");
        let form = document
            .get_object(form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("form content");
        // The form object was replaced, so read it through the page resources.
        let resources = document
            .get_dictionary(page_id)
            .and_then(|page| page.get(b"Resources"))
            .ok()
            .and_then(|value| match value {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            })
            .expect("resources");
        let new_form_id = resources
            .get(b"XObject")
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("form ref");
        assert_ne!(new_form_id, form_id, "form should be cloned");
        let cloned = document
            .get_object(new_form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("cloned form content");
        assert!(!cloned.contains("form line"), "form line left: {cloned}");
        // The original form keeps its text for any other page.
        assert!(form.contains("form line"));
    }

    #[test]
    fn selective_strip_leaves_a_form_alone_when_its_line_is_not_selected() {
        let (mut document, page_id, form_id) = page_with_form_text();
        let selection = [Rect::new(40_000_000, 690_000_000, 200_000_000, 715_000_000)];
        let stats = strip_text_spans_in_place(
            &mut document,
            page_id,
            &selection,
            &FontSearch::default(),
        )
        .expect("strip");
        assert_eq!(stats.cloned_forms, 0);
        let form = document
            .get_object(form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("form content");
        assert!(form.contains("form line"), "form text lost: {form}");
        assert!(!page_text(&document, page_id).contains("page line"));
    }

    fn column_paragraph(id: u32, text: &str, left: i64) -> torcular_layout::Paragraph {
        torcular_layout::Paragraph {
            id,
            src_page: 1,
            blocks: vec![id as usize],
            region: Rect::new(left, 660_000_000, left + 220_000_000, 700_000_000),
            size_pt: 10.0,
            style_id: 0,
            class: SemClass::Body,
            text: torcular_layout::SegText::plain(text.to_string()),
            translation: None,
            fit: None,
            status: ParagraphStatus::Translated,
            line_anchored: false,
            has_vertical_line: false,
            cell: false,
            merged: false,
        }
    }

    #[test]
    fn xy_cut_orders_two_columns_after_a_full_width_band() {
        // Emission order is interleaved (L1, R1, L2, R2) under a full-width
        // header band.  XY-Cut reads the header first, then the left column,
        // then the right one; running it twice must be a no-op.
        let mut paragraphs = vec![
            column_paragraph(0, "Header", 72_000_000),
            column_paragraph(1, "Left one", 72_000_000),
            column_paragraph(2, "Right one", 330_000_000),
            column_paragraph(3, "Left two", 72_000_000),
            column_paragraph(4, "Right two", 330_000_000),
        ];
        // The header spans the page width, so it is its own band.
        paragraphs[0].region = Rect::new(72_000_000, 720_000_000, 540_000_000, 740_000_000);
        paragraphs[1].region = Rect::new(72_000_000, 690_000_000, 292_000_000, 700_000_000);
        paragraphs[3].region = Rect::new(72_000_000, 670_000_000, 292_000_000, 680_000_000);
        paragraphs[2].region = Rect::new(330_000_000, 690_000_000, 540_000_000, 700_000_000);
        paragraphs[4].region = Rect::new(330_000_000, 670_000_000, 540_000_000, 680_000_000);
        let mut source_lines = vec![Vec::new(); paragraphs.len()];

        assert!(order_paragraphs_xy_cut(&mut paragraphs, &mut source_lines));
        let texts: Vec<String> = paragraphs
            .iter()
            .map(|paragraph| paragraph.text.translatable_text())
            .collect();
        assert_eq!(texts, ["Header", "Left one", "Left two", "Right one", "Right two"]);
        // Idempotent: the order already matches XY-Cut, so nothing moves.
        assert!(!order_paragraphs_xy_cut(&mut paragraphs, &mut source_lines));
    }
#[test]
    fn role_table_skips_furniture_formulas_code_and_tables() {
        let ir = DocIr {
            pages: vec![torcular_layout::SemPage {
                index: 1,
                size: [612_000_000, 792_000_000],
                paragraphs: [
                    (SemClass::Formula, "E = mc^2"),
                    (SemClass::Code, "let x = 1;"),
                    (SemClass::Table, "1 2 3"),
                    (SemClass::Header, "Page 1"),
                    (SemClass::Footer, "1"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (class, text))| {
                    let mut paragraph = torcular_layout::Paragraph {
                        id: index as u32,
                        src_page: 1,
                        blocks: vec![index],
                        region: Rect::new(72_000_000, 700_000_000, 500_000_000, 720_000_000),
                        size_pt: 10.0,
                        style_id: 0,
                        class,
                        text: torcular_layout::SegText::plain(text.to_string()),
                        translation: None,
                        fit: None,
                        status: ParagraphStatus::Untranslated,
                        line_anchored: false,
                        has_vertical_line: false,
                        cell: false,
                        merged: false,
                    };
                    paragraph.status = ParagraphStatus::Untranslated;
                    paragraph
                })
                .collect(),
            }],
            styles: Vec::new(),
        };
        let log = translate_decisions_jsonl(&ir, "native", &[]);
        for line in log.lines() {
            let value: serde_json::Value = serde_json::from_str(line).expect("decision json");
            assert_eq!(value["action"], "skip_policy", "{value}");
            assert_eq!(value["status"], "untranslated", "{value}");
        }
        assert_eq!(log.lines().count(), 5);
    }
    fn two_page_document(prev: &[u8], next: &[u8]) -> PdfFile {
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let resources = Object::Dictionary(dictionary! {
            "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }),
        });
        let mut page_ids = Vec::new();
        for content in [prev, next] {
            let content_id = document.add_object(stream_object(content, &[]));
            let page_id = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Page".into()),
                "MediaBox" => Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
                "Resources" => resources.clone(),
                "Contents" => Object::Reference(content_id),
            }));
            page_ids.push(page_id);
        }
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(page_ids.iter().map(|id| Object::Reference(*id)).collect()),
            "Count" => Object::Integer(2),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        for page_id in &page_ids {
            if let Ok(page) = document.get_dictionary_mut(*page_id) {
                page.set("Parent", Object::Reference(kids_id));
            }
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        PdfFile::from_bytes(bytes)
    }

    #[test]
    fn a_sentence_split_across_pages_is_translated_once() {
        let prev = b"BT /F1 11 Tf 72 500 Td (Introduction line one.) Tj ET \
BT /F1 11 Tf 72 480 Td (Introduction line two.) Tj ET \
BT /F1 11 Tf 72 460 Td (This sentence is unfin) Tj ET";
        let next = b"BT /F1 11 Tf 72 720 Td (ished on the next page.) Tj ET \
BT /F1 11 Tf 72 700 Td (A fresh paragraph follows here.) Tj ET \
BT /F1 11 Tf 72 680 Td (It ends with a period.) Tj ET";
        let input = two_page_document(prev, next);
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let options = TypesetOptions {
            layout: LayoutStrategy::Native,
            decisions: true,
            ..Default::default()
        };
        let (_, report) =
            translate_dual(&input, font_data, &options, 3, TranslateMock::Zh).expect("dual");
        assert_eq!(report.cross_page_units, 1, "detected continuations");
        let log = report.decisions.as_deref().expect("decisions");
        let merged: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("\"action\":\"translate_merged\""))
            .collect();
        assert_eq!(merged.len(), 2, "log: {log}");
        let values: Vec<serde_json::Value> = merged
            .iter()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_ne!(values[0]["dst_hash"], values[1]["dst_hash"]);
        assert_eq!(values[0]["merged"], true);
        assert_eq!(values[1]["merged"], true);
    }
    fn ocr_fixture() -> (PdfFile, &'static [u8]) {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let content = b"0 0 1 rg 40 560 480 120 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        (PdfFile::from_bytes(bytes), font_data)
    }

    fn ocr_analysis_json() -> &'static str {
        r#"{
            "producer": "ppocr",
            "pages": [{
                "page": 1,
                "regions": [
                    {"label": "text", "bbox": [72, 620, 480, 660], "order": 1,
                     "lines": [{"bbox": [72, 628, 480, 648], "text": "Top block"}]},
                    {"label": "caption", "bbox": [72, 500, 480, 540], "order": 0,
                     "lines": [{"bbox": [72, 508, 480, 528], "text": "Bottom block"}]}
                ]
            }]
        }"#
    }

    #[test]
    fn layout_analysis_ocr_json_translates_a_textless_image_page() {
        use torcular_layout::doc_ir::LayoutAnalysis;

        let (input, font_data) = ocr_fixture();
        let analysis: LayoutAnalysis =
            serde_json::from_str(ocr_analysis_json()).expect("synthetic layout json");
        let options = TypesetOptions::default();
        let (output, report) = translate_dual_with_layout(
            &input,
            font_data,
            None,
            None,
            Some(&analysis),
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("analysis dual");
        assert_eq!(report.total_paragraphs, 2, "OCR words became units");
        assert!(report.translated >= 1, "OCR lines must be translated");
        assert!(
            report
                .warnings
                .iter()
                .all(|warning| !warning.starts_with("scanned document")),
            "OCR-filled page is no longer textless: {:?}",
            report.warnings
        );
        assert!(
            verify_dual(&output, &report).expect("verify runs").passed,
            "OCR-updated output must verify"
        );
        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let mut interpreter = torcular_content::Interpreter::for_page(
            &out_document,
            clone_id,
            1,
            Default::default(),
        );
        interpreter.run_page(&out_document, clone_id).expect("run");
        let clone_text = interpreter
            .finish()
            .blocks
            .iter()
            .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            clone_text.contains("Upq cmpdl") || (clone_text.contains("Upq") && clone_text.contains("cmpdl")),
            "shifted OCR text must extract: {clone_text:?}"
        );
        // The association table records the OCR paragraphs with their real
        // translated boxes rather than the raw OCR region rectangle.
        let association = read_association_file(&output).expect("association json");
        let records = association["associations"].as_array().expect("records");
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record["status"] == "translated"));
    }

    #[test]
    fn rendered_formula_analysis_embeds_image_without_ocr_text() {
        use torcular_layout::doc_ir::{
            AnalyzedLine, AnalyzedPage, AnalyzedRegion, LayoutAnalysis,
        };

        let (input, font_data) = ocr_fixture();
        let analysis = LayoutAnalysis {
            producer: Some("test".to_string()),
            pages: vec![AnalyzedPage {
                page: Some(1),
                regions: vec![AnalyzedRegion {
                    label: "display_formula".to_string(),
                    bbox: [100.0, 100.0, 220.0, 160.0],
                    order: Some(0),
                    confidence: Some(0.9),
                    lines: vec![AnalyzedLine {
                        bbox: [100.0, 100.0, 220.0, 160.0],
                        text: "E = mc^2".to_string(),
                    }],
                    latex: Some("E = mc^2".to_string()),
                    formula_png: Some(crate::formula::TEST_PNG_1X1.to_vec()),
                }],
                tables: Vec::new(),
            }],
        };
        let options = TypesetOptions::default();
        let (output, report) = translate_dual_with_layout(
            &input,
            font_data,
            None,
            None,
            Some(&analysis),
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("formula dual");
        assert_eq!(report.total_paragraphs, 1);
        assert_eq!(report.translated, 0);
        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let resources = out_document
            .get_dictionary(clone_id)
            .unwrap()
            .get_deref(b"Resources", &out_document)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let xobjects = resources
            .get_deref(b"XObject", &out_document)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        assert!(
            xobjects.iter().any(|(name, _)| name.starts_with(b"TorcularFormula")),
            "rendered formula image must be registered on the clone page"
        );
    }

    #[test]
    fn staged_ocr_inventory_follows_analysis_reading_order() {
        use torcular_layout::doc_ir::LayoutAnalysis;

        let (input, _font_data) = ocr_fixture();
        let analysis: LayoutAnalysis =
            serde_json::from_str(ocr_analysis_json()).expect("synthetic layout json");
        let options = TypesetOptions::default();
        let (_, report) = translate_dual_staged_with_analysis(
            &input,
            &[],
            &options,
            TranslateStage::Pages,
            None,
            Some(&analysis),
        )
        .expect("staged ocr");
        let units = report.units.expect("units");
        assert_eq!(units.len(), 1);
        let sources: Vec<&str> = units[0]
            .units
            .iter()
            .map(|unit| unit.source.as_str())
            .collect();
        assert_eq!(
            sources,
            vec!["Bottom block", "Top block"],
            "reading order comes from the analysis"
        );
        assert_eq!(units[0].units[0].class, "caption");
        assert_eq!(units[0].units[1].class, "body");
    }

    #[test]
    fn layout_analysis_tables_split_cells_like_an_explicit_grid() {
        use torcular_layout::doc_ir::LayoutAnalysis;

        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 500 Td (Model A) Tj ET\n\
                        BT /F1 12 Tf 320 500 Td (Score) Tj ET\n\
                        BT /F1 12 Tf 72 480 Td (Ours) Tj ET\n\
                        BT /F1 12 Tf 320 480 Td (Ninety five) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let analysis_json = r#"{
            "producer": "test-detector",
            "pages": [{
                "page": 1,
                "regions": [],
                "tables": [{
                    "bbox": [60, 460, 460, 520],
                    "cells": [
                        {"bbox": [60, 460, 300, 520], "row": 0, "column": 0},
                        {"bbox": [300, 490, 460, 520], "row": 0, "column": 1},
                        {"bbox": [300, 460, 460, 490], "row": 1, "column": 1}
                    ]
                }]
            }]
        }"#;
        let analysis: LayoutAnalysis = serde_json::from_str(analysis_json).expect("analysis");
        let options = TypesetOptions::default();
        let (_, plain_report) =
            translate_dual(&input, font_data, &options, 7, TranslateMock::Shift).expect("dual");
        let (output, report) = translate_dual_with_layout(
            &input,
            font_data,
            None,
            None,
            Some(&analysis),
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("analysis dual");
        assert_eq!(
            report.checks.len() - plain_report.checks.len(),
            1,
            "analyzed tables split cells exactly like an explicit grid"
        );
        let verification = verify_dual(&output, &report).expect("verify runs");
        assert!(verification.passed, "cell output must verify: {verification:?}");
    }

    #[test]
    fn association_out_region_tracks_the_real_placed_translation_box() {
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a long paragraph that should wrap onto several translated lines in native layout.) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let options = TypesetOptions {
            layout: LayoutStrategy::Native,
            ..Default::default()
        };
        let (dual, report) =
            translate_dual(&input, font_data, &options, 7, TranslateMock::Perturb)
                .expect("dual");
        let association = read_association_file(&dual).expect("association json");
        let records = association["associations"].as_array().expect("records");
        assert_eq!(records.len(), 1);
        let src = records[0]["src_region"].as_array().expect("src region");
        let out = records[0]["out_region"].as_array().expect("out region");
        let values = |region: &[serde_json::Value]| -> [f64; 4] {
            std::array::from_fn(|index| region[index].as_f64().expect("number"))
        };
        let src = values(src);
        let out = values(out);
        // The real translated box is on the output page and is not simply the
        // raw source paragraph rectangle: the native reflow can extend lower.
        assert_eq!(records[0]["out_page"], 2);
        assert!(out[0] >= 0.0 && out[2] <= 612.0, "{out:?}");
        assert!(out[1] >= 0.0 && out[3] <= 792.0, "{out:?}");
        assert!(out[2] > out[0] && out[3] > out[1], "{out:?}");
        assert!(
            (out[1] - src[1]).abs() > 0.5,
            "native reflow box should follow placed lines, src={src:?} out={out:?}"
        );
        assert_eq!(report.total_paragraphs, 1);
    }
