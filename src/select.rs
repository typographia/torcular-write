//! Geometry-aware selection of text-showing operators.
//!
//! The surgical strip needs to remove only the source lines a translation
//! replaced.  A content stream is bytes, so the unit of deletion is the
//! show operator (Tj TJ ' ") with its operands; this module walks a page's
//! streams in execution order (page content, then Form XObjects at Do),
//! tracks the text matrix / CTM / text state the way a viewer does, and
//! reports the byte span of every show operator whose page-space box
//! intersects one of the caller's rectangles.
//!
//! It is deliberately conservative: a show operator whose geometry cannot be
//! established (unknown /Tf name, a vertical writing mode, a stream that
//! will not decode) is left in place and counted, so the caller can report
//! it.  Removing a line that was not translated would be a visible loss;
//! leaving a translated line in place is only a duplicate.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use torcular_content::substitute::FontSearch;
use torcular_content::{Font, fonts_for_resources};
use torcular_layout::Rect;
use torcular_syntax::lopdf::ObjectId;
use torcular_syntax::{Document, Object};

/// How far a show box may miss a selection box and still count as selected
/// (glyph metrics come from a width table, hinting may differ).
const BOX_TOLERANCE_PT: f64 = 0.5;

/// Selected show-operator byte spans, keyed by the stream they live in.
#[derive(Debug, Default)]
pub(crate) struct ShowSelection {
    /// Page content streams.
    pub streams: HashMap<ObjectId, Vec<Range<usize>>>,
    /// Form XObject content streams.
    pub forms: HashMap<ObjectId, Vec<Range<usize>>>,
    /// Show operators selected for deletion.
    pub selected_ops: usize,
    /// Show operators left because their box missed every rectangle.
    pub kept_ops: usize,
    /// Show operators left because their geometry was unknown.
    pub unresolved_ops: usize,
    /// Forms whose text stayed whole: undecodable stream or unaddressable id.
    pub unscanned_forms: usize,
    /// Forms reached from more than one matrix with different selections; the
    /// union of their selections is removed (reported, not silently widened).
    pub shared_forms: usize,
}

impl ShowSelection {
    pub(crate) fn stream(&self, id: ObjectId) -> &[Range<usize>] {
        self.streams.get(&id).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn form(&self, id: ObjectId) -> &[Range<usize>] {
        self.forms.get(&id).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// A PDF matrix [a b c d e f], applied to column vectors.
#[derive(Clone, Copy, Debug)]
struct Matrix([f64; 6]);

impl Matrix {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// self applied first, then outer.
    fn then(self, outer: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = outer.0;
        Self([
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ])
    }

    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    fn translated(tx: f64, ty: f64) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, tx, ty])
    }
}

/// Text state parameters that q/Q save and restore (ISO 32000-1 8.4.1,
/// 9.3).  The text matrix itself is not part of the graphics state.
#[derive(Clone)]
struct TextParams {
    font: Option<Font>,
    size: f64,
    char_spacing: f64,
    word_spacing: f64,
    hscale: f64,
    leading: f64,
    rise: f64,
    render_mode: u8,
}

impl Default for TextParams {
    fn default() -> Self {
        Self {
            font: None,
            size: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            hscale: 1.0,
            leading: 0.0,
            rise: 0.0,
            render_mode: 0,
        }
    }
}

/// A resource scope: the page's, or one Form XObject's.
struct Frame {
    fonts: Rc<BTreeMap<Vec<u8>, Font>>,
    resources: Option<Object>,
}

struct SavedState {
    ctm: Matrix,
    params: TextParams,
}

struct Walker<'a> {
    document: &'a Document,
    search: &'a FontSearch,
    boxes: Vec<[f64; 4]>,
    frames: Vec<Frame>,
    stack: Vec<SavedState>,
    ctm: Matrix,
    params: TextParams,
    tm: Matrix,
    tlm: Matrix,
    out: ShowSelection,
    /// Text object currently open and whether it selects a clipping render
    /// mode; such objects are kept whole (their glyph outlines build a clip).
    clip_object: bool,
    form_depth: usize,
    /// Form ids currently on the recursion stack (cycle guard).
    form_stack: Vec<ObjectId>,
    /// Forms already visited, to notice conflicting selections.
    visited_forms: HashMap<ObjectId, usize>,
}

