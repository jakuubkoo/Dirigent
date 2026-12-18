//! CSV / TSV for the file preview's table view: the delimiter guessed from the first lines, fields split with RFC 4180
//! quoting ("a ""b""", line breaks inside quotes). Read-only: the source view edits the file.

use std::path::Path;

/// A parsed table: rows of fields (the first is the header), and whether rows were cut off.
#[derive(Debug, PartialEq)]
pub struct Table {
    pub rows: Vec<Vec<String>>,
    pub truncated: bool,
}

/// Most rows parsed; the source view shows the whole file.
const MAX_ROWS: usize = 100_000;

/// `.csv` and `.tsv` files open as a table.
pub fn is_table(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv") || e.eq_ignore_ascii_case("tsv"))
}

/// The delimiter: tab for `.tsv`, else whichever of `,` `;` tab occurs most (outside quotes) in the first lines.
pub fn delimiter(path: &Path, text: &str) -> u8 {
    if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("tsv")) {
        return b'\t';
    }
    let mut counts = [0usize; 3];
    let mut quoted = false;
    for b in text.bytes().take(16 << 10) {
        match b {
            b'"' => quoted = !quoted,
            b',' if !quoted => counts[0] += 1,
            b';' if !quoted => counts[1] += 1,
            b'\t' if !quoted => counts[2] += 1,
            _ => {}
        }
    }
    // Ties go to the comma.
    let best = (0..3).rev().max_by_key(|&i| (counts[i], i == 0)).unwrap_or(0);
    b",;\t"[best]
}

pub fn parse(text: &str, delim: u8) -> Table {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let delim = delim as char;
    let mut rows = Vec::new();
    let (mut row, mut field) = (Vec::new(), String::new());
    let (mut quoted, mut after_quote) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                    after_quote = true;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() && !after_quote => quoted = true,
            c if c == delim => {
                row.push(std::mem::take(&mut field));
                after_quote = false;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                after_quote = false;
                if rows.len() == MAX_ROWS {
                    return Table { rows, truncated: chars.peek().is_some() };
                }
            }
            c => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() || after_quote {
        row.push(field);
        rows.push(row);
    }
    Table { rows, truncated: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(t: &str, d: u8) -> Vec<Vec<String>> {
        parse(t, d).rows
    }

    #[test]
    fn quotes_line_breaks_and_delimiters() {
        assert_eq!(rows("a,b\n1,2\n", b','), vec![vec!["a", "b"], vec!["1", "2"]]);
        assert_eq!(
            rows("\u{feff}x;\"y;z\"\r\n\"say \"\"hi\"\"\";\"two\nlines\"", b';'),
            vec![vec!["x", "y;z"], vec!["say \"hi\"", "two\nlines"]]
        );
        assert_eq!(rows("a,,\n", b','), vec![vec!["a", "", ""]]);
        assert_eq!(rows("\"\"", b','), vec![vec![""]]);
        assert!(rows("", b',').is_empty());
        let p = Path::new("data.csv");
        assert_eq!(delimiter(p, "a;b;c\n1;2;3"), b';');
        assert_eq!(delimiter(p, "a\tb\n\"x,y\"\tz"), b'\t');
        assert_eq!(delimiter(p, "one"), b',');
        assert_eq!(delimiter(Path::new("x.TSV"), "a,b"), b'\t');
        assert!(is_table(Path::new("A.CSV")) && !is_table(Path::new("a.txt")));
    }
}
