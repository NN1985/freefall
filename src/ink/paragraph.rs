//! Splits a reply into paragraphs, each with its own reading direction and formulas.
use super::{math::Segment, *};

/// Holds the place of a formula while the line is wrapped and reordered. It takes its
/// direction from its neighbors and, like a letter, sticks to adjacent punctuation.
const SLOT: char = '□';
const LRM: char = '\u{200e}';
const RLM: char = '\u{200f}';

pub(super) struct Slot {
    pub(super) at: usize,
    /// Added to the width of the placeholder, in em.
    pub(super) spacing: f32,
    pub(super) formula: Formula,
}

impl Slot {
    pub(super) fn range(&self) -> std::ops::Range<usize> {
        self.at..self.at + SLOT.len_utf8()
    }
}

pub(super) struct Paragraph {
    pub(super) text: String,
    pub(super) slots: Vec<Slot>,
    pub(super) align: LineAlign,
    /// Length of the invisible direction mark in front of the text.
    pub(super) mark: usize,
}

impl Paragraph {
    pub(super) fn plain(text: String) -> Self {
        Self {
            text,
            slots: Vec::new(),
            align: LineAlign::Left,
            mark: 0,
        }
    }
}

pub(super) fn compose(source: &str, style: TextStyle) -> Vec<Paragraph> {
    let (text, mut formulas) = if style.math {
        replace_math(source)
    } else {
        (source.to_owned(), Vec::new())
    };
    let advance = if formulas.is_empty() {
        0.0
    } else {
        slot_advance(style.weight)
    };
    let whole = reads_rtl(&text);
    let mut paragraphs = Vec::new();
    let mut open = true;
    for (range, ending) in LineIter::new(&text) {
        let line = &text[range.clone()];
        // Lines without words, such as a formula or a number, follow the rest of the reply.
        let rtl = reads_rtl(line).or(whole).unwrap_or(false);
        let base = unicode_bidi::get_base_direction(line);
        let mark = match (rtl, base) {
            (true, unicode_bidi::Direction::Rtl) => None,
            (true, _) => Some(RLM),
            (false, unicode_bidi::Direction::Rtl) => Some(LRM),
            (false, _) => None,
        };
        let mark_len = mark.map_or(0, char::len_utf8);
        let count = formulas.partition_point(|(at, ..)| *at < range.end);
        let mut display = false;
        let slots = formulas
            .drain(..count)
            .map(|(at, formula, own_line)| {
                display |= own_line;
                Slot {
                    at: at - range.start + mark_len,
                    spacing: formula.width - advance,
                    formula,
                }
            })
            .collect();
        paragraphs.push(Paragraph {
            text: mark.into_iter().chain(line.chars()).collect(),
            slots,
            align: if display {
                LineAlign::Center
            } else if rtl || whole == Some(true) {
                LineAlign::Right
            } else {
                LineAlign::Left
            },
            mark: mark_len,
        });
        open = ending != LineEnding::None;
    }
    if open {
        paragraphs.push(Paragraph::plain(String::new()));
    }
    paragraphs
}

/// Swap each formula for a placeholder and give displayed formulas a line of their own.
fn replace_math(source: &str) -> (String, Vec<(usize, Formula, bool)>) {
    let mut text = String::with_capacity(source.len());
    let mut formulas = Vec::new();
    let mut after_display = false;
    for segment in math::split(source) {
        match segment {
            Segment::Text(mut part) => {
                if after_display {
                    let rest = part.trim_start_matches(['.', ',', ';', ':']);
                    text.push_str(&part[..part.len() - rest.len()]);
                    part = rest.trim_start_matches([' ', '\t']);
                    if !part.is_empty() && !part.starts_with(['\n', '\r']) {
                        text.push('\n');
                    }
                }
                text.push_str(part);
                // Only spaces or punctuation so far, so a new line is still due.
                after_display &= part.is_empty();
            }
            Segment::Math { formula, display } => {
                if display || after_display {
                    text.truncate(text.trim_end_matches([' ', '\t']).len());
                    if !text.is_empty() && !text.ends_with(['\n', '\r']) {
                        text.push('\n');
                    }
                }
                formulas.push((text.len(), formula, display));
                text.push(SLOT);
                after_display = display;
            }
        }
    }
    (text, formulas)
}

fn slot_advance(weight: Weight) -> f32 {
    let slot = [Paragraph::plain(SLOT.to_string())];
    let buffer = shape_buffer(&slot, Metrics::new(1.0, 2.0), 100.0, weight);
    buffer.layout_runs().map(|run| run.line_w).sum()
}

/// Whether most of the text reads right to left, or `None` without any words.
///
/// The first letter alone is not enough: Hebrew and Arabic replies often open with a Latin
/// name, and English ones can quote a Hebrew word.
fn reads_rtl(text: &str) -> Option<bool> {
    let mut words = 0;
    let mut rtl = 0;
    let mut first = false;
    for word in text.split_whitespace() {
        if !word.chars().any(char::is_alphabetic) {
            continue;
        }
        let is_rtl = word.chars().any(math::is_rtl);
        first |= words == 0 && is_rtl;
        words += 1;
        rtl += usize::from(is_rtl);
    }
    (words > 0).then(|| rtl * 5 >= words * 2 || first && rtl * 4 >= words)
}
