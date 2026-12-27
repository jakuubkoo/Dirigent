//! A database in a Docker container whose port isn't published: a Compose service name (`db` in the project's `.env`)
//! or a container's name is found with `docker ps`, and each connection goes through a `docker exec` in it. Works the
//! same with Docker Desktop, whose containers have no address reachable from outside.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Copies stdin and stdout to port `$1` of the container itself, until either side closes. `dd`, not `cat`: Alpine's cat
/// (sendfile) waits for a full buffer from a pipe, and PostgreSQL's client is the one that speaks first. `wait -n` needs bash 4.3,
/// `mysql:5.7` has 4.2. The last `wait`: the database is process 1 in there and never collects what others leave behind.
const PIPE: &str = r#"exec 3<>"/dev/tcp/127.0.0.1/$1" 4<&0 || exit 1
exec 2>/dev/null
dd bs=64k <&3 & a=$!
dd bs=64k <&4 >&3 & b=$!
if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403)); then wait -n
else while kill -0 $a && kill -0 $b; do sleep .5; done 2>/dev/null; fi
kill $a $b 2>/dev/null
wait"#;

/// `PIPE` with bash (the official database images have it), else `nc` (Alpine).
const ENTRY: &str = r#"command -v bash >/dev/null && exec bash -c "$0" bash "$1"; exec nc 127.0.0.1 "$1""#;

const PS: &str =
    r#"{{.Names}}	{{.Label "com.docker.compose.service"}}	{{.Label "com.docker.compose.project.working_dir"}}"#;

/// `docker`, inside the distro of a WSL project.
fn docker(dir: Option<&Path>) -> Command {
    dir.and_then(|d| git::wsl::command(d, "docker")).unwrap_or_else(|| git::cmd("docker"))
}

/// Can `host` be a container's or a service's name? Not an address, nor a name with a domain.
pub fn is_name(host: &str) -> bool {
    !crate::db::is_local(host) && !host.contains(['.', ':'])
}

/// The running container `host` names. The error says why there's none (empty: no `docker` command here).
pub fn find(host: &str, dir: Option<&Path>) -> Result<String, String> {
    let mut child = docker(dir)
        .args(["ps", "--format", PS])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| String::new())?;
    let (tx, rx) = std::sync::mpsc::channel();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    std::thread::spawn(move || {
        let (mut out, mut err) = (String::new(), String::new());
        // One after the other: an error is far smaller than the pipe.
        let _ = stdout.map(|mut r| r.read_to_string(&mut out));
        let _ = stderr.map(|mut r| r.read_to_string(&mut err));
        let _ = tx.send((out, err));
    });
    // A starting Docker Desktop doesn't answer for minutes.
    let said = rx.recv_timeout(Duration::from_secs(10));
    if said.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    match said {
        Err(_) => Err("Docker doesn't answer.".into()),
        // A distro without docker: `wsl.exe` did start.
        Ok((_, err)) if err.contains("execvpe") => Err(String::new()),
        Ok((_, err)) if !ok => Err(format!("Docker: {}", err.trim().lines().next().unwrap_or("docker ps failed"))),
        Ok((out, _)) => pick(&out, host, dir),
    }
}

/// From `docker ps` lines (`PS`): the container running the service `host` of the Compose project in `dir` (or the
/// nearest one around it, or the only one below it), else the container named `host`, unless it's only another
/// unrelated project's service `host`: that would be the wrong database.
fn pick(ps: &str, host: &str, dir: Option<&Path>) -> Result<String, String> {
    let distro = dir.and_then(git::wsl::of).map(|(d, _)| d);
    let real = |p: &Path| p.canonicalize().map_or_else(|_| p.to_path_buf(), git::plain_path);
    let dir = dir.map(real);
    // Name, service, and how far from `dir` its Compose project is: 0 in it, 1.. above, `BELOW`.
    const BELOW: usize = usize::MAX;
    let far = |wd: &str| {
        let wd = match &distro {
            Some(d) => real(&git::wsl::to_windows(d, wd)),
            None => real(wd.as_ref()),
        };
        let dir = dir.as_deref()?;
        match (git::path_under(dir, &wd), git::path_under(&wd, dir)) {
            (true, _) => Some(dir.components().count() - wd.components().count()),
            (_, true) => Some(BELOW),
            _ => None,
        }
    };
    let rows: Vec<(&str, &str, bool, Option<usize>)> = ps
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (name, service, wd) = (f.next()?, f.next().unwrap_or(""), f.next().unwrap_or(""));
            Some((name, service, !wd.is_empty(), Some(wd).filter(|wd| !wd.is_empty()).and_then(far)))
        })
        .collect();
    let list = |names: Vec<&str>| names.join(", ");
    let own = || rows.iter().filter(|r| r.1 == host && r.3.is_some());
    if let Some(nearest) = own().filter_map(|r| r.3).min() {
        let names: Vec<&str> = own().filter(|r| r.3 == Some(nearest)).map(|r| r.0).collect();
        return match names[..] {
            [name] => Ok(name.to_string()),
            _ => Err(format!("Several containers run {host} here: {}. Put one's name in Host.", list(names))),
        };
    }
    if let Some(&(_, service, compose, near)) = rows.iter().find(|r| r.0 == host)
        && (near.is_some() || !compose || service != host)
    {
        return Ok(host.to_string());
    }
    let mut e = format!("No running Docker container is this project's {host}.");
    let others: Vec<&str> = rows.iter().filter(|r| r.1 == host && r.0 != host).map(|r| r.0).collect();
    if rows.iter().any(|r| r.0 == host) {
        e.push_str(" The one named so is another Compose project's: publish its port and use 127.0.0.1.");
    }
    if !others.is_empty() {
        e.push_str(&format!(" Other projects run {}: to use one, put its name in Host.", list(others)));
    }
    Err(e)
}

