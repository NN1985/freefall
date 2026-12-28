//! LaTeX in replies and labels, drawn as vector shapes inside the line.
use std::{borrow::Cow, collections::HashMap, ops::Range, sync::Arc};

use ratex_font::FontId;
use ratex_layout::{FallbackGlyphMetrics, LayoutOptions};
use ratex_types::{
    display_item::{DisplayItem, DisplayList},
    math_style::MathStyle,
    path_command::PathCommand,
};
use ttf_parser::{Face, GlyphId, OutlineBuilder};
use unicode_script::{Script, UnicodeScript};

use super::*;

/// Matches the x-height of the math fonts to the sans-serif text around them.
const MATH_SCALE: f32 = 1.2;
const MAX_SOURCE: usize = 2048;
const MAX_FORMULAS: usize = 64;
/// In em. Anything larger is a mistake or an attempt to exhaust memory.
const MAX_EXTENT: f64 = 400.0;

/// A formula in units of the surrounding font size, with y down from the baseline.
pub(super) struct Formula {
    shapes: Vec<Path>,
    pub(super) width: f32,
    pub(super) ascent: f32,
    pub(super) descent: f32,
}

impl Formula {
    /// Negative spacing can move symbols outside the reported size, and so off the card.
    fn is_contained(&self) -> bool {
        const SLACK: f32 = 0.5;
        self.shapes.iter().map(Path::bounds).all(|b| {
            b.left() >= -SLACK
                && b.right() <= self.width + SLACK
                && b.top() >= -self.ascent - SLACK
                && b.bottom() <= self.descent + SLACK
        })
    }

    pub(super) fn paint(&self, pixmap: &mut Pixmap, x: f32, y: f32, size: f32, color: Color) {
        let transform = Transform::from_translate(x, y).pre_scale(size, size);
        let paint = color.paint();
        for path in &self.shapes {
            pixmap.fill_path(path, &paint, FillRule::Winding, transform, None);
        }
    }
}

/// Part of a reply: plain text, or the formula drawn in place of its source.
pub(super) enum Segment<'a> {
    Text(&'a str),
    Math { formula: Formula, display: bool },
}

/// Split text at formulas. A formula that cannot be drawn stays in the text as written.
pub(super) fn split(text: &str) -> Vec<Segment<'_>> {
    let mut segments = Vec::new();
    let mut plain = 0;
    let mut from = 0;
    let mut unclosed = Vec::new();
    // Failed parses also count against the work budget.
    for _ in 0..MAX_FORMULAS {
        let Some(found) = next_formula(text, from, &mut unclosed) else {
            break;
        };
        from = found.outer.end;
        let Some(formula) = render(&text[found.inner], found.display) else {
            continue;
        };
        if plain < found.outer.start {
            segments.push(Segment::Text(&text[plain..found.outer.start]));
        }
        segments.push(Segment::Math {
            formula,
            display: found.display,
        });
        plain = found.outer.end;
    }
    if plain < text.len() {
        segments.push(Segment::Text(&text[plain..]));
    }
    segments
}

#[derive(Debug, PartialEq)]
struct Delimited {
    outer: Range<usize>,
    inner: Range<usize>,
    display: bool,
}

