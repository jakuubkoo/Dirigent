//! Word completion in the editor: words of the open file that start with the word before the cursor, nearest
//! first. No language knowledge. ponytail: scans the whole buffer per keystroke (files are at most
//! `editor::MAX_BYTES`); other open files and tree-sitter symbols when this file's words fall short.

use ropey::Rope;

/// Typed characters before the popup opens by itself (Ctrl+Space opens it at any length).
pub const MIN_PREFIX: usize = 3;
const MAX_ITEMS: usize = 8;

pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The word part before `cursor` (char index): its start and text.
pub fn prefix(rope: &Rope, cursor: usize) -> (usize, String) {
    let mut start = cursor;
    while start > 0 && is_word(rope.char(start - 1)) {
        start -= 1;
    }
    (start, rope.slice(start..cursor).to_string())
}

/// Words starting with `prefix` (exact case first, then any case), longer than it, nearest to `at` first; the
/// word being typed (the one at `at`) doesn't count.
pub fn candidates(rope: &Rope, prefix: &str, at: usize) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let low = prefix.to_lowercase();
    // word → (case rank, distance)
    let mut best: std::collections::HashMap<String, (u8, usize)> = Default::default();
    let mut word = String::new();
    let mut start = 0;
    for (i, c) in rope.chars().chain(std::iter::once(' ')).enumerate() {
        if is_word(c) {
            if word.is_empty() {
                start = i;
            }
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            let end = i;
            let typing = start <= at && at <= end;
            if !typing && word.chars().count() > prefix.chars().count() {
                let rank = if word.starts_with(prefix) {
                    Some(0)
                } else if word.to_lowercase().starts_with(&low) {
                    Some(1)
                } else {
                    None
                };
                if let Some(rank) = rank {
                    let dist = if end < at { at - end } else { start - at };
                    let e = best.entry(std::mem::take(&mut word)).or_insert((rank, dist));
                    e.1 = e.1.min(dist);
                }
            }
            word.clear();
        }
    }
    let mut out: Vec<(String, (u8, usize))> = best.into_iter().collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out.into_iter().take(MAX_ITEMS).map(|(w, _)| w).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_exact_case_words_first() {
        let text = "render_row far\nRenderer\nrender_list\nlet x = ren";
        let rope = Rope::from_str(text);
        let at = rope.len_chars();
        let (start, p) = prefix(&rope, at);
        assert_eq!((start, p.as_str()), (at - 3, "ren"));
        assert_eq!(candidates(&rope, &p, at), ["render_list", "render_row", "Renderer"]);
        // The word under the cursor isn't offered back; "ren" itself is too short.
        let rope = Rope::from_str("rend ren");
        assert_eq!(candidates(&rope, "ren", 8), ["rend"]);
        assert!(candidates(&rope, "", 8).is_empty());
    }
}
