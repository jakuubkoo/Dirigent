//! Pairing for remote mode (#121): one typed code sets up ssh between two machines, instead of copying keys by hand.
//!
//! The machine that wants to connect (the client) shows a code and listens on `PORT` while its dialog is open, five
//! minutes at most. The code is typed on the host, which dials the client: the host opens no port, so its firewall
//! has nothing to allow. They swap the client's public ssh key and the host's user and ssh host keys; the host adds
//! the key to `~/.ssh/authorized_keys` and the client the host keys to `~/.ssh/known_hosts`. From then on it is ssh.
//!
//! The key is let in for remote mode only (`restrict`, and `remote::ATTACH` as its forced command): no shell, no port
//! forwarding. So it can do nothing while Dirigent isn't running there or lets nobody in. Settings → Remote lists
//! these keys and removes them.
//!
//! Only public things cross, so nothing is encrypted; what matters is that nobody swaps them on the way. Every
//! message carries an HMAC-SHA256 keyed with the code: 80 random bits, so it can be neither guessed nor searched
//! from a recorded message. A code works once.

use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::hmac;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Below what systems hand out by themselves: Linux from 32768 (WSL reserves a piece of that on Windows, where nothing
/// else can listen on it then), Windows from 49152.
pub const PORT: u16 = 27113;
const LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Longer than any message.
const MAX: usize = 32 * 1024;
/// No I, L, O, U: 32 letters, 5 bits each.
const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE: usize = 16;

/// A new code, as shown: `7K2M-…`.
fn new_code() -> Result<String, String> {
    let mut b = [0u8; CODE];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).map_err(|_| "no random numbers")?;
    let c: Vec<u8> = b.iter().map(|x| LETTERS[(x % 32) as usize]).collect();
    Ok(c.chunks(4).map(|p| std::str::from_utf8(p).unwrap()).collect::<Vec<_>>().join("-"))
}

/// A typed code without its dashes, with the look-alikes read as the letters used; None when it can't be one.
fn typed_code(s: &str) -> Option<String> {
    let c: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    (c.len() == CODE && c.bytes().all(|b| LETTERS.contains(&b))).then_some(c)
}

/// The host, as it introduces itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Host {
    user: String,
    /// Its ssh server's public keys.
    keys: Vec<String>,
}

/// The client's answer: its public ssh key.
#[derive(Serialize, Deserialize)]
struct Mine {
    key: String,
}

/// The host's last word: the key is in (None), or why not.
#[derive(Serialize, Deserialize)]
struct Done {
    error: Option<String>,
}

/// One line on the wire.
#[derive(Serialize, Deserialize)]
struct Signed {
    body: String,
    mac: String,
}

/// `what` names the message, so one can't stand for another.
fn signed_text(what: &str, body: &str) -> Vec<u8> {
    format!("dirigent pair 1 {what}\n{body}").into_bytes()
}

fn send(s: &mut TcpStream, key: &hmac::Key, what: &str, m: &impl Serialize) -> Result<(), String> {
    let body = serde_json::to_string(m).map_err(|e| e.to_string())?;
    let mac = B64.encode(hmac::sign(key, &signed_text(what, &body)));
    let mut line = serde_json::to_vec(&Signed { body, mac }).map_err(|e| e.to_string())?;
    line.push(b'\n');
    s.write_all(&line).map_err(|e| e.to_string())
}

/// The next message, within `wait`; None when it doesn't come whole or isn't signed with the code.
fn recv<T: DeserializeOwned>(s: &mut TcpStream, key: &hmac::Key, what: &str, wait: Duration) -> Option<T> {
    let end = Instant::now() + wait;
    let (mut line, mut buf) = (Vec::new(), [0u8; 1024]);
    while line.last() != Some(&b'\n') {
        let left = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        s.set_read_timeout(Some(left)).ok()?;
        let n = s.read(&mut buf).ok().filter(|n| *n > 0)?;
        line.extend(&buf[..n]);
        if line.len() > MAX {
            return None;
        }
    }
    let m: Signed = serde_json::from_slice(&line).ok()?;
    hmac::verify(key, &signed_text(what, &m.body), &B64.decode(&m.mac).ok()?).ok()?;
    serde_json::from_str(&m.body).ok()
}

