//! Finding text on a page.
//!
//! Works on the same glyphs copy mode uses, so it reaches every format that has a text layer.
//! Matching ignores case and treats any run of white space as one space. A line break counts as a
//! space between words but as nothing between two characters of a script written without spaces
//! (Japanese, Chinese), so a phrase that wraps onto the next line is still found.

use vecview_pdf::Glyph;

/// One match: the rectangles to highlight, one per line it covers, in page coordinates.
pub type Match = Vec<[f32; 4]>;

/// Turn what the reader typed into the form [`find`] compares against. Empty when there is nothing
/// to look for.
pub fn needle(query: &str) -> Vec<char> {
    let mut out: Vec<char> = Vec::new();
    for c in query.trim().chars() {
        if c.is_whitespace() {
            if out.last() != Some(&' ') {
                out.push(' ');
            }
        } else {
            out.push(fold(c));
        }
    }
    out
}

/// Every non-overlapping occurrence of `needle` among `glyphs` (a page's text layer in reading
/// order), first to last.
pub fn find(glyphs: &[Glyph], needle: &[char]) -> Vec<Match> {
    if needle.is_empty() {
        return Vec::new();
    }
    let hay: Vec<(char, Option<usize>)> = layout(glyphs)
        .into_iter()
        .map(|(c, g)| (fold(c), g))
        .collect();

    let mut out = Vec::new();
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        if hay[at..at + needle.len()]
            .iter()
            .map(|&(c, _)| c)
            .eq(needle.iter().copied())
        {
            let indices = hay[at..at + needle.len()].iter().filter_map(|&(_, g)| g);
            out.push(spans(glyphs, indices));
            at += needle.len();
        } else {
            at += 1;
        }
    }
    out
}

/// The page's text in reading order, with the same line handling [`find`] uses: a line break is a
/// space between words and nothing between two characters of a script written without spaces.
pub fn plain(glyphs: &[Glyph]) -> String {
    layout(glyphs).into_iter().map(|(c, _)| c).collect()
}

/// The page as one string, each character remembering the glyph it came from. A space inserted
/// for a line break has none. Runs of white space collapse into one space.
fn layout(glyphs: &[Glyph]) -> Vec<(char, Option<usize>)> {
    let mut hay: Vec<(char, Option<usize>)> = Vec::new();
    let mut line_y = f32::NAN;
    for (i, g) in glyphs.iter().enumerate() {
        if g.ch.is_control() {
            continue;
        }
        // The same rule as copy mode: a new line when the centre moves by more than half a
        // character height.
        let cy = g.rect[1] + g.rect[3] / 2.0;
        let new_line = !line_y.is_nan() && (cy - line_y).abs() > g.rect[3].max(1.0) * 0.5;
        if line_y.is_nan() || new_line {
            line_y = cy;
        }
        if new_line {
            if let Some(&(prev, _)) = hay.last() {
                if prev != ' ' && !(unspaced(prev) && unspaced(g.ch)) {
                    hay.push((' ', None));
                }
            }
        }
        if g.ch.is_whitespace() {
            if hay.last().is_some_and(|&(c, _)| c != ' ') {
                hay.push((' ', Some(i)));
            }
        } else {
            hay.push((g.ch, Some(i)));
        }
    }
    hay
}

/// Merge the rectangles of consecutive glyphs on the same line into one, so a match reads as a
/// single highlight rather than a row of separate boxes.
fn spans(glyphs: &[Glyph], indices: impl Iterator<Item = usize>) -> Match {
    let mut out: Match = Vec::new();
    let mut span: Option<[f32; 4]> = None; // [x0, y0, x1, y1]
    for i in indices {
        let r = glyphs[i].rect;
        if r[2] <= 0.0 || r[3] <= 0.0 {
            continue;
        }
        let (x0, y0, x1, y1) = (r[0], r[1], r[0] + r[2], r[1] + r[3]);
        match span.as_mut() {
            Some(s) if (y0 - s[1]).abs() < r[3] * 0.5 && x0 <= s[2] + r[3] && x1 >= s[0] => {
                s[1] = s[1].min(y0);
                s[2] = s[2].max(x1);
                s[3] = s[3].max(y1);
            }
            _ => {
                out.extend(span.map(|s| [s[0], s[1], s[2] - s[0], s[3] - s[1]]));
                span = Some([x0, y0, x1, y1]);
            }
        }
    }
    out.extend(span.map(|s| [s[0], s[1], s[2] - s[0], s[3] - s[1]]));
    out
}

/// Case folding, one character to one, which is all a reader typing a query expects.
fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Characters of scripts written without spaces between words, where a line break joins the two
/// lines directly.
fn unspaced(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x30FF   // CJK punctuation, hiragana, katakana
        | 0x3400..=0x4DBF // CJK extension A
        | 0x4E00..=0x9FFF // CJK unified ideographs
        | 0xF900..=0xFAFF // CJK compatibility ideographs
        | 0xFF00..=0xFFEF // full-width forms
        | 0x20000..=0x2FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lay `lines` out as glyphs, 10 units per character and 20 per line.
    fn page(lines: &[&str]) -> Vec<Glyph> {
        let mut out = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                out.push(Glyph {
                    ch,
                    rect: [col as f32 * 10.0, row as f32 * 20.0, 10.0, 12.0],
                });
            }
            // pdfium reports the break as control characters with no rectangle.
            out.push(Glyph {
                ch: '\n',
                rect: [0.0; 4],
            });
        }
        out
    }

    #[test]
    fn ignores_case_and_extra_spaces() {
        let hits = find(
            &page(&["The  Quick fox", "the quick dog"]),
            &needle(" the   QUICK "),
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0], vec![[0.0, 0.0, 100.0, 12.0]]);
        assert_eq!(hits[1], vec![[0.0, 20.0, 90.0, 12.0]]);
    }

    #[test]
    fn a_phrase_wrapped_onto_the_next_line_is_found() {
        let english = find(
            &page(&["see the vector", "quality here"]),
            &needle("vector quality"),
        );
        assert_eq!(
            english,
            vec![vec![[80.0, 0.0, 60.0, 12.0], [0.0, 20.0, 70.0, 12.0]]]
        );
        // Japanese joins across the break with no space at all.
        let japanese = find(&page(&["ベクター品", "質で表示"]), &needle("品質"));
        assert_eq!(japanese.len(), 1);
        assert_eq!(japanese[0].len(), 2);
        // ...so a space typed there does not match.
        assert!(find(&page(&["ベクター品", "質で表示"]), &needle("品 質")).is_empty());
    }

    #[test]
    fn plain_joins_lines_like_find() {
        assert_eq!(
            plain(&page(&["see the vector", "quality here"])),
            "see the vector quality here"
        );
        assert_eq!(
            plain(&page(&["ベクター品", "質で表示"])),
            "ベクター品質で表示"
        );
    }

    #[test]
    fn matches_do_not_overlap_and_empty_finds_nothing() {
        assert_eq!(find(&page(&["aaaa"]), &needle("aa")).len(), 2);
        assert!(find(&page(&["abc"]), &needle("   ")).is_empty());
        assert!(find(&page(&["abc"]), &needle("abcd")).is_empty());
    }
}
