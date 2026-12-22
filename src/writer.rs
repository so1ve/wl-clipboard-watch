use std::collections::HashMap;
use std::collections::hash_map::Entry as MapEntry;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, ensure};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::{Errno, read, write};
use rustix::pipe::{PipeFlags, pipe_with};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self as ext_device, ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::ExtDataControlOfferV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self as ext_source, ExtDataControlSourceV1,
};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::{
    self as wlr_device, ZwlrDataControlDeviceV1,
};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_offer_v1::ZwlrDataControlOfferV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_source_v1::{
    self as wlr_source, ZwlrDataControlSourceV1,
};

use crate::Protocol;

type SourceData = Arc<HashMap<String, Arc<[u8]>>>;

enum Command {
    Set {
        mime_types: Vec<String>,
        data: SourceData,
    },
    Clear,
}

struct Request {
    command: Command,
    reply: mpsc::SyncSender<Result<()>>,
}

struct Channel {
    requests: mpsc::Sender<Request>,
    wakeup: OwnedFd,
}

/// A Wayland clipboard selection writer.
///
/// The writer maintains a background thread that serves the active clipboard
/// selection until it is replaced, cleared, or the writer is dropped.
///
/// Like [`Watcher`](crate::Watcher), it prefers `ext-data-control-v1` and
/// falls back to `wlr-data-control-v1`.
pub struct Writer {
    protocol: Protocol,
    channel: Mutex<Option<Channel>>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    /// Connects to the compositor and starts serving clipboard selections.
    pub fn connect() -> Result<Self> {
        let connection =
            Connection::connect_to_env().context("cannot connect to the Wayland compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .context("cannot initialize the Wayland registry")?;
        let handle = queue.handle();

        let seat = globals
            .bind::<WlSeat, _, _>(&handle, 1..=9, ())
            .context("Wayland compositor has no seat")?;
        let backend = Backend::bind(&globals, &seat, &handle)?;
        let protocol = backend.protocol();

        let mut state = State::default();
        queue
            .roundtrip(&mut state)
            .context("cannot initialize Wayland data-control device")?;
        ensure!(!state.finished, "Wayland data-control device was removed");

        let (read_fd, write_fd) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
            .context("cannot create a Wayland clipboard wakeup pipe")?;
        let (requests, receiver) = mpsc::channel();

        let thread = thread::spawn(move || {
            run_loop(&connection, queue, &backend, state, &receiver, &read_fd);
        });

        Ok(Self {
            protocol,
            channel: Mutex::new(Some(Channel {
                requests,
                wakeup: write_fd,
            })),
            thread: Some(thread),
        })
    }

    /// Returns the data-control protocol selected for this connection.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Sets the clipboard selection to the offered MIME types and payloads.
    ///
    /// MIME type strings are advertised verbatim (including custom target names
    /// without a slash). Duplicate MIME types keep the first payload.
    pub fn set<I, M, B>(&self, offers: I) -> Result<()>
    where
        I: IntoIterator<Item = (M, B)>,
        M: Into<String>,
        B: Into<Arc<[u8]>>,
    {
        let (mime_types, data) = prepare_offers(offers)?;

        self.send(Command::Set { mime_types, data })
    }

    /// Clears the clipboard selection.
    pub fn clear(&self) -> Result<()> {
        self.send(Command::Clear)
    }

    fn send(&self, command: Command) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.channel.lock().unwrap();
            let Some(channel) = guard.as_ref() else {
                anyhow::bail!("Wayland clipboard writer is closed");
            };
            channel
                .requests
                .send(Request {
                    command,
                    reply: reply_tx,
                })
                .map_err(|_| anyhow::anyhow!("Wayland clipboard writer thread stopped"))?;
            let _ = write(&channel.wakeup, &[0]);
        }

        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Wayland clipboard writer thread stopped"))?
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.channel.lock().unwrap().take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn prepare_offers<I, M, B>(offers: I) -> Result<(Vec<String>, SourceData)>
where
    I: IntoIterator<Item = (M, B)>,
    M: Into<String>,
    B: Into<Arc<[u8]>>,
{
    let mut mime_types = Vec::new();
    let mut map = HashMap::new();

    for (mime_type, bytes) in offers {
        let mime_type = mime_type.into();
        ensure!(
            !mime_type.is_empty() && !mime_type.contains('\0'),
            "MIME type {mime_type:?} must be non-empty and contain no NUL bytes"
        );

        if let MapEntry::Vacant(slot) = map.entry(mime_type) {
            mime_types.push(slot.key().clone());
            slot.insert(bytes.into());
        }
    }

    ensure!(
        !mime_types.is_empty(),
        "clipboard selection must offer at least one MIME type"
    );

    Ok((mime_types, Arc::new(map)))
}

enum Backend {
    Ext {
        manager: ExtDataControlManagerV1,
        device: ExtDataControlDeviceV1,
    },
    Wlr {
        manager: ZwlrDataControlManagerV1,
        device: ZwlrDataControlDeviceV1,
    },
}

impl Backend {
    fn bind(globals: &GlobalList, seat: &WlSeat, handle: &QueueHandle<State>) -> Result<Self> {
        if let Ok(manager) = globals.bind::<ExtDataControlManagerV1, _, _>(handle, 1..=1, ()) {
            let device = manager.get_data_device(seat, handle, ());

            return Ok(Self::Ext { manager, device });
        }

        let manager = globals
            .bind::<ZwlrDataControlManagerV1, _, _>(handle, 1..=2, ())
            .context("compositor supports neither ext-data-control-v1 nor wlr-data-control-v1")?;
        let device = manager.get_data_device(seat, handle, ());

        Ok(Self::Wlr { manager, device })
    }