impl<'a> Walker<'a> {
    fn new(document: &'a Document, search: &'a FontSearch, boxes: &[Rect]) -> Self {
        Self {
            document,
            search,
            boxes: boxes.iter().map(rect_points).collect(),
            frames: Vec::new(),
            stack: Vec::new(),
            ctm: Matrix::IDENTITY,
            params: TextParams::default(),
            tm: Matrix::IDENTITY,
            tlm: Matrix::IDENTITY,
            out: ShowSelection::default(),
            clip_object: false,
            form_depth: 0,
            form_stack: Vec::new(),
            visited_forms: HashMap::new(),
        }
    }

    fn record(&mut self, key: Option<ObjectId>, span: Range<usize>, is_form: bool) {
        let Some(key) = key else {
            // No object id: the span cannot be addressed, keep the text.
            self.out.unresolved_ops += 1;
            return;
        };
        let map = if is_form {
            &mut self.out.forms
        } else {
            &mut self.out.streams
        };
        map.entry(key).or_default().push(span);
    }

    fn walk(&mut self, data: &[u8], key: Option<ObjectId>, is_form: bool) {
        let mut lexer = Lexer::new(data);
        let mut operands: Vec<Token> = Vec::new();
        let mut operands_start: Option<usize> = None;
        loop {
            let Some((token, range)) = lexer.next_token() else {
                break;
            };
            match token {
                Token::Keyword(keyword) => {
                    let span = operands_start.unwrap_or(range.start)..range.end;
                    if keyword == b"BI" {
                        lexer.skip_inline_image();
                        operands.clear();
                        operands_start = None;
                        continue;
                    }
                    if is_show_operator(&keyword) {
                        self.show(&keyword, &operands, span, key, is_form);
                    } else {
                        self.apply(&keyword, &operands);
                    }
                    operands.clear();
                    operands_start = None;
                }
                Token::Array(items) => {
                    operands_start.get_or_insert(range.start);
                    operands.push(Token::Array(items));
                }
                other => {
                    operands_start.get_or_insert(range.start);
                    operands.push(other);
                }
            }
        }
    }

    fn apply(&mut self, keyword: &[u8], operands: &[Token]) {
        match keyword {
            b"q" => self.stack.push(SavedState {
                ctm: self.ctm,
                params: self.params.clone(),
            }),
            b"Q" => {
                if let Some(saved) = self.stack.pop() {
                    self.ctm = saved.ctm;
                    self.params = saved.params;
                }
            }
            b"cm" => {
                if let Some(matrix) = matrix_operands(operands, 6) {
                    self.ctm = matrix.then(self.ctm);
                }
            }
            b"BT" => {
                self.tm = Matrix::IDENTITY;
                self.tlm = Matrix::IDENTITY;
                self.clip_object = false;
            }
            b"ET" => self.clip_object = false,
            b"Tf" => {
                let name = operands.iter().find_map(|token| match token {
                    Token::Name(name) => Some(name.clone()),
                    _ => None,
                });
                self.params.size = operands
                    .get(1)
                    .and_then(|token| match token {
                        Token::Number(value) => Some(*value),
                        _ => None,
                    })
                    .unwrap_or(0.0);
                if let Some(name) = name {
                    // A name the resource dictionary does not list leaves the
                    // previous font in place, exactly like a viewer.
                    if let Some(font) = self
                        .frames
                        .last()
                        .and_then(|frame| frame.fonts.get(&name))
                        .cloned()
                    {
                        self.params.font = Some(font);
                    }
                }
            }
            b"Tc" => self.params.char_spacing = number_at(operands, 0).unwrap_or(0.0),
            b"Tw" => self.params.word_spacing = number_at(operands, 0).unwrap_or(0.0),
            b"Tz" => self.params.hscale = number_at(operands, 0).unwrap_or(100.0) / 100.0,
            b"TL" => self.params.leading = number_at(operands, 0).unwrap_or(0.0),
            b"Ts" => self.params.rise = number_at(operands, 0).unwrap_or(0.0),
            b"Tr" => {
                if let Some(value) = number_at(operands, 0) {
                    if (0.0..=7.0).contains(&value) {
                        self.params.render_mode = value as u8;
                        if (4..=7).contains(&self.params.render_mode) {
                            self.clip_object = true;
                        }
                    }
                }
            }
            b"Td" | b"TD" => {
                if keyword == b"TD" {
                    self.params.leading = -number_at(operands, 1).unwrap_or(0.0);
                }
                let tx = number_at(operands, 0).unwrap_or(0.0);
                let ty = number_at(operands, 1).unwrap_or(0.0);
                self.tlm = Matrix::translated(tx, ty).then(self.tlm);
                self.tm = self.tlm;
            }
            b"T*" => self.next_line(),
            b"Tm" => {
                if let Some(matrix) = matrix_operands(operands, 6) {
                    self.tlm = matrix;
                    self.tm = matrix;
                }
            }
            b"Do" => self.do_form(operands),
            _ => {}
        }
    }

