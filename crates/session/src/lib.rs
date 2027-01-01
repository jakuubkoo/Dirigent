//! One agent session: a PTY running a shell plus its terminal state. No UI dependencies.

pub mod expect;
pub mod find;
pub mod keys;
pub mod links;
pub mod mouse;
pub mod osc7;
pub mod select;
pub mod snapshot;
pub mod spill;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{ClipboardType, Config};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use async_channel::{Receiver, TrySendError};
pub use portable_pty::CommandBuilder;
use portable_pty::{Child, MasterPty, PtySize, native_pty_system};

pub use alacritty_terminal;

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// Grid size plus cell size in pixels (the latter only for TIOCGWINSZ / size reports).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

impl Size {
    fn pty(self) -> PtySize {
        PtySize {
            rows: self.rows,
            cols: self.cols,
            pixel_width: self.cols * self.cell_width,
            pixel_height: self.rows * self.cell_height,
        }
    }
}

/// Answers terminal queries (device status, colors, size) by writing back to the PTY.
pub struct Listener {
    writer: Writer,
    size: Arc<Mutex<Size>>,
    title: Arc<Mutex<Option<String>>>,
    clipboard: Arc<Mutex<Option<String>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let reply = match event {
            Event::PtyWrite(s) => s,
            Event::TextAreaSizeRequest(f) => {
                let s = *self.size.lock().unwrap();
                f(WindowSize {
                    num_lines: s.rows,
                    num_cols: s.cols,
                    cell_width: s.cell_width,
                    cell_height: s.cell_height,
                })
            }
            // OSC 11 (background) and OSC 10 (foreground) queries; other indices get the foreground too.
            Event::ColorRequest(idx, f) => {
                let (fg, bg) = *REPORTED.lock().unwrap();
                f(if idx == 257 { bg } else { fg })
            }
            Event::Title(t) => {
                *self.title.lock().unwrap() = Some(t);
                return;
            }
            Event::ResetTitle => {
                *self.title.lock().unwrap() = None;
                return;
            }
            // OSC 52 copy (Claude Code copies its own mouse selection this way; reading the clipboard stays denied).
            Event::ClipboardStore(ClipboardType::Clipboard, text) => {
                *self.clipboard.lock().unwrap() = Some(text);
                return;
            }
            _ => return,
        };
        let mut w = self.writer.lock().unwrap();
        let _ = w.write_all(reply.as_bytes()).and_then(|_| w.flush());
    }
}

static REPORTED: std::sync::Mutex<(Rgb, Rgb)> =
    std::sync::Mutex::new((Rgb { r: 0xd8, g: 0xd8, b: 0xd8 }, Rgb { r: 0x1e, g: 0x1e, b: 0x24 }));

/// Reader thread: feeds the pending `answer_once`; on a match the reply goes out from a short-lived thread (the
/// pauses must not stall reading).
fn answer(flags: &Flags, writer: &Writer, chunk: &[u8]) {
    let mut slot = flags.expect.lock().unwrap();
    let Some(e) = slot.as_mut() else { return };
    let expired = std::time::Instant::now() > e.deadline;
    let hit = !expired && e.feed(chunk);
    if hit || expired {
        let done = slot.take();
        flags.expecting.store(false, Ordering::Release);
        if let (true, Some(e)) = (hit, done) {
            let writer = writer.clone();
            let _ = thread::Builder::new().name("pty-answer".into()).spawn(move || {
                for part in &e.reply {
                    // The TUI drops keys sent right as it draws (claude 2.1.318's trust dialog: ~0.5 s): wait each time.
                    thread::sleep(std::time::Duration::from_millis(400));
                    let mut w = writer.lock().unwrap();
                    let _ = w.write_all(part).and_then(|_| w.flush());
                }
            });
        }
    }
}

/// The foreground/background the terminal reports to apps that ask (OSC 10/11): the UI theme's terminal colors,
/// set at startup and on every theme switch, so e.g. Claude Code picks its light/dark styling to match (an app that
/// already asked keeps its answer).
pub fn set_reported_colors(fg: [u8; 3], bg: [u8; 3]) {
    let rgb = |c: [u8; 3]| Rgb { r: c[0], g: c[1], b: c[2] };
    *REPORTED.lock().unwrap() = (rgb(fg), rgb(bg));
}

type Shared = Arc<FairMutex<Term<Listener>>>;

/// What an attached viewer gets after its snapshot, in order: the PTY's output and the grid's size changes.
#[derive(Debug, Clone, PartialEq)]
pub enum Feed {
    Out(Vec<u8>),
    Resize(Size),
    /// The screen as the session has it now (`snapshot::redraw`), drawn over whatever the viewer shows: after a
    /// resize, and now and then (`Viewer::redraw`), so a viewer that drifted comes back.
    Redraw(Vec<u8>),
}

/// Viewers' queues. Locked around parsing a chunk and around a resize, so a snapshot taken under it is exact.
type Taps = Arc<Mutex<Vec<async_channel::Sender<Feed>>>>;

/// Chunks a viewer may fall behind by before it is dropped (it attaches again for a new snapshot).
const TAP_QUEUE: usize = 4096;

/// A `Send` handle on a session for an attached viewer's thread.
#[derive(Clone)]
pub struct Viewer {
    term: Shared,
    taps: Taps,
    writer: Writer,
}

impl Viewer {
    /// The grid's size and contents now (`snapshot::snapshot`), then everything after it. The queue closes when the
    /// shell exits or the viewer falls `TAP_QUEUE` chunks behind.
    pub fn subscribe(&self) -> (Size, Vec<u8>, async_channel::Receiver<Feed>) {
        let mut taps = self.taps.lock().unwrap();
        let term = self.term.lock();
        let size =
            Size { cols: term.columns() as u16, rows: term.screen_lines() as u16, cell_width: 0, cell_height: 0 };
        let snap = snapshot::snapshot(&term);
        drop(term);
        let (tx, rx) = async_channel::bounded(TAP_QUEUE);
        taps.push(tx);
        (size, snap, rx)
    }