/// `unclosed` collects delimiters with no closing pair ahead, so each is searched for once.
fn next_formula(text: &str, mut at: usize, unclosed: &mut Vec<&'static str>) -> Option<Delimited> {
    while let Some(offset) = text[at..].find(['\\', '$', '`']) {
        let start = at + offset;
        let rest = &text[start..];
        let (open, close, display) = if rest.starts_with(r"\(") {
            (2, r"\)", false)
        } else if rest.starts_with(r"\[") {
            (2, r"\]", true)
        } else if rest.starts_with("$$") {
            (2, "$$", true)
        } else if rest.starts_with('$') {
            (1, "$", false)
        } else if rest.starts_with('`') {
            // Code keeps its delimiters.
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            at = start + ticks;
            if let Some(end) = text[at..].find(&rest[..ticks]) {
                at += end + ticks;
            }
            continue;
        } else {
            // An escaped character, such as \$ or \\, opens nothing.
            at = start + 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
            continue;
        };
        let inner = start + open;
        at = inner;
        if unclosed.contains(&close) {
            continue;
        }
        let Some(offset) = closing(&text[inner..], close) else {
            unclosed.push(close);
            continue;
        };
        let end = inner + offset;
        if !text[inner..end].trim().is_empty() && (close != "$" || single_dollars(text, start, end))
        {
            return Some(Delimited {
                outer: start..end + close.len(),
                inner: inner..end,
                display,
            });
        }
    }
    None
}

/// Find a closing delimiter that is not itself escaped.
fn closing(text: &str, close: &str) -> Option<usize> {
    let mut at = 0;
    loop {
        let start = at + text[at..].find(['\\', '$'])?;
        if text[start..].starts_with(close) {
            return Some(start);
        }
        let escaped = text[start..].starts_with('\\');
        at = start + 1;
        if escaped {
            at += text[at..].chars().next().map_or(0, char::len_utf8);
        }
    }
}

/// Tell `$x$` from prices, shell variables and templates.
fn single_dollars(text: &str, start: usize, end: usize) -> bool {
    let inner = &text[start + 1..end];
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '$' | '_');
    !inner.contains('\n')
        && !inner.starts_with(char::is_whitespace)
        && !inner.ends_with(char::is_whitespace)
        && !text[..start].ends_with(word)
        && !text[end + 1..].starts_with(|c| word(c) || matches!(c, '{' | '('))
}

fn render(source: &str, display: bool) -> Option<Formula> {
    if source.len() > MAX_SOURCE {
        return None;
    }
    let source = visual_order(source.trim())?;
    let nodes = ratex_parser::parse(&source).ok()?;
    let mut fallback = HashMap::new();
    let mut metrics = HashMap::new();
    for ch in source.chars().filter(|c| !c.is_ascii()) {
        if !fallback.contains_key(&ch)
            && let Some((glyph, size)) = system_glyph(ch)
        {
            fallback.insert(ch, glyph);
            metrics.insert(ch, size);
        }
    }
    let options = LayoutOptions {
        style: if display {
            MathStyle::Display
        } else {
            MathStyle::Text
        },
        ..LayoutOptions::default()
    };
    let layout = ratex_layout::layout_with_fallback_metrics(&nodes, &options, Arc::new(metrics));
    ratex_layout::validate_layout(&layout).ok()?;
    let list = ratex_layout::to_display_list(&layout);
    let sane = |v: f64| v.is_finite() && v.abs() <= MAX_EXTENT;
    if !(sane(list.width) && sane(list.height) && sane(list.depth)) || list.width <= 0.0 {
        return None;
    }
    let formula = Formula {
        shapes: shapes(&list, &fallback)?,
        width: list.width as f32 * MATH_SCALE,
        ascent: list.height as f32 * MATH_SCALE,
        descent: list.depth as f32 * MATH_SCALE,
    };
    formula.is_contained().then_some(formula)
}

/// The layout engine places every glyph left to right. Put Hebrew words in visual order,
/// and leave joining scripts, which also need shaping, to the text renderer.
fn visual_order(source: &str) -> Option<Cow<'_, str>> {
    if !source.chars().any(is_rtl) {
        return Some(Cow::Borrowed(source));
    }
    let simple = |c: char| !is_rtl(c) || matches!(c, 'א'..='ת' | '׳' | '״' | '־');
    if !source.chars().all(simple) {
        return None;
    }
    let mut out = String::with_capacity(source.len());
    // Reorder each run between commands and groups on its own.
    for run in source.split_inclusive(['\\', '{', '}', '&', '^', '_', '$']) {
        if run.chars().any(is_rtl) {
            let end = run.trim_end_matches(['\\', '{', '}', '&', '^', '_', '$']);
            let bidi = unicode_bidi::BidiInfo::new(end, None);
            for paragraph in &bidi.paragraphs {
                out.push_str(&bidi.reorder_line(paragraph, paragraph.range.clone()));
            }
            out.push_str(&run[end.len()..]);
        } else {
            out.push_str(run);
        }
    }
    Some(Cow::Owned(out))
}

