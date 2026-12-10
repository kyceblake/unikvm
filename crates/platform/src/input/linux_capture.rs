//! Hyprland capture through a layer-shell edge and compositor-owned pointer lock.
//!
//! No global evdev device or X11 connection is opened. Keyboard exclusivity and
//! pointer confinement exist only for a live, acknowledged forwarding lease.

use std::collections::HashSet;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::sync::{mpsc, watch};
use unikvm_core::geometry::Edge;
use unikvm_core::input::{ButtonState, InputEvent, PointerButton};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::EdgeLayout;
use super::capture::{
    ARM_DELAY, Command, MonitorOptions, MonitorWake, POLL, Shortcut, button_state, request_start,
};
use super::linux_keys::from_evdev;

pub(super) fn run_monitor(
    commands: watch::Receiver<Command>,
    signals: watch::Sender<Shortcut>,
    events: mpsc::Sender<InputEvent>,
    stop: Arc<AtomicBool>,
    initialized: &std::sync::mpsc::SyncSender<io::Result<MonitorWake>>,
    options: MonitorOptions,
) -> io::Result<()> {
    crate::wayland::ensure_session()?;
    if options.keyboard_only || options.paste.is_some() {
        return Err(unsupported(
            "global paste interception is unavailable on this Wayland backend",
        ));
    }
    let edge = options
        .edge
        .ok_or_else(|| unsupported("Wayland input requires input.peer_side (left or right)"))?;
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) =
        registry_queue_init::<Monitor>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).map_err(io::Error::other)?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        globals.bind(&qh, 1..=4, ()).map_err(io::Error::other)?;
    let constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 =
        globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
    let relative: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 =
        globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 5..=7, ()).map_err(io::Error::other)?;
    let output_global = globals
        .contents()
        .with_list(|list| {
            list.iter()
                .filter(|global| global.interface == "wl_output")
                .min_by_key(|global| global.name)
                .cloned()
        })
        .ok_or_else(|| unsupported("no Wayland output is available"))?;
    let output: wl_output::WlOutput =
        globals
            .registry()
            .bind(output_global.name, output_global.version.min(4), &qh, ());
    let surface = compositor.create_surface(&qh, ());
    let layer = shell.get_layer_surface(
        &surface,
        Some(&output),
        zwlr_layer_shell_v1::Layer::Overlay,
        "unikvm-edge".into(),
        &qh,
        (),
    );
    layer.set_size(1, 0);
    layer.set_anchor(
        zwlr_layer_surface_v1::Anchor::Top
            | zwlr_layer_surface_v1::Anchor::Bottom
            | match edge.side {
                Edge::Left => zwlr_layer_surface_v1::Anchor::Left,
                Edge::Right => zwlr_layer_surface_v1::Anchor::Right,
                _ => return Err(unsupported("only horizontal Wayland edges are supported")),
            },
    );
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    surface.commit();
    let mut state = Monitor {
        commands,
        signals,
        events,
        allow_send: options.allow_send,
        edge,
        qh,
        surface,
        layer,
        shm,
        compositor,
        constraints,
        relative,
        pointer: None,
        keyboard: None,
        relative_pointer: None,
        locked_pointer: None,
        edge_buffer: None,
        cursor_surface: None,
        cursor_buffer: None,
        height: 0,
        configured: false,
        closed: false,
        error: None,
        wanted: false,
        locked: false,
        generation: None,
        stopped: None,
        arm_until: Instant::now(),
        last_request: None,
        enter_serial: None,
        keys: HashSet::new(),
        buttons: HashSet::new(),
        remainder: [0.0; 2],
        wheel: [0.0; 2],
        discrete: [0; 2],
        zero_cursor: false,
    };
    let deadline = Instant::now() + ARM_DELAY;
    while !state.configured
        || (state.allow_send && (state.pointer.is_none() || state.keyboard.is_none()))
    {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Wayland edge surface or keyboard/pointer unavailable",
            ));
        }
        pump(&connection, &mut queue, &mut state)?;
        state.check_error()?;
    }
    // The fd is polled at most 20 ms; this wake function intentionally never
    // dispatches Wayland from the async agent thread.
    let _ = initialized.send(Ok(Box::new(|| {})));
    while !stop.load(Relaxed) && !state.closed {
        state.update_command();
        if !crate::wayland::session_available() {
            state.emergency();
        }
        pump(&connection, &mut queue, &mut state)?;
        state.check_error()?;
    }
    state.local(None);
    state.surface.attach(None, 0, 0);
    state.surface.commit();
    state.layer.destroy();
    state.surface.destroy();
    let _ = connection.flush();
    Ok(())
}

