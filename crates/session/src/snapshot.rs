//! A terminal's state as bytes: fed to a fresh terminal of the same size, it shows the same rows, cursor and modes,
//! so the output that follows lands where it does in the original (an attached remote viewer, `Session::subscribe`).

use alacritty_terminal::Term;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Line;
use alacritty_terminal::term::TermMode;

use crate::spill;

/// History (what is in memory) and screen, then the cursor and the modes that change what input or redraws mean.
/// Dropped: the main screen while the alternate one is up, the pen's colors, the scroll region and the cursor style.
pub fn snapshot<T>(term: &Term<T>) -> Vec<u8> {
    let mode = *term.mode();
    let mut out = Vec::new();
    if mode.contains(TermMode::ALT_SCREEN) {
        out.extend_from_slice(b"\x1b[?1049h");
    }
    let (rows, fed) = spill::encode_live(term);
    out.extend(rows);
    // Every screen row, blank ones too: the screen's top row is then the same row on both sides.
    let all = term.grid().history_size() + term.grid().screen_lines();
    for _ in fed..all {
        out.extend_from_slice(b"\r\n");
    }
    tail(term, true, &mut out);
    out
}

/// The screen as it is now, drawn over a terminal of the same size showing this one's output (a viewer that may have
/// drifted from it): every row, the cursor and the modes; its history is left alone.
pub fn redraw<T>(term: &Term<T>) -> Vec<u8> {
    let alt = term.mode().contains(TermMode::ALT_SCREEN);
    let mut out = if alt { b"\x1b[?1049h\x1b[0m".to_vec() } else { b"\x1b[?1049l\x1b[0m".to_vec() };
    let grid = term.grid();
    for l in 0..grid.screen_lines() as i32 {
        out.extend(format!("\x1b[{};1H\x1b[2K", l + 1).into_bytes());
        spill::encode_row(&grid[Line(l)], &mut out);
        if out.ends_with(b"\r\n") {
            out.truncate(out.len() - 2);
        }
    }
    tail(term, false, &mut out);
    out
}

