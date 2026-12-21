//! Remote mode (#121): this app shows and drives the sessions of a Dirigent running on another machine. The client
//! runs `ssh <host> <ATTACH>`, which starts `dirigent-hook attach` there (`hook::attach::bridge`), joined to that
//! app's attach endpoint; SSH does the auth and the encryption, no port is opened.
//!
//! Frames both ways: `u32 LE len | u8 kind | payload`, `len` counting from the kind. Both sides open with `Hello`
//! (the version). The host sends its session list whenever it changes. The client attaches to one session at a time:
//! the host answers with a snapshot of its terminal (`session::snapshot`), then its output bytes and size changes as
//! they happen; the client's own terminal parses the same bytes and stays identical. Typing goes the other way.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use session::{Feed, Viewer};

/// Bumped when the frames change: each side refuses another.
pub const VERSION: u32 = 1;
const MAX_FRAME: usize = 64 << 20;

/// Run on the host by the client's ssh: the first helper found (Windows' through WSL, then a Linux install).
/// `sh -c`: the login shell may be zsh, where an unmatched glob is an error.
pub const ATTACH: &str = "sh -c 'for f in /mnt/*/Users/*/AppData/Local/Programs/Dirigent/dirigent-hook.exe \
    \"$(command -v dirigent)\" \"$HOME/.local/bin/dirigent\" /usr/bin/dirigent; do \
    [ -x \"$f\" ] && [ -f \"$f\" ] && exec \"$f\" attach; done; \
    echo \"dirigent: not installed on this machine\" >&2; exit 127'";

/// A session on the host as the client lists it: what its row in the host's Sessions panel shows, in that order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub id: u64,
    pub title: String,
    pub cwd: String,
    /// Its project group's name ("Other" outside projects) and color (0xRRGGBB).
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub color: Option<u32>,
    /// The second line: the branch (`branch`), else the short path.
    #[serde(default)]
    pub second: String,
    #[serde(default)]
    pub branch: bool,
    #[serde(default)]
    pub state: AgentState,
    /// Finished while nobody looked.
    #[serde(default)]
    pub unseen: bool,
    /// "5m": since the agent's last activity.
    #[serde(default)]
    pub ago: Option<String>,
    /// "<1m": how long it's been in `state` (the session header's "Working · <1m").
    #[serde(default)]
    pub since: Option<String>,
    /// Changed files (when its agent ran), lines added, removed.
    #[serde(default)]
    pub changes: Option<(Option<u64>, u64, u64)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    #[default]
    None,
    Resumable,
    Ready,
    Working,
    NeedsYou,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Hello(u32),
    // Client → host.
    Attach(u64),
    Input(u64, Vec<u8>),
    Resize(u64, u16, u16),
    // Host → client.
    Sessions(Vec<Info>),
    Snapshot(u64, u16, u16, Vec<u8>),
    Out(u64, Vec<u8>),
    Size(u64, u16, u16),
    /// The session ended, or the client fell too far behind its output (attach again for a new snapshot).
    Ended(u64),
    Error(String),
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("remote: bad {what}"))
}

