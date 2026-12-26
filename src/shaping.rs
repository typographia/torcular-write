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
//! The writer can also use this shaping for output.  `shape_one_to_one`
//! returns the per-glyph advances of a plain left-to-right run, and
//! `torcular-write` turns them into TJ adjustments that pull each glyph from
//! its `hmtx` advance onto the shaped one (T-TYPE-1b2).  `shape_ligature_run`
//! adds the glyph ids of a substituted run (a Latin ligature) with the source
//! text of each cluster, so the writer can subset those ids and publish a
//! ToUnicode entry per gid.  Runs that need bidi or mark reordering (joined
//! Arabic) still decline and keep plain `Tj`.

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

/// One shaped glyph: the id the run paints, its placement in font units, and
/// the byte offset of the source cluster it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapedGlyph {
    /// Font glyph id, in the same space as the face charmap and the subsetter.
    pub glyph_id: u32,
    /// Horizontal advance in font units.
    pub x_advance: i32,
    /// Horizontal offset the run places the glyph at, in font units.  A TJ
    /// array cannot carry it, so any non-zero offset disqualifies a run.
    pub x_offset: i32,
    /// Vertical offset the run places the glyph at, in font units.
    pub y_offset: i32,
    /// UTF-8 byte offset of the first character of the cluster this glyph
    /// belongs to (rustybuzz's `cluster` value).
    pub cluster: u32,
}

/// A shaped run: every glyph in paint order plus the em the advances use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShapedRun {
    /// Glyphs in visual order as the shaper emits them.
    pub glyphs: Vec<ShapedGlyph>,
    /// Font units per em; advances are divided by it to reach thousandths.
    pub units_per_em: i32,
}

/// Shapes `text` with the whole OpenType layout and keeps the placement.
fn shape_on_face(face: &Face<'_>, text: &str) -> ShapedRun {
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    buffer.guess_segment_properties();
    let glyphs = rustybuzz::shape(face, &[], buffer);
    let positions = glyphs.glyph_positions();
    let shaped = glyphs
        .glyph_infos()
        .iter()
        .zip(positions)
        .map(|(info, position)| ShapedGlyph {
            glyph_id: info.glyph_id,
            x_advance: position.x_advance,
            x_offset: position.x_offset,
            y_offset: position.y_offset,
            cluster: info.cluster,
        })
        .collect();
    ShapedRun {
        glyphs: shaped,
        units_per_em: face.units_per_em().max(1),
    }
}

/// Shapes `text` and returns every glyph with its advance, offsets and
/// cluster.  Unlike [`shape_one_to_one`] this keeps substitutions and
/// reordering, so it is the entry point for writing shaped glyph ids.
pub fn shape_run(font_data: &[u8], text: &str) -> Option<ShapedRun> {
    if font_data.is_empty() || text.is_empty() {
        return None;
    }
    let face = Face::from_slice(font_data, 0)?;
    Some(shape_on_face(&face, text))
}

/// The source text of every cluster, in ascending byte order.
///
/// `glyphs` may repeat a cluster (several glyphs out of one character); each
/// distinct cluster yields one string, so the result is shorter than `glyphs`
/// when the run reordered or split.  A cluster that does not fall on a UTF-8
/// boundary yields an empty string for that slot.
pub fn cluster_texts(text: &str, glyphs: &[ShapedGlyph]) -> Vec<String> {
    let mut clusters: Vec<u32> = glyphs.iter().map(|glyph| glyph.cluster).collect();
    clusters.sort_unstable();
    clusters.dedup();
    let end_of_text = text.len() as u32;
    clusters
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = clusters.get(index + 1).copied().unwrap_or(end_of_text);
            let (start, end) = (*start as usize, end as usize);
            if start <= end
                && end <= text.len()
                && text.is_char_boundary(start)
                && text.is_char_boundary(end)
            {
                text[start..end].to_string()
            } else {
                String::new()
            }
        })
        .collect()
}