    const fn protocol(&self) -> Protocol {
        match self {
            Self::Ext { .. } => Protocol::ExtDataControlV1,
            Self::Wlr { .. } => Protocol::WlrDataControlV1,
        }
    }

    fn apply(&self, command: Command, handle: &QueueHandle<State>) {
        macro_rules! set {
            ($manager:expr, $device:expr, $mime_types:expr, $data:expr) => {{
                let source = $manager.create_data_source(handle, $data);
                for mime_type in $mime_types {
                    source.offer(mime_type);
                }
                $device.set_selection(Some(&source));
            }};
        }

        match (self, command) {
            (Self::Ext { manager, device }, Command::Set { mime_types, data }) => {
                set!(manager, device, mime_types, data);
            }
            (Self::Wlr { manager, device }, Command::Set { mime_types, data }) => {
                set!(manager, device, mime_types, data);
            }
            (Self::Ext { device, .. }, Command::Clear) => device.set_selection(None),
            (Self::Wlr { device, .. }, Command::Clear) => device.set_selection(None),
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        match self {
            Self::Ext { manager, device } => {
                device.destroy();
                manager.destroy();
            }
            Self::Wlr { manager, device } => {
                device.destroy();
                manager.destroy();
            }
        }
    }
}

#[derive(Default)]
struct State {
    finished: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _state: &mut Self,
        _proxy: &WlRegistry,
        _event: <WlRegistry as Proxy>::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

macro_rules! impl_data_control {
    ($device:ty, $device_mod:ident, $offer:ty, $source:ty, $source_mod:ident) => {
        impl Dispatch<$device, ()> for State {
            fn event(
                state: &mut Self,
                _proxy: &$device,
                event: $device_mod::Event,
                _data: &(),
                _connection: &Connection,
                _handle: &QueueHandle<Self>,
            ) {
                match event {
                    $device_mod::Event::Selection { id: Some(offer) }
                    | $device_mod::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    $device_mod::Event::Finished => state.finished = true,
                    _ => {}
                }
            }

            event_created_child!(State, $device, [
                $device_mod::EVT_DATA_OFFER_OPCODE => ($offer, ()),
            ]);
        }

        impl Dispatch<$source, SourceData> for State {
            fn event(
                _state: &mut Self,
                source: &$source,
                event: $source_mod::Event,
                data: &SourceData,
                _connection: &Connection,
                _handle: &QueueHandle<Self>,
            ) {
                match event {
                    $source_mod::Event::Send { mime_type, fd } => send_data(data, &mime_type, fd),
                    $source_mod::Event::Cancelled => source.destroy(),
                    _ => {}
                }
            }
        }
    };
}

impl_data_control!(
    ExtDataControlDeviceV1,
    ext_device,
    ExtDataControlOfferV1,
    ExtDataControlSourceV1,
    ext_source
);
impl_data_control!(
    ZwlrDataControlDeviceV1,
    wlr_device,
    ZwlrDataControlOfferV1,
    ZwlrDataControlSourceV1,
    wlr_source
);

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ExtDataControlManagerV1);
delegate_noop!(State: ignore ExtDataControlOfferV1);
delegate_noop!(State: ZwlrDataControlManagerV1);
delegate_noop!(State: ignore ZwlrDataControlOfferV1);

fn send_data(data: &SourceData, mime_type: &str, fd: OwnedFd) {
    let Some(bytes) = data.get(mime_type).map(Arc::clone) else {
        return;
    };

    thread::spawn(move || {
        let mut file = File::from(fd);
        let _ = file.write_all(&bytes);
    });
}

fn drain_pipe(fd: &OwnedFd) -> bool {
    let mut buffer = [0_u8; 64];
    loop {
        match read(fd, &mut buffer) {
            Ok(0) => return false,
            Ok(_) | Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => return true,
            Err(_) => return false,
        }
    }
}

fn run_loop(
    connection: &Connection,
    mut queue: EventQueue<State>,
    backend: &Backend,
    mut state: State,
    receiver: &mpsc::Receiver<Request>,
    read_fd: &OwnedFd,
) {
    let handle = queue.handle();

    while !state.finished {
        if !drain_pipe(read_fd) {
            break;
        }

        while let Ok(request) = receiver.try_recv() {
            backend.apply(request.command, &handle);
            let result = queue
                .roundtrip(&mut state)
                .context("cannot update Wayland clipboard selection")
                .and_then(|_| {
                    ensure!(!state.finished, "Wayland data-control device was removed");

                    Ok(())
                });
            let failed = result.is_err();
            let _ = request.reply.send(result);
            if failed {
                return;
            }
        }

        if queue.dispatch_pending(&mut state).is_err() || connection.flush().is_err() {
            break;
        }
        if state.finished {
            break;
        }

        let Some(guard) = queue.prepare_read() else {
            continue;
        };

        let wl_fd = guard.connection_fd();
        let mut descriptors = [
            PollFd::new(&wl_fd, PollFlags::IN),
            PollFd::new(read_fd, PollFlags::IN),
        ];
        let ready = poll(&mut descriptors, None);
        let wl_readable = descriptors[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
        match ready {
            Ok(_) if wl_readable => match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            },
            Ok(_) | Err(Errno::INTR) => drop(guard),
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_custom_and_deduplicated_offers() {
        let (mime_types, data) = prepare_offers([
            ("QQ_Unicode_RichEdit_Format", b"<QQ/>".as_slice()),
            ("text/html", b"<b>hi</b>".as_slice()),
            ("text/html", b"ignored".as_slice()),
        ])
        .unwrap();

        assert_eq!(mime_types, ["QQ_Unicode_RichEdit_Format", "text/html"]);
        assert_eq!(data["QQ_Unicode_RichEdit_Format"].as_ref(), b"<QQ/>");
        assert_eq!(data["text/html"].as_ref(), b"<b>hi</b>");
    }

    #[test]
    fn rejects_empty_or_invalid_offers() {
        assert!(prepare_offers(Vec::<(String, Vec<u8>)>::new()).is_err());
        assert!(prepare_offers([("", b"x".as_slice())]).is_err());
        assert!(prepare_offers([("text/plain\0bad", b"x".as_slice())]).is_err());
    }
}