    /// Input from the viewer, as if typed here.
    pub fn write(&self, bytes: &[u8]) {
        let mut w = self.writer.lock().unwrap();
        let _ = w.write_all(bytes).and_then(|_| w.flush());
    }

    /// Sends viewers the screen as it is now, between the output before and after it (`Feed::Redraw`).
    /// ponytail: every viewer of the session gets it, not only the one that asked.
    pub fn redraw(&self) {
        let mut taps = self.taps.lock().unwrap();
        let screen = snapshot::redraw(&self.term.lock());
        tap(&mut taps, Feed::Redraw(screen));
    }
}

/// Sends `feed` to every viewer; drops the ones that are gone or too far behind.
fn tap(taps: &mut Vec<async_channel::Sender<Feed>>, feed: Feed) {
    if !taps.is_empty() {
        taps.retain(|t| t.try_send(feed.clone()).is_ok());
    }
}

pub struct Session {
    /// The live terminal. What the UI draws, selects and searches is `shown()`.
    pub term: Shared,
    /// History rows above `spill::RAM_ROWS`, on disk (`set_options`); shared with the reader thread.
    spill: Arc<Mutex<Option<spill::Spill>>>,
    /// While scrolled back past the rows in memory: the disk and the live grid replayed into one read-only terminal.
    view: Mutex<Option<Shared>>,
    pinned: AtomicBool,
    /// `output_seq` when `view` was replayed: find refreshes a stale one.
    view_seq: AtomicU64,
    /// Visible session: one message per batch of new output (bounded(1): pending wakeups coalesce).
    /// Hidden session: one message when it first gets unread output, then silence until shown again.
    /// Closed when the shell exits.
    pub wakeups: Receiver<()>,
    pub title: Arc<Mutex<Option<String>>>,
    /// Text the app asked to copy (OSC 52), for the UI to put on the system clipboard.
    pub clipboard: Arc<Mutex<Option<String>>>,
    flags: Arc<Flags>,
    writer: Writer,
    /// `None` once a Windows pseudoconsole was closed after its shell exited (`watch_exit`).
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    /// Taken by whoever ends the process: the reader thread on EOF (reaps), or Drop (kills + reaps).
    child: Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>,
    size: Arc<Mutex<Size>>,
    taps: Taps,
    /// The size this side's UI last asked for.
    wanted: Mutex<Option<Size>>,
    /// An attached viewer's columns and rows (`resize_for_viewer`) and whether the terminal fits both sides (the
    /// smaller of each), else it has the viewer's size until this side types or clicks. ponytail: one viewer; with
    /// several the last one's size counts.
    viewer_size: Mutex<Option<(u16, u16, bool)>>,
    /// A session mirrored from another machine (`remote`): resizing asks the host, whose answer arrives as
    /// `Feed::Resize`.
    ask_resize: Option<Box<dyn Fn(Size) + Send + Sync>>,
}

/// Extras for `spawn_command_with`; the defaults are `spawn_command`'s behavior.
#[derive(Default)]
pub struct Opts {
    /// Accept a cwd report (OSC 7) naming any host: the shell runs on this machine under another hostname (WSL).
    pub any_host: bool,
    /// Runs on the reader thread at every cwd report, i.e. every prompt, changed or not.
    pub on_prompt: Option<Box<dyn Fn() + Send>>,
}

#[derive(Default)]
struct Flags {
    visible: AtomicBool,
    unread: AtomicBool,
    exited: AtomicBool,
    exit_code: Mutex<Option<u32>>,
    /// Last directory the shell reported (OSC 7); `cwd_changed` until the UI takes it.
    cwd: Mutex<Option<PathBuf>>,
    cwd_changed: AtomicBool,
    /// A prompt to answer once (`answer_once`); checked per chunk only while set.
    expect: Mutex<Option<expect::Expect>>,
    expecting: AtomicBool,
    /// Bumped per chunk of output: lets the UI tell whether the app went quiet (`output_seq`).
    output: AtomicU64,
}

impl Session {
    /// Spawns the user's default shell (as a login shell) in `cwd` with extra environment variables.
    pub fn spawn(cwd: &Path, size: Size, env: &[(String, String)]) -> std::io::Result<Self> {
        let mut cmd = CommandBuilder::new_default_prog();
        for (k, v) in env {
            cmd.env(k, v);
        }
        Self::spawn_command(cmd, cwd, size)
    }

    pub fn spawn_command(cmd: CommandBuilder, cwd: &Path, size: Size) -> std::io::Result<Self> {
        Self::spawn_command_with(cmd, cwd, size, Opts::default())
    }

