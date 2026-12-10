//! Bounded plain-text clipboard synchronization for Hyprland data-control.
//!
//! Selection ownership lives on one worker connection. Generation checks and
//! reads happen on that thread; a stalled owner cannot block the input runtime.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::pipe::{PipeFlags, pipe_with};
use unikvm_core::clipboard::Content;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_manager_v1 as ext_manager,
    ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_manager_v1 as wlr_manager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

use super::{Snapshot, WriteOutcome};

/// The Linux first slice is deliberately plain UTF-8 text, up to 64 KiB.
const TEXT_LIMIT: usize = 64 * 1024;
const INVALID_OFFER: &str = "application/x-unikvm-invalid-offer";
const IMPORTED: &str = "application/x-unikvm-received-";
const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
const PRIVATE_TYPES: &[&str] = &[
    INVALID_OFFER,
    "x-kde-passwordManagerHint",
    "application/x-keepassxc",
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
    "text/uri-list",
];
const IO_TIMEOUT: Duration = Duration::from_millis(500);
const SERVER_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(10);

pub struct Clipboard {
    commands: mpsc::Sender<Command>,
    worker: Option<JoinHandle<()>>,
    alive: Arc<AtomicBool>,
}

enum Command {
    Sequence(mpsc::SyncSender<io::Result<u64>>),
    Read(u64, mpsc::SyncSender<io::Result<Option<Snapshot>>>),
    Write(u64, String, mpsc::SyncSender<io::Result<WriteOutcome>>),
    Stop,
}

impl Clipboard {
    pub fn new() -> io::Result<Self> {
        crate::wayland::ensure_session()?;
        let (commands, requests) = mpsc::channel();
        let (initialized, ready) = mpsc::sync_channel(1);
        let alive = Arc::new(AtomicBool::new(true));
        let running = alive.clone();
        let worker = thread::Builder::new()
            .name("unikvm Wayland clipboard".into())
            .spawn(move || {
                let result = run(requests, &initialized);
                running.store(false, Ordering::Release);
                if let Err(error) = result {
                    let _ = initialized.send(Err(error));
                }
            })?;
        ready
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(response_error)??;
        Ok(Self {
            commands,
            worker: Some(worker),
            alive,
        })
    }

    pub fn available(&self) -> bool {
        self.alive.load(Ordering::Acquire) && crate::wayland::session_available()
    }

    pub fn sequence(&self) -> io::Result<u64> {
        self.request(Command::Sequence)
    }

    pub fn read(&self, previous: u64) -> io::Result<Option<Snapshot>> {
        self.request(|reply| Command::Read(previous, reply))
    }

    pub fn write(&self, expected: u64, content: &Content) -> io::Result<WriteOutcome> {
        let Content::Text { plain, .. } = content else {
            return Ok(WriteOutcome::Unsupported);
        };
        if plain.len() > TEXT_LIMIT || plain.contains('\0') {
            return Ok(WriteOutcome::Unsupported);
        }
        self.request(|reply| Command::Write(expected, plain.clone(), reply))
    }

    pub fn imported_files(&self) -> io::Result<Option<Vec<PathBuf>>> {
        Ok(None)
    }