    fn next_line(&mut self) {
        let ty = -self.params.leading;
        self.tlm = Matrix::translated(0.0, ty).then(self.tlm);
        self.tm = self.tlm;
    }

    fn show(
        &mut self,
        keyword: &[u8],
        operands: &[Token],
        span: Range<usize>,
        key: Option<ObjectId>,
        is_form: bool,
    ) {
        if keyword == b"'" {
            self.next_line();
        } else if keyword == b"\"" {
            self.params.word_spacing = number_at(operands, 0).unwrap_or(self.params.word_spacing);
            self.params.char_spacing = number_at(operands, 1).unwrap_or(self.params.char_spacing);
            self.next_line();
        }
        let text_index = if keyword == b"\"" { 2 } else { 0 };
        let mut advance = 0.0f64;
        let mut text_box: Option<[f64; 4]> = None;
        if let Some(operand) = operands.get(text_index) {
            self.collect_box(operand, &mut advance, &mut text_box);
        }
        let known = self.params.font.is_some() && text_box.is_some();
        if !known || self.clip_object {
            self.out.unresolved_ops += 1;
            self.tm = Matrix::translated(advance, 0.0).then(self.tm);
            return;
        }
        let text_box = text_box.expect("checked above");
        let matrix = self.tm.then(self.ctm);
        let page_box = transform_box(matrix, text_box);
        if intersects(page_box, &self.boxes) {
            self.out.selected_ops += 1;
            self.record(key, span, is_form);
        } else {
            self.out.kept_ops += 1;
        }
        self.tm = Matrix::translated(advance, 0.0).then(self.tm);
    }

