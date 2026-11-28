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
//! Measurement only: the PDF output still writes Unicode text (the writer's
//! Type0/Identity-H path), so shaping changes line breaks and fit sizes, not
//! glyph ids.  Emitting shaped GIDs/TJ adjustments is the separate T-TYPE-1b2
//! format decision.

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