pub(super) fn is_rtl(c: char) -> bool {
    use unicode_bidi::BidiClass::{AL, R};
    matches!(unicode_bidi::bidi_class(c), R | AL)
        || (matches!(c.script(), Script::Hebrew | Script::Arabic) && !c.is_ascii())
}

fn shapes(list: &DisplayList, fallback: &HashMap<char, Path>) -> Option<Vec<Path>> {
    let mut faces: HashMap<&str, Face<'static>> = HashMap::new();
    let mut out = Vec::with_capacity(list.items.len());
    let baseline = list.height;
    // Rules thinner than this vanish at reply sizes.
    let rule = |thickness: f64| thickness.max(0.05);
    let rect = |x: f64, y: f64, w: f64, h: f64| {
        Rect::from_xywh(
            x as f32 * MATH_SCALE,
            (y - baseline) as f32 * MATH_SCALE,
            w as f32 * MATH_SCALE,
            h as f32 * MATH_SCALE,
        )
        .map(PathBuilder::from_rect)
    };
    for item in &list.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                ..
            } => {
                let id = FontId::parse(font).unwrap_or(FontId::MainRegular);
                let ch = ratex_font::katex_ttf_glyph_char(id, *char_code);
                if ch.is_whitespace() {
                    continue;
                }
                let place = Transform::from_translate(
                    *x as f32 * MATH_SCALE,
                    (*y - baseline) as f32 * MATH_SCALE,
                )
                .pre_scale(*scale as f32 * MATH_SCALE, *scale as f32 * MATH_SCALE);
                let face = match faces.get(id.as_str()) {
                    Some(face) => Some(face),
                    None => {
                        if let Some(face) = math_face(id) {
                            faces.insert(id.as_str(), face);
                        }
                        faces.get(id.as_str())
                    }
                };
                let glyph = face.and_then(|face| outline(face, face.glyph_index(ch)?));
                // A missing symbol would silently change the meaning of the formula.
                let glyph = glyph.or_else(|| fallback.get(&ch).cloned())?;
                out.push(glyph.transform(place)?);
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                ..
            } => {
                let t = rule(*thickness);
                out.extend(rect(*x, y - t / 2.0, *width, t));
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                ..
            } => {
                // Replies have one color, so a \colorbox background would hide its text.
                if width.min(*height) < 0.2 {
                    out.extend(rect(*x, *y, *width, *height));
                }
            }
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                ..
            } => {
                let at = |px: f64, py: f64| {
                    (
                        (x + px) as f32 * MATH_SCALE,
                        (y + py - baseline) as f32 * MATH_SCALE,
                    )
                };
                // Subpaths can wind in opposite directions, so fill them one at a time.
                for part in commands.chunk_by(|_, next| !matches!(next, PathCommand::MoveTo { .. }))
                {
                    let Some(path) = subpath(part, at) else {
                        continue;
                    };
                    let path = if *fill {
                        Some(path)
                    } else {
                        path.stroke(&round_stroke(0.05 * MATH_SCALE), 64.0)
                    };
                    out.extend(path);
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn subpath(commands: &[PathCommand], at: impl Fn(f64, f64) -> (f32, f32)) -> Option<Path> {
    let mut builder = PathBuilder::new();
    for command in commands {
        match *command {
            PathCommand::MoveTo { x, y } => {
                let (x, y) = at(x, y);
                builder.move_to(x, y);
            }
            PathCommand::LineTo { x, y } => {
                let (x, y) = at(x, y);
                builder.line_to(x, y);
            }
            PathCommand::QuadTo { x1, y1, x, y } => {
                let ((x1, y1), (x, y)) = (at(x1, y1), at(x, y));
                builder.quad_to(x1, y1, x, y);
            }
            PathCommand::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                let ((x1, y1), (x2, y2), (x, y)) = (at(x1, y1), at(x2, y2), at(x, y));
                builder.cubic_to(x1, y1, x2, y2, x, y);
            }
            PathCommand::Close => builder.close(),
        }
    }
    builder.finish()
}

fn math_face(id: FontId) -> Option<Face<'static>> {
    let Cow::Borrowed(data) = ratex_katex_fonts::ttf_bytes(&format!("KaTeX_{}.ttf", id.as_str()))?
    else {
        return None;
    };
    Face::parse(data, 0).ok()
}

