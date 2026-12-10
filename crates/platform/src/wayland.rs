//! Hyprland session state shared by the native Wayland adapters.
//!
//! Lock state comes from the compositor, not an environment-variable guess.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::hyprland_lock_notify::{hyprland_lock_notification_v1, hyprland_lock_notifier_v1};
use unikvm_core::geometry::{DisplayRect, Point};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
static CONNECTED: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(true);
static STALE_GEOMETRY: AtomicBool = AtomicBool::new(false);
static OUTPUTS: Mutex<Vec<DisplayRect>> = Mutex::new(Vec::new());
static KEYMAP: Mutex<Option<String>> = Mutex::new(None);
static RECEIVERS: AtomicU32 = AtomicU32::new(0);
static LAST_INJECTION: Mutex<Option<Instant>> = Mutex::new(None);
static POINTER: Mutex<Option<Point>> = Mutex::new(None);

pub(crate) fn ensure_session() -> io::Result<()> {
    let result = STARTED.get_or_init(|| {
        let (ready, result) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("unikvm Wayland session".into())
            .spawn(move || {
                let result = monitor(&ready);
                CONNECTED.store(false, Ordering::Release);
                if let Err(error) = result {
                    let _ = ready.try_send(Err(error.to_string()));
                }
            })
            .map_err(|error| error.to_string())?;
        result
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Wayland compositor did not initialize within five seconds".to_owned())?
    });
    result
        .as_ref()
        .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error.clone()))?;
    if !session_available() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Hyprland session is locked, disconnected, or its output layout changed; unlock or restart the agent",
        ));
    }
    Ok(())
}

pub(crate) fn session_available() -> bool {
    CONNECTED.load(Ordering::Acquire)
        && !LOCKED.load(Ordering::Acquire)
        && !STALE_GEOMETRY.load(Ordering::Acquire)
}

pub(crate) fn outputs() -> io::Result<Vec<DisplayRect>> {
    ensure_session()?;
    let outputs = OUTPUTS
        .lock()
        .map_err(|_| io::Error::other("Wayland output state poisoned"))?
        .clone();
    if outputs.is_empty() {
        return Err(io::Error::other("no Wayland logical output available"));
    }
    Ok(outputs)
}

pub(crate) fn keymap() -> Option<String> {
    KEYMAP.lock().ok()?.clone()
}

fn read_keymap(mut file: std::fs::File, size: u32) -> io::Result<String> {
    // Descriptors can share their producer's offset. Keymaps start at byte zero.
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}
pub(crate) fn pointer() -> Option<Point> {
    POINTER.lock().ok()?.as_ref().copied()
}
pub(crate) fn record_pointer(point: Point) {
    if let Ok(mut saved) = POINTER.lock() {
        *saved = Some(point);
    }
}
pub(crate) fn injected() {
    if let Ok(mut saved) = LAST_INJECTION.lock() {
        *saved = Some(Instant::now());
    }
}
pub(crate) fn receiving_input() -> bool {
    RECEIVERS.load(Ordering::Acquire) != 0
        || LAST_INJECTION
            .lock()
            .ok()
            .and_then(|time| *time)
            .is_some_and(|time| time.elapsed() < Duration::from_millis(250))
}