fn pump(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<Monitor>,
    state: &mut Monitor,
) -> io::Result<()> {
    queue.dispatch_pending(state).map_err(io::Error::other)?;
    connection.flush().map_err(io::Error::other)?;
    if let Some(guard) = queue.prepare_read() {
        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(
            &fd,
            PollFlags::IN | PollFlags::ERR | PollFlags::HUP,
        )];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: POLL.as_nanos() as i64,
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => {}
            Ok(_) => {
                guard.read().map_err(io::Error::other)?;
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    queue.dispatch_pending(state).map_err(io::Error::other)?;
    Ok(())
}

struct Buffer {
    buffer: wl_buffer::WlBuffer,
    // Keep the shared file alive while the compositor may still use the buffer.
    _file: tempfile::NamedTempFile,
}

struct Monitor {
    commands: watch::Receiver<Command>,
    signals: watch::Sender<Shortcut>,
    events: mpsc::Sender<InputEvent>,
    allow_send: bool,
    edge: EdgeLayout,
    qh: QueueHandle<Self>,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    shm: wl_shm::WlShm,
    compositor: wl_compositor::WlCompositor,
    constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
    relative: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    locked_pointer: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    edge_buffer: Option<Buffer>,
    cursor_surface: Option<wl_surface::WlSurface>,
    cursor_buffer: Option<Buffer>,
    height: u32,
    configured: bool,
    closed: bool,
    error: Option<io::Error>,
    wanted: bool,
    locked: bool,
    generation: Option<u64>,
    stopped: Option<u64>,
    arm_until: Instant,
    last_request: Option<Instant>,
    enter_serial: Option<u32>,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
    remainder: [f64; 2],
    wheel: [f64; 2],
    discrete: [i32; 2],
    zero_cursor: bool,
}

impl Monitor {
    fn check_error(&mut self) -> io::Result<()> {
        self.error.take().map_or(Ok(()), Err)
    }

    fn make_buffer(&self, width: u32, height: u32, pixels: &[u8]) -> io::Result<Buffer> {
        let size = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .filter(|n| *n <= 8 * 1024 * 1024)
            .ok_or_else(|| io::Error::other("Wayland edge buffer size invalid"))?;
        if pixels.len() != size as usize {
            return Err(io::Error::other("Wayland edge buffer length invalid"));
        }
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(pixels)?;
        let pool = self
            .shm
            .create_pool(file.as_fd(), size as i32, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        pool.destroy();
        Ok(Buffer {
            buffer,
            _file: file,
        })
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        let Some(serial) = self.enter_serial else {
            return Ok(());
        };
        let Some(pointer) = &self.pointer else {
            return Ok(());
        };
        if self.cursor_surface.is_none() {
            let surface = self.compositor.create_surface(&self.qh, ());
            let mut pixels = vec![0u8; 16 * 24 * 4];
            for y in 0..20usize {
                for x in 0..=y.min(10) / 2 {
                    let color = if x == 0 || x == y.min(10) / 2 {
                        [0, 0, 0, 255]
                    } else {
                        [255; 4]
                    };
                    pixels[(y * 16 + x) * 4..(y * 16 + x + 1) * 4].copy_from_slice(&color);
                }
            }
            let buffer = self.make_buffer(16, 24, &pixels)?;
            surface.attach(Some(&buffer.buffer), 0, 0);
            surface.damage(0, 0, 16, 24);
            surface.commit();
            self.cursor_surface = Some(surface);
            self.cursor_buffer = Some(buffer);
        }
        pointer.set_cursor(serial, self.cursor_surface.as_ref(), 0, 0);
        self.zero_cursor = false;
        Ok(())
    }

    fn local(&mut self, height: Option<u16>) {
        self.wanted = false;
        self.locked = false;
        self.remainder = [0.0; 2];
        self.layer
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        if let Some(lock) = self.locked_pointer.take() {
            if let Some(height) = height {
                let y = f64::from(height) * f64::from(self.height.saturating_sub(1))
                    / f64::from(u16::MAX);
                lock.set_cursor_position_hint(0.0, y);
                self.surface.commit();
            }
            lock.destroy();
        }
        if let Some(pointer) = self.relative_pointer.take() {
            pointer.destroy();
        }
        self.surface.commit();
        if let Err(error) = self.show_cursor() {
            self.error = Some(error);
        }
    }

    fn emergency(&mut self) {
        if !self.wanted {
            return;
        }
        self.stopped = self.generation;
        self.local(None);
        self.signals.send_modify(|signal| {
            signal.stop = signal.stop.wrapping_add(1);
            signal.cancelled = true;
        });
    }

    fn emit(&mut self, event: InputEvent) {
        if self.events.try_send(event).is_err() {
            self.emergency();
        }
    }

    fn update_command(&mut self) {
        let command = *self.commands.borrow_and_update();
        match command {
            Command::Remote {
                generation,
                expires,
                drag,
                ..
            } => {
                if self.stopped == Some(generation) {
                    return;
                }
                if drag.is_some()
                    || !self.allow_send
                    || Instant::now() >= expires
                    || !crate::wayland::session_available()
                {
                    self.emergency();
                    return;
                }
                if !self.wanted {
                    if self.enter_serial.is_none()
                        || !self.keys.is_empty()
                        || !self.buttons.is_empty()
                    {
                        self.stopped = Some(generation);
                        self.signals.send_modify(|signal| {
                            signal.stop = signal.stop.wrapping_add(1);
                            signal.cancelled = true;
                        });
                        return;
                    }
                    self.generation = Some(generation);
                    self.arm_until = Instant::now() + ARM_DELAY;
                    self.wanted = true;
                    self.layer.set_keyboard_interactivity(
                        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
                    );
                    self.surface.commit();
                    if let Some(pointer) = &self.pointer {
                        self.relative_pointer =
                            Some(self.relative.get_relative_pointer(pointer, &self.qh, ()));
                        self.locked_pointer = Some(self.constraints.lock_pointer(
                            &self.surface,
                            pointer,
                            None,
                            zwp_pointer_constraints_v1::Lifetime::Persistent,
                            &self.qh,
                            (),
                        ));
                    }
                }
                if !self.locked && Instant::now() >= self.arm_until {
                    self.emergency();
                }
            }
            Command::Local { return_height } => {
                if self.wanted || self.zero_cursor {
                    self.local(return_height);
                }
            }
            Command::ReturnDrag { .. } => self.emergency(),
            Command::HideAfterEdgeReturn { .. } => {}
        }
    }

    fn maybe_start(&mut self, y: f64) {
        let Ok(display) = super::linux_edge::primary() else {
            return;
        };
        let (left, top, width, _) = super::linux_edge::bounds(display);
        let x = if self.edge.side == Edge::Left {
            left
        } else {
            left.saturating_add(width.saturating_sub(1) as i32)
        };
        let point = unikvm_core::geometry::Point {
            x,
            y: top.saturating_add(y.floor() as i32),
        };
        super::linux_edge::record_position(point);
        if !self.allow_send
            || self.wanted
            || crate::wayland::receiving_input()
            || !crate::wayland::session_available()
            || !self.keys.is_empty()
            || !self.buttons.is_empty()
            || self
                .last_request
                .is_some_and(|last| last.elapsed() < Duration::from_millis(400))
        {
            return;
        }
        let dx = if self.edge.side == Edge::Left { -4 } else { 4 };
        // A neighboring local output owns a shared edge; never capture there.
        let Some(height) = self.edge.crossing(point, dx, 0) else {
            return;
        };
        self.last_request = Some(Instant::now());
        request_start(&self.signals, Some(height));
    }

    fn flush_wheel(&mut self) {
        if self.locked {
            let delta = std::array::from_fn::<_, 2, _>(|axis| {
                scroll_delta(self.wheel[axis], self.discrete[axis], axis == 0)
            });
            if delta != [0, 0] {
                self.emit(InputEvent::Wheel {
                    horizontal: delta[0],
                    vertical: delta[1],
                });
            }
        }
        self.wheel = [0.0; 2];
        self.discrete = [0; 2];
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Monitor {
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
impl Dispatch<wl_seat::WlSeat, ()> for Monitor {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if capabilities.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if state.configured
                && (!capabilities.contains(wl_seat::Capability::Pointer)
                    || !capabilities.contains(wl_seat::Capability::Keyboard))
            {
                state.closed = true;
                state.emergency();
            }
        }
    }
}
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Monitor {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if width != 1 || height == 0 || height > 32768 {
                    state.error = Some(io::Error::other(
                        "unsupported Wayland edge surface dimensions",
                    ));
                    return;
                }
                if state.configured && state.height != height {
                    state.closed = true;
                    state.emergency();
                    return;
                }
                match state.make_buffer(width, height, &vec![0; height as usize * 4]) {
                    Ok(buffer) => {
                        state.surface.attach(Some(&buffer.buffer), 0, 0);
                        state.surface.damage(0, 0, 1, height as i32);
                        state.surface.commit();
                        state.edge_buffer = Some(buffer);
                        state.height = height;
                        state.configured = true;
                    }
                    Err(error) => state.error = Some(error),
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.emergency();
                state.closed = true;
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for Monitor {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_y,
                ..
            } if surface == state.surface => {
                state.enter_serial = Some(serial);
                if state.locked {
                    if let Some(pointer) = &state.pointer {
                        pointer.set_cursor(serial, None, 0, 0);
                        state.zero_cursor = true;
                    }
                } else {
                    if let Err(error) = state.show_cursor() {
                        state.error = Some(error);
                    }
                    state.maybe_start(surface_y);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.enter_serial = None;
                if !state.wanted {
                    state.buttons.clear();
                }
            }
            wl_pointer::Event::Motion { surface_y, .. } if !state.wanted => {
                state.maybe_start(surface_y)
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(button_state_value),
                ..
            } => {
                let pressed = button_state_value == wl_pointer::ButtonState::Pressed;
                if pressed {
                    state.buttons.insert(button);
                } else {
                    state.buttons.remove(&button);
                }
                if state.locked
                    && let Some(button) = pointer_button(button)
                {
                    state.emit(InputEvent::PointerButton {
                        button,
                        state: button_state(pressed),
                    });
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                let index = usize::from(axis == wl_pointer::Axis::VerticalScroll);
                state.wheel[index] += value;
            }
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => {
                let index = usize::from(axis == wl_pointer::Axis::VerticalScroll);
                state.discrete[index] = state.discrete[index].saturating_add(discrete);
            }
            wl_pointer::Event::Frame => state.flush_wheel(),
            _ => {}
        }
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for Monitor {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { keys, .. } => {
                state.keys = keys
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|key| u32::from_ne_bytes(*key))
                    .collect();
                if state.wanted && !state.keys.is_empty() {
                    state.emergency();
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                state.keys.clear();
                if state.wanted {
                    state.emergency();
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                let pressed = key_state == wl_keyboard::KeyState::Pressed;
                if pressed {
                    state.keys.insert(key);
                } else {
                    state.keys.remove(&key);
                }
                if !state.locked {
                    return;
                }
                if pressed
                    && key == 68
                    && (state.keys.contains(&29) || state.keys.contains(&97))
                    && (state.keys.contains(&42) || state.keys.contains(&54))
                {
                    state.emergency();
                    return;
                }
                if let Some(usage) = from_evdev(key) {
                    state.emit(InputEvent::Key {
                        usage,
                        state: if pressed {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                    });
                }
            }
            _ => {}
        }
    }
}
impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for Monitor {
    fn event(
        state: &mut Self,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked if state.wanted => {
                state.locked = true;
                if let (Some(pointer), Some(serial)) = (&state.pointer, state.enter_serial) {
                    pointer.set_cursor(serial, None, 0, 0);
                    state.zero_cursor = true;
                }
            }
            zwp_locked_pointer_v1::Event::Unlocked if state.wanted => state.emergency(),
            _ => {}
        }
    }
}
impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for Monitor {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.locked
            && let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event
        {
            let deltas = [dx, dy];
            let mut motion = [0; 2];
            for axis in 0..2 {
                let value = state.remainder[axis] + deltas[axis];
                motion[axis] = value.trunc().clamp(-32768.0, 32768.0) as i32;
                state.remainder[axis] = value - f64::from(motion[axis]);
            }
            if motion != [0, 0] {
                state.emit(InputEvent::PointerMove {
                    dx: motion[0],
                    dy: motion[1],
                });
            }
        }
    }
}
fn scroll_delta(value: f64, discrete: i32, horizontal: bool) -> i32 {
    let sign = if horizontal { 1.0 } else { -1.0 };
    let units = if discrete != 0 {
        f64::from(discrete) * 120.0
    } else {
        value * 8.0
    };
    (sign * units).round().clamp(-32768.0, 32768.0) as i32
}

fn pointer_button(code: u32) -> Option<PointerButton> {
    match code {
        0x110 => Some(PointerButton::Primary),
        0x111 => Some(PointerButton::Secondary),
        0x112 => Some(PointerButton::Middle),
        0x113 => Some(PointerButton::Back),
        0x114 => Some(PointerButton::Forward),
        _ => None,
    }
}
fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

delegate_noop!(Monitor: ignore wl_compositor::WlCompositor);
delegate_noop!(Monitor: ignore wl_shm::WlShm);
delegate_noop!(Monitor: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Monitor: ignore wl_buffer::WlBuffer);
delegate_noop!(Monitor: ignore wl_surface::WlSurface);
delegate_noop!(Monitor: ignore wl_output::WlOutput);
delegate_noop!(Monitor: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Monitor: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(Monitor: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_preserves_right_and_up_wire_directions() {
        assert_eq!(scroll_delta(15.0, 0, true), 120);
        assert_eq!(scroll_delta(15.0, 0, false), -120);
        assert_eq!(scroll_delta(-15.0, 0, false), 120);
        // Discrete wheel metadata replaces, rather than duplicates, axis values.
        assert_eq!(scroll_delta(10.0, 1, true), 120);
        assert_eq!(scroll_delta(10.0, 1, false), -120);
        assert_eq!(scroll_delta(1e9, 0, true), 32768);
    }
}
