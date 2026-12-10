//! Search and replace. Positions are byte offsets (on char boundaries).

// ponytail: per-char case folding, so "ß" never matches "SS"; good enough for a notepad.
fn char_eq(a: char, b: char, match_case: bool) -> bool {
    a == b || (!match_case && a.to_lowercase().eq(b.to_lowercase()))
}

/// Byte length of the match if `t` starts with `needle`.
fn match_len(t: &str, needle: &str, match_case: bool) -> Option<usize> {
    let mut it = t.char_indices();
    for n in needle.chars() {
        let (_, c) = it.next()?;
        if !char_eq(c, n, match_case) {
            return None;
        }
    }
    Some(it.next().map_or(t.len(), |(i, _)| i))
}

/// Next match at/after byte offset `from`, wrapping around. Returns a byte range.
// ponytail: naive O(text × needle) scan, fine for notepad-sized files.
pub fn find(text: &str, needle: &str, from: usize, match_case: bool) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let from = (0..=from.min(text.len())).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    let hit = |i: usize| match_len(&text[i..], needle, match_case).map(|len| (i, i + len));
    text[from..].char_indices().find_map(|(i, _)| hit(from + i)).or_else(|| text[..from].char_indices().find_map(|(i, _)| hit(i)))
}

/// None if there is nothing to replace.
pub fn replace_all(text: &str, needle: &str, replacement: &str, match_case: bool) -> Option<String> {
    if needle.is_empty() {
        return None;
    }
    let (mut out, mut rest, mut hit) = (String::with_capacity(text.len()), text, false);
    while let Some(c) = rest.chars().next() {
        if let Some(len) = match_len(rest, needle, match_case) {
            out.push_str(replacement);
            (rest, hit) = (&rest[len..], true);
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    hit.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_insensitive() {
        assert_eq!(find("Grüße GRÜN", "grü", 1, false), Some((8, 12)));
        assert_eq!(find("Grüße GRÜN", "grü", 1, true), None);
        assert_eq!(find("abc", "C", 0, false), Some((2, 3)));
        assert_eq!(replace_all("Foo foo FOO", "foo", "x", false).as_deref(), Some("x x x"));
        assert_eq!(replace_all("Foo foo FOO", "foo", "x", true).as_deref(), Some("Foo x FOO"));
        assert_eq!(replace_all("äbc äbc", "ÄB", "x", false).as_deref(), Some("xc xc"));
        assert_eq!(replace_all("abc", "x", "y", false), None);
    }

    #[test]
    fn find_wraps_and_counts_bytes() {
        assert_eq!(find("äb äb", "äb", 0, true), Some((0, 3)));
        assert_eq!(find("äb äb", "äb", 3, true), Some((4, 7)));
        assert_eq!(find("äb äb", "äb", 7, true), Some((0, 3)));
        assert_eq!(find("äb äb", "äb", 99, true), Some((0, 3)));
        assert_eq!(find("abc", "x", 0, true), None);
        assert_eq!(find("abc", "", 0, true), None);
    }
}