    fn request<T>(
        &self,
        command: impl FnOnce(mpsc::SyncSender<io::Result<T>>) -> Command,
    ) -> io::Result<T> {
        let (reply, response) = mpsc::sync_channel(1);
        self.commands
            .send(command(reply))
            .map_err(|_| disconnected())?;
        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(response_error)?
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn staging_directory() -> io::Result<PathBuf> {
    Err(unsupported(
        "clipboard file transfer is not supported on Linux Wayland",
    ))
}

pub fn open_source(_: &Path) -> io::Result<File> {
    Err(unsupported(
        "clipboard file transfer is not supported on Linux Wayland",
    ))
}

fn response_error(error: mpsc::RecvTimeoutError) -> io::Error {
    io::Error::new(
        match error {
            mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::BrokenPipe,
        },
        "Wayland clipboard worker did not respond",
    )
}
fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "Wayland clipboard connection closed",
    )
}
fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}
fn native(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[derive(Clone)]
enum Offer {
    Ext(ext_offer::ExtDataControlOfferV1),
    Wlr(wlr_offer::ZwlrDataControlOfferV1),
}
impl Offer {
    fn id(&self) -> ObjectId {
        match self {
            Self::Ext(p) => p.id(),
            Self::Wlr(p) => p.id(),
        }
    }
    fn receive(&self, mime: String, fd: &impl AsFd) {
        match self {
            Self::Ext(p) => p.receive(mime, fd.as_fd()),
            Self::Wlr(p) => p.receive(mime, fd.as_fd()),
        }
    }
    fn destroy(&self) {
        match self {
            Self::Ext(p) if p.is_alive() => p.destroy(),
            Self::Wlr(p) if p.is_alive() => p.destroy(),
            _ => {}
        }
    }
}
enum Device {
    Ext(ext_device::ExtDataControlDeviceV1),
    Wlr(wlr_device::ZwlrDataControlDeviceV1),
}
enum Source {
    Ext(ext_source::ExtDataControlSourceV1),
    Wlr(wlr_source::ZwlrDataControlSourceV1),
}
impl Source {
    fn id(&self) -> ObjectId {
        match self {
            Self::Ext(p) => p.id(),
            Self::Wlr(p) => p.id(),
        }
    }
    fn destroy(&self) {
        match self {
            Self::Ext(p) if p.is_alive() => p.destroy(),
            Self::Wlr(p) if p.is_alive() => p.destroy(),
            _ => {}
        }
    }
}
struct SourceData {
    bytes: Vec<u8>,
    marker: String,
}
#[derive(Default)]
struct State {
    seat: Option<wl_seat::WlSeat>,
    ext: Option<ext_manager::ExtDataControlManagerV1>,
    wlr: Option<wlr_manager::ZwlrDataControlManagerV1>,
    device: Option<Device>,
    selected: Option<Offer>,
    formats: HashMap<ObjectId, Vec<String>>,
    sequence: u64,
    sync_done: bool,
    finished: bool,
    source: Option<Source>,
    last_imported_text: Option<Vec<u8>>,
}

impl State {
    fn select(&mut self, offer: Option<Offer>) {
        if self.selected.as_ref().map(Offer::id) == offer.as_ref().map(Offer::id) {
            return;
        }
        if let Some(old) = self.selected.take() {
            self.formats.remove(&old.id());
            old.destroy();
        }
        self.selected = offer;
        self.sequence = self.sequence.wrapping_add(1);
    }
    fn format(&mut self, id: ObjectId, mime: String) {
        let formats = self.formats.entry(id).or_default();
        record_format(formats, mime);
    }

    fn cancelled(&mut self, id: ObjectId) {
        if self.source.as_ref().is_some_and(|source| source.id() == id) {
            self.source = None;
        }
    }
}

fn run(
    requests: mpsc::Receiver<Command>,
    initialized: &mpsc::SyncSender<io::Result<()>>,
) -> io::Result<()> {
    let connection = Connection::connect_to_env().map_err(|_| {
        unsupported(
            "connect to a native Hyprland Wayland session before enabling clipboard sharing",
        )
    })?;
    let mut queue = connection.new_event_queue::<State>();
    let handle = queue.handle();
    let mut state = State::default();
    connection.display().get_registry(&handle, ());
    synchronize(&connection, &mut queue, &mut state)?;
    let seat = state
        .seat
        .as_ref()
        .ok_or_else(|| unsupported("Wayland clipboard requires wl_seat"))?;
    state.device = Some(if let Some(manager) = &state.ext {
        Device::Ext(manager.get_data_device(seat, &handle, ()))
    } else if let Some(manager) = &state.wlr {
        Device::Wlr(manager.get_data_device(seat, &handle, ()))
    } else {
        return Err(unsupported(
            "Hyprland must advertise ext_data_control_manager_v1 or zwlr_data_control_manager_v1",
        ));
    });
    synchronize(&connection, &mut queue, &mut state)?;
    initialized.send(Ok(())).map_err(|_| disconnected())?;
    let marker = format!(
        "{IMPORTED}{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos())
    );
    loop {
        pump(&connection, &mut queue, &mut state, TICK)?;
        if state.finished {
            return Err(disconnected());
        }
        loop {
            let command = match requests.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            };
            match command {
                Command::Stop => {
                    if let Some(source) = state.source.take() {
                        source.destroy();
                    }
                    let _ = connection.flush();
                    return Ok(());
                }
                Command::Sequence(reply) => {
                    let result =
                        synchronize(&connection, &mut queue, &mut state).map(|()| state.sequence);
                    let _ = reply.send(result);
                }
                Command::Read(previous, reply) => {
                    let _ = reply.send(read_selection(
                        &connection,
                        &mut queue,
                        &mut state,
                        previous,
                    ));
                }
                Command::Write(expected, text, reply) => {
                    let _ = reply.send(write_selection(
                        &connection,
                        &mut queue,
                        &mut state,
                        expected,
                        text,
                        &marker,
                    ));
                }
            }
        }
    }
}