/// The cursor and the modes. `fresh`: for a terminal in its initial state (only what differs from it is sent).
fn tail<T>(term: &Term<T>, fresh: bool, out: &mut Vec<u8>) {
    let mode = *term.mode();
    let cursor = term.grid().cursor.point;
    out.extend(format!("\x1b[0m\x1b[{};{}H", cursor.line.0 + 1, cursor.column.0 + 1).into_bytes());
    for (flag, on, off) in [
        (TermMode::SHOW_CURSOR, "\x1b[?25h", "\x1b[?25l"),
        (TermMode::LINE_WRAP, "\x1b[?7h", "\x1b[?7l"),
        (TermMode::ALTERNATE_SCROLL, "\x1b[?1007h", "\x1b[?1007l"),
        (TermMode::APP_CURSOR, "\x1b[?1h", "\x1b[?1l"),
        (TermMode::APP_KEYPAD, "\x1b=", "\x1b>"),
        (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h", "\x1b[?1000l"),
        (TermMode::MOUSE_DRAG, "\x1b[?1002h", "\x1b[?1002l"),
        (TermMode::MOUSE_MOTION, "\x1b[?1003h", "\x1b[?1003l"),
        (TermMode::UTF8_MOUSE, "\x1b[?1005h", "\x1b[?1005l"),
        (TermMode::SGR_MOUSE, "\x1b[?1006h", "\x1b[?1006l"),
        (TermMode::FOCUS_IN_OUT, "\x1b[?1004h", "\x1b[?1004l"),
        (TermMode::BRACKETED_PASTE, "\x1b[?2004h", "\x1b[?2004l"),
        (TermMode::INSERT, "\x1b[4h", "\x1b[4l"),
        (TermMode::LINE_FEED_NEW_LINE, "\x1b[20h", "\x1b[20l"),
    ] {
        let on_now = mode.contains(flag);
        if !fresh || on_now != TermMode::default().contains(flag) {
            out.extend_from_slice(if on_now { on } else { off }.as_bytes());
        }
    }
    // Kitty keyboard flags, in the protocol's bit order (disambiguate = 1 … associated text = 16).
    let kitty =
        (mode & TermMode::KITTY_KEYBOARD_PROTOCOL).bits() >> TermMode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros();
    if !fresh {
        out.extend(format!("\x1b[={kitty};1u").into_bytes());
    } else if kitty != 0 {
        out.extend(format!("\x1b[>{kitty}u").into_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    use crate::Size;

    fn term(size: Size) -> Term<VoidListener> {
        Term::new(Config::default(), &size, VoidListener)
    }

    fn feed(t: &mut Term<VoidListener>, bytes: &[u8]) {
        let mut p: Processor = Processor::new();
        p.advance(t, bytes);
    }

    /// What a viewer can tell apart: every row's text and colors, the cursor and the modes.
    fn state(t: &Term<VoidListener>) -> (Vec<String>, (i32, usize), TermMode) {
        let g = t.grid();
        let rows = (-(g.history_size() as i32)..g.screen_lines() as i32)
            .map(|l| {
                let row = &g[alacritty_terminal::index::Line(l)];
                (0..g.columns())
                    .map(|c| {
                        let cell = &row[alacritty_terminal::index::Column(c)];
                        format!("{}{:?}{:?}{:?}", cell.c, cell.fg, cell.bg, cell.flags)
                    })
                    .collect()
            })
            .collect();
        (rows, (g.cursor.point.line.0, g.cursor.point.column.0), *t.mode())
    }

    /// The host's terminal and a viewer built from its snapshot stay identical through the output that follows.
    fn same_after(before: &[u8], after: &[u8]) {
        let size = Size { cols: 20, rows: 5, cell_width: 1, cell_height: 1 };
        let mut host = term(size);
        feed(&mut host, before);
        let mut viewer = term(size);
        feed(&mut viewer, &snapshot(&host));
        assert_eq!(state(&viewer), state(&host), "right after the snapshot");
        feed(&mut host, after);
        feed(&mut viewer, after);
        assert_eq!(state(&viewer), state(&host), "after more output");
    }

    #[test]
    fn a_redraw_lands_where_it_does_on_the_host() {
        // A TUI redrawing its last lines with relative moves (how Claude Code repaints its prompt box).
        let redraw = b"\x1b[2A\r\x1b[2K> typed\x1b[1B\r\x1b[2K\x1b[32mstatus\x1b[0m";
        same_after(b"hi\r\n\x1b[1mbold\x1b[0m\r\nbox\r\nline", redraw);
        // With history above the screen, and blank rows at the bottom after a clear.
        let long: Vec<u8> = (0..12).flat_map(|i| format!("row {i}\r\n").into_bytes()).collect();
        same_after(&long, redraw);
        same_after(&[&long[..], b"\x1b[2J\x1b[Htop"].concat(), b"\x1b[3;4Hx\x1b[Ay");
        // A wrapped row, a full-width row, wide characters.
        same_after("0123456789abcdefghijKLMN\r\nfull-width-row-of-20\r\n日本語".as_bytes(), b"\x1b[1A\rX");
    }

    #[test]
    fn a_redraw_brings_a_drifted_viewer_back() {
        let size = Size { cols: 20, rows: 5, cell_width: 1, cell_height: 1 };
        let screen = |t: &Term<VoidListener>| {
            let g = t.grid();
            let rows: Vec<String> = (0..g.screen_lines() as i32)
                .map(|l| {
                    let row = &g[alacritty_terminal::index::Line(l)];
                    (0..g.columns())
                        .map(|c| {
                            let cell = &row[alacritty_terminal::index::Column(c)];
                            let f = cell.flags - alacritty_terminal::term::cell::Flags::WRAPLINE;
                            format!("{}{:?}{:?}{:?}", cell.c, cell.fg, cell.bg, f)
                        })
                        .collect()
                })
                .collect();
            (rows, (g.cursor.point.line.0, g.cursor.point.column.0), *t.mode())
        };
        for (host_out, drift) in [
            (
                &b"a\r\n\x1b[31mred\x1b[0m\r\n0123456789abcdefghijKL\r\n\x1b[?2004h\x1b[?25l> x"[..],
                &b"zz\r\nzzzzz\x1b[?1h"[..],
            ),
            (b"main\x1b[?1049h\x1b[3;3Halt", b"\x1b[?1049l\x1b[>1u stale"),
        ] {
            let mut host = term(size);
            feed(&mut host, host_out);
            let mut viewer = term(size);
            feed(&mut viewer, drift);
            feed(&mut viewer, &redraw(&host));
            assert_eq!(screen(&viewer), screen(&host));
            feed(&mut host, b"\x1b[1A\rmore");
            feed(&mut viewer, b"\x1b[1A\rmore");
            assert_eq!(screen(&viewer), screen(&host), "after more output");
        }
    }

    #[test]
    fn modes_and_the_alternate_screen_carry_over() {
        same_after(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?25l\x1b[>1u", b"more");
        same_after(b"main\r\n\x1b[?1049h\x1b[Halt screen", b"\x1b[2;2Hz");
    }
}