/// A local port whose connections end at a port inside a container. Closes when dropped.
pub struct Relay {
    addr: SocketAddr,
    closed: Arc<AtomicBool>,
    /// What the last failed `docker exec` said.
    error: Arc<Mutex<String>>,
}

impl Relay {
    pub fn open(container: &str, port: u16, dir: Option<&Path>) -> Result<Self, String> {
        let args = ["exec", "-i", container, "sh", "-c", ENTRY, PIPE].map(String::from);
        let dir = dir.map(Path::to_path_buf);
        Self::start(move || {
            let mut c = docker(dir.as_deref());
            c.args(&args).arg(port.to_string());
            c
        })
        .map_err(|e| format!("Docker: no free local port ({e})"))
    }

    fn start(command: impl Fn() -> Command + Send + 'static) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let relay = Self { addr: listener.local_addr()?, closed: Default::default(), error: Default::default() };
        let (closed, error) = (relay.closed.clone(), relay.error.clone());
        std::thread::spawn(move || {
            for s in listener.incoming().map_while(Result::ok) {
                if closed.load(Ordering::Relaxed) {
                    return;
                }
                let (cmd, error) = (command(), error.clone());
                std::thread::spawn(move || {
                    let e = serve(&s, cmd).unwrap_or_else(|e| e.to_string());
                    if let Ok(mut last) = error.lock() {
                        *last = e;
                    }
                    // Only now does the client see the end: it finds the error.
                    let _ = s.shutdown(Shutdown::Both);
                });
            }
        });
        Ok(relay)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn error(&self) -> String {
        self.error.lock().map(|e| e.trim().to_string()).unwrap_or_default()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)); // wakes `incoming`
    }
}

