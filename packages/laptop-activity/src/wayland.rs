use std::io::ErrorKind;

use anyhow::Context;
use tokio::sync::{mpsc, oneshot};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{ConnectError, Connection, Dispatch, DispatchError, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1, ext_idle_notifier_v1,
};

#[derive(Debug)]
pub enum WaylandStartupError {
    NoCompositor,
    Fatal(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandEvent {
    Idled,
    Resumed,
    Disconnected,
}

struct WaylandState {
    event_tx: mpsc::Sender<WaylandEvent>,
    closed: bool,
}

impl WaylandState {
    fn send(&mut self, event: WaylandEvent) {
        if self.event_tx.blocking_send(event).is_err() {
            self.closed = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(WaylandState: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(WaylandState: ignore ext_idle_notifier_v1::ExtIdleNotifierV1);

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => state.send(WaylandEvent::Idled),
            ext_idle_notification_v1::Event::Resumed => state.send(WaylandEvent::Resumed),
            _ => {}
        }
    }
}

pub fn spawn(
    idle_timeout_secs: u32,
    event_tx: mpsc::Sender<WaylandEvent>,
) -> oneshot::Receiver<Result<(), WaylandStartupError>> {
    let (startup_tx, startup_rx) = oneshot::channel();
    std::thread::spawn(move || {
        run_thread(idle_timeout_secs, event_tx, startup_tx);
    });
    startup_rx
}

struct WaylandHandles {
    event_queue: wayland_client::EventQueue<WaylandState>,
    state: WaylandState,
    _globals: wayland_client::globals::GlobalList,
    _seat: wl_seat::WlSeat,
    _notifier: ext_idle_notifier_v1::ExtIdleNotifierV1,
    _notification: ext_idle_notification_v1::ExtIdleNotificationV1,
}

fn setup_wayland(
    idle_timeout_secs: u32,
    event_tx: mpsc::Sender<WaylandEvent>,
) -> Result<WaylandHandles, WaylandStartupError> {
    let conn = Connection::connect_to_env().map_err(|err| match err {
        ConnectError::NoCompositor => WaylandStartupError::NoCompositor,
        other => WaylandStartupError::Fatal(
            anyhow::Error::new(other).context("failed to connect to Wayland compositor"),
        ),
    })?;

    let (globals, mut event_queue) = registry_queue_init::<WaylandState>(&conn).map_err(|err| {
        WaylandStartupError::Fatal(
            anyhow::Error::new(err).context("failed to initialize Wayland registry"),
        )
    })?;

    let qh = event_queue.handle();
    let seat = globals
        .bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())
        .context("Wayland compositor does not advertise wl_seat")
        .map_err(WaylandStartupError::Fatal)?;
    let notifier = globals
        .bind::<ext_idle_notifier_v1::ExtIdleNotifierV1, _, _>(&qh, 1..=1, ())
        .context("Wayland compositor does not advertise ext_idle_notifier_v1")
        .map_err(WaylandStartupError::Fatal)?;

    let timeout_ms = idle_timeout_secs.saturating_mul(1000);
    let notification = notifier.get_idle_notification(timeout_ms, &seat, &qh, ());
    let mut state = WaylandState {
        event_tx,
        closed: false,
    };

    event_queue
        .roundtrip(&mut state)
        .context("failed to register ext_idle_notification_v1")
        .map_err(WaylandStartupError::Fatal)?;

    Ok(WaylandHandles {
        event_queue,
        state,
        _globals: globals,
        _seat: seat,
        _notifier: notifier,
        _notification: notification,
    })
}

fn run_thread(
    idle_timeout_secs: u32,
    event_tx: mpsc::Sender<WaylandEvent>,
    startup_tx: oneshot::Sender<Result<(), WaylandStartupError>>,
) {
    let mut handles = match setup_wayland(idle_timeout_secs, event_tx) {
        Ok(handles) => handles,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    let _ = startup_tx.send(Ok(()));

    loop {
        match handles.event_queue.blocking_dispatch(&mut handles.state) {
            Ok(_) => {
                if handles.state.closed {
                    return;
                }
            }
            Err(DispatchError::Backend(WaylandError::Io(ref io_err)))
                if matches!(
                    io_err.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                ) =>
            {
                tracing::info!(error = %io_err, "Wayland compositor disconnected");
                handles.state.send(WaylandEvent::Disconnected);
                return;
            }
            Err(err) => {
                tracing::error!(error = %err, "Wayland dispatch error");
                return;
            }
        }
    }
}