pub fn write(w: &mut dyn Write, m: &Msg) -> io::Result<()> {
    let mut b = vec![0u8; 4];
    let tab = |b: &mut Vec<u8>, kind: u8, t: u64| {
        b.push(kind);
        b.extend(t.to_le_bytes());
    };
    match m {
        Msg::Hello(v) => {
            b.push(1);
            b.extend(v.to_le_bytes());
        }
        Msg::Attach(t) => tab(&mut b, 2, *t),
        Msg::Input(t, bytes) => {
            tab(&mut b, 3, *t);
            b.extend(bytes);
        }
        Msg::Resize(t, c, r) => {
            tab(&mut b, 4, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        Msg::Sessions(list) => {
            b.push(10);
            b.extend(serde_json::to_vec(list).map_err(io::Error::other)?);
        }
        Msg::Snapshot(t, c, r, bytes) => {
            tab(&mut b, 11, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
            b.extend(bytes);
        }
        Msg::Out(t, bytes) => {
            tab(&mut b, 12, *t);
            b.extend(bytes);
        }
        Msg::Size(t, c, r) => {
            tab(&mut b, 13, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        Msg::Ended(t) => tab(&mut b, 14, *t),
        Msg::Error(e) => {
            b.push(15);
            b.extend(e.as_bytes());
        }
    }
    let len = (b.len() - 4) as u32;
    b[..4].copy_from_slice(&len.to_le_bytes());
    w.write_all(&b)?;
    w.flush()
}

pub fn read(r: &mut dyn Read) -> io::Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(bad("frame length"));
    }
    let mut b = vec![0u8; len];
    r.read_exact(&mut b)?;
    let (kind, p) = (b[0], &b[1..]);
    let u64_at =
        |i: usize| p.get(i..i + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("frame"));
    let u16_at =
        |i: usize| p.get(i..i + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("frame"));
    let rest = |i: usize| p.get(i..).map(<[u8]>::to_vec).ok_or_else(|| bad("frame"));
    Ok(match kind {
        1 => Msg::Hello(p.get(..4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("hello"))?),
        2 => Msg::Attach(u64_at(0)?),
        3 => Msg::Input(u64_at(0)?, rest(8)?),
        4 => Msg::Resize(u64_at(0)?, u16_at(8)?, u16_at(10)?),
        10 => Msg::Sessions(serde_json::from_slice(p).map_err(|_| bad("session list"))?),
        11 => Msg::Snapshot(u64_at(0)?, u16_at(8)?, u16_at(10)?, rest(12)?),
        12 => Msg::Out(u64_at(0)?, rest(8)?),
        13 => Msg::Size(u64_at(0)?, u16_at(8)?, u16_at(10)?),
        14 => Msg::Ended(u64_at(0)?),
        15 => Msg::Error(String::from_utf8_lossy(p).into_owned()),
        _ => return Err(bad("frame kind")),
    })
}

/// What a client's connection thread needs from the UI thread (which owns the sessions).
pub enum HostReq {
    List(std::sync::mpsc::Sender<Vec<Info>>),
    Viewer(u64, std::sync::mpsc::Sender<Option<Viewer>>),
    /// The client's columns and rows for a session (0, 0: it detached).
    Resize(u64, u16, u16),
}

/// Serves clients on the attach endpoint; their requests come out of the returned channel for the UI to answer.
pub fn serve(l: hook::attach::Listener) -> io::Result<async_channel::Receiver<HostReq>> {
    let (tx, rx) = async_channel::unbounded();
    hook::attach::serve(l, move |r, w| host_client(r, w, &tx))?;
    Ok(rx)
}

/// Asks the UI; None once it is gone.
fn ask<T>(ui: &async_channel::Sender<HostReq>, req: impl FnOnce(std::sync::mpsc::Sender<T>) -> HostReq) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    ui.send_blocking(req(tx)).ok()?;
    rx.recv().ok()
}

/// One client, until it disconnects.
fn host_client(mut r: hook::attach::Reader, w: hook::attach::Writer, ui: &async_channel::Sender<HostReq>) {
    let w = Arc::new(Mutex::new(w));
    let send = {
        let w = w.clone();
        move |m: &Msg| write(&mut *w.lock().unwrap(), m).is_ok()
    };
    if !send(&Msg::Hello(VERSION)) {
        return;
    }
    match read(&mut r) {
        Ok(Msg::Hello(VERSION)) => {}
        Ok(Msg::Hello(v)) => {
            send(&Msg::Error(format!("this Dirigent speaks remote version {VERSION}, yours {v}: update both")));
            return;
        }
        _ => return,
    }
    // Bumped when the client detaches (attaches elsewhere or leaves): that attachment's forwarder stops.
    let generation = Arc::new(AtomicU64::new(0));
    {
        // ponytail: the list is polled every second; push from the UI if that ever shows.
        let (ui, send, generation) = (ui.clone(), send.clone(), generation.clone());
        let _ = std::thread::Builder::new().name("attach-list".into()).spawn(move || {
            let mut last = None;
            while generation.load(Ordering::Relaxed) != u64::MAX {
                let Some(list) = ask(&ui, HostReq::List) else { return };
                if last.as_ref() != Some(&list) {
                    if !send(&Msg::Sessions(list.clone())) {
                        return;
                    }
                    last = Some(list);
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
    let mut attached: Option<(u64, Viewer, async_channel::Receiver<Feed>)> = None;
    let detach = |a: &mut Option<(u64, Viewer, async_channel::Receiver<Feed>)>| {
        if let Some((tab, _, feed)) = a.take() {
            feed.close();
            let _ = ui.send_blocking(HostReq::Resize(tab, 0, 0)); // gone: the host's own size again
        }
    };
    loop {
        match read(&mut r) {
            Ok(Msg::Attach(tab)) => {
                // Bumped first: the old forwarder must not report its closed queue as an ended session.
                let my = generation.fetch_add(1, Ordering::Relaxed) + 1;
                detach(&mut attached);
                let Some(viewer) = ask(ui, |tx| HostReq::Viewer(tab, tx)).flatten() else {
                    send(&Msg::Ended(tab));
                    continue;
                };
                let (size, snap, feed) = viewer.subscribe();
                if !send(&Msg::Snapshot(tab, size.cols, size.rows, snap)) {
                    feed.close();
                    break;
                }
                let (f, send, generation) = (feed.clone(), send.clone(), generation.clone());
                let _ = std::thread::Builder::new().name("attach-out".into()).spawn(move || {
                    while let Ok(x) = f.recv_blocking() {
                        let ok = match x {
                            Feed::Out(b) => send(&Msg::Out(tab, b)),
                            Feed::Resize(s) => send(&Msg::Size(tab, s.cols, s.rows)),
                        };
                        if !ok {
                            return;
                        }
                    }
                    // Closed by the session (exit, or this client too far behind), not by a detach.
                    if generation.load(Ordering::Relaxed) == my {
                        send(&Msg::Ended(tab));
                    }
                });
                attached = Some((tab, viewer, feed));
            }
            Ok(Msg::Input(tab, bytes)) => {
                if let Some((t, v, _)) = &attached
                    && *t == tab
                {
                    v.write(&bytes);
                }
            }
            Ok(Msg::Resize(tab, cols, rows)) => {
                if ui.send_blocking(HostReq::Resize(tab, cols, rows)).is_err() {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    generation.store(u64::MAX, Ordering::Relaxed);
    detach(&mut attached);
}

/// What the client's connection brings to the UI.
pub enum Event {
    Sessions(Vec<Info>),
    /// The attached session's terminal: its host size and the queue its snapshot and output arrive on.
    Attached(u64, u16, u16, async_channel::Receiver<Feed>),
    Ended(u64),
    /// The connection is over: why.
    Closed(String),
}

/// The connection to a host: `ssh` running `ATTACH` there.
pub struct Client {
    child: Mutex<std::process::Child>,
    w: Arc<Mutex<std::process::ChildStdin>>,
}

impl Client {
    /// Starts ssh to `dest` (`user@host` or a `~/.ssh/config` host). Keys and agent only: it never asks for a
    /// password. Events come out of the returned channel; `Closed` is the last.
    pub fn connect(dest: &str) -> Result<(Self, async_channel::Receiver<Event>), String> {
        let dest = dest.trim();
        if dest.is_empty() || dest.starts_with('-') || dest.contains(char::is_whitespace) {
            return Err("type the host as user@server or a name from ~/.ssh/config".into());
        }
        let mut child = git::cmd("ssh")
            .args(["-T", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=15", "--", dest, ATTACH])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't run ssh: {e}"))?;
        let (mut stdin, mut stdout, stderr) =
            (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        write(&mut stdin, &Msg::Hello(VERSION)).map_err(|e| format!("ssh: {e}"))?;
        let (tx, rx) = async_channel::unbounded();
        // ssh's own complaints (host key, auth, the remote command) are why it ended.
        let errors = Arc::new(Mutex::new(String::new()));
        let errors2 = errors.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::BufReader::new(stderr).take(16 * 1024).read_to_string(&mut text);
            *errors2.lock().unwrap() = text;
        });
        std::thread::Builder::new()
            .name("remote-client".into())
            .spawn(move || {
                let why = client_loop(&mut stdout, &tx);
                // stderr is complete once ssh exits; give it a moment.
                std::thread::sleep(Duration::from_millis(200));
                let said = errors.lock().unwrap().trim().to_string();
                let _ = tx.send_blocking(Event::Closed(if said.is_empty() { why } else { said }));
            })
            .map_err(|e| e.to_string())?;
        Ok((Self { child: Mutex::new(child), w: Arc::new(Mutex::new(stdin)) }, rx))
    }

    pub fn send(&self, m: &Msg) {
        let _ = write(&mut *self.w.lock().unwrap(), m);
    }

    /// Typing into `tab` (`Session::remote`'s input).
    pub fn input(&self, tab: u64) -> Box<dyn Write + Send> {
        Box::new(Input { w: self.w.clone(), tab })
    }

    /// Asking the host to resize `tab` (`Session::remote`'s resize).
    pub fn resizer(&self, tab: u64) -> Box<dyn Fn(session::Size) + Send + Sync> {
        let w = self.w.clone();
        Box::new(move |s| {
            let _ = write(&mut *w.lock().unwrap(), &Msg::Resize(tab, s.cols, s.rows));
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct Input {
    w: Arc<Mutex<std::process::ChildStdin>>,
    tab: u64,
}

impl Write for Input {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        write(&mut *self.w.lock().unwrap(), &Msg::Input(self.tab, b.to_vec()))?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads the host's frames until the connection ends; returns why it did.
fn client_loop(r: &mut dyn Read, tx: &async_channel::Sender<Event>) -> String {
    match read(r) {
        Ok(Msg::Hello(VERSION)) => {}
        Ok(Msg::Hello(v)) => {
            return format!("the host's Dirigent speaks remote version {v}, this one {VERSION}: update both");
        }
        Ok(Msg::Error(e)) => return e,
        Ok(_) => return "the host answered something else than Dirigent".into(),
        Err(e) => return format!("the connection closed ({e})"),
    }
    let mut feed: Option<(u64, async_channel::Sender<Feed>)> = None;
    loop {
        let m = match read(r) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "the host closed the connection".into(),
            Err(e) => return format!("the connection broke ({e})"),
        };
        let to_feed = |feed: &Option<(u64, async_channel::Sender<Feed>)>, tab: u64, f: Feed| {
            if let Some((t, s)) = feed
                && *t == tab
            {
                let _ = s.send_blocking(f);
            }
        };
        let ev = match m {
            Msg::Sessions(list) => Event::Sessions(list),
            Msg::Snapshot(tab, cols, rows, bytes) => {
                let (s, r) = async_channel::unbounded();
                let _ = s.send_blocking(Feed::Out(bytes));
                feed = Some((tab, s));
                Event::Attached(tab, cols, rows, r)
            }
            Msg::Out(tab, bytes) => {
                to_feed(&feed, tab, Feed::Out(bytes));
                continue;
            }
            Msg::Size(tab, cols, rows) => {
                to_feed(&feed, tab, Feed::Resize(session::Size { cols, rows, cell_width: 0, cell_height: 0 }));
                continue;
            }
            Msg::Ended(tab) => {
                if feed.as_ref().is_some_and(|(t, _)| *t == tab) {
                    feed = None;
                }
                Event::Ended(tab)
            }
            Msg::Error(e) => return e,
            _ => continue,
        };
        if tx.send_blocking(ev).is_err() {
            return String::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let all = [
            Msg::Hello(VERSION),
            Msg::Attach(7),
            Msg::Input(7, b"ls\r".to_vec()),
            Msg::Resize(7, 120, 40),
            Msg::Sessions(vec![Info { id: 3, title: "api".into(), state: AgentState::Working, ..Default::default() }]),
            Msg::Snapshot(7, 80, 24, b"\x1b[0mhi".to_vec()),
            Msg::Out(7, Vec::new()),
            Msg::Size(7, 100, 30),
            Msg::Ended(7),
            Msg::Error("nope".into()),
        ];
        let mut buf = Vec::new();
        for m in &all {
            write(&mut buf, m).unwrap();
        }
        let mut r = &buf[..];
        for m in &all {
            assert_eq!(&read(&mut r).unwrap(), m);
        }
        assert!(read(&mut &[0u8, 0, 0, 0][..]).is_err(), "an empty frame");
        assert!(read(&mut &[1u8, 0, 0, 0, 99][..]).is_err(), "an unknown kind");
    }

    /// The host's side of one client, against a fake UI with one real session: list, attach, snapshot, output,
    /// input, resize, and the end of the session.
    #[test]
    #[cfg(unix)]
    fn a_client_attaches_types_and_follows_a_session() {
        use session::{CommandBuilder, Session, Size};
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", "printf ready; read x; printf \"got $x\"; sleep 1"]);
        let size = Size { cols: 40, rows: 5, cell_width: 8, cell_height: 16 };
        let s = Session::spawn_command(cmd, &std::env::temp_dir(), size).unwrap();
        while !s.term.lock().renderable_content().display_iter.map(|c| c.c).collect::<String>().contains("ready") {
            std::thread::sleep(Duration::from_millis(20));
        }
        let (ui, reqs) = async_channel::unbounded();
        let viewer = s.viewer();
        let (resized_tx, resized) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(req) = reqs.recv_blocking() {
                match req {
                    HostReq::List(tx) => drop(tx.send(vec![Info { id: 1, title: "t".into(), ..Default::default() }])),
                    HostReq::Viewer(id, tx) => drop(tx.send((id == 1).then(|| viewer.clone()))),
                    HostReq::Resize(id, c, r) => drop(resized_tx.send((id, c, r))),
                }
            }
        });
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (hr, hw) = (b.try_clone().unwrap(), b);
        std::thread::spawn(move || host_client(Box::new(hr), Box::new(hw), &ui));
        let (mut r, mut w) = (a.try_clone().unwrap(), a);
        write(&mut w, &Msg::Hello(VERSION)).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Hello(VERSION));
        assert!(matches!(read(&mut r).unwrap(), Msg::Sessions(l) if l.len() == 1));
        write(&mut w, &Msg::Attach(9)).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Ended(9), "no such session");
        write(&mut w, &Msg::Attach(1)).unwrap();
        let Msg::Snapshot(1, 40, 5, snap) = read(&mut r).unwrap() else { panic!("a snapshot") };
        assert!(String::from_utf8_lossy(&snap).contains("ready"));
        write(&mut w, &Msg::Input(1, b"yes\r".to_vec())).unwrap();
        write(&mut w, &Msg::Resize(1, 30, 4)).unwrap();
        assert_eq!(resized.recv_timeout(Duration::from_secs(5)).unwrap(), (1, 30, 4));
        let mut out = Vec::new();
        loop {
            match read(&mut r).unwrap() {
                Msg::Out(1, b) => out.extend(b),
                Msg::Ended(1) => break,
                m => panic!("{m:?}"),
            }
        }
        assert!(String::from_utf8_lossy(&out).contains("got yes"), "{}", String::from_utf8_lossy(&out));
    }
}
