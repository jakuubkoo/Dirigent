//! Completion from a language server. For now only Godot's: its editor serves GDScript on 127.0.0.1:6005 while it
//! runs (like the VS Code extension, we connect to it; nothing is started). Blocking calls, made off the UI
//! thread; a reader thread hands each response to its waiting request.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Godot's default "Network → Language Server → Remote Port".
const GODOT_PORT: u16 = 6005;
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Client {
    out: Mutex<TcpStream>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    next: AtomicU64,
    /// Open documents and their last sent version.
    docs: Mutex<HashMap<String, i64>>,
    dead: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub label: String,
    pub insert: String,
    pub kind: &'static str,
    /// As received: `completionItem/resolve` wants it back.
    pub raw: Value,
}

impl Client {
    fn connect(port: u16, root: &Path) -> Option<Arc<Client>> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
        let reader = stream.try_clone().ok()?;
        let (pending, dead) = (Arc::<Mutex<HashMap<u64, Sender<Value>>>>::default(), Arc::new(AtomicBool::new(false)));
        {
            let (pending, dead) = (pending.clone(), dead.clone());
            std::thread::Builder::new()
                .name("lsp-read".into())
                .spawn(move || {
                    let mut r = BufReader::new(reader);
                    while let Ok(msg) = read_message(&mut r) {
                        // Responses only; the server's notifications (diagnostics, logs) are dropped.
                        let id = msg.get("id").and_then(Value::as_u64).filter(|_| msg.get("method").is_none());
                        if let Some(tx) = id.and_then(|id| pending.lock().unwrap().remove(&id)) {
                            let _ = tx.send(msg);
                        }
                    }
                    dead.store(true, Ordering::Relaxed);
                    pending.lock().unwrap().clear(); // waiting requests see the channel close
                })
                .ok()?;
        }
        let c = Client { out: Mutex::new(stream), pending, next: AtomicU64::new(1), docs: Default::default(), dead };
        let caps = json!({"textDocument": {"completion": {"completionItem": {
            "documentationFormat": ["plaintext", "markdown"],
            "resolveSupport": {"properties": ["documentation", "detail"]}}}}});
        c.request("initialize", json!({"processId": std::process::id(), "rootUri": uri(root), "capabilities": caps}))?;
        c.notify("initialized", json!({}));
        Some(Arc::new(c))
    }

    fn send(&self, msg: &Value) -> bool {
        let body = msg.to_string();
        let mut out = self.out.lock().unwrap();
        out.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).is_ok()
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The result of a request; None on an error, a timeout or a closed connection.
    fn request(&self, method: &str, params: Value) -> Option<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id, tx);
        if !self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            self.dead.store(true, Ordering::Relaxed);
            return None;
        }
        let msg = rx.recv_timeout(TIMEOUT);
        self.pending.lock().unwrap().remove(&id);
        msg.ok()?.get("result").cloned()
    }

    /// Completion at (0-based line, column in chars) of `path` holding `text` (sent whole first).
    /// ponytail: columns are chars, LSP wants UTF-16 units: off on lines with astral characters before the cursor.
    pub fn complete(&self, path: &Path, text: &str, line: usize, col: usize, dot: bool) -> Option<Vec<Item>> {
        let uri = uri(path);
        let version = {
            let mut docs = self.docs.lock().unwrap();
            let v = docs.entry(uri.clone()).or_insert(0);
            *v += 1;
            *v
        };
        let doc = json!({"uri": uri, "version": version});
        if version == 1 {
            let open = json!({"uri": uri, "languageId": "gdscript", "version": 1, "text": text});
            self.notify("textDocument/didOpen", json!({"textDocument": open}));
        } else {
            self.notify("textDocument/didChange", json!({"textDocument": doc, "contentChanges": [{"text": text}]}));
        }
        let context = if dot { json!({"triggerKind": 2, "triggerCharacter": "."}) } else { json!({"triggerKind": 1}) };
        let pos = json!({"line": line, "character": col});
        let r = self.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": pos, "context": context}),
        )?;
        Some(items(&r))
    }

    /// An item's documentation (plain text; Godot's markdown is mostly plain).
    pub fn resolve(&self, item: &Item) -> Option<String> {
        let r = self.request("completionItem/resolve", item.raw.clone())?;
        doc(&r)
    }
}

/// The Godot server for `file` (a `.gd` in a Godot project), connected on first use; None while the editor isn't
/// running (tried again after a few seconds). ponytail: one server, whatever project the running editor has open.
pub fn godot(file: &Path) -> Option<Arc<Client>> {
    static STATE: Mutex<(Option<Arc<Client>>, Option<Instant>)> = Mutex::new((None, None));
    let root = godot_root(file)?;
    let mut st = STATE.lock().unwrap();
    if let Some(c) = st.0.as_ref().filter(|c| !c.dead.load(Ordering::Relaxed)) {
        return Some(c.clone());
    }
    if st.1.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
        return None;
    }
    st.1 = Some(Instant::now());
    st.0 = Client::connect(GODOT_PORT, &root);
    st.0.clone()
}

