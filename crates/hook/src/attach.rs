//! The attach endpoint: another machine's Dirigent reaches the app running here over SSH by running
//! `dirigent-hook attach` (`dirigent attach` on Linux) on this machine, which joins its stdin and stdout to the app
//! (`bridge`). What goes over it is the app's business (`remote.rs`); this is only the local transport.
//!
//! Unix: a socket next to the single-instance one (in `$XDG_RUNTIME_DIR`: only this user). Windows: a named pipe
//! (this user, no remote clients), two connections per client, one per direction (a synchronous pipe handle can't
//! read and write at once), paired by a random id.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub type Reader = Box<dyn Read + Send>;
pub type Writer = Box<dyn Write + Send>;

/// `$XDG_RUNTIME_DIR` (else the temp dir).
pub fn runtime_parent() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// The app's single-instance socket: one per state file, so test runs (`DIRIGENT_STATE`) never reach your real app.
pub fn socket_path(runtime: &Path, state_override: Option<&Path>) -> PathBuf {
    match state_override {
        None => runtime.join("dirigent.sock"),
        Some(state) => runtime.join(format!("dirigent.{:016x}.sock", fnv(state))),
    }
}

/// The socket of the app this environment starts (`DIRIGENT_STATE` included).
pub fn app_socket() -> PathBuf {
    socket_path(&runtime_parent(), std::env::var_os("DIRIGENT_STATE").map(PathBuf::from).as_deref())
}

/// FNV-1a: stable across Rust versions (an old running app and a new client agree).
pub fn fnv(p: &Path) -> u64 {
    p.as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// Windows has no unix sockets: the pipe stands for the socket path (per user, since the path is in your temp
/// dir, and per state file like the socket).
#[cfg(windows)]
pub fn pipe_name(sock: &Path) -> String {
    format!("dirigent-{:016x}", fnv(sock))
}

/// The attach endpoint of the app whose single-instance socket is `sock`.
pub fn endpoint(sock: &Path) -> PathBuf {
    let mut p = sock.as_os_str().to_owned();
    p.push(".attach");
    p.into()
}

#[cfg(unix)]
pub struct Listener(std::os::unix::net::UnixListener, PathBuf);

#[cfg(windows)]
pub struct Listener(crate::pipe::Server, String);

/// Binds the endpoint for the app holding the single-instance `sock` (a file left there is a crashed run's).
pub fn bind(sock: &Path) -> io::Result<Listener> {
    let p = endpoint(sock);
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(&p);
        Ok(Listener(std::os::unix::net::UnixListener::bind(&p)?, p))
    }
    #[cfg(windows)]
    {
        let name = pipe_name(&p);
        Ok(Listener(crate::pipe::Server::bind(&name, true)?, name))
    }
}

#[cfg(unix)]
impl Listener {
    /// The socket file (removed when the app quits).
    pub fn path(&self) -> Option<&Path> {
        Some(&self.1)
    }
}

#[cfg(windows)]
impl Listener {
    /// A pipe leaves no file behind.
    pub fn path(&self) -> Option<&Path> {
        None
    }
}

/// Accepts clients on a thread of its own; `client` runs on a thread per client with its two directions.
pub fn serve(l: Listener, client: impl Fn(Reader, Writer) + Send + Sync + 'static) -> io::Result<()> {
    let client = std::sync::Arc::new(client);
    #[cfg(unix)]
    let run = move || {
        for conn in l.0.incoming() {
            let Ok(conn) = conn else { continue };
            let Ok(w) = conn.try_clone() else { continue };
            let client = client.clone();
            let _ =
                std::thread::Builder::new().name("attach".into()).spawn(move || (*client)(Box::new(conn), Box::new(w)));
        }
    };
    #[cfg(windows)]
    let run = move || {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        type Half = Option<crate::pipe::Owned>;
        type Waiting = Mutex<HashMap<[u8; 16], (Half, Half)>>;
        // ponytail: a client that dies between its two connections leaves one half here until the app quits.
        let waiting: Arc<Waiting> = Arc::default();
        let Listener(mut server, name) = l;
        loop {
            let Ok(conn) = server.accept_owned() else { return };
            match crate::pipe::Server::bind(&name, false) {
                Ok(next) => server = next,
                Err(e) => return eprintln!("dirigent: attach endpoint: {e}"),
            }
            let (client, waiting) = (client.clone(), waiting.clone());
            let _ = std::thread::Builder::new().name("attach".into()).spawn(move || {
                let mut head = [0u8; 17];
                if conn.file().read_exact(&mut head).is_err() {
                    return;
                }
                let id: [u8; 16] = head[1..].try_into().unwrap();
                let mut map = waiting.lock().unwrap();
                let slot = map.entry(id).or_default();
                match head[0] {
                    b'u' => slot.0 = Some(conn),
                    b'd' => slot.1 = Some(conn),
                    _ => return,
                }
                if let (Some(_), Some(_)) = slot {
                    let (Some(up), Some(down)) = map.remove(&id).unwrap() else { unreachable!() };
                    drop(map);
                    (*client)(Box::new(up), Box::new(down));
                }
            });
        }
    };
    std::thread::Builder::new().name("attach-listener".into()).spawn(run).map(drop)
}