fn pump(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    wait: Duration,
) -> io::Result<()> {
    queue.dispatch_pending(state).map_err(native)?;
    connection.flush().map_err(native)?;
    if let Some(guard) = queue.prepare_read() {
        let backend = connection.backend();
        let fd = backend.poll_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let time = Timespec {
            tv_sec: wait.as_secs() as _,
            tv_nsec: wait.subsec_nanos() as _,
        };
        if poll(&mut fds, Some(&time)).map_err(io::Error::from)? != 0 {
            guard.read().map_err(native)?;
        }
    }
    queue.dispatch_pending(state).map_err(native)?;
    Ok(())
}

fn synchronize(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
) -> io::Result<()> {
    state.sync_done = false;
    connection.display().sync(&queue.handle(), ());
    let deadline = Instant::now() + SERVER_TIMEOUT;
    while !state.sync_done {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Wayland clipboard compositor did not respond",
            ));
        }
        pump(connection, queue, state, TICK)?;
    }
    Ok(())
}

fn read_selection(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    previous: u64,
) -> io::Result<Option<Snapshot>> {
    synchronize(connection, queue, state)?;
    if state.sequence == previous {
        return Ok(None);
    }
    if !crate::wayland::session_available() {
        return Err(unsupported(
            "clipboard sharing is unavailable while the session is locked",
        ));
    }
    let sequence = state.sequence;
    let Some(offer) = state.selected.clone() else {
        state.last_imported_text = None;
        return Ok(Some(Snapshot {
            sequence,
            content: None,
            imported: false,
        }));
    };
    let formats = state.formats.get(&offer.id()).cloned().unwrap_or_default();
    let mut imported = formats.iter().any(|mime| mime.starts_with(IMPORTED));
    let mime = eligible_text(&formats);
    let mut content = if imported {
        None
    } else if let Some(mime) = mime {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).map_err(io::Error::from)?;
        let flags = fcntl_getfl(&read).map_err(io::Error::from)?;
        fcntl_setfl(&read, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;
        offer.receive(mime, &write);
        connection.flush().map_err(native)?;
        drop(write);
        let mut reader = File::from(read);
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut data = Vec::new();
        loop {
            let mut chunk = [0; 4096];
            let limit = chunk.len().min(TEXT_LIMIT + 1 - data.len());
            match reader.read(&mut chunk[..limit]) {
                Ok(0) => break decode_text(data),
                Ok(size) => {
                    data.extend_from_slice(&chunk[..size]);
                    if data.len() > TEXT_LIMIT {
                        break Some(Content::TooLarge);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Wayland clipboard owner did not provide bounded text",
                        ));
                    }
                    pump(connection, queue, state, TICK)?;
                    if state.sequence != sequence || !crate::wayland::session_available() {
                        return Ok(None);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    } else {
        None
    };
    pump(connection, queue, state, Duration::ZERO)?;
    if state.sequence != sequence || !crate::wayland::session_available() {
        return Ok(None);
    }
    if !imported {
        // A clipboard manager may take ownership without preserving our MIME
        // marker. An unchanged copy of the just-imported value must not echo.
        imported = matches!(&content, Some(Content::Text { plain, .. })
            if state.last_imported_text.as_deref() == Some(plain.as_bytes()));
        if imported {
            content = None;
        } else {
            state.last_imported_text = None;
        }
    }
    Ok(Some(Snapshot {
        sequence,
        content,
        imported,
    }))
}

fn record_format(formats: &mut Vec<String>, mime: String) {
    if formats.len() < 128 && mime.len() <= 256 {
        formats.push(mime);
    } else {
        // A discarded late MIME type might be a privacy marker: fail closed.
        formats.clear();
        formats.push(INVALID_OFFER.to_owned());
    }
}

fn eligible_text(formats: &[String]) -> Option<String> {
    if formats
        .iter()
        .any(|mime| PRIVATE_TYPES.contains(&mime.as_str()))
    {
        return None;
    }
    TEXT_TYPES
        .iter()
        .find(|candidate| formats.iter().any(|mime| mime == **candidate))
        .map(|mime| (*mime).to_owned())
}
fn decode_text(data: Vec<u8>) -> Option<Content> {
    if data.len() > TEXT_LIMIT {
        return Some(Content::TooLarge);
    }
    let plain = String::from_utf8(data).ok()?;
    (!plain.contains('\0')).then_some(Content::Text { plain, html: None })
}

fn write_selection(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    expected: u64,
    text: String,
    marker: &str,
) -> io::Result<WriteOutcome> {
    synchronize(connection, queue, state)?;
    if state.sequence != expected {
        return Ok(WriteOutcome::Changed);
    }
    if !crate::wayland::session_available() {
        return Err(unsupported(
            "clipboard sharing is unavailable while the session is locked",
        ));
    }
    let data = Arc::new(SourceData {
        bytes: text.into_bytes(),
        marker: marker.to_owned(),
    });
    state.last_imported_text = Some(data.bytes.clone());
    let source = match (&state.device, &state.ext, &state.wlr) {
        (Some(Device::Ext(device)), Some(manager), _) => {
            let source = manager.create_data_source(&queue.handle(), data);
            for mime in TEXT_TYPES {
                source.offer((*mime).to_owned());
            }
            source.offer(marker.to_owned());
            device.set_selection(Some(&source));
            Source::Ext(source)
        }
        (Some(Device::Wlr(device)), _, Some(manager)) => {
            let source = manager.create_data_source(&queue.handle(), data);
            for mime in TEXT_TYPES {
                source.offer((*mime).to_owned());
            }
            source.offer(marker.to_owned());
            device.set_selection(Some(&source));
            Source::Wlr(source)
        }
        _ => return Err(disconnected()),
    };
    if let Some(old) = state.source.replace(source) {
        old.destroy();
    }
    synchronize(connection, queue, state)?;
    Ok(WriteOutcome::Applied(state.sequence))
}

fn serve_text(fd: OwnedFd, mime: &str, data: &SourceData) {
    let bytes = if mime == data.marker {
        &[][..]
    } else if TEXT_TYPES.contains(&mime) {
        &data.bytes
    } else {
        return;
    };
    let Ok(flags) = fcntl_getfl(&fd) else {
        return;
    };
    if fcntl_setfl(&fd, flags | OFlags::NONBLOCK).is_err() {
        return;
    }
    let mut writer = File::from(fd);
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match writer.write(remaining) {
            Ok(0) => break,
            Ok(size) => remaining = &remaining[size..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    break;
                }
                let mut fds = [PollFd::new(&writer, PollFlags::OUT)];
                let _ = poll(
                    &mut fds,
                    Some(&Timespec {
                        tv_sec: 0,
                        tv_nsec: 10_000_000,
                    }),
                );
            }
            Err(_) => break,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()))
                }
                "ext_data_control_manager_v1" => state.ext = Some(registry.bind(name, 1, qh, ())),
                "zwlr_data_control_manager_v1" => {
                    state.wlr = Some(registry.bind(name, version.min(2), qh, ()))
                }
                _ => {}
            }
        }
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.sync_done = true;
    }
}
impl Dispatch<ext_manager::ExtDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ext_manager::ExtDataControlManagerV1,
        _: ext_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wlr_manager::ZwlrDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wlr_manager::ZwlrDataControlManagerV1,
        _: wlr_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ext_offer::ExtDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &ext_offer::ExtDataControlOfferV1,
        event: ext_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_offer::Event::Offer { mime_type } = event {
            state.format(offer.id(), mime_type);
        }
    }
}
impl Dispatch<wlr_offer::ZwlrDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &wlr_offer::ZwlrDataControlOfferV1,
        event: wlr_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wlr_offer::Event::Offer { mime_type } = event {
            state.format(offer.id(), mime_type);
        }
    }
}
impl Dispatch<ext_device::ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ext_device::ExtDataControlDeviceV1,
        event: ext_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_device::Event::Selection { id } => state.select(id.map(Offer::Ext)),
            ext_device::Event::Finished => state.finished = true,
            ext_device::Event::PrimarySelection { id: Some(offer) } => {
                state.formats.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }
    event_created_child!(State, ext_device::ExtDataControlDeviceV1, [0 => (ext_offer::ExtDataControlOfferV1, ())]);
}
impl Dispatch<wlr_device::ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &wlr_device::ZwlrDataControlDeviceV1,
        event: wlr_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wlr_device::Event::Selection { id } => state.select(id.map(Offer::Wlr)),
            wlr_device::Event::Finished => state.finished = true,
            wlr_device::Event::PrimarySelection { id: Some(offer) } => {
                state.formats.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }
    event_created_child!(State, wlr_device::ZwlrDataControlDeviceV1, [0 => (wlr_offer::ZwlrDataControlOfferV1, ())]);
}
impl Dispatch<ext_source::ExtDataControlSourceV1, Arc<SourceData>> for State {
    fn event(
        state: &mut Self,
        source: &ext_source::ExtDataControlSourceV1,
        event: ext_source::Event,
        data: &Arc<SourceData>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_source::Event::Send { mime_type, fd } => serve_text(fd, &mime_type, data),
            ext_source::Event::Cancelled => {
                state.cancelled(source.id());
                if source.is_alive() {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}
impl Dispatch<wlr_source::ZwlrDataControlSourceV1, Arc<SourceData>> for State {
    fn event(
        state: &mut Self,
        source: &wlr_source::ZwlrDataControlSourceV1,
        event: wlr_source::Event,
        data: &Arc<SourceData>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wlr_source::Event::Send { mime_type, fd } => serve_text(fd, &mime_type, data),
            wlr_source::Event::Cancelled => {
                state.cancelled(source.id());
                if source.is_alive() {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NATIVE_CLIPBOARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn private_file_and_invalid_text_never_leave_the_selection() {
        for private in PRIVATE_TYPES {
            assert!(eligible_text(&["text/plain".into(), (*private).into()]).is_none());
        }
        assert!(decode_text(vec![0xff]).is_none());
        assert!(decode_text(b"secret\0tail".to_vec()).is_none());
        assert!(matches!(
            decode_text(vec![b'x'; TEXT_LIMIT + 1]),
            Some(Content::TooLarge)
        ));
        assert!(
            matches!(decode_text("日本語 🦀".as_bytes().to_vec()), Some(Content::Text { plain, html: None }) if plain == "日本語 🦀")
        );
    }

    #[test]
    fn excessive_offer_metadata_cannot_hide_a_late_privacy_marker() {
        let mut formats = vec!["text/plain".to_owned()];
        for index in 0..300 {
            record_format(&mut formats, format!("application/x-extra-{index}"));
        }
        record_format(&mut formats, "text/plain".to_owned());
        assert!(eligible_text(&formats).is_none());
        assert!(formats.len() <= 128);
        let mut formats = vec!["text/plain".to_owned()];
        record_format(&mut formats, "x".repeat(257));
        assert!(eligible_text(&formats).is_none());
    }

    #[test]
    #[ignore = "requires an isolated native Hyprland compositor"]
    fn native_text_is_imported_without_echo_and_stale_writes_are_rejected() {
        let _guard = NATIVE_CLIPBOARD.lock().unwrap();
        let clipboard = Clipboard::new().unwrap();
        let initial = clipboard.sequence().unwrap();
        let content = Content::Text {
            plain: "UniKVM clipboard 日本語 🦀".into(),
            html: None,
        };
        let WriteOutcome::Applied(applied) = clipboard.write(initial, &content).unwrap() else {
            panic!("initial selection changed");
        };
        assert_ne!(initial, applied);
        let snapshot = clipboard.read(initial).unwrap().unwrap();
        assert!(snapshot.imported);
        assert!(snapshot.content.is_none());
        assert!(matches!(
            clipboard.write(initial, &content).unwrap(),
            WriteOutcome::Changed
        ));
        assert!(matches!(
            clipboard.write(applied, &Content::Png(vec![])).unwrap(),
            WriteOutcome::Unsupported
        ));
    }

    #[test]
    #[ignore = "requires isolated Hyprland and wl-copy/wl-paste"]
    fn native_external_unicode_privacy_and_limits() {
        let _guard = NATIVE_CLIPBOARD.lock().unwrap();
        let clipboard = Clipboard::new().unwrap();
        let baseline = clipboard.sequence().unwrap();
        assert!(clipboard.read(baseline).unwrap().is_none());
        let text = "External Unicode 日本語 🦀\nsecond line";
        external_copy("text/plain;charset=utf-8", text.as_bytes());
        let copy = clipboard.read(baseline).unwrap().unwrap();
        assert!(!copy.imported);
        assert!(matches!(copy.content, Some(Content::Text { plain, html: None }) if plain == text));

        let incoming = "Remote clipboard Україна\n🦀";
        let WriteOutcome::Applied(imported) = clipboard
            .write(
                copy.sequence,
                &Content::Text {
                    plain: incoming.into(),
                    html: None,
                },
            )
            .unwrap()
        else {
            panic!("external selection changed before write");
        };
        let output = std::process::Command::new("wl-paste")
            .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, incoming.as_bytes());
        let copy = clipboard.read(copy.sequence).unwrap().unwrap();
        assert!(copy.imported);
        assert!(copy.content.is_none());

        // Simulate a clipboard manager preserving text while stripping MIME metadata.
        external_copy("text/plain;charset=utf-8", incoming.as_bytes());
        let unmarked = clipboard.read(imported).unwrap().unwrap();
        assert!(unmarked.imported);
        assert!(unmarked.content.is_none());

        external_copy("x-kde-passwordManagerHint", b"secret");
        let private = clipboard.read(unmarked.sequence).unwrap().unwrap();
        assert!(!private.imported);
        assert!(private.content.is_none());
        external_copy("text/plain;charset=utf-8", &vec![b'x'; TEXT_LIMIT + 1]);
        let oversized = clipboard.read(private.sequence).unwrap().unwrap();
        assert!(matches!(oversized.content, Some(Content::TooLarge)));
        external_copy("text/plain;charset=utf-8", &[0xff, 0xfe]);
        let invalid = clipboard.read(oversized.sequence).unwrap().unwrap();
        assert!(invalid.content.is_none());
        // Release the last external clipboard owner before the test connection exits.
        assert!(matches!(
            clipboard
                .write(
                    invalid.sequence,
                    &Content::Text {
                        plain: String::new(),
                        html: None
                    }
                )
                .unwrap(),
            WriteOutcome::Applied(_)
        ));
    }

    fn external_copy(mime: &str, bytes: &[u8]) {
        use std::process::{Command, Stdio};
        let mut child = Command::new("wl-copy")
            .args(["--type", mime])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("wl-copy did not publish its native selection");
            }
            std::thread::sleep(TICK);
        }
    }
}
