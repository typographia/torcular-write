    use super::*;

    #[test]
    fn rotation_matrix_reproduces_the_text_axis() {
        // 0°: the unrotated [hscale, 0, shear, 1].
        assert_eq!(text_matrix_part(1.0, 0.0, 0), (1.0, 0.0, 0.0, 1.0));
        // 90° (bottom-to-top): text x-axis maps to page +y.
        let (a, b, c, d) = text_matrix_part(1.0, 0.0, 90);
        assert!(a.abs() < 1e-9 && (b - 1.0).abs() < 1e-9);
        assert!((c + 1.0).abs() < 1e-9 && d.abs() < 1e-9);
        // 180°: both axes flip.
        let (a, b, c, d) = text_matrix_part(2.0, 0.0, 180);
        assert!((a + 2.0).abs() < 1e-9 && b.abs() < 1e-9);
        assert!(c.abs() < 1e-9 && (d + 1.0).abs() < 1e-9);
    }

    #[test]
    fn rotated_line_length_projects_glyph_origins_on_the_axis() {
        let m = 1_000_000.0_f64;
        let glyph = |text: &str, x: f64, y: f64| torcular_layout::SourceGlyph {
            text: text.into(),
            x_pt: x,
            y_pt: y,
            advance_pt: 0.0,
        };
        let line = torcular_layout::SourceLine {
            text: "abc".into(),
            size_pt: 10.0,
            orientation_deg: 90,
            runs_typography: vec![torcular_layout::SourceRun {
                text: "abc".into(),
                x_pt: 30.0,
                advance_pt: 0.0,
                size_pt: 10.0,
                baseline_pt: 100.0,
                font: "Helvetica".into(),
                glyphs: vec![
                    glyph("a", 30.0, 100.0),
                    glyph("b", 30.0, 110.0),
                    glyph("c", 30.0, 120.0),
                ],
                fill_rgb: [0, 0, 0],
                italic_angle_deg: 0.0,
            }],
            ..Default::default()
        };
        let _ = m;
        let length = rotated_line_length(&line, 90).expect("rotated length");
        // Two glyph steps of 10 pt plus the 10 pt one-glyph step.
        assert!((length - 30.0).abs() < 0.01, "length {length}");
    }

    #[test]
    fn source_faces_select_their_companion_family() {
        assert_eq!(font_family("ArialMT"), 1);
        assert_eq!(font_family("GTARZZ+NimbusRomNo9L-Medi"), 2);
        assert_eq!(font_family("OVQUHK+CourierNewPSMT"), 3);
        assert_eq!(font_family("UnknownFace"), 0);
    }

    #[test]
    fn synthetic_shear_follows_the_source_italic_angle() {
        // tan(/ItalicAngle) when the descriptor carries one …
        let shear = shear_for_angle(-12.0);
        assert!((shear - (-12.0f32).to_radians().tan()).abs() < 1e-6);
        // … and the 12° typographic fallback for upright/unknown faces.
        assert!(
            (shear_for_angle(0.0) - SYNTHETIC_ITALIC_SHEAR as f32).abs() < 1e-6,
            "fallback = tan(ITALIC_FALLBACK_DEG)"
        );
        assert!((ITALIC_FALLBACK_DEG.to_radians().tan() - SYNTHETIC_ITALIC_SHEAR).abs() < 1e-4);
    }

    #[test]
    fn space_gap_uses_the_painted_whitespace_advance() {
        let m = 1_000_000.0_f64;
        let glyph = |text: &str, advance: f64| torcular_layout::SourceGlyph {
            text: text.into(),
            x_pt: 0.0,
            y_pt: 0.0,
            advance_pt: advance,
        };
        let line = torcular_layout::SourceLine {
            size_pt: 10.0,
            runs_typography: vec![torcular_layout::SourceRun {
                text: "a b".into(),
                size_pt: 10.0,
                glyphs: vec![glyph("a", 5.0), glyph(" ", 2.5), glyph("b", 5.0)],
                ..Default::default()
            }],
            ..Default::default()
        };
        // 0.8 × the painted space advance (2.5 pt), not the 0.2 em fallback.
        assert!((space_gap_threshold_pt(&line, 10.0) - 2.0).abs() < 1e-9);
        // No painted spaces → 0.2 em = 0.8 × the 0.25 em Latin standard.
        let bare = torcular_layout::SourceLine {
            size_pt: 10.0,
            ..Default::default()
        };
        assert!((space_gap_threshold_pt(&bare, 10.0) - 2.0).abs() < 1e-9);
        let _ = m;
    }

    #[test]
    fn reflow_pitch_comes_from_the_source_baselines() {
        let line = |y: f64| torcular_layout::SourceLine {
            baseline_pt: y,
            ..Default::default()
        };
        // 12 pt leading on a 10 pt face → pitch 1.2 replaces the 1.5 guess.
        let lines = vec![line(100.0), line(88.0), line(76.0)];
        assert!((source_line_pitch(&lines, 10.0).unwrap() - 1.2).abs() < 1e-9);
        // Degenerate: single line, or a pitch outside the 1.0–3.0 band.
        assert!(source_line_pitch(&lines[..1], 10.0).is_none());
        assert!(source_line_pitch(&[line(100.0), line(10.0)], 10.0).is_none());
    }

    #[test]
    fn cyrillic_routes_to_the_liberation_companion() {
        // Liberation Serif/Sans carry the full Cyrillic block: the
        // companion's encodable check passes for Russian text, so the
        // serif companion face is used (not the CJK main font).
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSerif-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        for ch in "РусскийтекстЁё".chars() {
            assert!(
                font.charmap().map(ch).is_some(),
                "Liberation Serif must map Cyrillic {ch:?}"
            );
        }
        // The script detector identifies the text as Cyrillic.
        assert_eq!(detect_script("Русский текст"), TargetScript::Cyrillic);
    }

    #[test]
    fn kana_and_hangul_fall_back_to_the_main_font() {
        // Liberation companions do NOT carry CJK: kana and hangul fail
        // the encodable check and the main --font face handles them.
        let font_data =
            include_bytes!("../../tests/assets/fonts/LiberationSerif-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        for ch in "あいうえおアイウエオ".chars() {
            assert!(
                font.charmap().map(ch).is_none(),
                "Liberation Serif must NOT map kana {ch:?}"
            );
        }
        for ch in "한국어텍스트".chars() {
            assert!(
                font.charmap().map(ch).is_none(),
                "Liberation Serif must NOT map hangul {ch:?}"
            );
        }
        // The main CJK font (Noto Serif CJK SC) DOES carry kana + hangul.
        let main_font_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-content/data/fonts/NotoSerifCJKsc-Regular.otf"
        );
        if let Ok(main_data) = std::fs::read(main_font_path) {
            let main = FontRef::new(&main_data).expect("main font");
            assert!(main.charmap().map('あ').is_some(), "main font covers kana");
            assert!(main.charmap().map('한').is_some(), "main font covers hangul");
        }
        // Script detection.
        assert_eq!(detect_script("これは日本語です"), TargetScript::Kana);
        assert_eq!(detect_script("한국어 텍스트"), TargetScript::Hangul);
        assert_eq!(detect_script("Hello world"), TargetScript::Latin);
    }

    #[test]
    fn open_url_tail_is_recognised_for_line_broken_urls() {
        assert!(ends_in_open_url("URL: https:"));
        assert!(ends_in_open_url("see https://www.sciencedirect.com/science/"));
        assert!(!ends_in_open_url("a normal sentence."));
        assert!(starts_url_continuation("//dx.doi.org/10.1"));
        assert!(!starts_url_continuation(" Next sentence"));
    }
