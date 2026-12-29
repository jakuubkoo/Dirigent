// Windows: a GUI app (no console window); `win::attach_console` lends it the caller's console for CLI messages.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod agent;
mod assets;
mod blur;
mod browser;
mod browser_own;
mod changes;
mod chrome;
mod cli;
mod commit_box;
mod complete;
mod db;
mod db_docker;
mod db_panel;
mod db_pg;
mod db_remote;
mod db_sqlite;
mod diff_syntax;
mod editor;
mod file_tree;
mod files_panel;
mod git_ops;
mod git_panel;
mod history;
mod keyring;
mod keys;
mod layout;
mod line_edit;
mod lsp;
mod markdown;
mod notify;
mod pair;
mod perf;
mod persist;
mod plugins;
mod pr;
mod projects;
mod quick_open;
mod remote;
mod review;
mod scrollbar;
mod search_panel;
mod settings;
mod settings_view;
#[cfg(windows)]
mod shell;
mod table;
mod terminal_element;
mod terminal_view;
mod text_area;
mod theme;
mod ui;
mod update;
mod window_chrome;
mod workspace;

use gpui::{App, Bounds, WindowBounds, WindowDecorations, WindowOptions, point, prelude::*, px, size};
use workspace::*;

use std::path::PathBuf;

fn main() {
    #[cfg(windows)]
    win::attach_console();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        // `DIRIGENT_BUILD` ("<hash> <date>") is set by scripts/install.sh.
        println!("Dirigent {} ({})", env!("CARGO_PKG_VERSION"), option_env!("DIRIGENT_BUILD").unwrap_or("dev build"));
        return;
    }
    // Run over SSH by another machine's Dirigent (remote mode): joins stdin/stdout to the app running here. Windows
    // uses the console helper, `dirigent-hook attach`.
    #[cfg(unix)]
    if args.first().map(String::as_str) == Some("attach") {
        if let Err(e) = hook::attach::bridge() {
            eprintln!("dirigent: {e}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if let (Some("--desktop-entry"), Some(exec)) = (args.first().map(String::as_str), args.get(1)) {
        // For packaging (scripts/build-deb.sh): the launcher entry for the app at `exec`.
        print!("{}", desktop_text(exec));
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(flag @ ("--install-desktop" | "--uninstall-desktop")) = args.first().map(String::as_str) {
        if let Err(e) = desktop_entry(flag == "--install-desktop") {
            eprintln!("dirigent: {e}");
            std::process::exit(1);
        }
        return;
    }
    let fail = |code, msg: String| -> ! {
        eprintln!("dirigent: {msg}");
        std::process::exit(code)
    };
    persist::migrate_old_state();
    let cmd = cli::parse(&args).unwrap_or_else(|e| fail(2, format!("{e}\n\n{}", cli::USAGE)));
    if cmd.help {
        print!("{}", cli::USAGE);
        return;
    }
    // The caller's activation token is for raising our window, once: our sessions must not inherit it.
    let token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|t| !t.is_empty()));
    // SAFETY: still single-threaded (nothing spawned yet).
    unsafe {
        std::env::remove_var("XDG_ACTIVATION_TOKEN");
        std::env::remove_var("DESKTOP_STARTUP_ID");
    }
    // Started from Finder or the Dock (Dirigent.app): launchd's bare PATH, no terminal for our output.
    #[cfg(target_os = "macos")]
    let from_finder = !std::io::IsTerminal::is_terminal(&std::io::stdin());
    #[cfg(target_os = "macos")]
    if from_finder {
        mac::adopt_login_path(); // still single-threaded
    }
    if cmd.headless && !cfg!(target_os = "linux") {
        fail(2, "--headless needs Linux (on Windows, run it inside WSL)".into());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|e| fail(1, format!("no current directory: {e}")));
    let req = cli::request(&cmd, &cwd, token).unwrap_or_else(|e| fail(1, e));
    let state_path = persist::path();
    let override_state = std::env::var_os("DIRIGENT_STATE").map(PathBuf::from);
    let sock = cli::socket_path(&agent::runtime_parent(), override_state.as_deref());
    // Already running: hand it the request and leave.
    let send = |req: &cli::Request| match cli::send(&sock, req) {
        Ok(cli::Sent::Done) => std::process::exit(0),
        Ok(cli::Sent::NotRunning) => {}
        Err(e) => fail(1, e),
    };
    let taken = || fail(1, "Dirigent runs already; quit it first to run it without a window".into());
    match cmd.headless {
        true => match cli::running(&sock) {
            Ok(true) => taken(),
            Ok(false) => {}
            Err(e) => fail(1, e),
        },
        false => send(&req),
    }
    // We are the app (not a request to a running one): two installs side by side get a hint, in the terminal and
    // the log.
    if let (Ok(exe), Some(home)) = (std::env::current_exe(), std::env::var_os("HOME").map(PathBuf::from)) {
        let exists = |p: &std::path::Path| p.exists();
        if let Some(hint) =
            cli::install_hint(&exe, &home, exists(&cli::local_exe(&home)), exists(cli::SYSTEM_EXE.as_ref()))
        {
            eprintln!("{hint}");
        }
    }
    // Without a window it stays in the foreground, as a server does: Ctrl+C is how to stop it.
    #[cfg(unix)]
    if !cmd.headless && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        // Started from a terminal: the app runs on its own (own process group, output to a log), the shell returns.
        detach(&state_path);
    }
    // A GUI app returns to the terminal at once anyway; its output (incl. DIRIGENT_PERF) goes to the log.
    #[cfg(windows)]
    win::log_to(&state_path);
    #[cfg(target_os = "macos")]
    if from_finder {
        mac::log_to(&state_path);
    }
    let listener = match cli::bind(&sock) {
        Ok(l) => Some(l),
        // Another instance started meanwhile.
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if cmd.headless {
                taken();
            }
            send(&req);
            None
        }
        // Nobody could reach it.
        Err(e) if cmd.headless => fail(1, format!("no single-instance socket ({}): {e}", sock.display())),
        Err(e) => {
            eprintln!("dirigent: no single-instance socket ({}): {e}", sock.display());
            None
        }
    };
    // Holding the single-instance socket: what's in this state file's scrollback folder is left over from a run that
    // ended without cleaning up. Without the socket another instance may be using those files.
    if listener.is_some() {
        persist::sweep_scrollback();
        std::thread::spawn(|| browser_own::tidy(&browser_own::base()));
    }
    let launch = cli::Launch { req, listener, sock, headless: cmd.headless };
    perf::process_started();
    // The only synchronous file IO: a small file, read before any window exists.
    let state_path = persist::path();
    let saved = persist::load(&state_path);
    // Before the state is saved again: a first start takes the preferences over from the old state file.
    let settings_path = settings::path();
    let mut loaded = settings::load(&settings_path, &state_path);
    // Dock widths moved from the state file into settings.json: taken over once.
    if settings::adopt_widths(
        &mut loaded.parsed.settings,
        loaded.text.as_deref(),
        saved.sidebar.width,
        saved.git_panel.width,
    ) {
        let text = loaded.parsed.settings.to_json();
        match settings::save(&settings_path, &text, false) {
            Ok(()) => loaded.text = Some(text),
            Err(e) => eprintln!("dirigent: couldn't write {}: {e}", settings_path.display()),
        }
    }
    plugins::set_icons(&loaded.plugins, &loaded.parsed.settings.plugins_disabled);
    let auto_blur = blur::decide(std::env::var("DIRIGENT_BLUR").ok().as_deref(), blur::wayland_globals);
    let backdrop = blur::appearance(loaded.parsed.settings.backdrop, auto_blur);
    let s = &loaded.parsed.settings;
    theme::set_modern(s.modern_look);
    theme::set_density(s.density);
    theme::set(theme::with_backdrop(
        theme::with_ansi(
            theme::with_accent(theme::resolve(theme::theme_id(&s.theme, s.modern_look), &loaded.themes).0, &s.accent),
            &s.ansi,
        ),
        backdrop != gpui::WindowBackgroundAppearance::Opaque,
    ));
    theme::set_fonts(&s.ui_font, &s.mono_font);
    loaded.parsed.notes.extend(theme::notes(&loaded.themes, &loaded.parsed.settings.theme));
    let app = if cmd.headless { gpui_platform::headless() } else { gpui_platform::application() };
    app.with_assets(assets::Assets).run(move |cx: &mut App| {
        #[cfg(target_os = "linux")]
        if cmd.headless {
            // No window to close: a service manager's stop (SIGTERM) or Ctrl+C quits as that does, the state saved.
            match stop_signals() {
                Ok(stop) => cx
                    .spawn(async move |cx| {
                        if stop.recv().await.is_ok() {
                            cx.update(|cx| cx.quit());
                        }
                    })
                    .detach(),
                Err(e) => eprintln!("dirigent: SIGTERM won't save the state: {e}"),
            }
            eprintln!("dirigent: running without a window");
        }
        // Toasts are shown under this AppUserModelID (gpui registers its display name under HKCU on the first one).
        #[cfg(windows)]
        cx.set_app_identity("dev.dirigent.Dirigent", "Dirigent");
        if let Err(e) = cx.text_system().add_fonts(assets::fonts()) {
            eprintln!("dirigent: bundled fonts failed to load: {e}");
        }
        keys::bind(cx);
        // macOS: the menu bar (its items show the shortcuts bound above) and Cmd+Q.
        #[cfg(target_os = "macos")]
        {
            cx.bind_keys([gpui::KeyBinding::new("cmd-q", QuitApp, Some("Workspace"))]);
            cx.set_menus(mac::menus());
        }
        // Wayland doesn't let clients place windows: only size + maximized/fullscreen take effect there.
        let window_bounds = match saved.window {
            // A size saved while minimized (older builds) opens at the default instead of the minimum.
            Some(w) if w.w >= persist::MIN_WINDOW.0 && w.h >= persist::MIN_WINDOW.1 => {
                let b = Bounds { origin: point(px(w.x), px(w.y)), size: size(px(w.w), px(w.h)) }; // unscaled: the compositor's window size
                match w.mode {
                    persist::WindowMode::Windowed => WindowBounds::Windowed(b),
                    persist::WindowMode::Maximized => WindowBounds::Maximized(b),
                    persist::WindowMode::Fullscreen => WindowBounds::Fullscreen(b),
                }
            }
            _ => WindowBounds::Windowed(Bounds::centered(None, size(px(1200.), px(750.)), cx)), // unscaled: window size
        };
        // Custom title bar: Windows hides its caption and lets the workspace's bar stand in (hit-tested by the OS,
        // so snapping and the window menu keep working); Linux asks for client-side decorations. Otherwise
        // server-side where the platform has them (X11, KDE); GNOME Wayland falls back to client-side anyway and
        // the workspace draws its own title bar (window_chrome.rs).
        let custom = loaded.parsed.settings.custom_title_bar;
        window_chrome::WINDOWS_CUSTOM.store(cfg!(windows) && custom, std::sync::atomic::Ordering::Relaxed);
        terminal_view::OPTION_AS_META
            .store(loaded.parsed.settings.option_as_meta, std::sync::atomic::Ordering::Relaxed);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(window_bounds),
                titlebar: Some(gpui::TitlebarOptions {
                    appears_transparent: cfg!(windows) && custom,
                    ..Default::default()
                }),
                window_decorations: Some(if custom && !cfg!(windows) {
                    WindowDecorations::Client
                } else {
                    WindowDecorations::Server
                }),
                window_background: backdrop,
                app_id: Some("dirigent".into()),
                // X11 only; on Wayland the dock takes the icon from dirigent.desktop (`--install-desktop`).
                icon: image::load_from_memory(assets::APP_ICON_PNG).ok().map(|i| std::sync::Arc::new(i.into_rgba8())),
                ..Default::default()
            },
            |window, cx| {
                #[cfg(windows)]
                ui_owner(window);
                cx.new(|cx| {
                    Workspace::new(
                        saved.clone(),
                        state_path.clone(),
                        (settings_path, loaded),
                        auto_blur,
                        launch,
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("open window");
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);
    });
}

/// The main window owns the Recycle Bin's questions; `git::write::trash` refuses this (the UI) thread.
#[cfg(windows)]
fn ui_owner(window: &gpui::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(h) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::Win32(w) = h.as_raw()
    {
        git::write::set_ui_owner(w.hwnd.get());
    }
}

/// Tells when SIGTERM, SIGINT or SIGHUP (its terminal closed) arrives. The handler only writes a byte to a socket a thread waits on; programs
/// started here get the default handling back (exec resets handlers, not a blocked mask).
#[cfg(target_os = "linux")]
fn stop_signals() -> std::io::Result<async_channel::Receiver<()>> {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};
    static WAKE: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn on_signal(_: libc::c_int) {
        // SAFETY: write(2) is async-signal-safe; the descriptor is never closed.
        unsafe { libc::write(WAKE.load(Ordering::Relaxed), [1u8].as_ptr().cast(), 1) };
    }
    let (mut woken, wake) = std::os::unix::net::UnixStream::pair()?;
    WAKE.store(wake.into_raw_fd(), Ordering::Relaxed);
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new().name("signals".into()).spawn(move || {
        if woken.read_exact(&mut [0]).is_ok() {
            let _ = tx.send_blocking(());
        }
    })?;
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a handler that does nothing but the write above.
        if unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) } == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(rx)
}

