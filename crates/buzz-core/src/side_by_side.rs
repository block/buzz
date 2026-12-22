//! What the blind search comparisons of `buzz-admin` and `buzz-cli` share.

/// Characters of a message [`snippet`] shows, and how many of them come
/// before the first word of the query.
const SNIPPET: usize = 240;
const BEFORE_MATCH: usize = 60;

/// The part of `text` around the first word of `query` in it, on one line and
/// safe to print to a terminal.
pub fn snippet(text: &str, query: &str) -> String {
    let text: Vec<char> = printable(text).chars().collect();
    // One character each, so positions in both are the same.
    let lower: String = text
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let words = query.split(|c: char| !c.is_alphanumeric());
    let found = words
        .filter(|word| !word.is_empty())
        .filter_map(|word| lower.find(&word.to_lowercase()))
        .min()
        .map_or(0, |byte| lower[..byte].chars().count());
    // Not past the last full window, so a match at the end has context.
    let start = found
        .saturating_sub(BEFORE_MATCH)
        .min(text.len().saturating_sub(SNIPPET));
    let end = text.len().min(start + SNIPPET);
    let mut snippet: String = text[start..end].iter().collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < text.len() {
        snippet.push('…');
    }
    snippet
}

/// `text` on one line, without the characters that drive a terminal or
/// reorder what it shows.
pub fn printable(text: &str) -> String {
    let shown: String = text
        .chars()
        .map(|c| {
            let reorders = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || reorders {
                ' '
            } else {
                c
            }
        })
        .collect();
    shown.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How long ago `created_at` was, at `now`, both in Unix seconds.
pub fn age(created_at: i64, now: i64) -> String {
    let hours = (now - created_at).max(0) / 3_600;
    match hours {
        0..48 => format!("{hours} h"),
        _ => format!("{} days", hours / 24),
    }
}

/// `wins` out of `of` as a share, with its 95% Wilson interval. `None`
/// without any.
pub fn wilson(wins: u32, of: u32) -> Option<(f64, [f64; 2])> {
    const Z: f64 = 1.959_964;
    if of == 0 {
        return None;
    }
    let n = f64::from(of);
    let share = f64::from(wins) / n;
    let scale = 1.0 + Z * Z / n;
    let center = (share + Z * Z / (2.0 * n)) / scale;
    let half = Z * (share * (1.0 - share) / n + Z * Z / (4.0 * n * n)).sqrt() / scale;
    Some((share, [center - half, center + half]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snippet_is_around_the_first_match() {
        let text = format!("{}\nMarmalade {}", "x ".repeat(200), "y ".repeat(200));
        let around = snippet(&text, "jar marmalade");
        assert!(around.starts_with('…') && around.ends_with('…'));
        assert_eq!(around.chars().count(), SNIPPET + 2);
        assert_eq!(
            around.find("Marmalade"),
            Some(BEFORE_MATCH + '…'.len_utf8())
        );
        assert_eq!(snippet("ẞtraße Jar", "jar"), "ẞtraße Jar");
        assert_eq!(snippet("", "jar"), "");
        assert_eq!(
            snippet("three\x1b[2J\u{202e}\nfour", "jar"),
            "three [2J four"
        );
    }

    #[test]
    fn a_win_rate_has_its_wilson_interval() {
        let low = |wins, of| wilson(wins, of).unwrap().1[0];
        assert!((low(21, 30) - 0.521).abs() < 1e-3);
        assert!((low(20, 30) - 0.488).abs() < 1e-3);
        let (share, [low, high]) = wilson(1, 1).unwrap();
        assert!(share == 1.0 && low > 0.2 && (high - 1.0).abs() < 1e-9);
        assert!(wilson(0, 0).is_none());
    }
}