    /// Accumulates the total advance (text space) and the ink box (text space
    /// user units, rise included) of a show operand.
    fn collect_box(&self, operand: &Token, advance: &mut f64, union: &mut Option<[f64; 4]>) {
        let Some(font) = self.params.font.as_ref() else {
            return;
        };
        match operand {
            Token::Text(bytes) => self.string_box(font, bytes, advance, union),
            Token::Array(items) => {
                for item in items {
                    match item {
                        Token::Text(bytes) => self.string_box(font, bytes, advance, union),
                        Token::Number(value) => {
                            *advance -= value / 1000.0 * self.params.size * self.params.hscale;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn string_box(
        &self,
        font: &Font,
        bytes: &[u8],
        advance: &mut f64,
        union: &mut Option<[f64; 4]>,
    ) {
        if font.vertical {
            return;
        }
        let size = self.params.size;
        let hscale = self.params.hscale;
        let start = *advance;
        let mut width_em = 0.0f64;
        for chunk in font.code_chunks(bytes) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let width = font.width(code) / 1000.0;
            width_em += width;
            let is_space = chunk.len() == 1 && chunk[0] == b' ';
            let spacing = self.params.char_spacing
                + if is_space {
                    self.params.word_spacing
                } else {
                    0.0
                };
            *advance += (width * size + spacing) * hscale;
        }
        let (mut y_max, mut y_min) = font.show_band(bytes);
        // A Type 1 font with no /FontDescriptor and no program has no ink
        // box; a degenerate band would make every box zero-height and no
        // selection could ever match it.  Use the em box instead.
        if (y_max - y_min).abs() < 1e-6 {
            y_max = 1.0;
            y_min = -0.25;
        }
        let ink = font.show_ink_box(bytes);
        let (ink_left, ink_right) = ink.map(|ink| (ink[0], ink[2])).unwrap_or((0.0, width_em));
        let x0 = start + ink_left.min(0.0) * size * hscale;
        let x1 = start + width_em.max(ink_right) * size * hscale;
        let y0 = y_min * size + self.params.rise;
        let y1 = y_max * size + self.params.rise;
        let bbox = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
        *union = Some(match *union {
            Some(current) => [
                current[0].min(bbox[0]),
                current[1].min(bbox[1]),
                current[2].max(bbox[2]),
                current[3].max(bbox[3]),
            ],
            None => bbox,
        });
    }

    fn do_form(&mut self, operands: &[Token]) {
        let Some(name) = operands.iter().find_map(|token| match token {
            Token::Name(name) => Some(name.clone()),
            _ => None,
        }) else {
            return;
        };
        if self.form_depth > 8 {
            return;
        }
        let Some(frame) = self.frames.last() else {
            return;
        };
        let Some(resources) = frame.resources.as_ref() else {
            return;
        };
        let Some(xobjects) = resolve_dict(self.document, resources)
            .and_then(|resources| resources.get(b"XObject").ok().cloned())
            .and_then(|value| resolve_dict(self.document, &value).cloned())
        else {
            return;
        };
        let Some(value) = xobjects.get(name.as_slice()).ok().cloned() else {
            return;
        };
        let key = match &value {
            Object::Reference(id) => Some(*id),
            _ => None,
        };
        let Some(stream) =
            resolve_object(self.document, &value).and_then(|object| object.as_stream().ok())
        else {
            return;
        };
        if !stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|value| value.as_name().ok())
            .is_some_and(|name| name == b"Form")
        {
            return;
        }
        if key.is_some_and(|key| self.form_stack.contains(&key)) {
            return;
        }
        let Ok(data) = stream.get_plain_content() else {
            self.out.unscanned_forms += 1;
            return;
        };
        let matrix = stream
            .dict
            .get(b"Matrix")
            .ok()
            .and_then(|value| matrix_object(self.document, value))
            .unwrap_or(Matrix::IDENTITY);
        let form_resources = stream.dict.get(b"Resources").ok().cloned();
        let fonts = match form_resources.as_ref() {
            Some(resources) => Rc::new(fonts_for_resources(self.document, resources, self.search)),
            None => Rc::clone(&frame.fonts),
        };
        let resources = form_resources.or_else(|| frame.resources.clone());

        let saved_ctm = self.ctm;
        let saved_params = self.params.clone();
        self.ctm = matrix.then(self.ctm);
        self.frames.push(Frame { fonts, resources });
        let before = key.map(|key| self.out.forms.get(&key).map_or(0, Vec::len));
        if let Some(key) = key {
            self.form_stack.push(key);
            *self.visited_forms.entry(key).or_insert(0) += 1;
        }
        self.form_depth += 1;
        self.walk(&data, key, true);
        self.form_depth -= 1;
        if let Some(key) = key {
            self.form_stack.pop();
            let after = self.out.forms.get(&key).map_or(0, Vec::len);
            let reused = self.visited_forms.get(&key).copied().unwrap_or(0) > 1;
            if before.is_some_and(|before| after > before) && reused {
                self.out.shared_forms += 1;
            }
        }
        self.frames.pop();
        self.ctm = saved_ctm;
        self.params = saved_params;
    }
}

fn is_show_operator(keyword: &[u8]) -> bool {
    matches!(keyword, b"Tj" | b"TJ" | b"'" | b"\"")
}

fn rect_points(rect: &Rect) -> [f64; 4] {
    [
        rect.left as f64 / 1_000_000.0,
        rect.bottom as f64 / 1_000_000.0,
        rect.right as f64 / 1_000_000.0,
        rect.top as f64 / 1_000_000.0,
    ]
}

fn transform_box(matrix: Matrix, bbox: [f64; 4]) -> [f64; 4] {
    let corners = [
        matrix.apply(bbox[0], bbox[1]),
        matrix.apply(bbox[2], bbox[1]),
        matrix.apply(bbox[2], bbox[3]),
        matrix.apply(bbox[0], bbox[3]),
    ];
    let mut out = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for (x, y) in corners {
        out[0] = out[0].min(x);
        out[1] = out[1].min(y);
        out[2] = out[2].max(x);
        out[3] = out[3].max(y);
    }
    out
}

fn intersects(show: [f64; 4], boxes: &[[f64; 4]]) -> bool {
    let show_area = (show[2] - show[0]) * (show[3] - show[1]);
    if show_area <= 1e-6 {
        // An empty or zero-width show (a positioning-only `() Tj`) has no box;
        // it belongs to the line its origin sits on.
        let (x, y) = ((show[0] + show[2]) * 0.5, (show[1] + show[3]) * 0.5);
        return boxes.iter().any(|select| {
            x >= select[0] - BOX_TOLERANCE_PT
                && x <= select[2] + BOX_TOLERANCE_PT
                && y >= select[1] - BOX_TOLERANCE_PT
                && y <= select[3] + BOX_TOLERANCE_PT
        });
    }
    boxes.iter().any(|select| {
        let left = show[0].max(select[0] - BOX_TOLERANCE_PT);
        let bottom = show[1].max(select[1] - BOX_TOLERANCE_PT);
        let right = show[2].min(select[2] + BOX_TOLERANCE_PT);
        let top = show[3].min(select[3] + BOX_TOLERANCE_PT);
        if right <= left || top <= bottom {
            return false;
        }
        // A show operator belongs to the line it paints.  A large glyph that
        // merely overlaps a translated line (text painted over text on a test
        // sheet) is not part of it and must stay.
        (right - left) * (top - bottom) / show_area >= 0.5
    })
}

fn number_at(operands: &[Token], index: usize) -> Option<f64> {
    operands
        .iter()
        .filter_map(|token| match token {
            Token::Number(value) => Some(*value),
            _ => None,
        })
        .nth(index)
}

fn matrix_operands(operands: &[Token], count: usize) -> Option<Matrix> {
    let values: Vec<f64> = operands
        .iter()
        .filter_map(|token| match token {
            Token::Number(value) => Some(*value),
            _ => None,
        })
        .collect();
    if values.len() < count {
        return None;
    }
    let values = &values[values.len() - count..];
    Some(Matrix([
        values[0], values[1], values[2], values[3], values[4], values[5],
    ]))
}

fn matrix_object(document: &Document, value: &Object) -> Option<Matrix> {
    let array = match resolve_object(document, value)? {
        Object::Array(array) => array,
        _ => return None,
    };
    let values: Vec<f64> = array
        .iter()
        .filter_map(|value| match resolve_object(document, value) {
            Some(Object::Integer(value)) => Some(*value as f64),
            Some(Object::Real(value)) => Some(f64::from(*value)),
            _ => None,
        })
        .collect();
    if values.len() != 6 {
        return None;
    }
    Some(Matrix([
        values[0], values[1], values[2], values[3], values[4], values[5],
    ]))
}

fn resolve_object<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Object> {
    match value {
        Object::Reference(id) => document.get_object(*id).ok(),
        _ => Some(value),
    }
}

fn resolve_dict<'a>(
    document: &'a Document,
    value: &'a Object,
) -> Option<&'a torcular_syntax::Dictionary> {
    resolve_object(document, value).and_then(|object| object.as_dict().ok())
}

/// The public entry point: page-space rectangles in PDF points (bottom-left
/// origin) to the byte spans to delete.
pub(crate) fn select_show_ops(
    document: &Document,
    page_id: ObjectId,
    boxes: &[Rect],
    search: &FontSearch,
) -> ShowSelection {
    let mut walker = Walker::new(document, search, boxes);
    if boxes.is_empty() {
        return walker.out;
    }
    let page_dict = match document.get_dictionary(page_id) {
        Ok(dict) => dict.clone(),
        Err(_) => return walker.out,
    };
    let resources = effective_resources(document, &page_dict);
    let fonts = resources
        .as_ref()
        .map(|resources| Rc::new(fonts_for_resources(document, resources, search)))
        .unwrap_or_else(|| Rc::new(BTreeMap::new()));
    walker.frames.push(Frame { fonts, resources });
    for stream_id in document.get_page_contents(page_id) {
        let data = document
            .get_object(stream_id)
            .ok()
            .and_then(|object| object.as_stream().ok())
            .and_then(|stream| stream.get_plain_content().ok());
        let Some(data) = data else {
            continue;
        };
        walker.walk(&data, Some(stream_id), false);
    }
    walker.out
}

/// The resource dictionary a page paints with: its own /Resources when
/// present, otherwise the nearest ancestor's (ISO 32000-1 7.7.3.4).
fn effective_resources(
    document: &Document,
    page_dict: &torcular_syntax::Dictionary,
) -> Option<Object> {
    let mut current = Some(page_dict.clone());
    let mut guard = 0;
    while let Some(dict) = current {
        guard += 1;
        if guard > 64 {
            return None;
        }
        if let Ok(value) = dict.get(b"Resources") {
            return Some(value.clone());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|value| value.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok())
            .cloned();
    }
    None
}

enum Token {
    Number(f64),
    Text(Vec<u8>),
    Name(Vec<u8>),
    Array(Vec<Token>),
    Keyword(Vec<u8>),
    Other,
}

struct Lexer<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Lexer<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn next_token(&mut self) -> Option<(Token, Range<usize>)> {
        let data = self.data;
        while self.at < data.len() {
            let byte = data[self.at];
            if is_space(byte) {
                self.at += 1;
                continue;
            }
            if byte == b'%' {
                while self.at < data.len() && data[self.at] != b'\r' && data[self.at] != b'\n' {
                    self.at += 1;
                }
                continue;
            }
            break;
        }
        if self.at >= data.len() {
            return None;
        }
        let start = self.at;
        let byte = data[self.at];
        let token = match byte {
            b'(' => Token::Text(self.literal_string()),
            b'<' if data.get(self.at + 1) == Some(&b'<') => {
                self.at += 2;
                Token::Other
            }
            b'<' => Token::Text(self.hex_string()),
            b'>' => {
                self.at += if data.get(self.at + 1) == Some(&b'>') {
                    2
                } else {
                    1
                };
                Token::Other
            }
            b'[' => {
                self.at += 1;
                Token::Array(self.array())
            }
            b']' | b'{' | b'}' | b')' => {
                self.at += 1;
                Token::Other
            }
            b'/' => {
                self.at += 1;
                Token::Name(self.name())
            }
            _ if byte == b'-' || byte == b'+' || byte == b'.' || byte.is_ascii_digit() => {
                match self.number() {
                    Some(value) => Token::Number(value),
                    None => {
                        self.at += 1;
                        Token::Other
                    }
                }
            }
            _ if byte.is_ascii_alphanumeric() || byte == b'\'' || byte == b'"' => {
                let word_start = self.at;
                self.at += 1;
                while self.at < data.len() && !is_delimiter(data[self.at]) {
                    self.at += 1;
                }
                Token::Keyword(data[word_start..self.at].to_vec())
            }
            _ => {
                self.at += 1;
                Token::Other
            }
        };
        Some((token, start..self.at))
    }

    fn array(&mut self) -> Vec<Token> {
        let mut items = Vec::new();
        loop {
            let position = self.at;
            let Some((token, _)) = self.next_token() else {
                break;
            };
            match token {
                Token::Other if self.data[position..self.at].first() == Some(&b']') => break,
                Token::Other => {}
                other => items.push(other),
            }
        }
        items
    }

    fn name(&mut self) -> Vec<u8> {
        let data = self.data;
        let mut out = Vec::new();
        while self.at < data.len() && !is_delimiter(data[self.at]) {
            if data[self.at] == b'#' && self.at + 2 < data.len() {
                let high = hex_value(data[self.at + 1]);
                let low = hex_value(data[self.at + 2]);
                if let (Some(high), Some(low)) = (high, low) {
                    out.push(high << 4 | low);
                    self.at += 3;
                    continue;
                }
            }
            out.push(data[self.at]);
            self.at += 1;
        }
        out
    }

    fn number(&mut self) -> Option<f64> {
        let data = self.data;
        let start = self.at;
        while self.at < data.len() && !is_delimiter(data[self.at]) {
            self.at += 1;
        }
        std::str::from_utf8(&data[start..self.at])
            .ok()
            .and_then(|text| text.parse::<f64>().ok())
    }

    fn literal_string(&mut self) -> Vec<u8> {
        let data = self.data;
        self.at += 1;
        let mut out = Vec::new();
        let mut depth = 1usize;
        while self.at < data.len() {
            let byte = data[self.at];
            self.at += 1;
            match byte {
                b'\\' => {
                    if self.at >= data.len() {
                        break;
                    }
                    let escaped = data[self.at];
                    self.at += 1;
                    match escaped {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'(' => out.push(b'('),
                        b')' => out.push(b')'),
                        b'\\' => out.push(b'\\'),
                        b'\r' => {
                            if data.get(self.at) == Some(&b'\n') {
                                self.at += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut value = u32::from(escaped - b'0');
                            let mut count = 1;
                            while count < 3 {
                                match data.get(self.at) {
                                    Some(digit @ b'0'..=b'7') => {
                                        value = value * 8 + u32::from(digit - b'0');
                                        self.at += 1;
                                        count += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(value as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'(' => {
                    depth += 1;
                    out.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push(byte);
                }
                other => out.push(other),
            }
        }
        out
    }

    fn hex_string(&mut self) -> Vec<u8> {
        let data = self.data;
        self.at += 1;
        let mut out = Vec::new();
        let mut high: Option<u8> = None;
        while self.at < data.len() {
            let byte = data[self.at];
            self.at += 1;
            if byte == b'>' {
                break;
            }
            if is_space(byte) {
                continue;
            }
            let Some(value) = hex_value(byte) else {
                continue;
            };
            match high.take() {
                Some(high) => out.push(high << 4 | value),
                None => high = Some(value),
            }
        }
        if let Some(high) = high {
            out.push(high << 4);
        }
        out
    }

    /// BI <dict> ID <data> EI: the dictionary lexes as ordinary tokens, so
    /// the caller only has to jump over the binary data.
    fn skip_inline_image(&mut self) {
        let data = self.data;
        while self.at < data.len() {
            let start = self.at;
            if is_space(data[self.at]) {
                self.at += 1;
                continue;
            }
            if data[self.at].is_ascii_alphabetic() {
                self.at += 1;
                while self.at < data.len() && !is_delimiter(data[self.at]) {
                    self.at += 1;
                }
                if &data[start..self.at] == b"ID" {
                    if self.at < data.len() && is_space(data[self.at]) {
                        self.at += 1;
                    }
                    break;
                }
            } else if data[self.at] == b'(' {
                let _ = self.literal_string();
            } else if data[self.at] == b'<' {
                let _ = self.hex_string();
            } else {
                self.at += 1;
            }
        }
        while self.at + 1 < data.len() {
            if is_space(data[self.at])
                && data[self.at + 1] == b'E'
                && data.get(self.at + 2) == Some(&b'I')
                && (self.at + 3 == data.len() || is_delimiter(data[self.at + 3]))
            {
                self.at += 3;
                return;
            }
            self.at += 1;
        }
        self.at = data.len();
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x00 | 0x0c)
}

fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    ) || is_space(byte)
}
