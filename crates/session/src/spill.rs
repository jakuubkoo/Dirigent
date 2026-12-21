//! Terminal history on disk (`terminal.history_on_disk`): a session keeps `RAM_ROWS` history rows in memory and
//! writes older ones to a file, as text with color escapes (~100 bytes a row instead of ~3 KB of cells). Scrolling
//! past the rows in memory replays the file and the live grid into a read-only `Term` (`replay`), so find, select
//! and copy work there too, and a width changed since then reflows like live text.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};

/// History rows kept in memory while the rest goes to disk: a few screens, so scrolling back a little never
/// touches the file (~0.7 MB at 120 columns).
pub const RAM_ROWS: usize = 200;

/// Bytes parsed between spills: a byte scrolls at most one row, so the rows held at once stay near
/// `RAM_ROWS + PIECE`. Nothing is lost when a piece scrolls more (`CSI n S`, a synchronized update replayed at its
/// end): the grid's own limit stays the whole scrollback, rows are just written a little later.
pub const PIECE: usize = 1024;

/// One session's rows on disk: an older and a current segment of up to `limit` rows each, so there are always at
/// least `limit` (as many as the scrollback setting promises) and dropping the oldest never rewrites a file.
pub struct Spill {
    base: PathBuf,
    cur: File,
    old_rows: usize,
    cur_rows: usize,
    /// Most rows kept on disk.
    limit: usize,
    /// The grid's own history limit (the whole scrollback), restored after each spill.
    max: usize,
}

static NEXT: AtomicU64 = AtomicU64::new(0);

impl Spill {
    /// A new pair of files in `dir` (made if missing), readable by this user only, for a scrollback of `lines`
    /// (> `RAM_ROWS`).
    pub fn new(dir: &Path, lines: usize) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let base = dir.join(format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let cur = create(&seg(&base, 1))?;
        Ok(Self { base, cur, old_rows: 0, cur_rows: 0, limit: lines - RAM_ROWS, max: lines })
    }

    pub fn rows(&self) -> usize {
        self.old_rows + self.cur_rows
    }

    /// A new scrollback of `lines` (> `RAM_ROWS`); a lower one drops the older segment now when the current one
    /// alone holds the new limit.
    pub fn set_lines(&mut self, lines: usize) {
        let limit = lines - RAM_ROWS;
        (self.limit, self.max) = (limit, lines);
        if self.cur_rows >= limit && self.old_rows > 0 {
            self.old_rows = 0;
            let _ = std::fs::remove_file(seg(&self.base, 0));
        }
    }

    /// The program cleared its history (`clear`, CSI 3J, reset): so does the disk.
    pub fn clear(&mut self) {
        let _ = std::fs::remove_file(seg(&self.base, 0));
        let _ = self.cur.set_len(0);
        (self.old_rows, self.cur_rows) = (0, 0);
    }

    /// Moves the history rows above `RAM_ROWS` from `term`'s grid to disk. Not while the view is scrolled up (it
    /// would slide away under the reader: the rows wait until it is back at the bottom), and not on the alternate
    /// screen (no history there; the primary one waits underneath, unchanged).
    pub fn take<T>(&mut self, term: &mut Term<T>) {
        if term.mode().contains(TermMode::ALT_SCREEN) || term.grid().display_offset() > 0 {
            return;
        }
        let h = term.grid().history_size();
        if h <= RAM_ROWS {
            return;
        }
        let n = h - RAM_ROWS;
        let mut out = b"\x1b[0m".to_vec();
        for i in 0..n {
            encode_row(&term.grid()[Line(i as i32 - h as i32)], &mut out);
        }
        let grid = term.grid_mut();
        grid.update_history(RAM_ROWS); // drops the n oldest rows
        grid.update_history(self.max);
        if self.cur.write_all(&out).is_ok() {
            self.cur_rows += n;
        }
        if self.cur_rows >= self.limit {
            self.rotate();
        }
    }

