//! Shaped text measurement for the reflow layout pass.
//!
//! The layout engine has to predict how wide the writer will paint a line.
//! Character-by-character advances (skrifa, `Font::width`) ignore kerning and
//! never apply the shaping a complex script needs: Arabic letters keep their
//! isolated forms and get the wrong advance, and a Latin kern pair such as
//! `AV` measures wider than the run the renderer draws.  This module runs the
//! full OpenType layout with rustybuzz (HarfBuzz port) and sums the shaped
//! advances, which is exactly what pdfium does through HarfBuzz/FreeType
//! (`CFX_Font::LoadGlyph` advances come from the shaped run in
//! `cpdf_textobject.cpp`).
//!
//! The writer can also use this shaping for output: `shape_one_to_one` returns
//! the per-glyph advances of a plain left-to-right run, and `torcular-write`
//! turns them into TJ adjustments that pull each glyph from its `hmtx` advance
//! onto the shaped one (T-TYPE-1b2).  Runs with substitutions (ligatures,
//! joined Arabic) decline and stay on plain `Tj`, so only their measurement is
//! shaped.

use rustybuzz::{Face, UnicodeBuffer};

/// True when `font_data` is an sfnt/CFF face rustybuzz can parse.  The
/// translate report records this as `shaped_measure` so a run that fell back
/// to per-character advances is visible in the JSON.
pub fn shaping_supported(font_data: &[u8]) -> bool {
    !font_data.is_empty() && Face::from_slice(font_data, 0).is_some()
}

/// Sums the shaped horizontal advances of `text` at `size` points.
///
/// Direction and script come from the text itself (Arabic joins and runs
/// right-to-left), so the advance sum is the same either way.  Returns `None`
/// when the face cannot be parsed or when a non-space character has no glyph:
/// callers keep their previous fallback instead of measuring .notdef boxes.
pub fn measure_shaped_text_width(font_data: &[u8], text: &str, size: f64) -> Option<f64> {
    if font_data.is_empty() || !size.is_finite() {
        return None;
    }
    if text.is_empty() {
        return Some(0.0);
    }
    let face = Face::from_slice(font_data, 0)?;
    // A face that cannot map a character would shape it to .notdef and report
    // a width the writer cannot reproduce; leave those runs to the fallback.
    if text
        .chars()
        .any(|ch| !ch.is_whitespace() && !ch.is_control() && face.glyph_index(ch).is_none())
    {
        return None;
    }
    let units_per_em = face.units_per_em().max(1) as f64;
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    buffer.guess_segment_properties();
    let glyphs = rustybuzz::shape(&face, &[], buffer);
    let advances: f64 = glyphs
        .glyph_positions()
        .iter()
        .map(|position| f64::from(position.x_advance))
        .sum();
    Some(advances / units_per_em * size)
}

/// Shaped width with the per-character skrifa advance as the fallback: the
/// entry point the layout pass uses when it has a caller-supplied face.
pub fn measure_text_width_shaped(font_data: &[u8], text: &str, size: f64) -> Option<f64> {
    measure_shaped_text_width(font_data, text, size)
        .or_else(|| super::measure_text_width(font_data, text, size))
}

/// One shaped glyph of a run that maps one-to-one onto its characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapedGlyph {
    /// Font glyph id, in the same space as the face charmap and the subsetter.
    pub glyph_id: u32,
    /// Horizontal advance in font units.
    pub x_advance: i32,
}