/// Shapes `text` and returns the run only when it can be painted as its
/// shaped glyph ids, together with the cluster text in glyph (visual) order.
///
/// The guard is what a TJ array and a single ToUnicode entry per gid can
/// express: strictly monotonic clusters (one glyph per cluster, no repeated
/// reordering), no placement offsets, valid UTF-8 cluster boundaries, and at
/// least one glyph that is not the cluster's charmap entry (otherwise the
/// one-to-one path is already correct and must keep its bytes).  Decreasing
/// clusters are left-to-right visual glyphs for an RTL run such as joined
/// Arabic; zero-offset joining substitutions paint correctly in that order.
pub fn shape_ligature_run(font_data: &[u8], text: &str) -> Option<(ShapedRun, Vec<String>)> {
    if font_data.is_empty() || text.is_empty() {
        return None;
    }
    let face = Face::from_slice(font_data, 0)?;
    // A character the face cannot map shapes to .notdef, whose cluster text
    // and gid the writer cannot publish; keep such runs on the old path.
    if text
        .chars()
        .any(|ch| !ch.is_whitespace() && !ch.is_control() && face.glyph_index(ch).is_none())
    {
        return None;
    }
    let run = shape_on_face(&face, text);
    if run.glyphs.is_empty() {
        return None;
    }
    // Placement offsets have no TJ encoding.
    if run
        .glyphs
        .iter()
        .any(|glyph| glyph.x_offset != 0 || glyph.y_offset != 0)
    {
        return None;
    }
    let increasing = run
        .glyphs
        .windows(2)
        .all(|pair| pair[0].cluster < pair[1].cluster);
    let decreasing = run
        .glyphs
        .windows(2)
        .all(|pair| pair[0].cluster > pair[1].cluster);
    if !increasing && !decreasing {
        return None;
    }
    if run
        .glyphs
        .iter()
        .any(|glyph| !text.is_char_boundary(glyph.cluster as usize))
    {
        return None;
    }
    let sorted_texts = cluster_texts(text, &run.glyphs);
    if sorted_texts.len() != run.glyphs.len() || sorted_texts.iter().any(String::is_empty) {
        return None;
    }
    let mut cluster_map = std::collections::BTreeMap::new();
    let mut sorted_clusters: Vec<u32> = run.glyphs.iter().map(|glyph| glyph.cluster).collect();
    sorted_clusters.sort_unstable();
    for (cluster, cluster_text) in sorted_clusters.into_iter().zip(sorted_texts) {
        cluster_map.insert(cluster, cluster_text);
    }
    let texts: Vec<String> = run
        .glyphs
        .iter()
        .map(|glyph| cluster_map.get(&glyph.cluster).cloned())
        .collect::<Option<Vec<_>>>()?;
    let substituted = run
        .glyphs
        .iter()
        .zip(texts.iter())
        .any(|(glyph, cluster)| {
            cluster
                .chars()
                .next()
                .and_then(|ch| face.glyph_index(ch))
                .map(|glyph| u32::from(glyph.0))
                != Some(glyph.glyph_id)
        });
    if !substituted {
        return None;
    }
    Some((run, texts))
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
    let run = shape_on_face(&face, text);
    if run.glyphs.len() != text.chars().count() {
        return None;
    }
    for (glyph, (offset, ch)) in run.glyphs.iter().zip(text.char_indices()) {
        // One cluster per character means no reordering and no ligature; the
        // glyph must also be the charmap entry, not a contextual substitute.
        if glyph.cluster as usize != offset {
            return None;
        }
        if face.glyph_index(ch).map(|glyph| u32::from(glyph.0)) != Some(glyph.glyph_id) {
            return None;
        }
    }
    Some((run.glyphs, run.units_per_em))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn liberation_sans() -> &'static [u8] {
        include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf")
    }

    /// Noto Sans Arabic, subset to the letters of "السلام" with GSUB intact so
    /// the joining forms survive (rebuild recipe in the fixture README).
    fn arabic() -> &'static [u8] {
        include_bytes!("../tests/assets/fonts/noto-arabic-subset.ttf")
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
        include_bytes!("../tests/assets/fonts/noto-serif-fi-liga-subset.otf")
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
    fn a_ligature_run_keeps_its_glyph_and_cluster_text() {
        let (run, texts) = shape_ligature_run(noto_fi_liga(), "fi").expect("fi ligature");
        assert_eq!(run.glyphs.len(), 1, "the liga feature must merge fi");
        assert_eq!(run.glyphs[0].cluster, 0);
        assert_eq!(run.glyphs[0].x_offset, 0);
        assert_eq!(run.glyphs[0].y_offset, 0);
        assert_eq!(texts, vec!["fi".to_string()]);
        // The run must not be the characters' own glyphs: that is what makes
        // the one-to-one path decline and this one take over.
        let face = Face::from_slice(noto_fi_liga(), 0).unwrap();
        let f = face.glyph_index('f').unwrap().0;
        assert_ne!(run.glyphs[0].glyph_id, u32::from(f));
        assert_eq!(run.units_per_em, 1000);
    }

    #[test]
    fn cluster_texts_slice_at_the_cluster_offsets() {
        let run = shape_run(noto_fi_liga(), "ffi").expect("shaped ffi");
        let texts = cluster_texts("ffi", &run.glyphs);
        // Every byte of the run belongs to exactly one cluster, in order.
        assert_eq!(texts.concat(), "ffi");
        assert_eq!(texts.len(), run.glyphs.len());
        let (run, texts) = shape_ligature_run(noto_fi_liga(), "ffi").expect("ffi ligature");
        assert_eq!(run.glyphs.len(), texts.len());
        assert_eq!(texts.concat(), "ffi");
    }

    #[test]
    fn a_plain_run_has_nothing_to_substitute() {
        // Kerning alone is already expressible as a TJ adjustment, so the
        // shaped-id path must decline and keep the one-to-one bytes.
        assert!(shape_ligature_run(liberation_sans(), "To AV").is_none());
        assert!(shape_ligature_run(&[0x5au8; 64], "AV").is_none());
        assert!(shape_ligature_run(liberation_sans(), "").is_none());
        // A face without the characters must not publish .notdef ids.
        assert!(shape_ligature_run(liberation_sans(), "السلام").is_none());
    }

    #[test]
    fn joined_arabic_paints_shaped_glyphs_in_decreasing_cluster_order() {
        let run = shape_run(arabic(), "السلام").expect("arabic shaped run");
        assert!(
            run.glyphs
                .windows(2)
                .any(|pair| pair[0].cluster >= pair[1].cluster)
                || run.glyphs.iter().any(|glyph| glyph.x_offset != 0),
            "guard needs a property this run violates"
        );
        assert!(shape_one_to_one(arabic(), "السلام").is_none());
        let (shaped, texts) =
            shape_ligature_run(arabic(), "السلام").expect("joined Arabic must paint");
        assert_eq!(shaped.glyphs.len(), texts.len());
        assert!(shaped
            .glyphs
            .windows(2)
            .all(|pair| pair[0].cluster > pair[1].cluster));
        assert!(texts.iter().all(|text| !text.is_empty()));
        assert_eq!(texts.iter().rev().cloned().collect::<String>(), "السلام");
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