    fn rotate(&mut self) {
        let (old, cur) = (seg(&self.base, 0), seg(&self.base, 1));
        if std::fs::rename(&cur, &old).is_ok()
            && let Ok(f) = create(&cur)
        {
            self.cur = f;
            (self.old_rows, self.cur_rows) = (self.cur_rows, 0);
        }
    }

    /// Everything on disk, oldest first.
    pub fn read(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let _ = self.cur.flush();
        for i in [0, 1] {
            if let Ok(mut f) = File::open(seg(&self.base, i)) {
                let _ = f.read_to_end(&mut out);
            }
        }
        out
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(seg(&self.base, 0));
        let _ = std::fs::remove_file(seg(&self.base, 1));
    }
}

fn seg(base: &Path, i: u8) -> PathBuf {
    base.with_extension(i.to_string())
}

fn create(p: &Path) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(p)
}

/// Parses `bytes` into `term`, writing history rows above `RAM_ROWS` to `spill` (if any) as it goes.
pub fn feed<T: EventListener>(
    term: &FairMutex<Term<T>>,
    parser: &mut Processor,
    spill: &Mutex<Option<Spill>>,
    bytes: &[u8],
) {
    let mut spill = spill.lock().unwrap();
    let Some(s) = spill.as_mut() else {
        parser.advance(&mut *term.lock(), bytes);
        return;
    };
    for piece in bytes.chunks(PIECE) {
        let mut t = term.lock();
        let alt = t.mode().contains(TermMode::ALT_SCREEN);
        let before = t.grid().history_size();
        parser.advance(&mut *t, piece);
        // History only shrinks by itself when the program clears it (switching screens aside).
        if !alt && !t.mode().contains(TermMode::ALT_SCREEN) && t.grid().history_size() < before {
            s.clear();
        }
        s.take(&mut t);
    }
}

/// The live grid's rows from its oldest history row down to the last row with text, as `encode_row` writes them.
pub fn encode_live<T>(term: &Term<T>) -> (Vec<u8>, usize) {
    let grid = term.grid();
    let (h, screen) = (grid.history_size() as i32, grid.screen_lines() as i32);
    let last = (0..screen).rev().find(|&l| !blank(&grid[Line(l)])).unwrap_or(0);
    let mut out = b"\x1b[0m".to_vec();
    for l in -h..=last {
        encode_row(&grid[Line(l)], &mut out);
    }
    // No line break after the last row: the cursor stays on it.
    if out.ends_with(b"\r\n") {
        out.truncate(out.len() - 2);
    }
    (out, (h + last + 1) as usize)
}

/// A read-only terminal of `size` holding `bytes` as history, for scrolling back through what is on disk.
pub fn replay<T: EventListener>(bytes: &[u8], size: &impl Dimensions, listener: T) -> Term<T> {
    // Every line break, plus room for lines a narrower width wraps into more rows.
    let rows = bytes.iter().filter(|&&b| b == b'\n').count() + bytes.len() / size.columns().max(1) + 1;
    let mut term = Term::new(Config { scrolling_history: rows, ..Config::default() }, size, listener);
    let mut parser: Processor = Processor::new();
    parser.advance(&mut term, bytes);
    term
}

fn blank(row: &Row<Cell>) -> bool {
    (0..row.len()).all(|i| {
        let c = &row[Column(i)];
        c.c == ' ' && c.bg == Color::Named(NamedColor::Background) && !c.flags.contains(Flags::INVERSE)
    })
}

/// Attributes that change how a character looks, i.e. what an SGR sequence sets.
const STYLE: Flags = Flags::BOLD
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::INVERSE)
    .union(Flags::DIM)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

