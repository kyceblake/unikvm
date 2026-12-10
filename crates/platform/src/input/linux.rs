//! Hyprland virtual input. No X11 or privileged uinput device is used.

use std::collections::BTreeSet;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::time::Instant;

use unikvm_core::geometry::{DisplayRect, Point};
use unikvm_core::input::{ButtonState, InputEvent, KeyUsage, PointerButton};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use xkbcommon::xkb;

use super::linux_edge::{bounds, primary};
use super::linux_keys::to_evdev;
use super::{EdgeLayout, NativePostTiming};

#[derive(Default)]
struct State;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(State: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

struct Pointer {
    connection: Connection,
    queue: EventQueue<State>,
    object: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    display: DisplayRect,
    clock: Instant,
}
impl Pointer {
    fn connect() -> io::Result<(Self, GlobalList, wl_seat::WlSeat)> {
        crate::wayland::ensure_session()?;
        let connection = Connection::connect_to_env().map_err(io::Error::other)?;
        let (globals, queue) =
            registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).map_err(io::Error::other)?;
        let manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 =
            globals.bind(&qh, 2..=2, ()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Hyprland wlr-virtual-pointer version 2 is required",
                )
            })?;
        let output = globals
            .contents()
            .clone_list()
            .into_iter()
            .filter(|global| global.interface == "wl_output")
            .min_by_key(|global| global.name)
            .ok_or_else(|| io::Error::other("no Wayland output"))?;
        let output: wl_output::WlOutput =
            globals
                .registry()
                .bind(output.name, output.version.min(4), &qh, ());
        let object =
            manager.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ());
        let display = primary()?;
        Ok((
            Self {
                connection,
                queue,
                object,
                display,
                clock: Instant::now(),
            },
            globals,
            seat,
        ))
    }
    fn time(&self) -> u32 {
        self.clock.elapsed().as_millis() as u32
    }
    fn flush(&self) -> io::Result<()> {
        self.connection.flush().map_err(io::Error::other)
    }
    fn absolute(&self, point: Point) -> io::Result<()> {
        let (left, top, width, height) = bounds(self.display);
        let x = (i64::from(point.x) - i64::from(left)).clamp(0, i64::from(width) - 1) as u32;
        let y = (i64::from(point.y) - i64::from(top)).clamp(0, i64::from(height) - 1) as u32;
        crate::wayland::injected();
        self.object
            .motion_absolute(self.time(), x, y, width, height);
        self.object.frame();
        crate::wayland::record_pointer(Point {
            x: left + x as i32,
            y: top + y as i32,
        });
        self.flush()
    }
}
impl Drop for Pointer {
    fn drop(&mut self) {
        self.object.destroy();
        let _ = self.connection.flush();
    }
}

pub struct LinuxInputSink {
    pointer: Pointer,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    state: xkb::State,
    keys: BTreeSet<u32>,
    buttons: [bool; 5],
    position: Point,
    _receiving: crate::wayland::Receiving,
    profile: bool,
    timing: Option<NativePostTiming>,
}