/// The folder with `project.godot` above `file`.
pub fn godot_root(file: &Path) -> Option<PathBuf> {
    if file.extension()? != "gd" {
        return None;
    }
    file.ancestors().skip(1).find(|d| d.join("project.godot").is_file()).map(Path::to_path_buf)
}

/// `file:///C:/x/y.gd` / `file:///home/x/y.gd`, spaces and `%` escaped.
fn uri(path: &Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/").replace('%', "%25").replace(' ', "%20");
    if p.starts_with('/') { format!("file://{p}") } else { format!("file:///{p}") }
}

/// One framed message (`Content-Length: N` header block, then N bytes of JSON).
fn read_message(r: &mut impl BufRead) -> std::io::Result<Value> {
    let mut len = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; len.ok_or(std::io::ErrorKind::InvalidData)?];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

/// A completion result (a list, or `{items}`).
fn items(result: &Value) -> Vec<Item> {
    let list = result.as_array().or_else(|| result.get("items").and_then(Value::as_array));
    list.into_iter()
        .flatten()
        .filter_map(|v| {
            let label = v.get("label")?.as_str()?.to_string();
            let insert = v.get("insertText").and_then(Value::as_str).unwrap_or(&label).to_string();
            let kind = kind(v.get("kind").and_then(Value::as_u64).unwrap_or(0));
            Some(Item { label, insert, kind, raw: v.clone() })
        })
        .collect()
}

fn doc(resolved: &Value) -> Option<String> {
    let d = resolved.get("documentation")?;
    let text = d.as_str().or_else(|| d.get("value").and_then(Value::as_str))?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A short tag for an LSP CompletionItemKind.
fn kind(k: u64) -> &'static str {
    match k {
        2..=4 => "fn",
        5 | 10 => "prop",
        6 => "var",
        7 | 8 | 22 | 25 => "class",
        13 => "enum",
        20 | 21 => "const",
        23 => "signal",
        14 => "kw",
        _ => "",
    }
}

/// Indices of `items` matching the typed `prefix`: label starts with it (any case) first, then contains it; in
/// the server's order within each group.
pub fn filter(items: &[Item], prefix: &str) -> Vec<usize> {
    let p = prefix.to_lowercase();
    let (mut starts, mut inside) = (Vec::new(), Vec::new());
    for (i, it) in items.iter().enumerate() {
        let l = it.insert.to_lowercase();
        if l.starts_with(&p) {
            starts.push(i);
        } else if !p.is_empty() && l.contains(&p) {
            inside.push(i);
        }
    }
    starts.extend(inside);
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
        serde_json::from_str(&std::fs::read_to_string(format!("{p}{name}")).unwrap()).unwrap()
    }

    #[test]
    fn godot_items_docs_and_filter() {
        let it = items(&fixture("godot_lsp_completion_vector2.json")["result"]);
        let got: Vec<(&str, &str, &str)> = it.iter().map(|i| (i.label.as_str(), i.insert.as_str(), i.kind)).collect();
        assert_eq!(
            got[..4],
            [("x", "x", "prop"), ("y", "y", "prop"), ("angle()", "angle()", "fn"), ("angle_to(…)", "angle_to", "fn")]
        );
        let labels = |ix: Vec<usize>| ix.into_iter().map(|i| it[i].insert.clone()).collect::<Vec<_>>();
        assert_eq!(labels(filter(&it, "ANG")), ["angle()", "angle_to", "angle_to_point"]);
        assert_eq!(labels(filter(&it, "to")), ["angle_to", "angle_to_point", "direction_to"]);
        assert_eq!(filter(&it, "").len(), it.len());
        let object = items(&fixture("godot_lsp_completion_object.json")["result"]);
        assert_eq!(object[0].kind, "enum");
        let d = doc(&fixture("godot_lsp_resolve_x.json")["result"]).unwrap();
        assert!(d.starts_with("var Vector2.x: float"), "{d}");
    }

    #[test]
    fn framing_and_uris() {
        let body = r#"{"jsonrpc":"2.0","id":3,"result":[]}"#;
        let raw = format!("Content-Length: {}\r\nContent-Type: x\r\n\r\n{body}", body.len());
        let mut r = std::io::Cursor::new(raw.into_bytes());
        assert_eq!(read_message(&mut r).unwrap()["id"], 3);
        assert!(read_message(&mut r).is_err());
        assert_eq!(uri(Path::new(r"C:\Farm Game\a.gd")), "file:///C:/Farm%20Game/a.gd");
        assert_eq!(uri(Path::new("/home/x/a.gd")), "file:///home/x/a.gd");
    }
}
