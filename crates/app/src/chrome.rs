//! The user's own Chrome (or Edge, Chromium, Brave) without a window, for the built-in browser (`browser`). It is
//! driven with the DevTools protocol over two pipes, so no port is opened; it sends pictures of its page and ends when
//! the pipes close, also after a crash of ours.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use gpui::RenderImage;
use serde_json::{Value, json};

pub enum Event {
    /// A picture of the page (None: one that can't be read); Chrome sends the next one after `seen` with this number.
    /// When it came: reading it takes a while.
    Frame(Option<Arc<RenderImage>>, i64, Instant),
    /// Any other event of the page: its method and parameters.
    Page(String, Value),
    /// Chrome ended.
    Gone,
}

type Answer = Result<Value, String>;
type Waiting = Arc<Mutex<HashMap<u64, async_channel::Sender<Answer>>>>;

/// A running Chrome with one page. Dropped: it ends.
pub struct Chrome {
    /// To the thread that writes: a Chrome that hangs must not block the window.
    out: mpsc::Sender<Vec<u8>>,
    next: AtomicU64,
    waiting: Waiting,
    session: String,
    /// The page: its target's id, its main frame's too.
    pub page: String,
    /// Device pixels per CSS pixel its pictures have, fixed at the start.
    pub scale: f32,
}

pub const MISSING: &str = "The built-in browser needs Chrome, Edge, Chromium or Brave on this computer.";

/// The browser to run: the first one installed.
fn find() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let roots = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].map(std::env::var_os);
        let exes = [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"Chromium\Application\chrome.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ];
        exes.iter().flat_map(|e| roots.iter().flatten().map(move |r| Path::new(r).join(e))).find(|p| p.is_file())
    }
    #[cfg(target_os = "macos")]
    {
        ["Google Chrome", "Microsoft Edge", "Chromium", "Brave Browser"]
            .iter()
            .map(|n| PathBuf::from(format!("/Applications/{n}.app/Contents/MacOS/{n}")))
            .find(|p| p.is_file())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
        ];
        let path = std::env::var_os("PATH")?;
        names.iter().flat_map(|n| std::env::split_paths(&path).map(move |d| d.join(n))).find(|p| p.is_file())
    }
}