impl LinuxInputSink {
    pub fn new() -> io::Result<Self> {
        Self::with_locked_receive(false)
    }
    pub fn with_locked_receive(allow_locked_receive: bool) -> io::Result<Self> {
        if allow_locked_receive {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "locked Linux input reception is unsupported",
            ));
        }
        let (mut pointer, globals, seat) = Pointer::connect()?;
        let qh = pointer.queue.handle();
        let manager: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 =
            globals.bind(&qh, 1..=1, ()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Hyprland virtual-keyboard protocol is required",
                )
            })?;
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = crate::wayland::keymap()
            .and_then(|text| {
                xkb::Keymap::new_from_string(
                    &context,
                    text,
                    xkb::KEYMAP_FORMAT_TEXT_V1,
                    xkb::COMPILE_NO_FLAGS,
                )
            })
            .or_else(|| {
                xkb::Keymap::new_from_names(&context, "", "", "us", "", None, xkb::COMPILE_NO_FLAGS)
            })
            .ok_or_else(|| io::Error::other("could not compile Wayland keyboard map"))?;
        let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let mut file = tempfile::tempfile()?;
        file.write_all(text.as_bytes())?;
        file.write_all(&[0])?;
        file.flush()?;
        file.seek(SeekFrom::Start(0))?;
        keyboard.keymap(
            1,
            file.as_fd(),
            u32::try_from(text.len() + 1).map_err(io::Error::other)?,
        );
        pointer
            .queue
            .roundtrip(&mut State)
            .map_err(io::Error::other)?;
        let (left, top, width, height) = bounds(pointer.display);
        let position = super::linux_edge::position()
            .ok()
            .filter(|point| pointer.display.contains(*point))
            .unwrap_or(Point {
                x: left + (width / 2) as i32,
                y: top + (height / 2) as i32,
            });
        Ok(Self {
            pointer,
            keyboard,
            state: xkb::State::new(&keymap),
            keys: BTreeSet::new(),
            buttons: [false; 5],
            position,
            _receiving: crate::wayland::Receiving::new(),
            profile: false,
            timing: None,
        })
    }
    pub fn has_permission() -> bool {
        crate::wayland::ensure_session().is_ok()
    }
    pub fn request_permission() -> bool {
        Self::has_permission()
    }
    pub fn check_permission(&self) -> bool {
        crate::wayland::session_available()
    }
    pub fn is_locked_receiver(&self) -> bool {
        false
    }
    pub(super) fn pointer_display(&self) -> super::linux_motion::PointerDisplay {
        Default::default()
    }
    pub fn set_post_diagnostics(&mut self, enabled: bool) {
        self.profile = enabled;
        self.timing = None;
    }
    pub fn take_post_timing(&mut self) -> Option<NativePostTiming> {
        self.timing.take()
    }
    fn access(&self) -> io::Result<()> {
        if !self.check_permission() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Hyprland session is locked, disconnected, or changed outputs",
            ));
        }
        Ok(())
    }
    pub fn send(&mut self, event: InputEvent) -> io::Result<()> {
        let start = Instant::now();
        self.access()?;
        let checked = Instant::now();
        crate::wayland::injected();
        match event {
            InputEvent::Key { usage, state } => self.key(usage, state)?,
            InputEvent::PointerMove { dx, dy } => self.move_pointer(dx, dy)?,
            InputEvent::PointerButton { button, state } => {
                let (index, code) = button_code(button);
                let pressed = state == ButtonState::Pressed;
                if self.buttons[index] != pressed {
                    self.pointer.object.button(
                        self.pointer.time(),
                        code,
                        if pressed {
                            wl_pointer::ButtonState::Pressed
                        } else {
                            wl_pointer::ButtonState::Released
                        },
                    );
                    self.pointer.object.frame();
                    self.buttons[index] = pressed;
                }
            }
            InputEvent::Wheel {
                horizontal,
                vertical,
            } => {
                self.pointer
                    .object
                    .axis_source(wl_pointer::AxisSource::Wheel);
                if horizontal != 0 {
                    self.pointer.object.axis(
                        self.pointer.time(),
                        wl_pointer::Axis::HorizontalScroll,
                        f64::from(horizontal) / 120.0 * 15.0,
                    );
                }
                if vertical != 0 {
                    self.pointer.object.axis(
                        self.pointer.time(),
                        wl_pointer::Axis::VerticalScroll,
                        -f64::from(vertical) / 120.0 * 15.0,
                    );
                }
                self.pointer.object.frame();
            }
        }
        let prepared = Instant::now();
        self.pointer.flush()?;
        if self.profile {
            self.timing = Some(NativePostTiming {
                access: checked.duration_since(start),
                prepare: prepared.duration_since(checked),
                post: prepared.elapsed(),
            });
        }
        Ok(())
    }
    fn key(&mut self, usage: KeyUsage, state: ButtonState) -> io::Result<()> {
        let code = to_evdev(usage).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported USB keyboard position",
            )
        })?;
        let pressed = state == ButtonState::Pressed;
        let changed = if pressed {
            self.keys.insert(code)
        } else {
            self.keys.remove(&code)
        };
        if changed {
            self.state.update_key(
                xkb::Keycode::new(code + 8),
                if pressed {
                    xkb::KeyDirection::Down
                } else {
                    xkb::KeyDirection::Up
                },
            );
            self.keyboard
                .key(self.pointer.time(), code, u32::from(pressed));
            self.keyboard.modifiers(
                self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
                self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
                self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
                self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
            );
        }
        Ok(())
    }
    fn move_pointer(&mut self, dx: i32, dy: i32) -> io::Result<()> {
        let (left, top, width, height) = bounds(self.pointer.display);
        self.position = Point {
            x: (i64::from(self.position.x) + i64::from(dx))
                .clamp(i64::from(left), i64::from(left) + i64::from(width) - 1)
                as i32,
            y: (i64::from(self.position.y) + i64::from(dy))
                .clamp(i64::from(top), i64::from(top) + i64::from(height) - 1)
                as i32,
        };
        // Absolute motion keeps the receiver's tracked position and native pointer
        // identical despite differing acceleration settings or fractional scaling.
        self.pointer.absolute(self.position)
    }
    pub fn enter_edge(&mut self, edge: EdgeLayout, height: u16) -> io::Result<()> {
        self.access()?;
        self.position = edge.place(height)?;
        self.pointer.absolute(self.position)
    }
    pub fn exit_edge(&mut self, edge: EdgeLayout, dx: i32, dy: i32) -> io::Result<Option<u16>> {
        self.access()?;
        if !self.keys.is_empty() || self.buttons.contains(&true) {
            return Ok(None);
        }
        let height = edge.crossing(self.position, dx, dy);
        if let Some(height) = height {
            self.position = edge.place_exit(height)?;
            self.pointer.absolute(self.position)?;
        }
        Ok(height)
    }
    pub fn move_or_exit(
        &mut self,
        edge: Option<EdgeLayout>,
        dx: i32,
        dy: i32,
    ) -> io::Result<Option<u16>> {
        if let Some(edge) = edge
            && let Some(height) = self.exit_edge(edge, dx, dy)?
        {
            return Ok(Some(height));
        }
        self.send(InputEvent::PointerMove { dx, dy })?;
        Ok(None)
    }
    pub fn remote_drag_height(&self, _: EdgeLayout) -> Option<u16> {
        None
    }
    pub fn cancel_remote_drag(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Wayland file dragging is not implemented",
        ))
    }
    pub fn release_all(&mut self) -> io::Result<()> {
        // Releases are permitted after a lock/disconnect transition; they cannot
        // introduce a new press and prevent a stuck modifier after unlock.
        let keys = self.keys.iter().copied().collect::<Vec<_>>();
        for code in keys {
            if let Some(usage) = super::linux_keys::from_evdev(code) {
                self.key(usage, ButtonState::Released)?;
            }
        }
        for (index, &code) in [272, 273, 274, 278, 277].iter().enumerate() {
            if self.buttons[index] {
                self.pointer.object.button(
                    self.pointer.time(),
                    code,
                    wl_pointer::ButtonState::Released,
                );
                self.buttons[index] = false;
            }
        }
        self.pointer.object.frame();
        self.pointer.flush()
    }
}
impl Drop for LinuxInputSink {
    fn drop(&mut self) {
        let _ = self.release_all();
        self.keyboard.destroy();
        let _ = self.pointer.flush();
    }
}
fn button_code(button: PointerButton) -> (usize, u32) {
    match button {
        PointerButton::Primary => (0, 272),
        PointerButton::Secondary => (1, 273),
        PointerButton::Middle => (2, 274),
        PointerButton::Back => (3, 278),
        PointerButton::Forward => (4, 277),
    }
}

