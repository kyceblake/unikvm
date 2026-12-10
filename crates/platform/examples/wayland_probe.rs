//! Explicit native Hyprland checks; normal agent startup never injects test events.

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use std::{
        io, thread,
        time::{Duration, Instant},
    };
    use unikvm_core::geometry::Edge;
    use unikvm_core::input::{ButtonState, InputEvent, KeyUsage, PointerButton};
    use unikvm_platform::input::{Capture, EdgeLayout, InputSink};
    let mode = std::env::args().nth(1).unwrap_or_else(|| "--check".into());
    let side = match std::env::args().nth(2).as_deref() {
        None | Some("--right") => Edge::Right,
        Some("--left") => Edge::Left,
        _ => return Err(io::Error::other("choose --left or --right")),
    };
    if std::env::args().count() > 3 {
        return Err(io::Error::other(
            "usage: wayland_probe [--check | --exercise | --capture | --drive-capture | --drive-escape] [--left | --right]",
        ));
    }
    let edge = EdgeLayout::primary(side)?;
    match mode.as_str() {
        "--check" => {
            let sink = InputSink::new()?;
            let capture = Capture::with_edge(false, Some(edge))?;
            drop(capture);
            drop(sink);
            println!(
                "Hyprland session, outputs, virtual input, and native capture protocols available."
            );
        }
        "--exercise" | "--drive-capture" | "--drive-escape" => {
            let mut sink = InputSink::new()?;
            if mode == "--exercise" {
                // Leave the edge before a subsequent capture probe maps its strip.
                sink.send(InputEvent::PointerMove { dx: -200, dy: 0 })?;
            } else {
                sink.enter_edge(edge, u16::MAX / 2)?;
                let outward = if side == Edge::Left { -4 } else { 4 };
                sink.send(InputEvent::PointerMove { dx: outward, dy: 0 })?;
                thread::sleep(Duration::from_millis(750));
            }
            if mode == "--drive-escape" {
                for usage in [0xe0, 0xe1, 0x43] {
                    sink.send(InputEvent::Key {
                        usage: KeyUsage(usage),
                        state: ButtonState::Pressed,
                    })?;
                }
                for usage in [0x43, 0xe1, 0xe0] {
                    sink.send(InputEvent::Key {
                        usage: KeyUsage(usage),
                        state: ButtonState::Released,
                    })?;
                }
            } else {
                let mut relative = relative_driver::Driver::new()?;
                for state in [ButtonState::Pressed, ButtonState::Released] {
                    sink.send(InputEvent::Key {
                        usage: KeyUsage(0x73),
                        state,
                    })?;
                }
                for _ in 0..4 {
                    relative.motion(-4.0, 1.0)?;
                    relative.motion(4.0, -1.0)?;
                    thread::sleep(Duration::from_millis(40));
                }
                for state in [ButtonState::Pressed, ButtonState::Released] {
                    sink.send(InputEvent::PointerButton {
                        button: PointerButton::Primary,
                        state,
                    })?;
                }
                sink.send(InputEvent::Wheel {
                    horizontal: 120,
                    vertical: -120,
                })?;
                // Keep the virtual device present until the observer drains its
                // queue. Removing an active device can unlock pointer constraints.
                thread::sleep(Duration::from_millis(300));
            }
            sink.release_all()?;
            println!("Explicit native input exercise completed; held state released.");
        }
        "--capture" => {
            let mut capture = Capture::with_edge(true, Some(edge))?;
            println!(
                "Move to the configured native display edge within 20 seconds. Capture lasts 3 seconds; Ctrl+Shift+F10 returns immediately."
            );
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut began = None;
            let mut returned = false;
            let mut counts = [0u64; 4];
            let initial_stop = capture.shortcuts.borrow().stop;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let signal = *capture.shortcuts.borrow_and_update();
                if began.is_none() && signal.start != 0 {
                    began = Some(now);
                }
                if signal.stop != initial_stop {
                    returned = true;
                }
                if let Some(started) = began {
                    if now.duration_since(started) >= Duration::from_secs(3) {
                        break;
                    }
                    capture.renew_session(1, now + Duration::from_millis(1250), true);
                }
                while let Ok(event) = capture.events.try_recv() {
                    let category = match event {
                        InputEvent::Key { .. } => 0,
                        InputEvent::PointerMove { .. } => 1,
                        InputEvent::PointerButton { .. } => 2,
                        InputEvent::Wheel { .. } => 3,
                    };
                    counts[category] += 1;
                }
                if returned {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            capture.local();
            thread::sleep(Duration::from_millis(50));
            drop(capture);
            println!(
                "Native capture counts: keyboard={} motion={} buttons={} scroll={}; stop signal={returned}; local control restored.",
                counts[0], counts[1], counts[2], counts[3],
            );
            if began.is_none() || (counts.iter().sum::<u64>() == 0 && !returned) {
                return Err(io::Error::other("no native capture events observed"));
            }
        }
        _ => {
            return Err(io::Error::other(
                "usage: wayland_probe [--check | --exercise | --capture | --drive-capture | --drive-escape] [--left | --right]",
            ));
        }
    }
    Ok(())
}

// Relative virtual-pointer events model physical motion while the capture surface
// owns a pointer lock. InputSink deliberately uses absolute motion for receiving
// remote input, which the compositor does not relay as locked relative motion.
#[cfg(target_os = "linux")]
mod relative_driver {
    use std::io;
    use wayland_client::{
        Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_seat},
    };
    use wayland_protocols_wlr::virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
    };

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
    delegate_noop!(State: ignore wl_seat::WlSeat);
    delegate_noop!(State: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
    delegate_noop!(State: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);

    pub struct Driver {
        _connection: Connection,
        queue: EventQueue<State>,
        pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    }
    impl Driver {
        pub fn new() -> io::Result<Self> {
            let connection = Connection::connect_to_env().map_err(io::Error::other)?;
            let (globals, queue) =
                registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
            let handle = queue.handle();
            let seat: wl_seat::WlSeat =
                globals.bind(&handle, 1..=7, ()).map_err(io::Error::other)?;
            let manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 =
                globals.bind(&handle, 1..=2, ()).map_err(io::Error::other)?;
            let pointer = manager.create_virtual_pointer(Some(&seat), &handle, ());
            Ok(Self {
                _connection: connection,
                queue,
                pointer,
            })
        }
        pub fn motion(&mut self, dx: f64, dy: f64) -> io::Result<()> {
            self.pointer.motion(1, dx, dy);
            self.pointer.frame();
            self.queue
                .roundtrip(&mut State)
                .map(|_| ())
                .map_err(io::Error::other)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("The Wayland probe requires a native Linux Hyprland session.");
    std::process::ExitCode::FAILURE
}
