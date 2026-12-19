//! Whether the compositor will blur behind a transparent window. gpui requests blur through
//! `ext_background_effect_manager_v1` or `org_kde_kwin_blur_manager` and silently does nothing without them (and
//! X11 has no blur at all), so we check the Wayland globals ourselves. Without blur the sidebar stays opaque:
//! plain transparency hurts readability.

const BLUR_GLOBALS: [&str; 2] = ["ext_background_effect_manager_v1", "org_kde_kwin_blur_manager"];

/// `DIRIGENT_BLUR=force|off` overrides; otherwise blur iff one of the protocols is advertised.
pub fn decide(env: Option<&str>, globals: impl FnOnce() -> Vec<String>) -> bool {
    match env {
        Some("force") => true,
        Some("off") => false,
        _ => globals().iter().any(|g| BLUR_GLOBALS.contains(&g.as_str())),
    }
}

/// The window background `b` asks for; `auto_blur`: what `decide` said (Automatic follows it).
pub fn appearance(b: crate::settings::Backdrop, auto_blur: bool) -> gpui::WindowBackgroundAppearance {
    use crate::settings::Backdrop;
    use gpui::WindowBackgroundAppearance as A;
    match b {
        Backdrop::Auto if auto_blur => A::Blurred,
        Backdrop::Auto | Backdrop::Opaque => A::Opaque,
        Backdrop::Blur => A::Blurred,
        Backdrop::Mica if cfg!(windows) => A::MicaBackdrop,
        Backdrop::Mica => A::Blurred,
    }
}

/// Switches a live window to `a`. On Windows gpui leaves the previous effect on (blur under Mica, Mica under
/// everything else): Opaque clears the blur, and Mica is turned off with DWM itself first.
pub fn apply(window: &gpui::Window, a: gpui::WindowBackgroundAppearance) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Graphics::Dwm::{DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DwmSetWindowAttribute};
        if let Ok(h) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(w) = h.as_raw()
        {
            let none = DWMSBT_NONE;
            // SAFETY: our own live window's handle and a u32 the size says; older Windows just returns an error.
            unsafe {
                DwmSetWindowAttribute(
                    w.hwnd.get() as _,
                    DWMWA_SYSTEMBACKDROP_TYPE as _,
                    std::ptr::from_ref(&none).cast(),
                    size_of_val(&none) as u32,
                )
            };
        }
        window.set_background_appearance(gpui::WindowBackgroundAppearance::Opaque);
    }
    window.set_background_appearance(a);
}

/// No Wayland: opaque unless `DIRIGENT_BLUR=force`.
#[cfg(not(target_os = "linux"))]
pub fn wayland_globals() -> Vec<String> {
    Vec::new()
}

/// Interfaces the Wayland compositor advertises (empty on X11 or on error). One registry round trip (~1 ms).
#[cfg(target_os = "linux")]
pub fn wayland_globals() -> Vec<String> {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct Probe;
    impl Dispatch<WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    // gpui picks Wayland exactly when WAYLAND_DISPLAY is set and non-empty.
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|d| d.is_empty()) {
        return Vec::new();
    }
    let Ok(conn) = Connection::connect_to_env() else { return Vec::new() };
    let Ok((globals, _queue)) = registry_queue_init::<Probe>(&conn) else { return Vec::new() };
    globals.contents().clone_list().into_iter().map(|g| g.interface).collect()
}

#[cfg(test)]
mod tests {
    use super::decide;

    #[test]
    fn blur_decision() {
        let gnome = || vec!["wl_compositor".to_string(), "xdg_wm_base".into(), "zwp_linux_dmabuf_v1".into()];
        let kde = || vec!["wl_compositor".to_string(), "org_kde_kwin_blur_manager".into()];
        let newer = || vec!["ext_background_effect_manager_v1".to_string()];
        assert!(!decide(None, gnome));
        assert!(decide(None, kde));
        assert!(decide(None, newer));
        assert!(decide(Some("force"), gnome));
        assert!(!decide(Some("off"), kde));
    }
}