    // ponytail: one reader thread per session; fine for tens of sessions, switch to one poll(2) thread for hundreds.
    pub fn spawn_command_with(mut cmd: CommandBuilder, cwd: &Path, size: Size, opts: Opts) -> std::io::Result<Self> {
        let pair = native_pty_system().openpty(size.pty()).map_err(io_err)?;
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.cwd(cwd);
        let child = Arc::new(Mutex::new(Some(pair.slave.spawn_command(cmd).map_err(io_err)?)));
        drop(pair.slave); // otherwise the reader never sees EOF
        let mut reader = pair.master.try_clone_reader().map_err(io_err)?;
        let writer: Writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(io_err)?));

        let size_shared = Arc::new(Mutex::new(size));
        let title = Arc::new(Mutex::new(None));
        let clipboard = Arc::new(Mutex::new(None));
        let listener = Listener {
            writer: writer.clone(),
            size: size_shared.clone(),
            title: title.clone(),
            clipboard: clipboard.clone(),
        };
        let term = Arc::new(FairMutex::new(Term::new(Config::default(), &size, listener)));
        let flags = Arc::new(Flags::default());

        let (tx, wakeups) = async_channel::bounded(1);
        let spill: Arc<Mutex<Option<spill::Spill>>> = Arc::default();
        let taps: Taps = Arc::default();
        let (term2, flags2, child2, writer2, spill2, taps2) =
            (term.clone(), flags.clone(), child.clone(), writer.clone(), spill.clone(), taps.clone());
        thread::Builder::new().name("pty-reader".into()).spawn(move || {
            let mut parser: Processor = Processor::new();
            let mut buf = vec![0u8; 64 * 1024];
            let (mut scanner, host) = (osc7::Scanner::default(), osc7::hostname());
            let Opts { any_host, on_prompt } = opts;
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break, // EOF / EIO when the shell exits
                    Ok(n) => n,
                };
                flags2.output.fetch_add(1, Ordering::Relaxed);
                // The shell's prompt hook reports its cwd every prompt; only a real change wakes the UI, hidden or not.
                let reported = scanner
                    .scan(&buf[..n])
                    .and_then(|p| if any_host { osc7::parse_any_host(&p) } else { osc7::parse(&p, &host) });
                if let (Some(_), Some(f)) = (&reported, &on_prompt) {
                    f();
                }
                let moved = reported.is_some_and(|dir| {
                    let mut cwd = flags2.cwd.lock().unwrap();
                    let changed = cwd.as_ref() != Some(&dir);
                    if changed {
                        *cwd = Some(dir);
                        flags2.cwd_changed.store(true, Ordering::Release);
                    }
                    changed
                });
                if flags2.expecting.load(Ordering::Acquire) {
                    answer(&flags2, &writer2, &buf[..n]);
                }
                // Lock held only while parsing this chunk, never while the UI shapes/paints.
                let mut taps = taps2.lock().unwrap();
                spill::feed(&term2, &mut parser, &spill2, &buf[..n]);
                if !taps.is_empty() {
                    tap(&mut taps, Feed::Out(buf[..n].to_vec()));
                }
                drop(taps);
                // Hidden sessions wake the UI only on the unread flip, so background floods cost the UI nothing.
                let wake = flags2.visible.load(Ordering::Acquire) || !flags2.unread.swap(true, Ordering::AcqRel);
                if wake || moved {
                    match tx.try_send(()) {
                        Ok(()) | Err(TrySendError::Full(())) => {}
                        Err(TrySendError::Closed(())) => break,
                    }
                }
            }
            // Reap here so exited background sessions don't linger as zombies. Taken out of the lock first:
            // Drop must never wait on it.
            let child = child2.lock().unwrap().take();
            if let Some(mut child) = child {
                *flags2.exit_code.lock().unwrap() = child.wait().ok().map(|s| s.exit_code());
            }
            flags2.exited.store(true, Ordering::Release);
            // dropping `tx` closes the channel = exit notification; dropping the taps ends the viewers' queues
            taps2.lock().unwrap().clear();
        })?;

        let master = Arc::new(Mutex::new(Some(pair.master)));
        #[cfg(windows)]
        watch_exit(&child, &master)?;
        Ok(Self {
            term,
            spill,
            view: Mutex::new(None),
            pinned: AtomicBool::new(false),
            view_seq: AtomicU64::new(0),
            wakeups,
            title,
            clipboard,
            flags,
            writer,
            master,
            child,
            size: size_shared,
            taps,
            wanted: Mutex::new(Some(size)),
            viewer_size: Mutex::new(None),
            ask_resize: None,
        })
    }

    /// A session running on another machine: `feed` brings its output and size changes (the first `Out` its
    /// snapshot), `input` takes what is typed here, `ask_resize` asks the host for another size. No process here:
    /// the session ends when `feed` closes. Queries in the output (cursor position, colors) are the host's to answer.
    pub fn remote(
        size: Size,
        feed: async_channel::Receiver<Feed>,
        input: Box<dyn Write + Send>,
        ask_resize: Box<dyn Fn(Size) + Send + Sync>,
    ) -> std::io::Result<Self> {
        let writer: Writer = Arc::new(Mutex::new(input));
        let size_shared = Arc::new(Mutex::new(size));
        let (title, clipboard) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
        let listener = Listener {
            writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
            size: size_shared.clone(),
            title: title.clone(),
            clipboard: clipboard.clone(),
        };
        let term = Arc::new(FairMutex::new(Term::new(Config::default(), &size, listener)));
        let flags = Arc::new(Flags::default());
        let (tx, wakeups) = async_channel::bounded(1);
        let (term2, flags2, size2) = (term.clone(), flags.clone(), size_shared.clone());
        thread::Builder::new().name("remote-reader".into()).spawn(move || {
            let mut parser: Processor = Processor::new();
            while let Ok(f) = feed.recv_blocking() {
                match f {
                    Feed::Out(bytes) => {
                        flags2.output.fetch_add(1, Ordering::Relaxed);
                        parser.advance(&mut *term2.lock(), &bytes);
                    }
                    Feed::Resize(s) => {
                        // The host's grid with this side's cell size.
                        let mut cur = size2.lock().unwrap();
                        *cur = Size { cols: s.cols, rows: s.rows, ..*cur };
                        let s = *cur;
                        drop(cur);
                        term2.lock().resize(s);
                    }
                    Feed::Redraw(screen) => {
                        flags2.output.fetch_add(1, Ordering::Relaxed);
                        // A fresh parser: whatever it held (a sequence cut at a chunk's end, a synchronized update)
                        // belongs to the screen this one replaces.
                        parser = Processor::new();
                        parser.advance(&mut *term2.lock(), &screen);
                    }
                }
                let wake = flags2.visible.load(Ordering::Acquire) || !flags2.unread.swap(true, Ordering::AcqRel);
                if wake && let Err(TrySendError::Closed(())) = tx.try_send(()) {
                    break;
                }
            }
            flags2.exited.store(true, Ordering::Release);
        })?;
        Ok(Self {
            term,
            spill: Arc::default(),
            view: Mutex::new(None),
            pinned: AtomicBool::new(false),
            view_seq: AtomicU64::new(0),
            wakeups,
            title,
            clipboard,
            flags,
            writer,
            master: Arc::new(Mutex::new(None)),
            child: Arc::new(Mutex::new(None)),
            size: size_shared,
            taps: Arc::default(),
            wanted: Mutex::new(None),
            viewer_size: Mutex::new(None),
            ask_resize: Some(ask_resize),
        })
    }

    /// A handle for an attached viewer's thread.
    pub fn viewer(&self) -> Viewer {
        Viewer { term: self.term.clone(), taps: self.taps.clone(), writer: self.writer.clone() }
    }

    /// A viewer elsewhere has this many columns and rows (None: it left). `fit_both`: the terminal takes the smaller
    /// of each side; else the viewer's size, until something is typed or clicked here.
    pub fn resize_for_viewer(&self, viewer: Option<(u16, u16)>, fit_both: bool) -> bool {
        *self.viewer_size.lock().unwrap() = viewer.filter(|&(c, r)| c > 0 && r > 0).map(|(c, r)| (c, r, fit_both));
        let want = self.wanted.lock().unwrap().unwrap_or_else(|| self.size());
        self.resize_now(self.fit(want))
    }

    /// `want` with an attached viewer's size applied.
    fn fit(&self, want: Size) -> Size {
        match *self.viewer_size.lock().unwrap() {
            Some((c, r, true)) => Size { cols: want.cols.min(c), rows: want.rows.min(r), ..want },
            Some((c, r, false)) => Size { cols: c, rows: r, ..want },
            None => want,
        }
    }

    /// Typed or clicked here: a viewer elsewhere that took the size (`resize_for_viewer` without `fit_both`) gives it
    /// back; a session mirrored from another machine asks its host for this side's size again.
    pub fn reclaim(&self) {
        let Some(want) = *self.wanted.lock().unwrap() else { return };
        match &self.ask_resize {
            Some(ask) if self.size() != want => ask(want),
            Some(_) => {}
            None => {
                let mut v = self.viewer_size.lock().unwrap();
                if v.is_some_and(|(_, _, fit)| !fit) {
                    *v = None;
                    drop(v);
                    self.resize_now(want);
                }
            }
        }
    }

    /// Answers a prompt once: when `needle` (whitespace ignored, escapes stripped) appears in the output before
    /// `within` runs out, writes `reply`'s parts, each after a 400 ms pause. Replaces an earlier one.
    pub fn answer_once(&self, needle: &str, reply: Vec<Vec<u8>>, within: std::time::Duration) {
        *self.flags.expect.lock().unwrap() =
            Some(expect::Expect::new(needle, reply, std::time::Instant::now() + within));
        self.flags.expecting.store(true, Ordering::Release);
    }

    /// Scrollback limit in lines (alacritty's default is 10 000; shrinking drops the oldest history lines now), the
    /// cursor a program gets until it asks for another, and where history beyond `spill::RAM_ROWS` goes: files in
    /// `disk`, or memory (None; turning it off drops what was on disk).
    pub fn set_options(&self, lines: usize, cursor: alacritty_terminal::vte::ansi::CursorStyle, disk: Option<&Path>) {
        // Spill first, term second, like the reader thread.
        let mut spill = self.spill.lock().unwrap();
        let on_disk = lines.saturating_sub(spill::RAM_ROWS);
        match (disk, spill.as_mut()) {
            (Some(_), Some(s)) if on_disk > 0 => s.set_lines(lines),
            (Some(dir), None) if on_disk > 0 => *spill = spill::Spill::new(dir, lines).ok(),
            _ => *spill = None,
        }
        let mut term = self.term.lock();
        if let Some(s) = spill.as_mut() {
            s.take(&mut term);
        }
        // The grid's limit stays the whole scrollback either way: with a spill its rows above `RAM_ROWS` only pass
        // through (and wait there while the view is scrolled up).
        term.set_options(Config { scrolling_history: lines, default_cursor_style: cursor, ..Config::default() });
    }

    /// With history on disk: frees the empty rows alacritty keeps for reuse (it grows a grid 1 000 rows at a time,
    /// ~3 MB at 120 columns); the next output allocates them again. For idle moments, not per chunk.
    pub fn compact(&self) {
        if self.spill.lock().unwrap().is_some() {
            self.term.lock().grid_mut().truncate();
        }
    }

    /// The terminal to draw and select in: the history replay while scrolled up into it (or holding a selection),
    /// else the live one, so at the bottom new output always shows (the find bar keeps a replay open meanwhile).
    pub fn shown(&self) -> Shared {
        let view = self.view.lock().unwrap().clone();
        view.filter(|v| {
            let v = v.lock();
            v.grid().display_offset() > 0 || v.selection.is_some()
        })
        .unwrap_or_else(|| self.term.clone())
    }

    /// The terminal find searches and steps through: the history replay when one is open (brought up to date
    /// first if there was output since it was made), else the live one.
    pub fn search_target(&self) -> Shared {
        if self.view.lock().unwrap().is_some() && self.view_seq.load(Ordering::Relaxed) != self.output_seq() {
            self.refresh_history();
        }
        self.view.lock().unwrap().clone().unwrap_or_else(|| self.term.clone())
    }

    /// Replays the history view again with the output since, showing the same rows (or the bottom, if it was there).
    fn refresh_history(&self) {
        let Some((offset, vh)) = self.view.lock().unwrap().as_ref().map(|v| {
            let v = v.lock();
            (v.grid().display_offset(), v.grid().history_size())
        }) else {
            return;
        };
        if !self.open_history() {
            return;
        }
        if let Some(v) = self.view.lock().unwrap().as_ref() {
            let mut v = v.lock();
            let grown = v.grid().history_size().saturating_sub(vh);
            let want = if offset == 0 { 0 } else { offset + grown };
            let now = v.grid().display_offset() as i32;
            v.scroll_display(Scroll::Delta(want as i32 - now));
        }
    }

    /// Find and select all: everything, disk included, from here on (the view stays where it is). False: nothing on
    /// disk, the live terminal has it all.
    pub fn show_history(&self) -> bool {
        self.view.lock().unwrap().is_some() || self.open_history()
    }

    /// While set (the find bar is open), scrolling back to the bottom keeps the history view: its matches would
    /// point at other rows in the live terminal.
    pub fn pin_history(&self, on: bool) {
        self.pinned.store(on, Ordering::Relaxed);
    }

    /// Replays the disk and the live grid into `view`, showing the rows the live view shows. False: nothing on disk,
    /// or the alternate screen is up.
    fn open_history(&self) -> bool {
        let seq = self.output_seq();
        let mut spill = self.spill.lock().unwrap();
        let Some(s) = spill.as_mut().filter(|s| s.rows() > 0) else { return false };
        let live = self.term.lock();
        if live.mode().contains(alacritty_terminal::term::TermMode::ALT_SCREEN) {
            return false;
        }
        let mut bytes = s.read();
        let (rows, fed) = spill::encode_live(&live);
        let (h, live_offset) = (live.grid().history_size(), live.grid().display_offset());
        drop(live);
        drop(spill);
        bytes.extend(rows);
        let listener = Listener {
            writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
            size: Arc::new(Mutex::new(self.size())),
            title: Arc::default(),
            clipboard: Arc::default(),
        };
        let mut view = spill::replay(&bytes, &self.size(), listener);
        // `fed` rows of the live grid end at the view's cursor row; the live view's top row is `h - live_offset`
        // rows into them.
        let vh = view.grid().history_size();
        let content = vh + view.grid().cursor.point.line.0 as usize + 1;
        let top = (content + h).saturating_sub(fed + live_offset);
        view.scroll_display(Scroll::Delta(vh.saturating_sub(top) as i32));
        *self.view.lock().unwrap() = Some(Arc::new(FairMutex::new(view)));
        self.view_seq.store(seq, Ordering::Relaxed);
        true
    }

    /// Typed input.
    pub fn write(&self, bytes: &[u8]) {
        self.reclaim();
        let mut w = self.writer.lock().unwrap();
        let _ = w.write_all(bytes).and_then(|_| w.flush());
    }

    /// Resizes PTY and grid (a remote session: asks the host); returns false (no-op) when nothing changed.
    pub fn resize(&self, new: Size) -> bool {
        if new.cols == 0 || new.rows == 0 {
            return false;
        }
        let before = self.wanted.lock().unwrap().replace(new);
        match &self.ask_resize {
            // The host answers with the size that fits both sides, maybe smaller than this one: ask once per change.
            Some(ask) if before != Some(new) => {
                ask(new);
                true
            }
            Some(_) => false,
            None => self.resize_now(self.fit(new)),
        }
    }

    fn resize_now(&self, new: Size) -> bool {
        let mut cur = self.size.lock().unwrap();
        if *cur == new || new.cols == 0 || new.rows == 0 {
            return false;
        }
        *cur = new;
        drop(cur);
        // A history view is replayed again at the new width (the find bar may be searching it), as far up as it was.
        let was = self.view.lock().unwrap().take().map(|v| v.lock().grid().display_offset());
        // Viewers get the size change between the output before and after it, like the grid.
        let mut taps = self.taps.lock().unwrap();
        let mut term = self.term.lock();
        term.resize(new);
        if !taps.is_empty() {
            // The program redraws for the new size relative to the grid it reflowed: the viewer gets that grid too.
            let screen = snapshot::redraw(&term);
            tap(&mut taps, Feed::Resize(new));
            tap(&mut taps, Feed::Redraw(screen));
        }
        drop(term); // `open_history` locks it
        drop(taps);
        if let Some(offset) = was
            && self.open_history()
            && let Some(v) = self.view.lock().unwrap().as_ref()
        {
            let mut v = v.lock();
            let now = v.grid().display_offset() as i32;
            v.scroll_display(Scroll::Delta(offset as i32 - now));
        }
        if let Some(m) = self.master.lock().unwrap().as_ref() {
            let _ = m.resize(new.pty());
        }
        true
    }

    pub fn size(&self) -> Size {
        *self.size.lock().unwrap()
    }

    /// Scrollback: positive = up into history.
    pub fn scroll(&self, lines: i32) {
        let view = self.view.lock().unwrap().clone();
        if let Some(v) = view {
            let mut v = v.lock();
            v.scroll_display(Scroll::Delta(lines));
            if v.grid().display_offset() == 0 && !self.pinned.load(Ordering::Relaxed) {
                // Back down to where the live terminal has it all: leave the replay.
                drop(v);
                self.scroll_to_bottom();
            }
            return;
        }
        let mut term = self.term.lock();
        // A selection being dragged stays in the live terminal: the replay would drop it.
        let at_top = term.grid().display_offset() == term.grid().history_size() && term.selection.is_none();
        term.scroll_display(Scroll::Delta(lines));
        drop(term);
        if lines > 0 && at_top && self.open_history() {
            self.scroll(lines);
        }
    }

    /// (rows of history above the screen, how many of them the view is scrolled up) in the terminal shown: for a
    /// scrollbar.
    pub fn scroll_pos(&self) -> (usize, usize) {
        let shown = self.shown();
        let t = shown.lock();
        (t.grid().history_size(), t.grid().display_offset())
    }

    /// Scrolls so the view is `offset` rows up into the history (a scrollbar's drag).
    pub fn scroll_to(&self, offset: usize) {
        let (_, now) = self.scroll_pos();
        let delta = offset as i64 - now as i64;
        if delta != 0 {
            self.scroll(delta.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        }
    }

    pub fn scroll_to_bottom(&self) {
        *self.view.lock().unwrap() = None;
        self.term.lock().scroll_display(Scroll::Bottom);
    }

    /// Showing a session clears its unread flag.
    pub fn set_visible(&self, visible: bool) {
        self.flags.visible.store(visible, Ordering::Release);
        if visible {
            self.flags.unread.store(false, Ordering::Release);
        }
    }

    pub fn is_visible(&self) -> bool {
        self.flags.visible.load(Ordering::Acquire)
    }

    /// Clears the unread flag without showing the session (the sidebar's "Mark as read").
    pub fn clear_unread(&self) {
        self.flags.unread.store(false, Ordering::Release);
    }

    pub fn is_unread(&self) -> bool {
        self.flags.unread.load(Ordering::Acquire)
    }

    pub fn is_exited(&self) -> bool {
        self.flags.exited.load(Ordering::Acquire)
    }

    /// Exit code once the shell has exited.
    pub fn exit_code(&self) -> Option<u32> {
        *self.flags.exit_code.lock().unwrap()
    }

    /// The shell's new directory if it reported a different one (OSC 7) since the last call.
    pub fn take_cwd_change(&self) -> Option<PathBuf> {
        if !self.flags.cwd_changed.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.flags.cwd.lock().unwrap().clone()
    }

    /// Changes whenever output arrived; equal across two reads = nothing was printed in between.
    pub fn output_seq(&self) -> u64 {
        self.flags.output.load(Ordering::Relaxed)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref()?.process_id()
    }

    /// The name of the program in the terminal's foreground (the shell at its prompt, else what it runs: `vim`,
    /// `htop`, ...). None once the shell exited, and where it can't be read (Windows).
    pub fn foreground_name(&self) -> Option<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if self.is_exited() {
                return None;
            }
            let pid = self.master.lock().unwrap().as_ref()?.process_group_leader()?;
            let name = process_name(pid)?;
            (!name.is_empty()).then_some(name)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        None
    }
}