/// Starts it with its ends of the pipes: it reads `from_us` and writes `to_us`.
fn spawn(exe: &Path, profile: &Path, scale: f32, from_us: PipeReader, to_us: PipeWriter) -> std::io::Result<Child> {
    let mut c = Command::new(exe);
    c.args(["--headless=new", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check"])
        // Fewer requests of its own.
        .args(["--disable-background-networking", "--disable-component-update", "--disable-sync"])
        // A page's pictures come in CSS pixels otherwise: blurred on a scaled display.
        .arg(format!("--force-device-scale-factor={scale}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let (r, w) = (from_us.as_raw_fd(), to_us.as_raw_fd());
        // SAFETY: only async-signal-safe calls. Chrome wants 3 and 4: ours may be these, so out of the way first.
        unsafe {
            c.pre_exec(move || {
                let (r, w) = (libc::fcntl(r, libc::F_DUPFD_CLOEXEC, 10), libc::fcntl(w, libc::F_DUPFD_CLOEXEC, 10));
                if r < 0 || w < 0 || libc::dup2(r, 3) < 0 || libc::dup2(w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        let (r, w) = (from_us.as_raw_handle(), to_us.as_raw_handle());
        for h in [r, w] {
            // SAFETY: a handle we own. ponytail: a program started at this very moment gets them too, and then we
            // don't see Chrome end while it runs.
            if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        c.arg(format!("--remote-debugging-io-pipes={},{}", r as usize, w as usize));
    }
    // Our copies of its ends close here.
    let child = c.spawn();
    drop((from_us, to_us));
    child
}

impl Chrome {
    /// Starts Chrome with its own profile in `profile` (sign-ins stay there). Blocking.
    pub fn start(profile: &Path, scale: f32) -> Result<(Chrome, async_channel::Receiver<Event>), String> {
        let exe = find().ok_or(MISSING)?;
        std::fs::create_dir_all(profile).map_err(|e| format!("Couldn't create {}: {e}", profile.display()))?;
        let mut tries = 0;
        loop {
            // One that is just ending still holds the profile: the new one gives up at once.
            match Self::open(&exe, profile, scale) {
                Err(_) if tries < 8 => tries += 1,
                done => return done.map_err(|e| format!("Couldn't start {}: {e}", exe.display())),
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn open(exe: &Path, profile: &Path, scale: f32) -> Result<(Chrome, async_channel::Receiver<Event>), String> {
        let text = |e: std::io::Error| e.to_string();
        let (from_us, mut to_chrome) = std::io::pipe().map_err(text)?;
        let (from_chrome, to_us) = std::io::pipe().map_err(text)?;
        let mut child = spawn(exe, profile, scale, from_us, to_us).map_err(text)?;
        let (out, lines) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in lines {
                if to_chrome.write_all(&line).is_err() {
                    break;
                }
            }
        });
        let (events, rx) = async_channel::unbounded();
        let waiting = Waiting::default();
        let answers = waiting.clone();
        std::thread::spawn(move || {
            read(BufReader::with_capacity(1 << 20, from_chrome), &answers, &events);
            // Nobody waits for ever: a dropped sender is an answer too.
            answers.lock().unwrap().clear();
            let _ = events.send_blocking(Event::Gone);
            let _ = child.wait();
        });
        let mut chrome =
            Chrome { out, next: AtomicU64::new(1), waiting, session: String::new(), page: String::new(), scale };
        let ask = |c: &Chrome, method: &str, params: Value| {
            c.call(method, params).recv_blocking().unwrap_or_else(|_| Err("it ended at once".into()))
        };
        let id = |v: &Value, key: &str| v[key].as_str().map(str::to_string).ok_or("an unexpected answer".to_string());
        let target = id(&ask(&chrome, "Target.createTarget", json!({ "url": "about:blank" }))?, "targetId")?;
        let session = ask(&chrome, "Target.attachToTarget", json!({ "targetId": target, "flatten": true }))?;
        // They would land in Downloads unseen.
        ask(&chrome, "Browser.setDownloadBehavior", json!({ "behavior": "deny" }))?;
        ask(&chrome, "Target.setDiscoverTargets", json!({ "discover": true }))?;
        chrome.session = id(&session, "sessionId")?;
        chrome.page = target;
        for method in ["Page.enable", "DOM.enable", "Overlay.enable", "Inspector.enable"] {
            ask(&chrome, method, json!({}))?;
        }
        Ok((chrome, rx))
    }

    /// Calls a method of the page (of the browser: `Target.…`). The answer may be ignored.
    pub fn call(&self, method: &str, params: Value) -> async_channel::Receiver<Answer> {
        let (tx, rx) = async_channel::bounded(1);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if !self.session.is_empty() && !method.starts_with("Target.") {
            msg["sessionId"] = self.session.as_str().into();
        }
        self.waiting.lock().unwrap().insert(id, tx);
        let mut line = msg.to_string().into_bytes();
        line.push(0);
        if self.out.send(line).is_err() {
            self.waiting.lock().unwrap().remove(&id);
        }
        rx
    }

    /// Asks for the next picture.
    pub fn seen(&self, frame: i64) {
        self.call("Page.screencastFrameAck", json!({ "sessionId": frame }));
    }
}

/// What Chrome says, until it ends.
fn read(mut from: impl BufRead, answers: &Waiting, events: &async_channel::Sender<Event>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(from.read_until(0, &mut line), Ok(n) if n > 0) {
            return;
        }
        let Ok(mut msg) = serde_json::from_slice::<Value>(line.strip_suffix(&[0]).unwrap_or(&line)) else { continue };
        if let Some(id) = msg["id"].as_u64() {
            let answer = match msg["error"]["message"].as_str() {
                Some(e) => Err(e.to_string()),
                None => Ok(msg["result"].take()),
            };
            let waits = answers.lock().unwrap().remove(&id);
            if let Some(tx) = waits {
                let _ = tx.try_send(answer);
            }
            continue;
        }
        let params = msg["params"].take();
        let event = match msg["method"].as_str() {
            Some("Page.screencastFrame") => {
                let no = params["sessionId"].as_i64().unwrap_or(0);
                let came = Instant::now();
                Event::Frame(params["data"].as_str().and_then(picture), no, came)
            }
            Some(method) => Event::Page(method.to_string(), params),
            None => continue,
        };
        if events.send_blocking(event).is_err() {
            return;
        }
    }
}

/// A picture of the page (a JPEG in base64) as gpui draws it.
fn picture(data: &str) -> Option<Arc<RenderImage>> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
    let mut image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).ok()?.into_rgba8();
    // gpui wants BGRA.
    image.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_and_events_are_told_apart() {
        let waiting = Waiting::default();
        let (tx, ok) = async_channel::bounded(1);
        let (tx2, bad) = async_channel::bounded(1);
        waiting.lock().unwrap().extend([(1, tx), (2, tx2)]);
        let (events, rx) = async_channel::unbounded();
        let said = concat!(
            r#"{"id":1,"result":{"a":5}}"#,
            "\0",
            r#"{"method":"Page.loadEventFired","params":{"timestamp":1}}"#,
            "\0not json\0",
            r#"{"id":2,"error":{"message":"No node"}}"#,
            "\0",
            r#"{"method":"Page.screencastFrame","params":{"data":"%%","sessionId":1}}"#,
            "\0"
        );
        read(said.as_bytes(), &waiting, &events);
        assert_eq!(ok.try_recv().unwrap().unwrap()["a"], 5);
        assert_eq!(bad.try_recv().unwrap().unwrap_err(), "No node");
        assert!(matches!(rx.try_recv(), Ok(Event::Page(m, _)) if m == "Page.loadEventFired"));
        // Still told: one without an answer holds up those after it.
        assert!(matches!(rx.try_recv(), Ok(Event::Frame(None, 1, _))));
        assert!(rx.try_recv().is_err());
    }

    /// Needs a browser: `cargo test -p dirigent chrome -- --ignored`.
    #[test]
    #[ignore]
    fn a_real_page_is_drawn_and_picked() {
        let dir = std::env::temp_dir().join(format!("dirigent-chrome-test-{}", std::process::id()));
        let (chrome, events) = Chrome::start(&dir, 1.5).unwrap();
        let ask = |m: &str, p: Value| chrome.call(m, p).recv_blocking().unwrap().unwrap();
        ask(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": 400, "height": 300, "deviceScaleFactor": 0, "mobile": false }),
        );
        let page = "data:text/html,<body style='margin:0'><div id=box class='card big' style='width:100px;height:50px;color:red'>Hi <b>you</b></div>";
        ask("Page.navigate", json!({ "url": page }));
        let wait = |want: &dyn Fn(&Event) -> bool| {
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while std::time::Instant::now() < end {
                match events.try_recv() {
                    Ok(e) if want(&e) => return e,
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            panic!("nothing came");
        };
        wait(&|e| matches!(e, Event::Page(m, _) if m == "Page.loadEventFired"));
        ask("Page.startScreencast", json!({ "format": "jpeg", "quality": 92 }));
        let Event::Frame(Some(image), ..) = wait(&|e| matches!(e, Event::Frame(Some(_), ..))) else { unreachable!() };
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (600, 450));
        ask("DOM.getDocument", json!({}));
        let node = ask("DOM.getNodeForLocation", json!({ "x": 60, "y": 40 }))["backendNodeId"].clone();
        let object = ask("DOM.resolveNode", json!({ "backendNodeId": node }))["object"]["objectId"].clone();
        let told = ask(
            "Runtime.callFunctionOn",
            json!({ "objectId": object, "functionDeclaration": crate::browser::PICK_JS, "returnByValue": true }),
        );
        let picked: crate::browser::Picked = serde_json::from_str(told["result"]["value"].as_str().unwrap()).unwrap();
        assert_eq!((picked.label.as_str(), picked.selector.as_str()), ("div#box.card.big", "#box"));
        assert_eq!((picked.w, picked.h), (100., 50.));
        assert!(picked.styles.iter().any(|(k, v)| k == "color" && v.contains("255, 0, 0")), "{:?}", picked.styles);
        // A download stays out of the user's folder, and the page where it is.
        ask("Page.navigate", json!({ "url": "data:application/octet-stream,x" }));
        let end =
            wait(&|e| matches!(e, Event::Page(m, p) if m == "Page.downloadProgress" && p["state"] != "inProgress"));
        assert!(matches!(end, Event::Page(_, p) if p["state"] == "canceled"));
        // A field named "id" isn't its form's id.
        let form = "document.body.innerHTML = '<form><input name=id><p>x</p></form>'; document.querySelector('p')";
        let object = ask("Runtime.evaluate", json!({ "expression": form }))["result"]["objectId"].clone();
        let told = ask(
            "Runtime.callFunctionOn",
            json!({ "objectId": object, "functionDeclaration": crate::browser::PICK_JS, "returnByValue": true }),
        );
        let picked: crate::browser::Picked = serde_json::from_str(told["result"]["value"].as_str().unwrap()).unwrap();
        assert!(!picked.selector.contains("object") && picked.parents[0] == "form", "{picked:?}");
        drop(chrome);
        wait(&|e| matches!(e, Event::Gone));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