fn mac_key(code: &str) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, code.as_bytes())
}

/// A public key line as `type base64` and its comment (letters, digits and `@._-` kept); None for anything else:
/// it goes into `authorized_keys` / `known_hosts`, where options or a second line would mean something.
fn public_key(line: &str) -> Option<(String, String)> {
    let mut w = line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
    let (kind, b64) = (w.next()?, w.next()?);
    let known = ["ssh-ed25519", "ssh-rsa", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521"];
    if !known.contains(&kind) {
        return None;
    }
    // The key itself starts with its type, length first.
    let raw = B64.decode(b64).ok()?;
    let len = u32::from_be_bytes(raw.get(..4)?.try_into().ok()?) as usize;
    (raw.get(4..4 + len)? == kind.as_bytes()).then_some(())?;
    let keep = |c: &char| c.is_ascii_alphanumeric() || "@._-".contains(*c);
    Some((format!("{kind} {b64}"), w.next().unwrap_or("").chars().filter(keep).take(100).collect()))
}

/// A user name that is safe in `user@host`.
fn plain_user(u: &str) -> bool {
    !u.is_empty() && !u.starts_with('-') && u.chars().all(|c| c.is_alphanumeric() || "._-".contains(c))
}

// ---- The client: shows the code.

/// The host that answered: connect to `dest`.
#[derive(Debug, PartialEq)]
pub struct Paired {
    pub dest: String,
    ip: IpAddr,
    keys: Vec<String>,
}

/// A shown code; dropping it stops listening.
pub struct Offer {
    pub code: String,
    /// This machine's address, to type on the host.
    pub addr: String,
    stop: Arc<AtomicBool>,
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Makes a code and waits for a host that knows it: what came of it is the one message on the channel. Blocks for
/// `ssh-keygen` when this machine has no key yet.
pub fn offer() -> Result<(Offer, async_channel::Receiver<Result<String, String>>), String> {
    let ssh = crate::workspace::home().join(".ssh");
    let key = own_key(&ssh)?;
    // Test runs listen on 127.0.0.1: nothing for the firewall to ask about.
    let bind = std::env::var("DIRIGENT_PERF_PAIR").unwrap_or_else(|_| "0.0.0.0".into());
    let l = TcpListener::bind((bind.as_str(), PORT)).map_err(|e| format!("can't listen on port {PORT}: {e}"))?;
    let (code, stop) = (new_code()?, Arc::new(AtomicBool::new(false)));
    let (tx, rx) = async_channel::bounded(1);
    let (code2, stop2) = (code.clone(), stop.clone());
    std::thread::Builder::new()
        .name("pair".into())
        .spawn(move || {
            let r = wait_for_host(l, &code2, &key, &stop2).and_then(|p| {
                trust_host(&ssh.join("known_hosts"), &p.ip.to_string(), &p.keys)?;
                Ok(p.dest)
            });
            let _ = tx.send_blocking(r);
        })
        .map_err(|e| e.to_string())?;
    // The address of the interface that leads out; connecting a UDP socket sends nothing.
    let addr = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").and_then(|_| s.local_addr()))
        .map_or("this machine's address".into(), |a| a.ip().to_string());
    Ok((Offer { code, addr, stop }, rx))
}

fn wait_for_host(l: TcpListener, code: &str, mine: &str, stop: &AtomicBool) -> Result<Paired, String> {
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    let key = mac_key(&typed_code(code).ok_or("bad code")?);
    let end = Instant::now() + LIFETIME;
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() > end {
            return Err("The code ran out. Close this and pair again.".into());
        }
        let Ok((mut s, peer)) = l.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // Whoever doesn't know the code is ignored.
        // ponytail: one caller at a time, a silent one holds it up for 5 s; a thread each if that ever shows.
        if s.set_nonblocking(false).is_err() {
            continue;
        }
        let Some(h) = recv::<Host>(&mut s, &key, "host", Duration::from_secs(5)) else { continue };
        let keys: Vec<String> = h.keys.iter().filter_map(|k| public_key(k)).map(|k| k.0).collect();
        if !plain_user(&h.user) || keys.is_empty() {
            return Err("The host sent something this Dirigent can't use".into());
        }
        send(&mut s, &key, "client", &Mine { key: mine.into() })?;
        return match recv::<Done>(&mut s, &key, "done", Duration::from_secs(40)) {
            Some(Done { error: None }) => Ok(Paired { dest: format!("{}@{}", h.user, peer.ip()), ip: peer.ip(), keys }),
            Some(Done { error: Some(e) }) => Err(format!("The host couldn't add this machine's key: {e}")),
            None => Err("The host left before it was done".into()),
        };
    }
    Err(String::new())
}

/// This machine's public ssh key: the one ssh uses by default, made when there is none.
fn own_key(ssh: &Path) -> Result<String, String> {
    let read = || {
        ["id_ed25519", "id_ecdsa", "id_rsa"].iter().find_map(|n| {
            let text = std::fs::read_to_string(ssh.join(format!("{n}.pub"))).ok()?;
            (ssh.join(n).is_file() && public_key(&text).is_some()).then(|| text.trim().to_string())
        })
    };
    if let Some(k) = read() {
        return Ok(k);
    }
    std::fs::create_dir_all(ssh).map_err(|e| format!("{}: {e}", ssh.display()))?;
    // No stdin: it can't ask to overwrite a key that is there without its .pub.
    let out = git::cmd("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(ssh.join("id_ed25519"))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("can't run ssh-keygen: {e}"))?;
    read().ok_or_else(|| format!("can't make an ssh key: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// Adds the host's keys to `known_hosts` (ssh in batch mode refuses a host it doesn't know). A different key saved
/// for that address stays: replacing it is the user's call.
fn trust_host(file: &Path, ip: &str, keys: &[String]) -> Result<(), String> {
    let out = git::cmd("ssh-keygen")
        .args(["-F", ip, "-f"])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("can't run ssh-keygen: {e}"))?;
    let have = String::from_utf8_lossy(&out.stdout);
    if have.lines().any(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        return match keys.iter().any(|k| have.contains(k.as_str())) {
            true => Ok(()),
            false => Err(format!(
                "Paired, but ssh has another key saved for {ip}. If that machine was reinstalled, run: ssh-keygen -R {ip}"
            )),
        };
    }
    let mut text = match std::fs::read(file) {
        Ok(b) if !b.is_empty() && !b.ends_with(b"\n") => "\n".to_string(),
        _ => String::new(),
    };
    keys.iter().for_each(|k| text.push_str(&format!("{ip} {k}\n")));
    let w = std::fs::OpenOptions::new().create(true).append(true).open(file);
    w.and_then(|mut f| f.write_all(text.as_bytes())).map_err(|e| format!("{}: {e}", file.display()))
}

// ---- The host: the code is typed here.

/// Lets the machine at `addr` showing `code` in: its key goes to `authorized_keys` here (in WSL's default distro on
/// Windows, where remote mode's ssh lands). Its key's comment, to name it. Blocks up to a minute.
pub fn let_in(addr: &str, code: &str) -> Result<String, String> {
    let code = typed_code(code).ok_or("The code is 16 letters and digits")?;
    let facts = host_sh(FACTS, "")?;
    let mut lines = facts.lines().map(str::trim);
    let user = lines.next().unwrap_or_default().to_string();
    let keys: Vec<String> = lines.filter_map(public_key).map(|k| k.0).collect();
    if keys.is_empty() {
        let at = if cfg!(windows) { "in WSL's default distro" } else { "on this machine" };
        return Err(format!("There is no ssh server {at} (no keys in /etc/ssh). Install openssh-server first."));
    }
    let to = (addr.trim(), PORT).to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4()));
    let to = to.ok_or_else(|| format!("No machine called \"{}\"", addr.trim()))?;
    let s = TcpStream::connect_timeout(&to, Duration::from_secs(8)).map_err(|e| {
        format!(
            "Can't reach {} on port {PORT}: is the code still shown there, and does its firewall allow it? ({e})",
            to.ip()
        )
    })?;
    greet(s, &code, &Host { user, keys }, |k, line| host_sh(ADD, &format!("{k}\n{line}\n")).map(drop))
}

/// The host's side of the connection; `add` gets the key (`type base64`) and its whole line.
fn greet(
    mut s: TcpStream,
    code: &str,
    me: &Host,
    add: impl FnOnce(&str, &str) -> Result<(), String>,
) -> Result<String, String> {
    let key = mac_key(code);
    send(&mut s, &key, "host", me)?;
    let m: Mine = recv(&mut s, &key, "client", Duration::from_secs(10))
        .ok_or("The code doesn't match the one shown there, or it ran out")?;
    let (k, name) = public_key(&m.key).ok_or("That machine's ssh key is of a kind Dirigent doesn't know")?;
    let name = if name.is_empty() { "unnamed".into() } else { name };
    let added = add(&k, &allowed_line(&k, &name));
    let _ = send(&mut s, &key, "done", &Done { error: added.clone().err() });
    added.map(|()| name)
}

/// What ends the lines pairing adds: only those are listed and removed.
const MARK: &str = " (Dirigent)";

/// The key's `authorized_keys` line: it runs the attach helper whatever the other side asks for, nothing else.
fn allowed_line(key: &str, name: &str) -> String {
    format!("restrict,command=\"{}\" {key} {name}{MARK}", crate::remote::ATTACH.replace('"', "\\\""))
}

/// A machine let in by pairing: its key's comment, and its whole line.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    pub name: String,
    pub line: String,
}

/// The machines let in here. Blocks while WSL starts.
pub fn machines() -> Result<Vec<Machine>, String> {
    Ok(listed(&host_sh("cat \"$HOME/.ssh/authorized_keys\" 2>/dev/null; true", "")?))
}

fn listed(file: &str) -> Vec<Machine> {
    let one = |l: &str| Some(Machine { name: l.strip_suffix(MARK)?.rsplit(' ').next()?.into(), line: l.into() });
    file.lines().filter(|l| !l.trim_start().starts_with('#')).filter_map(one).collect()
}

/// Takes a machine's key out again: ssh refuses it from now on (a connection it has goes on, see `Gate::end_all`).
pub fn shut_out(m: &Machine) -> Result<(), String> {
    host_sh(REMOVE, &format!("{}\n", m.line)).map(drop)
}

const FACTS: &str = "id -un; cat /etc/ssh/ssh_host_*_key.pub 2>/dev/null; true";

/// Reads the key and its line; adds the line, in place of one pairing added before. A line of the user's own with
/// that key stays, and is said: it may allow more.
const ADD: &str = r#"set -e
umask 077
IFS= read -r key
IFS= read -r line
f="$HOME/.ssh/authorized_keys"
mkdir -p "$HOME/.ssh"
touch "$f"
if grep -v '^[[:space:]]*#' "$f" | grep -F -- "$key" | grep -qv ' (Dirigent)$'; then
  echo "its key is already in ~/.ssh/authorized_keys, with full ssh access. It can connect as it is; to limit it to Dirigent, remove that line and pair again" >&2
  exit 1
fi
t="$f.dirigent"
old=$(grep -v '^[[:space:]]*#' "$f" | grep -F -- "$key" || true)
if [ -n "$old" ]; then grep -vxF -- "$old" "$f" >"$t" || [ $? = 1 ]; else grep '' "$f" >"$t" || [ $? = 1 ]; fi
mv "$t" "$f"
printf '%s\n' "$line" >>"$f""#;

/// Reads a line and takes it out.
const REMOVE: &str = r#"set -e
umask 077
IFS= read -r line
f="$HOME/.ssh/authorized_keys"
t="$f.dirigent"
grep -vxF -- "$line" "$f" >"$t" || [ $? = 1 ]
mv "$t" "$f""#;

/// Runs `script` where the ssh server is.
/// ponytail: on Windows the default distro and its default user; ask which when somebody's sshd is in another.
fn host_sh(script: &str, stdin: &str) -> Result<String, String> {
    let mut c = if cfg!(windows) {
        let mut c = git::cmd("wsl.exe");
        c.env("WSL_UTF8", "1").args(["-e", "sh"]);
        c
    } else {
        git::cmd("sh")
    };
    c.args(["-c", script]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let what = if cfg!(windows) { "WSL" } else { "sh" };
    let mut child = c.spawn().map_err(|e| format!("can't run {what}: {e}"))?;
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        false => Err(format!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_key(comment: &str) -> String {
        let raw = [&[0, 0, 0, 11][..], b"ssh-ed25519", &[0, 0, 0, 32], &[7; 32]].concat();
        format!("ssh-ed25519 {} {comment}", B64.encode(raw))
    }

    #[test]
    fn codes() {
        let c = new_code().unwrap();
        assert_eq!((c.len(), c.matches('-').count()), (19, 3));
        assert_ne!(c, new_code().unwrap());
        assert_eq!(typed_code(&c.to_lowercase().replace('-', " ")).unwrap(), c.replace('-', ""));
        assert_eq!(typed_code("oil0-0000-0000-0000").unwrap(), "0110000000000000");
        assert_eq!((typed_code("7K2M"), typed_code("U000-0000-0000-0000")), (None, None));
    }

    #[test]
    fn only_plain_public_keys() {
        let k = a_key("me@mac");
        assert_eq!(public_key(&k), Some((k.rsplit_once(' ').unwrap().0.into(), "me@mac".into())));
        assert_eq!(public_key(&a_key("a b\nssh-rsa x")).unwrap().1, "abssh-rsax", "one line, no spaces");
        for bad in [format!("command=\"x\" {k}"), "ssh-ed25519 AAAA x".into(), k.replace("ssh-ed25519 ", "ssh-rsa ")] {
            assert_eq!(public_key(&bad), None, "{bad}");
        }
        assert!(plain_user("jakub") && !plain_user("-oProxyCommand=x") && !plain_user("a b"));
    }

    /// Both sides over a real socket: (the client's result, the host's, the line the host was to add).
    fn pair(
        shown: &str,
        typed: &str,
        added: Result<(), String>,
    ) -> (Result<Paired, String>, Result<String, String>, String) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let (to, shown) = (l.local_addr().unwrap(), shown.to_string());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let client = std::thread::spawn(move || wait_for_host(l, &shown, &a_key("me@mac"), &stop2));
        let me = Host { user: "jakub".into(), keys: vec![a_key("root@pc")] };
        let mut line = String::new();
        let host = greet(TcpStream::connect(to).unwrap(), &typed_code(typed).unwrap(), &me, |_, l| {
            line = l.into();
            added
        });
        if line.is_empty() {
            stop.store(true, Ordering::Relaxed); // it went on waiting
        }
        (client.join().unwrap(), host, line)
    }

    #[test]
    fn a_machine_pairs() {
        let code = new_code().unwrap();
        let (client, host, line) = pair(&code, &code.to_lowercase(), Ok(()));
        let p = client.unwrap();
        assert_eq!((p.dest.as_str(), p.keys.len()), ("jakub@127.0.0.1", 1));
        assert_eq!(host.unwrap(), "me@mac");
        assert!(
            line.starts_with("restrict,command=\"sh -c '")
                && line.ends_with(&format!("{} (Dirigent)", a_key("me@mac")))
        );
        assert_eq!(
            listed(&format!("{}\n# {line}\n{line}\n", a_key("mine"))),
            [Machine { name: "me@mac".into(), line }]
        );
    }

    #[test]
    fn a_wrong_code_adds_nothing() {
        let (client, host, line) = pair("0000-0000-0000-0000", "0000-0000-0000-0001", Ok(()));
        assert!(host.unwrap_err().contains("doesn't match"));
        assert!(client.is_err() && line.is_empty());
    }

    #[test]
    fn a_failed_add_shows_on_both_sides() {
        let (client, host, _) = pair("0000-0000-0000-0000", "0000-0000-0000-0000", Err("disk full".into()));
        assert!(client.unwrap_err().contains("disk full") && host.unwrap_err() == "disk full");
    }

    #[test]
    fn a_message_cant_stand_for_another() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let mut b = l.accept().unwrap().0;
        let key = mac_key("0000000000000000");
        send(&mut a, &key, "client", &Done { error: None }).unwrap();
        assert!(recv::<Done>(&mut b, &key, "done", Duration::from_secs(2)).is_none());
    }

    /// The script that adds the key, where it really runs (WSL on Windows, skipped without a distro), in a temporary
    /// home.
    #[test]
    fn wsl_or_sh_adds_the_key_once() {
        if host_sh("exit 0", "").is_err() {
            return eprintln!("skipped: no shell to run it in");
        }
        // Commands on a file in a fresh home, then the file.
        let run = |file: &str, script: &str, stdin: &str| {
            let sh = format!(
                "HOME=$(mktemp -d); mkdir \"$HOME/.ssh\"; printf '{file}' >\"$HOME/.ssh/authorized_keys\"\n(\n{script}\n) 2>&1 \
                 || echo failed\ncat \"$HOME/.ssh/authorized_keys\"; rm -r \"$HOME\""
            );
            host_sh(&sh, stdin).unwrap()
        };
        let new = allowed_line("k1", "me");
        let add = format!("k1\n{new}\n");
        assert_eq!(run("# k1\\nx", ADD, &add), format!("# k1\nx\n{new}\n"), "no newline at its end");
        assert_eq!(run("old k1 me (Dirigent)\\nx\\n", ADD, &add), format!("x\n{new}\n"), "paired again");
        let own = run("k1 mine\\n", ADD, &add);
        assert!(own.contains("full ssh access") && own.ends_with("failed\nk1 mine\n"), "{own}");
        assert_eq!(run("a\\nb (Dirigent)\\nc\\n", REMOVE, "b (Dirigent)\n"), "a\nc\n");
        assert_eq!(run("b (Dirigent)\\n", REMOVE, "b (Dirigent)\n"), "");
        assert!(host_sh(FACTS, "").unwrap().lines().next().is_some_and(plain_user));
    }

    #[test]
    fn known_hosts_get_the_keys_once() {
        let f = std::env::temp_dir().join(format!("dirigent-known-hosts-{}", std::process::id()));
        std::fs::write(&f, "other ssh-ed25519 AAAA").unwrap(); // no newline at its end
        let key = public_key(&a_key("")).unwrap().0;
        for _ in 0..2 {
            trust_host(&f, "10.0.0.7", std::slice::from_ref(&key)).unwrap();
        }
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(text, format!("other ssh-ed25519 AAAA\n10.0.0.7 {key}\n"));
        let e = trust_host(&f, "10.0.0.7", &["ssh-rsa AAAA".into()]).unwrap_err();
        assert!(e.contains("ssh-keygen -R 10.0.0.7"), "{e}");
        let _ = std::fs::remove_file(&f);
    }
}
