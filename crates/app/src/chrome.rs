//! Chrome without a window, for the built-in browser (`browser`): the one downloaded for it (`browser_own`), or else the
//! user's own (or their Edge, Chromium, Brave). It is
//! driven with the DevTools protocol over two pipes, so no port is opened; it sends pictures of its page and ends when
//! the pipes close, also after a crash of ours.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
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
/// Calls without an answer yet. None: it ended, there will be none.
type Waiting = Arc<Mutex<Option<HashMap<u64, async_channel::Sender<Answer>>>>>;

/// How long a start may take: one that hangs would block the next one, and its removal.
const START: Duration = Duration::from_secs(60);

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

pub const MISSING: &str =
    "There is no Chrome, Edge, Chromium or Brave on this computer. Dirigent can download a browser of its own.";

/// The user's browser to run: the first one installed.
pub fn find() -> Option<PathBuf> {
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
fn spawn(
    exe: &Path,
    profile: &Path,
    own: bool,
    scale: f32,
    from_us: PipeReader,
    to_us: PipeWriter,
) -> std::io::Result<Child> {
    // The downloaded one is a console program: without a window of its own on Windows.
    let mut c = git::cmd(exe);
    c.args(["--headless=new", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check"])
        // Fewer requests of its own.
        .args(["--disable-background-networking", "--disable-component-update", "--disable-sync"])
        // A page's pictures come in CSS pixels otherwise: blurred on a scaled display.
        .arg(format!("--force-device-scale-factor={scale}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        // The downloaded one has no WebGL otherwise; an installed one draws it the same way without a window.
        .args(own.then_some("--enable-unsafe-swiftshader"))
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
    /// Starts Chrome with a profile of its own in `base` (sign-ins stay there). Blocking. Only one at a time.
    pub fn start(base: &Path, scale: f32) -> Result<(Chrome, async_channel::Receiver<Event>), String> {
        let _use = crate::browser_own::in_use();
        let own = crate::browser_own::installed(base);
        // A profile each: an older Chrome doesn't open a newer one's, and can't read its sign-ins.
        let profile = &base.join(if own.is_some() { "browser-own" } else { "browser" });
        let exe = match &own {
            Some((_, exe)) => exe.clone(),
            None => find().ok_or(MISSING)?,
        };
        std::fs::create_dir_all(profile).map_err(|e| format!("Couldn't create {}: {e}", profile.display()))?;
        let (mut tries, began) = (0, Instant::now());
        loop {
            // One that is just ending still holds the profile: the new one gives up at once.
            match Self::open(&exe, profile, own.is_some(), scale, START) {
                Err(_) if tries < 8 && began.elapsed() < START => tries += 1,
                Err(e) if own.is_some() => {
                    let to_do = "Without it (Settings → Browser → Remove) an installed Chrome or Edge is used.";
                    return Err(format!("Couldn't start {}: {e}. {to_do}", exe.display()));
                }
                Err(e) => return Err(format!("Couldn't start {}: {e}", exe.display())),
                Ok(started) => {
                    // Only now: the ones before are not needed.
                    if let Some((v, _)) = own {
                        crate::browser_own::sweep(base, v);
                    }
                    return Ok(started);
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn open(
        exe: &Path,
        profile: &Path,
        own: bool,
        scale: f32,
        limit: Duration,
    ) -> Result<(Chrome, async_channel::Receiver<Event>), String> {
        let text = |e: std::io::Error| e.to_string();
        let (from_us, mut to_chrome) = std::io::pipe().map_err(text)?;
        let (from_chrome, to_us) = std::io::pipe().map_err(text)?;
        let child = spawn(exe, profile, own, scale, from_us, to_us).map_err(text)?;
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::new())));
        let child = Arc::new(Mutex::new(child));
        // Until `open` returns: `_started` is dropped.
        let (_started, wait) = mpsc::channel::<()>();
        let (late, unanswered) = (child.clone(), waiting.clone());
        std::thread::spawn(move || {
            if wait.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
                *unanswered.lock().unwrap() = None;
                let _ = late.lock().unwrap().kill();
            }
        });
        let (out, lines) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in lines {
                if to_chrome.write_all(&line).is_err() {
                    break;
                }
            }
        });
        let (events, rx) = async_channel::unbounded();
        let answers = waiting.clone();
        std::thread::spawn(move || {
            read(BufReader::with_capacity(1 << 20, from_chrome), &answers, &events);
            // Nobody waits for ever: a dropped sender is an answer too.
            *answers.lock().unwrap() = None;
            let _ = events.send_blocking(Event::Gone);
            let _ = child.lock().unwrap().wait();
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
        match self.waiting.lock().unwrap().as_mut() {
            Some(waiting) => drop(waiting.insert(id, tx)),
            None => return rx,
        }
        let mut line = msg.to_string().into_bytes();
        line.push(0);
        if self.out.send(line).is_err()
            && let Some(waiting) = self.waiting.lock().unwrap().as_mut()
        {
            waiting.remove(&id);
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
            let waits = answers.lock().unwrap().as_mut().and_then(|w| w.remove(&id));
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
        let (tx, ok) = async_channel::bounded(1);
        let (tx2, bad) = async_channel::bounded(1);
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::from([(1, tx), (2, tx2)]))));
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

    #[test]
    fn a_call_after_the_end_is_answered() {
        let (out, _lines) = mpsc::channel();
        let (next, session, page) = (AtomicU64::new(1), String::new(), String::new());
        let chrome = Chrome { out, next, waiting: Arc::new(Mutex::new(None)), session, page, scale: 1. };
        assert!(chrome.call("Page.enable", json!({})).recv_blocking().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_start_that_hangs_ends() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dirigent-chrome-hangs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("browser");
        std::fs::write(&exe, "#!/bin/sh\nsleep 15\nexit\n").unwrap();
        std::fs::set_permissions(&exe, PermissionsExt::from_mode(0o755)).unwrap();
        // Its child holds the pipes after the kill.
        let began = Instant::now();
        assert!(Chrome::open(&exe, &dir, true, 1., Duration::from_millis(300)).is_err());
        assert!(began.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(&dir).unwrap();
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
            json!({ "objectId": object, "functionDeclaration": crate::browser::PICK_JS, "awaitPromise": true, "returnByValue": true }),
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
            json!({ "objectId": object, "functionDeclaration": crate::browser::PICK_JS, "awaitPromise": true, "returnByValue": true }),
        );
        let picked: crate::browser::Picked = serde_json::from_str(told["result"]["value"].as_str().unwrap()).unwrap();
        assert!(!picked.selector.contains("object") && picked.parents[0] == "form", "{picked:?}");
        // Where the frameworks' dev builds say it is.
        let source = |setup: &str| {
            let made = ask("Runtime.evaluate", json!({ "expression": format!("(() => {{ {setup} }})()") }));
            let told = ask(
                "Runtime.callFunctionOn",
                json!({ "objectId": made["result"]["objectId"], "functionDeclaration": crate::browser::PICK_JS, "awaitPromise": true, "returnByValue": true }),
            );
            let p: crate::browser::Picked = serde_json::from_str(told["result"]["value"].as_str().unwrap()).unwrap();
            (p.component.unwrap_or_default(), p.source.unwrap_or_default())
        };
        // React 19 has the calls that made it, in the served script: its line 2 is the source's line 3.
        let react = |code: &str, name: &str, calls: &str| {
            format!(
                r#"const part = {{ version: 3, sources: ["file:///app/x.ts", "file:///app/{name}"], sourcesContent: ["", {code:?}], mappings: "AAIA,CCFA" }};
                const map = {{ version: 3, sections: [{{ offset: {{ line: 0, column: 0 }}, map: {{ ...part, mappings: "AAAA" }} }}, {{ offset: {{ line: 1, column: 4 }}, map: part }}] }};
                const js = "data:text/javascript;base64," + btoa("1;\n    2;\n//# sourceMappingURL=data:application/json;base64," + btoa(JSON.stringify(map)));
                const e = document.createElement("p");
                const stack = "Error\n    at jsxDEV (" + js + ":1:1)\n" + {calls:?}.replace("JS", js) + "\n    at Object.react_stack_bottom_frame (http://x/node_modules/r.js:1:1)";
                const around = {{ type: "div", _debugSource: {{ fileName: "/app/Other.tsx", lineNumber: 1 }} }};
                e.__reactFiber$x = {{ type: "p", _debugStack: {{ stack }}, _debugOwner: {{ name: "Card" }}, return: around }};
                return e;"#
            )
        };
        let call = "    at Card (JS:2:6)";
        let card = |s: &str| ("Card".to_string(), s.to_string());
        let of = |code: &str| source(&react(code, "Card.tsx", call));
        assert_eq!(of("\n\n<p>"), card("/app/Card.tsx:3"));
        assert_eq!(of("\n\n\n\n<p>"), card("/app/Card.tsx (around line 5)"), "edited since");
        assert_eq!(of("<p>\n\n<h2>\n<p>"), card("/app/Card.tsx (around line 3)"), "which one can't be told");
        assert_eq!(of("<p>\n\n<p>"), card("/app/Card.tsx (around line 3)"));
        assert_eq!(
            of("const Tag = 'p';\n<Tag>\n\n<p>"),
            card("/app/Card.tsx (around line 3)"),
            "may be the variable's"
        );
        // A library's: where the app used it, also when the library only wraps React's call.
        assert_eq!(source(&react("\n\n<p>", "node_modules/ui/i.js", call)).1, "/app/Other.tsx:1");
        let wrapped = format!("    at jsx (http://x/node_modules/css/i.js:1:1)\n{call}");
        assert_eq!(source(&react("\n\n<p>", "Card.tsx", &wrapped)), card("/app/Card.tsx:3"));
        // A function without a name is the app's, too; one of the browser's own has no address.
        for calls in ["    at <anonymous> (JS:2:6)", "    at Array.map (<anonymous>:1:18)\n    at Card (JS:2:6)"] {
            assert_eq!(source(&react("\n\n<p>", "Card.tsx", calls)), card("/app/Card.tsx:3"));
        }
        let outside = react("\n\n<p>", "Card.tsx", &wrapped).replace("react_stack_bottom_frame", "x");
        assert_eq!(source(&outside), card("/app/Card.tsx:3"), "made outside a component");
        // Without a map, or a call React didn't keep: nothing, not what is around it.
        assert_eq!(source(&react("\n\n<p>", "Card.tsx", call).replace("sourceMappingURL", "none")), card(""));
        assert_eq!(source(&react("\n\n<p>", "Card.tsx", "    at Object.react_stack_bottom_frame (JS:2:6)")), card(""));
        // Vue: what fills a slot is in the component that wrote it, not in the one that shows it.
        let vue = "const e = document.createElement('p'); const at = (f, vnode) => ({ type: { __file: f, __name: 'N' }, slots: { default: 1 }, vnode });
            const props = LINE; const app = at('/app/App.vue'); e.__vueParentComponent = at('/app/Box.vue'); ";
        let slot = format!("{vue} e.__vnode = {{ ctx: app, props }}; return e;");
        assert_eq!(source(&slot.replace("LINE", "null")).1, "/app/App.vue");
        assert_eq!(source(&slot.replace("LINE", "{ __v_inspector: 'src/App.vue:10:5' }")).1, "src/App.vue:10");
        let lib =
            format!("{vue} e.__vnode = {{ ctx: at('/app/node_modules/ui/B.vue', {{ ctx: app, props }}) }}; return e;");
        assert_eq!(source(&lib.replace("LINE", "{ __v_inspector: 'src/App.vue:12:5' }")).1, "src/App.vue:12");
        assert_eq!(source(&format!("{vue} return e;").replace("LINE", "null")).1, "", "an old Vue doesn't tell");
        let svelte = "const e = document.createElement('p'); const at = (file, line) => ({ type: 'component', file, line });
            e.__svelte_meta = { loc: at('node_modules/ui/B.svelte', 1), parent: { ...at('src/App.svelte', 12), type: 'if', parent: at('src/App.svelte', 9) } }; return e;";
        assert_eq!(source(svelte).1, "src/App.svelte:9");
        let old = "const e = document.createElement('p'); e.__svelte_meta = { loc: { file: 'src/A.svelte', line: 2, column: 0, char: 9 } }; return e;";
        assert_eq!(source(old).1, "src/A.svelte:3");
        // Many library levels over a big map: still the app's in the end, and in time.
        let deep = r#"const part = { version: 3, sources: ["file:///a/node_modules/ui/i.js", "file:///app/Card.tsx"], sourcesContent: ["", "<p>"], mappings: "AAAA;ACAA" + ";AAAA".repeat(600000) + ";ADAA" };
            const url = URL.createObjectURL(new Blob(["//# sourceMappingURL=data:application/json," + encodeURIComponent(JSON.stringify(part))]));
            const real = window.fetch; window.fetch = (u, o) => real(u === "http://big/x.js" ? url : u, o);
            const at = (line) => ({ stack: `Error\n    at jsx (http://big/x.js:1:1)\n    at C (http://big/x.js:${line}:1)\n    at Object.react_stack_bottom_frame (http://big/x.js:1:1)` });
            let f = { type: "p", _debugStack: at(2), _debugOwner: { name: "Card" } };
            for (let i = 0; i < 60; i++) f = { type: "div", _debugStack: at(600003), return: f };
            const e = document.createElement("p"); e.__reactFiber$x = f; return e;"#;
        assert_eq!(source(deep), card("/app/Card.tsx:1"));
        // A page whose own `fetch` never answers.
        let dead = format!("window.fetch = () => new Promise(() => {{}}); {}", react("\n\n<p>", "Card.tsx", call));
        assert_eq!(source(&dead), card(""));
        drop(chrome);
        wait(&|e| matches!(e, Event::Gone));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