/// Copies `s` to and from `cmd` until either ends; what it wrote to stderr. Closing its stdin ends it inside the
/// container too, also when Dirigent dies.
fn serve(s: &TcpStream, mut cmd: Command) -> std::io::Result<String> {
    s.set_nodelay(true)?;
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(Some(child)));
    let end = |child: &Mutex<Option<Child>>| {
        if let Some(mut c) = child.lock().ok().and_then(|mut c| c.take()) {
            let _ = c.kill();
            let _ = c.wait();
        }
    };
    let mut from = s.try_clone()?;
    let theirs = child.clone();
    std::thread::spawn(move || {
        let _ = stdin.map(|mut i| copy(&mut from, &mut i));
        // stdin is closed now, which ends it. Not when the container is paused or Docker hangs.
        for _ in 0..20 {
            if theirs.lock().is_ok_and(|c| c.is_none()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        end(&theirs);
    });
    let mut to = s;
    let _ = stdout.map(|mut o| copy(&mut o, &mut to));
    let mut e = Vec::new();
    let _ = stderr.map(|r| r.take(2000).read_to_end(&mut e));
    end(&child);
    Ok(String::from_utf8_lossy(&e).into_owned())
}

/// Not `std::io::copy`: on Linux it splices, and a splice waiting for the socket holds the pipe's lock, so the child
/// can't even read what's already there.
fn copy(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let mut buf = [0; 16 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buf[..n])?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_names_are_looked_up() {
        assert!(is_name("db") && is_name("shop-db-1"));
        for h in ["", "localhost", "127.0.0.1", "10.0.0.5", "db.example.com", "::1", "fe80::1"] {
            assert!(!is_name(h), "{h}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_service_is_this_projects_own() {
        let ps = "shop-db-1\tdb\t/code/shop\nblog-db-1\tdb\t/code/blog/docker\nold\t\t\n";
        let at = |host: &str, dir: &str| pick(ps, host, Some(Path::new(dir)));
        assert_eq!(at("db", "/code/shop").unwrap(), "shop-db-1");
        assert_eq!(at("db", "/code/shop/api").unwrap(), "shop-db-1", "compose file above the project");
        assert_eq!(at("db", "/code/blog").unwrap(), "blog-db-1", "and below it");
        assert_eq!(at("old", "/code/shop").unwrap(), "old", "a container's name, wherever it's from");
        assert_eq!(at("blog-db-1", "/code/shop").unwrap(), "blog-db-1");
        let e = at("db", "/code/shop2").unwrap_err();
        assert!(e.contains("shop-db-1, blog-db-1"), "{e}");
        assert!(pick(ps, "db", None).is_err());
        assert!(!at("mysql", "/code/shop").unwrap_err().contains("Other"));
    }

    #[cfg(unix)]
    #[test]
    fn a_wrong_database_is_never_picked() {
        let at = |ps: &str, dir: &str| pick(ps, "db", Some(Path::new(dir)));
        // Another project's container that is itself called `db`.
        let (blog, shop) = ("db\tdb\t/code/blog\n", "shop-db-1\tdb\t/code/shop\n");
        assert_eq!(at(&format!("{blog}{shop}"), "/code/shop").unwrap(), "shop-db-1");
        let e = at(blog, "/code/shop").unwrap_err();
        assert!(e.contains("127.0.0.1") && !e.contains("in Host"), "also while shop's own is down: {e}");
        let named = "db\tmysql\t/code/blog\n";
        assert_eq!(at(named, "/code/shop").unwrap(), "db", "an own container_name: meant to be used by name");
        assert_eq!(at("db\t\t\n", "/code/shop").unwrap(), "db", "docker run --name db");
        // Several of this project: the nearest one, else none.
        let e2e = "e2e-db-1\tdb\t/code/shop/e2e\n";
        assert_eq!(at(&format!("{e2e}{shop}"), "/code/shop").unwrap(), "shop-db-1");
        assert_eq!(at(&format!("{shop}{e2e}"), "/code/shop/e2e/x").unwrap(), "e2e-db-1");
        assert_eq!(at(&format!("home-db-1\tdb\t/code\n{shop}"), "/code/shop").unwrap(), "shop-db-1");
        assert!(at(&format!("{blog}{shop}"), "/code").unwrap_err().contains("db, shop-db-1"));
        assert!(at(&format!("{shop}b-db-1\tdb\t/code/shop\n"), "/code/shop").is_err());
    }

    /// The real script, against a port of this machine.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_script_ends_when_either_side_closes() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port().to_string();
        let relay = Relay::start(move || {
            let mut c = git::cmd("bash");
            c.args(["-c", PIPE, "bash", &port]);
            c
        })
        .unwrap();
        for server_first in [true, false] {
            let mut client = TcpStream::connect(relay.addr).unwrap();
            let (mut s, _) = server.accept().unwrap();
            s.write_all(b"hello").unwrap();
            let mut buf = [0; 5];
            client.read_exact(&mut buf).unwrap();
            client.write_all(b"query").unwrap();
            s.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"query");
            let (closing, mut left) = if server_first { (s, client) } else { (client, s) };
            drop(closing);
            left.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(left.read(&mut buf).unwrap(), 0, "server first: {server_first}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_ignores_the_end_is_killed() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (s, _) = server.accept().unwrap();
        drop(client);
        let mut cmd = git::cmd("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        serve(&s, cmd).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn the_relay_copies_both_ways_and_reports_errors() {
        let relay = Relay::start(|| {
            let mut c = git::cmd("sh");
            c.args(["-c", "read x; echo \"got $x\"; echo oops >&2"]);
            c
        })
        .unwrap();
        let mut s = TcpStream::connect(relay.addr).unwrap();
        s.write_all(b"hi\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert_eq!((out.as_str(), relay.error().as_str()), ("got hi\n", "oops"));
        let addr = relay.addr;
        drop(relay);
        let gone = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            TcpStream::connect(addr).is_err()
        });
        assert!(gone, "the port closes");
    }
}