/// Shapes `text` and returns its glyphs with advances, but only when the run
/// is a plain left-to-right one-to-one mapping: one glyph per character, in
/// character order, each glyph the character's own cmap entry.
///
/// The caller writes those advances as TJ adjustments, so a substituted run
/// (an `fi` ligature, joined Arabic) must decline: its glyph count differs or
/// a glyph is not the character's nominal one, and a byte-level adjustment
/// could not reproduce it.  `units_per_em` converts the advances to
/// thousandths of an em.
pub fn shape_one_to_one(font_data: &[u8], text: &str) -> Option<(Vec<ShapedGlyph>, i32)> {
    if font_data.is_empty() || text.is_empty() {
        return None;
    }
    let face = Face::from_slice(font_data, 0)?;
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    buffer.guess_segment_properties();
    let glyphs = rustybuzz::shape(&face, &[], buffer);
    let infos = glyphs.glyph_infos();
    let positions = glyphs.glyph_positions();
    if infos.len() != text.chars().count() {
        return None;
    }
    let mut shaped = Vec::with_capacity(infos.len());
    for ((info, position), (offset, ch)) in infos.iter().zip(positions).zip(text.char_indices()) {
        // One cluster per character means no reordering and no ligature; the
        // glyph must also be the charmap entry, not a contextual substitute.
        if info.cluster as usize != offset {
            return None;
        }
        if face.glyph_index(ch).map(|glyph| u32::from(glyph.0)) != Some(info.glyph_id) {
            return None;
        }
        shaped.push(ShapedGlyph {
            glyph_id: info.glyph_id,
            x_advance: position.x_advance,
        });
    }
    Some((shaped, face.units_per_em().max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn liberation_sans() -> &'static [u8] {
        include_bytes!("../../torcular-content/data/fonts/LiberationSans-Regular.ttf")
    }

    /// Noto Sans Arabic, subset to the letters of "السلام" with GSUB intact so
    /// the joining forms survive (rebuild recipe in the fixture README).
    fn arabic() -> &'static [u8] {
        include_bytes!("../../torcular-content/data/fonts/test/noto-arabic-subset.ttf")
    }

    #[test]
    fn a_kern_pair_is_narrower_than_its_two_glyphs() {
        let size = 100.0;
        let shaped = measure_shaped_text_width(liberation_sans(), "AV", size).expect("AV");
        let separate = crate::measure_text_width(liberation_sans(), "A", size).unwrap()
            + crate::measure_text_width(liberation_sans(), "V", size).unwrap();
        assert!(
            shaped < separate - 0.1,
            "GPOS kern must pull AV below A+V: {shaped} vs {separate}"
        );
        let via_entry = measure_text_width_shaped(liberation_sans(), "AV", size).unwrap();
        assert!((via_entry - shaped).abs() < 1e-9);
    }

    #[test]
    fn arabic_joining_changes_the_advance() {
        let size = 100.0;
        let shaped =
            measure_shaped_text_width(arabic(), "السلام", size).expect("arabic shaped width");
        let naive = crate::measure_text_width(arabic(), "السلام", size).expect("naive");
        assert!(
            (shaped - naive).abs() > 0.1,
            "joined forms must move the advance: shaped {shaped} naive {naive}"
        );
    }

    #[test]
    fn a_face_without_the_glyphs_declines_instead_of_measuring_notdef() {
        // Liberation Sans has no Arabic: the shaped path must return None so
        // the caller keeps its previous fallback (and never measures .notdef).
        assert!(measure_shaped_text_width(liberation_sans(), "السلام", 10.0).is_none());
        assert!(measure_text_width_shaped(liberation_sans(), "السلام", 10.0).is_none());
    }

    #[test]
    fn a_plain_run_maps_one_glyph_per_character() {
        let (glyphs, units_per_em) = shape_one_to_one(liberation_sans(), "To AV").expect("plain");
        assert_eq!(glyphs.len(), 5);
        let face = Face::from_slice(liberation_sans(), 0).unwrap();
        for (glyph, ch) in glyphs.iter().zip("To AV".chars()) {
            assert_eq!(
                Some(glyph.glyph_id),
                face.glyph_index(ch).map(|gid| u32::from(gid.0)),
                "glyph order must follow the characters"
            );
        }
        assert!(units_per_em > 0);
        // The kern shows up as a smaller advance than the two plain glyphs.
        let (av, _) = shape_one_to_one(liberation_sans(), "AV").unwrap();
        assert_eq!(av.len(), 2);
        let (a, _) = shape_one_to_one(liberation_sans(), "A").unwrap();
        let (v, _) = shape_one_to_one(liberation_sans(), "V").unwrap();
        assert!(av[0].x_advance < a[0].x_advance, "A in AV must be kerned");
        assert!(av[1].x_advance <= v[0].x_advance);
    }

    /// Noto Serif CJK subset to `f`, `i` and their liga glyph (rebuild
    /// recipe in the fixture README).  A ligature run must not be written as
    /// one adjustment per character.
    fn noto_fi_liga() -> &'static [u8] {
        include_bytes!("../../torcular-content/data/fonts/test/noto-serif-fi-liga-subset.otf")
    }

    #[test]
    fn a_substituted_run_declines() {
        // A ligature has fewer glyphs than characters, joined Arabic glyphs
        // are not the characters' cmap entries, and both run through GSUB.
        assert!(
            shape_one_to_one(noto_fi_liga(), "f").is_some(),
            "fixture must parse"
        );
        assert!(shape_one_to_one(noto_fi_liga(), "fi").is_none());
        assert!(shape_one_to_one(arabic(), "السلام").is_none());
        assert!(shape_one_to_one(liberation_sans(), "").is_none());
        assert!(shape_one_to_one(&[0x5au8; 64], "AV").is_none());
    }

    #[test]
    fn an_unparsable_font_falls_back_without_panicking() {
        let junk = [0x5au8; 64];
        assert!(!shaping_supported(&junk));
        assert!(measure_shaped_text_width(&junk, "AV", 10.0).is_none());
        assert!(measure_text_width_shaped(&junk, "AV", 10.0).is_none());
        assert!(measure_shaped_text_width(&[], "AV", 10.0).is_none());
        assert!(measure_shaped_text_width(liberation_sans(), "AV", f64::NAN).is_none());
        assert!(shaping_supported(liberation_sans()));
    }
}