/// One row as text with SGR escapes; a row that wraps into the next has no line break, so a replay at another width
/// wraps it anew. Hyperlinks and underline colors are dropped.
pub(crate) fn encode_row(row: &Row<Cell>, out: &mut Vec<u8>) {
    let cols = row.len();
    let wrapped = cols > 0 && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
    let end = if wrapped {
        cols
    } else {
        (0..cols)
            .rev()
            .find(|&i| {
                let c = &row[Column(i)];
                c.c != ' ' || c.bg != Color::Named(NamedColor::Background) || c.flags.intersects(STYLE)
            })
            .map_or(0, |i| i + 1)
    };
    let default = (Color::Named(NamedColor::Foreground), Color::Named(NamedColor::Background), Flags::empty());
    let mut pen = default;
    let mut buf = [0u8; 4];
    for i in 0..end {
        let c = &row[Column(i)];
        if c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let style = (c.fg, c.bg, c.flags & STYLE);
        if style != pen {
            sgr(style, out);
            pen = style;
        }
        out.extend_from_slice(c.c.encode_utf8(&mut buf).as_bytes());
        for z in c.zerowidth().unwrap_or(&[]) {
            out.extend_from_slice(z.encode_utf8(&mut buf).as_bytes());
        }
    }
    if pen != default {
        out.extend_from_slice(b"\x1b[0m");
    }
    if !wrapped {
        out.extend_from_slice(b"\r\n");
    }
}

fn sgr((fg, bg, flags): (Color, Color, Flags), out: &mut Vec<u8>) {
    let mut s = String::from("\x1b[0");
    for (f, code) in [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ] {
        if flags.contains(f) {
            s.push(';');
            s.push_str(code);
        }
    }
    color(fg, 30, &mut s);
    color(bg, 40, &mut s);
    s.push('m');
    out.extend_from_slice(s.as_bytes());
}