pub(crate) struct Receiving;
impl Receiving {
    pub(crate) fn new() -> Self {
        RECEIVERS.fetch_add(1, Ordering::AcqRel);
        injected();
        Self
    }
}
impl Drop for Receiving {
    fn drop(&mut self) {
        injected();
        RECEIVERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct Output {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
#[derive(Default)]
struct State {
    outputs: BTreeMap<u32, Output>,
    initializing: bool,
    keyboard: Option<wl_keyboard::WlKeyboard>,
}
impl State {
    fn publish(&self) {
        let outputs = self
            .outputs
            .values()
            .filter_map(|output| {
                DisplayRect::new(
                    Point {
                        x: output.x,
                        y: output.y,
                    },
                    u32::try_from(output.width).ok()?.try_into().ok()?,
                    u32::try_from(output.height).ok()?.try_into().ok()?,
                )
            })
            .collect::<Vec<_>>();
        if !self.initializing
            && let Ok(mut current) = OUTPUTS.lock()
        {
            if current.is_empty() {
                *current = outputs;
            } else if *current != outputs {
                STALE_GEOMETRY.store(true, Ordering::Release);
            }
        }
    }
}

fn monitor(ready: &std::sync::mpsc::SyncSender<Result<(), String>>) -> io::Result<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Linux input requires a native Hyprland Wayland session (WAYLAND_DISPLAY is missing)",
        ));
    }
    let conn = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut state = State {
        initializing: true,
        ..State::default()
    };
    let notifier: hyprland_lock_notifier_v1::HyprlandLockNotifierV1 = globals.bind(&qh, 1..=1, ())
        .map_err(|_| io::Error::new(io::ErrorKind::Unsupported, "Hyprland lock-notify protocol is required; this compositor/version is not supported"))?;
    let _notification = notifier.get_lock_notification(&qh, ());
    let manager: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
        globals.bind(&qh, 1..=3, ()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "xdg-output logical geometry protocol is required",
            )
        })?;
    let mut output_objects = Vec::new();
    for global in globals
        .contents()
        .clone_list()
        .into_iter()
        .filter(|global| global.interface == "wl_output")
    {
        let output: wl_output::WlOutput =
            globals
                .registry()
                .bind(global.name, global.version.min(4), &qh, global.name);
        state.outputs.insert(global.name, Output::default());
        let logical = manager.get_xdg_output(&output, &qh, global.name);
        output_objects.push((output, logical));
    }
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).map_err(io::Error::other)?;
    // A round trip after registration orders an immediate Locked event before
    // permission is published. No initial event means the compositor is unlocked.
    LOCKED.store(false, Ordering::Release);
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    state.initializing = false;
    state.publish();
    if OUTPUTS
        .lock()
        .map_err(|_| io::Error::other("Wayland output state poisoned"))?
        .is_empty()
    {
        return Err(io::Error::other(
            "Hyprland supplied no valid logical output",
        ));
    }
    CONNECTED.store(true, Ordering::Release);
    let _ = ready.send(Ok(()));
    loop {
        queue
            .blocking_dispatch(&mut state)
            .map_err(io::Error::other)?;
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::GlobalRemove { name }
                if state.outputs.remove(&name).is_some() && !state.initializing =>
            {
                STALE_GEOMETRY.store(true, Ordering::Release);
            }
            wl_registry::Event::Global { interface, .. }
                if interface == "wl_output" && !state.initializing =>
            {
                // A new output changes edge adjacency even though the original
                // output still exists. Do not retain an incomplete layout.
                STALE_GEOMETRY.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}
impl Dispatch<hyprland_lock_notification_v1::HyprlandLockNotificationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &hyprland_lock_notification_v1::HyprlandLockNotificationV1,
        event: hyprland_lock_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            hyprland_lock_notification_v1::Event::Locked => LOCKED.store(true, Ordering::Release),
            hyprland_lock_notification_v1::Event::Unlocked => {
                LOCKED.store(false, Ordering::Release)
            }
        }
    }
}
impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.x = x;
                output.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.width = width;
                output.height = height;
            }
            zxdg_output_v1::Event::Done => state.publish(),
            _ => {}
        }
    }
}
impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Since xdg-output v3, wl_output.done completes the logical update.
        if let wl_output::Event::Done = event {
            state.publish();
        }
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            if format != wayland_client::WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)
                || size > 1_048_576
            {
                return;
            }
            if let Ok(text) = read_keymap(std::fs::File::from(fd), size)
                && let Ok(mut keymap) = KEYMAP.lock()
            {
                *keymap = Some(text);
            }
        }
    }
}
delegate_noop!(State: ignore hyprland_lock_notifier_v1::HyprlandLockNotifierV1);
delegate_noop!(State: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let keyboard = matches!(capabilities, wayland_client::WEnum::Value(value) if value.contains(wl_seat::Capability::Keyboard));
            if keyboard && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !keyboard {
                if let Some(keyboard) = state.keyboard.take() {
                    keyboard.release();
                }
                if let Ok(mut keymap) = KEYMAP.lock() {
                    *keymap = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn keymap_descriptor_is_read_from_start_despite_shared_offset() {
        let text = "xkb_keymap { test };";
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.write_all(&[0]).unwrap();
        // Cloned descriptors share the writer's offset, currently at EOF.
        let read = read_keymap(file.try_clone().unwrap(), (text.len() + 1) as u32).unwrap();
        assert_eq!(read, text);
    }
}