struct Outline {
    builder: PathBuilder,
    scale: f32,
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x * self.scale, -y * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x * self.scale, -y * self.scale);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let s = self.scale;
        self.builder.quad_to(x1 * s, -y1 * s, x * s, -y * s);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let s = self.scale;
        self.builder
            .cubic_to(x1 * s, -y1 * s, x2 * s, -y2 * s, x * s, -y * s);
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

fn outline(face: &Face<'_>, glyph: GlyphId) -> Option<Path> {
    let mut outline = Outline {
        builder: PathBuilder::new(),
        scale: 1.0 / f32::from(face.units_per_em()),
    };
    face.outline_glyph(glyph, &mut outline)?;
    outline.builder.finish()
}

/// Take letters the math fonts lack, such as Hebrew in \text{}, from the reply font.
fn system_glyph(ch: char) -> Option<(Path, FallbackGlyphMetrics)> {
    let letter = [Paragraph::plain(ch.to_string())];
    let buffer = shape_buffer(&letter, Metrics::new(1.0, 2.0), 100.0, Weight::NORMAL);
    let run = buffer.layout_runs().next()?;
    let [glyph] = run.glyphs else {
        return None;
    };
    if glyph.glyph_id == 0 {
        return None;
    }
    let font = with_font_system(|fonts| fonts.get_font(glyph.font_id, Weight::NORMAL))?;
    let index = with_font_system(|fonts| fonts.db().face(glyph.font_id).map(|f| f.index))?;
    let face = Face::parse(font.data(), index).ok()?;
    let path = outline(&face, GlyphId(glyph.glyph_id))?;
    let bounds = path.bounds();
    let size = FallbackGlyphMetrics {
        width: f64::from(glyph.w),
        height: f64::from(-bounds.top()).max(0.0),
        depth: f64::from(bounds.bottom()).max(0.0),
    };
    Some((path, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(text: &str) -> Vec<&str> {
        let mut found = Vec::new();
        let mut at = 0;
        let mut unclosed = Vec::new();
        while let Some(next) = next_formula(text, at, &mut unclosed) {
            at = next.outer.end;
            found.push(&text[next.inner]);
        }
        found
    }

    #[test]
    fn delimiters_select_formulas_and_leave_ordinary_text_alone() {
        assert_eq!(
            sources(r"a \(x\) b \[y\] c $z$ d $$w$$"),
            ["x", "y", "z", "w"]
        );
        assert_eq!(
            sources(r"\(\text{a \$5}\) and $\$$"),
            [r"\text{a \$5}", r"\$"]
        );
        // Hebrew prefixes attach directly to the formula.
        assert_eq!(sources("ב$x$"), ["x"]);
        for text in [
            "It costs $5 and $10",
            "$5-$10",
            "US$5 or C$6",
            "$HOME/bin:$PATH",
            "PATH=$HOME:$PATH",
            "echo $PATH:${HOME}/bin",
            "echo $HOME/$(whoami)",
            "$HOME/$_dir",
            "$ x $",
            "$a\nb$",
            r"\$x$",
            r"\\(x)",
            r"`\(x\)` and ``$y$``",
            r"\(  \)",
            r"\(open",
            "$",
            "\\",
            "`",
        ] {
            assert!(sources(text).is_empty(), "{text}: {:?}", sources(text));
        }
    }

    #[test]
    fn unsupported_or_oversized_formulas_stay_in_the_text() {
        for text in [
            r"\(\nosuchcommand{x}\)".to_owned(),
            r"\(\frac{a}{\)".to_owned(),
            r"\(\text{مرحبا}\)".to_owned(),
            r"\(\kern99999em x\)".to_owned(),
            r"\(x\kern30em y\kern-30em z\)".to_owned(),
            format!(r"\({}\)", "x".repeat(MAX_SOURCE + 1)),
            format!(r"\({}x{}\)", "{".repeat(900), "}".repeat(900)),
        ] {
            assert!(
                matches!(split(&text).as_slice(), [Segment::Text(t)] if *t == text),
                "{}",
                &text[..text.len().min(40)]
            );
        }
        let many = r"\(x\) ".repeat(MAX_FORMULAS + 5);
        let drawn = split(&many)
            .iter()
            .filter(|s| matches!(s, Segment::Math { .. }))
            .count();
        assert_eq!(drawn, MAX_FORMULAS);
        let invalid = r"\(\nosuchcommand\)".repeat(MAX_FORMULAS) + r"\(x\)";
        assert!(matches!(split(&invalid).as_slice(), [Segment::Text(t)] if *t == invalid));
    }

    #[test]
    fn unclosed_delimiters_are_searched_for_once() {
        let text = r"\(".repeat(16 * 1024) + &r"\[".repeat(16 * 1024);
        let mut unclosed = Vec::new();
        assert_eq!(next_formula(&text, 0, &mut unclosed), None);
        assert_eq!(unclosed, [r"\)", r"\]"]);
        for empty in ["$$ ", "$ "] {
            let text = empty.repeat(64 * 1024 / empty.len());
            assert!(matches!(split(&text).as_slice(), [Segment::Text(t)] if *t == text));
        }
        // One missing pair does not hide the formulas of another kind.
        assert_eq!(sources(r"\(a \[b\] $c$"), ["b", "c"]);
    }

    #[test]
    fn common_notation_is_drawn() {
        for source in [
            "E = mc^2",
            r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}",
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            r"\sum_{n=1}^{N} \vec{F}_n = m\ddot{\mathbf{r}}",
            r"\nabla \times \mathbf{E} = -\frac{\partial \mathbf{B}}{\partial t}",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"\begin{cases} 1 & x>0 \\ 0 & \text{otherwise} \end{cases}",
            r"\hbar\omega \approx 5\,\text{eV} \Rightarrow \langle\psi|\hat{H}|\psi\rangle",
            r"\underbrace{a+b}_{c} \xrightarrow{k} \overline{AB} \in \mathbb{R}",
        ] {
            assert!(render(source, false).is_some(), "{source}");
            assert!(render(source, true).is_some(), "{source}");
        }
        let inline = render(r"\frac{a}{b}", false).unwrap();
        let display = render(r"\frac{a}{b}", true).unwrap();
        assert!(display.ascent + display.descent > inline.ascent + inline.descent);
    }

    #[test]
    fn hebrew_words_in_a_formula_are_laid_out_in_visual_order() {
        assert_eq!(
            visual_order(r"v = \frac{\text{דרך כוללת}}{\text{זמן}}").unwrap(),
            r"v = \frac{\text{תללוכ ךרד}}{\text{ןמז}}"
        );
        assert_eq!(
            visual_order(r"x_{\text{שלב 12}}").unwrap(),
            r"x_{\text{12 בלש}}"
        );
        // Vowel points must stay on their letter, which the layout engine cannot do.
        assert!(visual_order(r"\text{שָׁלוֹם}").is_none());
    }
}
