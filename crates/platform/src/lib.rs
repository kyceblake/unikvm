//! Operating system integration for unikvm.

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod clipboard;

#[cfg(all(
    feature = "file-drag-probe",
    any(target_os = "macos", target_os = "windows")
))]
pub mod drag_probe;

#[cfg(any(
    all(target_os = "macos", feature = "macos-file-drop"),
    all(target_os = "windows", feature = "windows-file-drop")
))]
pub mod file_drop;

#[cfg(all(target_os = "macos", feature = "macos-file-drag"))]
mod file_drag_edge;

#[cfg(all(target_os = "macos", feature = "macos-file-drag"))]
pub mod file_drag_source;

#[cfg(all(
    feature = "clipboard-monitor",
    any(target_os = "macos", target_os = "windows")
))]
pub mod clipboard_monitor;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub mod local;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub mod credential;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod input;

#[cfg(target_os = "linux")]
pub(crate) mod wayland;

// The protocol XML retains the upstream BSD-3-Clause notice. Generated unsafe
// marshalling stays within the native platform boundary.
#[cfg(target_os = "linux")]
#[allow(unsafe_code, unused_imports, dead_code, non_camel_case_types)]
pub(crate) mod hyprland_lock_notify {
    #[allow(clippy::single_component_path_imports)]
    use wayland_client;
    use wayland_client::backend as wayland_backend;
    use wayland_client::protocol::*;
    mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/hyprland-lock-notify-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/hyprland-lock-notify-v1.xml");
}