#[cfg(target_os = "linux")]
fn process_name(pid: i32) -> Option<String> {
    Some(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim().to_string())
}

#[cfg(target_os = "macos")]
fn process_name(pid: i32) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; proc_name returns how many bytes it wrote (0: no such process).
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

impl Drop for Session {
    fn drop(&mut self) {
        // kill() = SIGHUP + up to ~200 ms of polling + SIGKILL: never on the UI thread. wait() reaps the zombie.
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = thread::Builder::new().name("pty-reaper".into()).spawn(move || {
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

/// ConPTY keeps the output pipe open after the shell exits, until the pseudoconsole is closed. A waiter thread
/// closes it when the process ends, while the reader thread is still reading (`ClosePseudoConsole` waits for the
/// output to be drained); the reader then sees EOF and runs the normal exit path.
#[cfg(windows)]
fn watch_exit(
    child: &Mutex<Option<Box<dyn Child + Send + Sync>>>,
    master: &Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let raw =
        child.lock().unwrap().as_ref().and_then(|c| c.as_raw_handle()).ok_or_else(|| io_err("no process handle"))?;
    // Our own handle: the reader thread may drop the child (and its handle) while we wait.
    // SAFETY: `raw` belongs to the child, which is alive and locked above while we duplicate it.
    let process = unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()?;
    let master = master.clone();
    thread::Builder::new().name("pty-exit".into()).spawn(move || {
        // SAFETY: a valid process handle we own.
        unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
        drop(master.lock().unwrap().take());
    })?;
    Ok(())
}

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const SIZE: Size = Size { cols: 40, rows: 5, cell_width: 8, cell_height: 16 };

    fn grid_text(s: &Session) -> String {
        let term = s.term.lock();
        term.renderable_content().display_iter.map(|c| c.c).collect()
    }

    #[cfg(unix)]
    fn sh(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        // PowerShell alone can take seconds to start on a cold CI runner.
        let deadline = Instant::now() + Duration::from_secs(if cfg!(windows) { 30 } else { 5 });
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Collects what a remote session's user types.
    struct Typed(Arc<Mutex<Vec<u8>>>);

    impl Write for Typed {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn remote_session_mirrors_its_feed_and_asks_the_host_to_resize() {
        let (tx, rx) = async_channel::unbounded();
        let (typed, asked) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let asked2 = asked.clone();
        let s = Session::remote(
            SIZE,
            rx,
            Box::new(Typed(typed.clone())),
            Box::new(move |z| asked2.lock().unwrap().push(z)),
        )
        .unwrap();
        s.set_visible(true);
        tx.send_blocking(Feed::Out(b"hello".to_vec())).unwrap();
        wait_until("output", || grid_text(&s).contains("hello"));
        let small = Size { cols: 20, ..SIZE };
        assert!(s.resize(small));
        assert_eq!(*asked.lock().unwrap(), [small], "asked the host");
        assert_eq!(s.term.lock().columns(), 40, "the grid waits for the host");
        tx.send_blocking(Feed::Resize(Size { cols: 20, rows: 5, cell_width: 0, cell_height: 0 })).unwrap();
        wait_until("resize", || s.term.lock().columns() == 20);
        assert_eq!(s.size(), small, "the host's grid, this side's cells");
        s.write(b"x");
        assert_eq!(*typed.lock().unwrap(), b"x");
        // The host is smaller: its size is shown, and the same size isn't asked for again.
        tx.send_blocking(Feed::Resize(Size { cols: 15, rows: 5, cell_width: 0, cell_height: 0 })).unwrap();
        wait_until("resize", || s.term.lock().columns() == 15);
        assert!(!s.resize(small));
        assert_eq!(asked.lock().unwrap().len(), 1, "asked once per size");
        s.write(b"y");
        assert_eq!(asked.lock().unwrap().len(), 2, "typing here asks for this side's size again");
        drop(tx);
        wait_until("exit", || s.is_exited());
    }

    #[test]
    #[cfg(unix)]
    fn a_viewer_sees_what_the_session_shows_and_follows_it() {
        let s = Session::spawn_command(
            sh("printf 'one\\ntwo'; read x; printf '\\033[1A\\rX'; sleep 2"),
            &std::env::temp_dir(),
            SIZE,
        )
        .unwrap();
        wait_until("output", || grid_text(&s).contains("two"));
        let (size, snap, feed) = s.viewer().subscribe();
        assert_eq!((size.cols, size.rows), (40, 5));
        let (tx, rx) = async_channel::unbounded();
        let v = Session::remote(SIZE, rx, Box::new(std::io::sink()), Box::new(|_| {})).unwrap();
        tx.send_blocking(Feed::Out(snap)).unwrap();
        s.write(b"\n");
        assert!(s.resize(Size { cols: 30, ..SIZE }));
        std::thread::spawn(move || {
            while let Ok(f) = feed.recv_blocking() {
                let _ = tx.send_blocking(f);
            }
        });
        wait_until("the viewer to follow", || grid_text(&v) == grid_text(&s) && grid_text(&v).contains('X'));
        assert_eq!(v.term.lock().columns(), 30);
    }

    #[test]
    #[cfg(unix)]
    fn output_cwd_and_resize() {
        // macOS: $PWD is the real path (/private/var/…), not the temp dir's /var link.
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let s = Session::spawn_command(sh("printf '%s-%s' \"$COLORTERM\" \"$PWD\"; sleep 2"), &dir, SIZE).unwrap();
        s.set_visible(true);
        let want = format!("truecolor-{}", dir.display().to_string().trim_end_matches('/'));
        wait_until("output", || grid_text(&s).contains(&want[..want.len().min(38)]));
        assert!(s.wakeups.try_recv().is_ok(), "visible session must signal a wakeup");
        assert!(s.resize(Size { cols: 20, rows: 3, ..SIZE }));
        assert!(!s.resize(Size { cols: 20, rows: 3, ..SIZE }), "same size is a no-op");
        let term = s.term.lock();
        assert_eq!((term.columns(), term.screen_lines()), (20, 3));
        drop(term);
        // A viewer elsewhere: the smaller of each side, here too after this side resizes; its own again once it left.
        assert!(s.resize_for_viewer(Some((12, 9)), true));
        assert_eq!((s.size().cols, s.size().rows), (12, 3));
        s.resize(Size { cols: 30, rows: 2, ..SIZE });
        assert_eq!((s.size().cols, s.size().rows), (12, 2));
        assert!(s.resize_for_viewer(None, true));
        assert_eq!((s.size().cols, s.size().rows), (30, 2));
        // Not fitting both: the viewer's size, until something is typed here.
        assert!(s.resize_for_viewer(Some((12, 9)), false));
        assert_eq!((s.size().cols, s.size().rows), (12, 9));
        s.write(b"");
        assert_eq!((s.size().cols, s.size().rows), (30, 2));
    }

    /// Scrolled up into history on disk, which is replayed at the new width: once a deadlock on the terminal's lock.
    #[test]
    #[cfg(unix)]
    fn resizing_while_scrolled_into_history() {
        let disk = std::env::temp_dir().join(format!("dirigent-resize-{}", std::process::id()));
        let lines = spill::RAM_ROWS * 2;
        let s =
            Session::spawn_command(sh(&format!("sleep 0.3; seq 1 {lines}; sleep 5")), Path::new("/"), SIZE).unwrap();
        s.set_options(lines * 2, Default::default(), Some(&disk));
        wait_until("output", || grid_text(&s).contains(&lines.to_string()));
        wait_until("history", || s.show_history());
        s.scroll(10);
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || tx.send(s.resize(Size { cols: 20, rows: 3, ..SIZE })));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true), "resize never returned");
        let _ = std::fs::remove_dir_all(&disk);
    }

    #[test]
    #[cfg(unix)]
    fn osc52_copy_reaches_the_clipboard_slot() {
        // "aGk=" = "hi"; the primary selection ('p') is ignored.
        let s = Session::spawn_command(sh(r"printf '\033]52;p;eA==\a\033]52;c;aGk=\a'; sleep 2"), Path::new("/"), SIZE)
            .unwrap();
        wait_until("copy", || s.clipboard.lock().unwrap().is_some());
        assert_eq!(s.clipboard.lock().unwrap().take().as_deref(), Some("hi"));
    }

    #[test]
    #[cfg(unix)]
    fn scrollback_limit_applies_live() {
        let s = Session::spawn_command(sh("seq 1 500; sleep 2"), Path::new("/"), SIZE).unwrap();
        wait_until("output", || s.term.lock().grid().history_size() >= 400);
        s.set_options(100, Default::default(), None);
        assert_eq!(s.term.lock().grid().history_size(), 100, "shrinking drops the oldest lines now");
        s.set_options(0, Default::default(), None);
        assert_eq!(s.term.lock().grid().history_size(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn hidden_flood_wakes_once() {
        let s = Session::spawn_command(sh("sleep 0.2; exec yes"), Path::new("/"), SIZE).unwrap();
        wait_until("unread", || s.is_unread());
        assert!(s.wakeups.try_recv().is_ok());
        thread::sleep(Duration::from_millis(300)); // flood continues
        assert!(s.wakeups.try_recv().is_err(), "hidden session must not wake again");
        s.set_visible(true);
        assert!(!s.is_unread());
    }

    #[test]
    #[cfg(unix)]
    fn shell_cwd_reports_wake_once_per_change() {
        // Like the zsh precmd hook: the same dir reported twice (BEL, then ST), then a new one.
        let script = r#"printf '\033]7;file://%s/tmp\a' "$(cat /proc/sys/kernel/hostname)"; sleep 0.3
            printf '\033]7;file:///tmp\033\\'; sleep 0.3; printf '\033]7;file:///var\a'; sleep 2"#;
        let s = Session::spawn_command(sh(script), Path::new("/"), SIZE).unwrap();
        wait_until("first cwd", || s.wakeups.try_recv().is_ok() && s.flags.cwd.lock().unwrap().is_some());
        assert_eq!(s.take_cwd_change(), Some(PathBuf::from("/tmp")));
        wait_until("second cwd", || {
            let _ = s.wakeups.try_recv();
            s.flags.cwd.lock().unwrap().as_deref() == Some(Path::new("/var"))
        });
        assert_eq!(s.take_cwd_change(), Some(PathBuf::from("/var")), "the repeated /tmp was not a change");
        assert_eq!(s.take_cwd_change(), None);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn foreground_name_follows_the_running_program() {
        // Job control on: sh puts `sleep` in its own process group, the one in front.
        let s = Session::spawn_command(sh("set -m; sleep 30"), Path::new("/"), SIZE).unwrap();
        wait_until("sleep in front", || s.foreground_name().as_deref() == Some("sleep"));
        drop(s);
        let s = Session::spawn_command(sh("exit 0"), Path::new("/"), SIZE).unwrap();
        wait_until("exit", || s.is_exited());
        assert_eq!(s.foreground_name(), None);
    }

    #[test]
    #[cfg(unix)]
    fn exit_is_reported_with_code() {
        let s = Session::spawn_command(sh("exit 3"), Path::new("/"), SIZE).unwrap();
        // None when the shell already exited and was reaped (the reader thread took the child): nothing to check.
        let pid = s.pid();
        wait_until("exit", || s.is_exited() && s.wakeups.is_closed());
        assert_eq!(s.exit_code(), Some(3));
        if let Some(pid) = pid {
            assert!(!Path::new(&format!("/proc/{pid}")).exists(), "exited shell must be reaped, not a zombie");
        }
    }

    #[test]
    #[cfg(target_os = "linux")] // reads /proc
    fn drop_kills_shell_and_foreground_child() {
        let s = Session::spawn_command(sh("sleep 1000; true"), Path::new("/"), SIZE).unwrap();
        let pid = s.pid().unwrap();
        let child_pid = || {
            std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default().trim().to_string()
        };
        wait_until("sleep child", || !child_pid().is_empty());
        let sleep_pid = child_pid();
        let started = Instant::now();
        drop(s);
        assert!(started.elapsed() < Duration::from_millis(20), "drop must not block");
        let gone = |p: &str| !Path::new(&format!("/proc/{p}")).exists();
        wait_until("shell reaped", || gone(&pid.to_string()));
        wait_until("sleep killed", || gone(&sleep_pid));
    }

    #[cfg(windows)]
    fn ps(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.args(["-NoLogo", "-NoProfile", "-Command", script]);
        cmd
    }

    #[cfg(windows)]
    fn alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output();
        String::from_utf8_lossy(&out.unwrap().stdout).contains(&pid.to_string())
    }

    #[test]
    #[cfg(windows)]
    fn conpty_output_resize_and_exit_code() {
        let dir = std::env::temp_dir();
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/c", "echo out-%COLORTERM%-%CD%& ping -n 2 127.0.0.1 >nul & exit /b 3"]);
        let s = Session::spawn_command(cmd, &dir, SIZE).unwrap();
        s.set_visible(true);
        wait_until("output", || grid_text(&s).contains("out-truecolor-"));
        assert!(s.wakeups.try_recv().is_ok(), "visible session must signal a wakeup");
        assert!(s.resize(Size { cols: 20, rows: 3, ..SIZE }));
        // The exit must come through although ConPTY never closes the pipe on its own (`watch_exit`).
        wait_until("exit", || s.is_exited() && s.wakeups.is_closed());
        assert_eq!(s.exit_code(), Some(3));
    }

    #[test]
    #[cfg(windows)]
    fn conpty_passes_osc7_through() {
        let s = Session::spawn_command(
            ps("[Console]::Write([char]27 + ']7;file://localhost/C:/Windows' + [char]7); Start-Sleep 3"),
            &std::env::temp_dir(),
            SIZE,
        )
        .unwrap();
        wait_until("cwd", || s.flags.cwd.lock().unwrap().is_some());
        assert_eq!(s.take_cwd_change(), Some(PathBuf::from(r"C:\Windows")));
    }

    /// The browser's notes and plugin prompts are only pasted into a program that asked for it.
    #[test]
    #[cfg(windows)]
    fn conpty_passes_bracketed_paste_through() {
        let write = ps("[Console]::Write([char]27 + '[?2004h'); Start-Sleep 3");
        let s = Session::spawn_command(write, &std::env::temp_dir(), SIZE).unwrap();
        wait_until("the mode", || s.term.lock().mode().contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE));
    }

    #[test]
    #[cfg(windows)]
    fn conpty_keys_reach_the_shell() {
        let s = Session::spawn_command(
            ps("$l = Read-Host; Write-Host \"got-$l\"; Start-Sleep 3"),
            &std::env::temp_dir(),
            SIZE,
        )
        .unwrap();
        s.set_visible(true);
        thread::sleep(Duration::from_millis(1500)); // powershell startup
        s.write(b"abc\r");
        wait_until("echo", || grid_text(&s).contains("got-abc"));
    }

    #[test]
    #[cfg(windows)]
    fn conpty_drop_kills_the_shell() {
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/c", "ping -n 1000 127.0.0.1 >nul"]);
        let s = Session::spawn_command(cmd, &std::env::temp_dir(), SIZE).unwrap();
        let pid = s.pid().unwrap();
        assert!(alive(pid));
        let started = Instant::now();
        drop(s);
        assert!(started.elapsed() < Duration::from_millis(50), "drop must not block");
        wait_until("shell killed", || !alive(pid));
    }
}