/// Connects to the endpoint of the app whose single-instance socket is `sock`: (what it sends, what we send).
pub fn connect(sock: &Path) -> io::Result<(Reader, Writer)> {
    let p = endpoint(sock);
    #[cfg(unix)]
    {
        let s = std::os::unix::net::UnixStream::connect(&p)?;
        Ok((Box::new(s.try_clone()?), Box::new(s)))
    }
    #[cfg(windows)]
    {
        use std::hash::BuildHasher;
        let name = pipe_name(&p);
        let mut id = [0u8; 16];
        let r = std::hash::RandomState::new();
        id[..8].copy_from_slice(&r.hash_one(std::process::id()).to_le_bytes());
        id[8..].copy_from_slice(&r.hash_one(std::time::SystemTime::now()).to_le_bytes());
        let half = |role: u8| -> io::Result<std::fs::File> {
            let mut f = crate::pipe::connect(&name, std::time::Duration::from_secs(5))?;
            f.write_all(&[&[role][..], &id].concat())?;
            Ok(f)
        };
        let up = half(b'u')?;
        Ok((Box::new(half(b'd')?), Box::new(up)))
    }
}

/// `dirigent-hook attach`: joins stdin and stdout to the running app's endpoint until either side ends. Exits the
/// process when the app's side does.
pub fn bridge() -> Result<(), String> {
    let (mut from_app, mut to_app) = connect(&app_socket()).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => "no Dirigent is running on this machine".into(),
        _ => format!("can't reach the running Dirigent: {e}"),
    })?;
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let _ = io::copy(&mut stdin, &mut to_app);
        // The client went away (SSH closed): the app sees the end of our input.
        drop(to_app);
        std::process::exit(0);
    });
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = io::stdout().lock();
    loop {
        match from_app.read(&mut buf) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|_| out.flush()).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_talks_to_the_app_both_ways_at_once() {
        let dir = std::env::temp_dir().join(format!("dirigent-attach-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("dirigent.sock");
        // The app's side: echoes upper-cased, while the client keeps reading (both directions busy).
        serve(bind(&sock).unwrap(), |mut r, mut w| {
            let mut buf = [0u8; 64];
            while let Ok(n @ 1..) = r.read(&mut buf) {
                w.write_all(&buf[..n].to_ascii_uppercase()).unwrap();
                w.flush().unwrap();
            }
        })
        .unwrap();
        for _ in 0..2 {
            let (mut r, mut w) = connect(&sock).unwrap();
            let reader = std::thread::spawn(move || {
                let mut got = vec![0u8; 6];
                r.read_exact(&mut got).unwrap();
                got
            });
            std::thread::sleep(std::time::Duration::from_millis(50)); // the reader blocks first
            w.write_all(b"hello!").unwrap();
            w.flush().unwrap();
            assert_eq!(reader.join().unwrap(), b"HELLO!");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_runs_get_their_own_socket() {
        let rt = Path::new("/run/user/1000");
        assert_eq!(socket_path(rt, None), rt.join("dirigent.sock"));
        let a = socket_path(rt, Some(Path::new("/tmp/a/state.json")));
        assert_ne!(a, socket_path(rt, None));
        assert_ne!(a, socket_path(rt, Some(Path::new("/tmp/b/state.json"))));
        assert_eq!(a, socket_path(rt, Some(Path::new("/tmp/a/state.json"))), "stable");
        assert_eq!(endpoint(&rt.join("dirigent.sock")), rt.join("dirigent.sock.attach"));
    }
}