/// Re-runs this binary detached (own process group: Ctrl+C or closing the terminal don't reach it), stdout/stderr
/// appended to `dirigent.log` next to the state file (moved to `.log.old` past 1 MB), then exits.
#[cfg(unix)]
fn detach(state_path: &std::path::Path) -> ! {
    use std::os::unix::process::CommandExt;
    let started = open_log(state_path).and_then(|out| {
        std::process::Command::new(std::env::current_exe()?)
            .args(std::env::args_os().skip(1))
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .process_group(0)
            .spawn()
    });
    match started {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!("dirigent: couldn't start in the background: {e}");
            std::process::exit(1)
        }
    }
}

/// `dirigent.log` next to the state file, appended to (moved to `.log.old` past 1 MB).
fn open_log(state_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let dir = state_path.parent().unwrap_or(std::path::Path::new("."));
    let log = dir.join("dirigent.log");
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&log, dir.join("dirigent.log.old"));
    }
    std::fs::create_dir_all(dir)?;
    std::fs::OpenOptions::new().create(true).append(true).open(&log)
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    /// Started from a console (`dirigent <dir>` in a terminal): our messages (usage, errors) go there.
    pub fn attach_console() {
        // SAFETY: no arguments to get wrong; fails harmlessly when there is no parent console.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }

    /// We are the app: leave the caller's console (closing that terminal or Ctrl+C there would end us, like the
    /// process group Linux's `detach` leaves), and from now on stdout/stderr go to `dirigent.log` (std looks the
    /// handles up on every write).
    pub fn log_to(state_path: &std::path::Path) {
        // SAFETY: no arguments; a no-op without a console.
        unsafe { FreeConsole() };
        match super::open_log(state_path) {
            Ok(f) => {
                let h = f.into_raw_handle(); // kept open for the process's lifetime
                // SAFETY: a valid file handle we own and never close.
                unsafe {
                    SetStdHandle(STD_OUTPUT_HANDLE, h);
                    SetStdHandle(STD_ERROR_HANDLE, h);
                }
            }
            Err(e) => eprintln!("dirigent: no log file: {e}"),
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::os::fd::IntoRawFd;

    use gpui::{Menu, MenuItem, SystemMenuType};

    use crate::workspace::*;

    /// The menu bar: every item is a workspace action, so it runs like its shortcut.
    pub fn menus() -> Vec<Menu> {
        vec![
            Menu::new("Dirigent").items([
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit Dirigent", QuitApp),
            ]),
            Menu::new("Session").items([
                MenuItem::action("New Session…", NewSession),
                MenuItem::action("New Session in This Project", NewInProject),
                MenuItem::action("New Terminal", NewTerminal),
                MenuItem::separator(),
                MenuItem::action("Rename…", Rename),
                MenuItem::action("Resume All Claude Sessions", ResumeAll),
                MenuItem::action("Session History…", SessionHistory),
                MenuItem::separator(),
                MenuItem::action("Close Session", CloseSession),
            ]),
            Menu::new("Go").items([
                MenuItem::action("Go to File…", QuickOpen),
                MenuItem::action("Run a Command…", CommandPalette),
                MenuItem::action("Search in Files…", FindInFiles),
                MenuItem::separator(),
                MenuItem::action("Next Session", NextSession),
                MenuItem::action("Previous Session", PrevSession),
                MenuItem::action("Next Session That Needs You", NextNeedsYou),
            ]),
            Menu::new("View").items([
                MenuItem::action("Sessions", ToggleSidebar),
                MenuItem::action("Changes", ShowChanges),
                MenuItem::action("Files", ShowFiles),
                MenuItem::action("Unified / Split Diff", ToggleDiffMode),
                MenuItem::separator(),
                MenuItem::action("Zoom In", ZoomIn),
                MenuItem::action("Zoom Out", ZoomOut),
                MenuItem::action("Actual Size", ZoomReset),
            ]),
            Menu::new("Git").items([
                MenuItem::action("Sync", GitSync),
                MenuItem::action("Fetch", GitFetch),
                MenuItem::action("Pull", GitPull),
                MenuItem::action("Push", GitPush),
                MenuItem::separator(),
                MenuItem::action("Switch or Create a Branch…", SwitchBranch),
            ]),
        ]
    }

    /// The PATH your login shell sets up (Homebrew's `brew shellenv` in ~/.zprofile, /etc/paths): what `gh`, `glab`,
    /// language servers and the `claude` lookup need. launchd gives an app only /usr/bin:/bin:/usr/sbin:/sbin.
    /// Sessions don't depend on it (they run a login shell). Call while single-threaded.
    // ponytail: no timeout; a login profile that waits for input would hold the start (Zed has the same trade-off).
    pub fn adopt_login_path() {
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
        let out = std::process::Command::new(&shell)
            .args(["-l", "-c", "printf '%s' \"$PATH\""])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() && !o.stdout.is_empty() => {
                let path = String::from_utf8_lossy(&o.stdout).into_owned();
                // SAFETY: the caller is still single-threaded.
                unsafe { std::env::set_var("PATH", path) };
            }
            _ => eprintln!("dirigent: couldn't read PATH from `{shell} -l`; keeping launchd's"),
        }
    }

    /// stdout and stderr to `dirigent.log` (Finder gives them nowhere to go).
    pub fn log_to(state_path: &std::path::Path) {
        match super::open_log(state_path) {
            Ok(f) => {
                let fd = f.into_raw_fd(); // kept open for the process's lifetime
                // SAFETY: a valid descriptor we own and never close; dup2 onto the standard ones.
                unsafe {
                    libc::dup2(fd, libc::STDOUT_FILENO);
                    libc::dup2(fd, libc::STDERR_FILENO);
                }
            }
            Err(e) => eprintln!("dirigent: no log file: {e}"),
        }
    }
}

/// The launcher entry starting the app at `exec` (`--install-desktop`, and the .deb via `--desktop-entry`).
#[cfg(target_os = "linux")]
fn desktop_text(exec: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Dirigent\nComment=Many Claude Code sessions in one window\n\
         Exec=\"{exec}\"\nIcon=dirigent\nTerminal=false\nCategories=Development;\nStartupWMClass=dirigent\n"
    )
}

/// `--install-desktop`: `~/.local/share/applications/dirigent.desktop` (launching this binary) and the icon, so
/// GNOME names notifications and shows the dock icon; `--uninstall-desktop` removes both. Nothing else ever writes
/// to your home directory.
#[cfg(target_os = "linux")]
fn desktop_entry(install: bool) -> std::io::Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| std::io::Error::other("no HOME"))?;
    let entry = data.join("applications/dirigent.desktop");
    let icon = data.join("icons/hicolor/scalable/apps/dirigent.svg");
    if !install {
        for p in [&entry, &icon] {
            match std::fs::remove_file(p) {
                Ok(()) => println!("removed {}", p.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    }
    let body = desktop_text(&std::env::current_exe()?.display().to_string());
    for (path, bytes) in [(&entry, body.as_bytes()), (&icon, assets::APP_ICON_SVG)] {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, bytes)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