pub(super) fn place_pointer(point: Point) -> io::Result<()> {
    let (pointer, _, _) = Pointer::connect()?;
    pointer.absolute(point)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_receive_override_is_rejected_before_connecting() {
        assert!(matches!(
            LinuxInputSink::with_locked_receive(true),
            Err(error) if error.kind() == io::ErrorKind::Unsupported
        ));
    }

    /// Run in a separate process after locking a disposable compositor.
    #[test]
    #[ignore = "requires an already locked isolated Hyprland session"]
    fn native_locked_session_denies_input() {
        assert!(matches!(
            LinuxInputSink::new(),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(!LinuxInputSink::has_permission());
    }

    /// Sends real native input. Run only on a disposable, isolated compositor.
    #[test]
    #[ignore = "injects keyboard and mouse input; requires isolated Hyprland"]
    fn native_sink_releases_held_keys_and_buttons() {
        let mut sink = LinuxInputSink::new().expect("native Hyprland input sink");
        for usage in [KeyUsage(0xe1), KeyUsage(0x04)] {
            sink.send(InputEvent::Key {
                usage,
                state: ButtonState::Pressed,
            })
            .expect("press key");
        }
        sink.send(InputEvent::PointerButton {
            button: PointerButton::Primary,
            state: ButtonState::Pressed,
        })
        .expect("press primary button");
        assert_eq!(sink.keys.len(), 2);
        assert_ne!(sink.state.serialize_mods(xkb::STATE_MODS_DEPRESSED), 0);
        assert!(sink.buttons[0]);

        sink.release_all().expect("release native held input");
        sink.pointer
            .queue
            .roundtrip(&mut State)
            .expect("compositor acknowledges releases");
        assert!(sink.keys.is_empty());
        assert!(!sink.buttons.contains(&true));
        assert_eq!(sink.state.serialize_mods(xkb::STATE_MODS_DEPRESSED), 0);
        // Cleanup is idempotent and should not synthesize another key press.
        sink.release_all().expect("repeated native cleanup");
    }
}