/// `base` 30 for the foreground, 40 for the background; the defaults need nothing after the reset.
fn color(c: Color, base: u16, s: &mut String) {
    use std::fmt::Write as _;
    let _ = match c {
        Color::Named(n) => {
            let n = n as u16;
            let dim = NamedColor::DimBlack as u16;
            match n {
                0..8 => write!(s, ";{}", base + n),
                8..16 => write!(s, ";{}", base + 60 + n - 8),
                _ if (dim..dim + 8).contains(&n) => write!(s, ";{}", base + n - dim),
                _ => Ok(()),
            }
        }
        Color::Indexed(i) => write!(s, ";{};5;{i}", base + 8),
        Color::Spec(rgb) => write!(s, ";{};2;{};{};{}", base + 8, rgb.r, rgb.g, rgb.b),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;

    struct Size(usize, usize);
    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn lines<T>(t: &Term<T>) -> Vec<String> {
        let g = t.grid();
        (-(g.history_size() as i32)..g.screen_lines() as i32)
            .map(|l| {
                let row = &g[Line(l)];
                (0..row.len()).map(|i| row[Column(i)].c).collect::<String>().trim_end().to_string()
            })
            .collect()
    }

    fn setup(dir: &Path) -> (FairMutex<Term<VoidListener>>, Mutex<Option<Spill>>) {
        let config = Config { scrolling_history: 100_000, ..Config::default() };
        let term = FairMutex::new(Term::new(config, &Size(40, 10), VoidListener));
        (term, Mutex::new(Some(Spill::new(dir, 100_000).unwrap())))
    }

    #[test]
    fn every_line_comes_back_once_in_order() {
        let dir = std::env::temp_dir().join(format!("dirigent-spill-test-{}", std::process::id()));
        let (term, spill) = setup(&dir);
        let mut text = String::new();
        for i in 1..=3000 {
            // Colors and a line longer than the width (wraps) on the way.
            text.push_str(&if i % 7 == 0 {
                format!("\x1b[31;1mline {i}\x1b[0m {}\r\n", "x".repeat(50))
            } else {
                format!("line {i}\r\n")
            });
        }
        // One read far larger than what stays in memory.
        feed(&term, &mut Processor::new(), &spill, text.as_bytes());
        assert!(term.lock().grid().history_size() <= RAM_ROWS, "the rest went to disk");
        let mut bytes = spill.lock().unwrap().as_mut().unwrap().read();
        bytes.extend(encode_live(&term.lock()).0);
        let view = replay(&bytes, &Size(40, 10), VoidListener);
        let got: Vec<String> = lines(&view).into_iter().filter(|l| l.starts_with("line ")).collect();
        let want: Vec<String> = (1..=3000).map(|i| format!("line {i}")).collect();
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(&want) {
            assert!(g == w || g.starts_with(&format!("{w} ")), "{g} for {w}");
        }
        let red = lines(&view).iter().position(|l| l.starts_with("line 7 ")).unwrap();
        let h = view.grid().history_size() as i32;
        assert_eq!(view.grid()[Line(red as i32 - h)][Column(0)].fg, Color::Named(NamedColor::Red), "colors kept");

        // CSI 3J clears the history: the disk too.
        feed(&term, &mut Processor::new(), &spill, b"\x1b[3J");
        assert_eq!(spill.lock().unwrap().as_ref().unwrap().rows(), 0);
        drop(spill);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "files go with the session");
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn a_synchronized_update_loses_nothing() {
        let dir = std::env::temp_dir().join(format!("dirigent-spill-sync-{}", std::process::id()));
        let (term, spill) = setup(&dir);
        // The parser holds it all back and replays it at the end marker: far more than one piece scrolls at once.
        let body: String = (1..=3000).map(|i| format!("line {i}\r\n")).collect();
        let text = format!("\x1b[?2026h{body}\x1b[?2026l");
        feed(&term, &mut Processor::new(), &spill, text.as_bytes());
        assert!(term.lock().grid().history_size() <= RAM_ROWS);
        let mut bytes = spill.lock().unwrap().as_mut().unwrap().read();
        bytes.extend(encode_live(&term.lock()).0);
        let view = replay(&bytes, &Size(40, 10), VoidListener);
        let got: Vec<String> = lines(&view).into_iter().filter(|l| l.starts_with("line ")).collect();
        assert_eq!(got, (1..=3000).map(|i| format!("line {i}")).collect::<Vec<_>>());
        drop(spill);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn nothing_moves_while_scrolled_up() {
        let dir = std::env::temp_dir().join(format!("dirigent-spill-up-{}", std::process::id()));
        let (term, spill) = setup(&dir);
        let first: String = (1..=300).map(|i| format!("line {i}\r\n")).collect();
        feed(&term, &mut Processor::new(), &spill, first.as_bytes());
        term.lock().scroll_display(alacritty_terminal::grid::Scroll::Delta(20));
        let more: String = (301..=2000).map(|i| format!("line {i}\r\n")).collect();
        feed(&term, &mut Processor::new(), &spill, more.as_bytes());
        let t = term.lock();
        let top = t.grid().display_offset() as i32;
        let row = &t.grid()[Line(-top)];
        let text: String = (0..row.len()).map(|i| row[Column(i)].c).collect();
        assert_eq!(text.trim_end(), "line 272", "the view stays on the line it showed");
        drop(t);
        drop(spill);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn the_limit_drops_the_oldest_segment() {
        let dir = std::env::temp_dir().join(format!("dirigent-spill-limit-{}", std::process::id()));
        let (term, spill) = setup(&dir);
        spill.lock().unwrap().as_mut().unwrap().set_lines(RAM_ROWS + 1000);
        let text: String = (1..=5000).map(|i| format!("line {i}\r\n")).collect();
        feed(&term, &mut Processor::new(), &spill, text.as_bytes());
        let mut s = spill.lock().unwrap();
        let rows = s.as_ref().unwrap().rows();
        assert!((1000..=2000 + PIECE).contains(&rows), "at least the limit: {rows}");
        let kept = String::from_utf8(s.as_mut().unwrap().read()).unwrap();
        assert!(!kept.contains("line 1\r\n") && kept.contains("line 3500\r\n"));
        drop(s);
        drop(spill);
        let _ = std::fs::remove_dir(&dir);
    }
}
