use std::collections::HashMap;
use std::io::ErrorKind;
use std::thread::JoinHandle;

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

/// Aggregates idle notifications across all bound seats so an always-idle virtual seat
/// cannot mask activity on another seat, and seat hotplug/removal stays accurate.
#[derive(Debug)]
struct SeatTracker {
    idle_by_seat: HashMap<u32, bool>,
    reported_idle: bool,
}

impl SeatTracker {
    fn new() -> Self {
        Self {
            idle_by_seat: HashMap::new(),
            reported_idle: false,
        }
    }

    fn add_seat(&mut self, name: u32) -> Option<WaylandEvent> {
        self.idle_by_seat.entry(name).or_insert(false);
        self.recompute()
    }

    fn set_idle(&mut self, name: u32, is_idle: bool) -> Option<WaylandEvent> {
        let entry = self.idle_by_seat.get_mut(&name)?;
        *entry = is_idle;
        self.recompute()
    }

    fn remove_seat(&mut self, name: u32) -> Option<WaylandEvent> {
        self.idle_by_seat.remove(&name)?;
        self.recompute()
    }

    fn recompute(&mut self) -> Option<WaylandEvent> {
        if self.idle_by_seat.is_empty() {
            return None;
        }
        let all_idle = self.idle_by_seat.values().all(|&is_idle| is_idle);
        if all_idle == self.reported_idle {
            return None;
        }
        self.reported_idle = all_idle;
        Some(if all_idle {
            WaylandEvent::Idled
        } else {
            WaylandEvent::Resumed
        })
    }
}

struct SeatEntry {
    _seat: wl_seat::WlSeat,
    notification: ext_idle_notification_v1::ExtIdleNotificationV1,
}

struct WaylandState {
    event_tx: mpsc::Sender<WaylandEvent>,
    closed: bool,
    timeout_ms: u32,
    notifier: Option<ext_idle_notifier_v1::ExtIdleNotifierV1>,
    seats: HashMap<u32, SeatEntry>,
    tracker: SeatTracker,
}

impl WaylandState {
    fn send(&mut self, event: WaylandEvent) {
        if self.event_tx.blocking_send(event).is_err() {
            self.closed = true;
        }
    }

    fn bind_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        if version == 0 || self.seats.contains_key(&name) {
            return;
        }
        let Some(notifier) = self.notifier.as_ref() else {
            return;
        };
        let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, 1, qh, ());
        let notification = notifier.get_idle_notification(self.timeout_ms, &seat, qh, name);
        self.seats.insert(
            name,
            SeatEntry {
                _seat: seat,
                notification,
            },
        );
        if let Some(event) = self.tracker.add_seat(name) {
            self.send(event);
        }
    }

    fn remove_seat(&mut self, name: u32) {
        let Some(entry) = self.seats.remove(&name) else {
            return;
        };
        entry.notification.destroy();
        if let Some(event) = self.tracker.remove_seat(name) {
            self.send(event);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => {
                tracing::info!(seat_global = name, "binding Wayland seat");
                state.bind_seat(proxy, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } if state.seats.contains_key(&name) => {
                tracing::info!(seat_global = name, "removing Wayland seat");
                state.remove_seat(name);
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(WaylandState: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(WaylandState: ignore ext_idle_notifier_v1::ExtIdleNotifierV1);

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        seat_name: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let maybe_event = match event {
            ext_idle_notification_v1::Event::Idled => state.tracker.set_idle(*seat_name, true),
            ext_idle_notification_v1::Event::Resumed => state.tracker.set_idle(*seat_name, false),
            _ => None,
        };
        if let Some(ev) = maybe_event {
            state.send(ev);
        }
    }
}

pub fn spawn(
    idle_timeout_secs: u32,
    event_tx: mpsc::Sender<WaylandEvent>,
) -> (
    oneshot::Receiver<Result<(), WaylandStartupError>>,
    JoinHandle<()>,
) {
    let (startup_tx, startup_rx) = oneshot::channel();
    let thread = std::thread::spawn(move || {
        run_thread(idle_timeout_secs, event_tx, startup_tx);
    });
    (startup_rx, thread)
}

/// Joins the Wayland thread after it has exited (startup failure, disconnect, or channel close).
pub fn join_thread(handle: JoinHandle<()>) {
    if handle.join().is_err() {
        tracing::error!("Wayland event thread panicked");
    }
}

struct WaylandHandles {
    event_queue: wayland_client::EventQueue<WaylandState>,
    state: WaylandState,
    _globals: wayland_client::globals::GlobalList,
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
    let notifier = globals
        .bind::<ext_idle_notifier_v1::ExtIdleNotifierV1, _, _>(&qh, 1..=1, ())
        .context("Wayland compositor does not advertise ext_idle_notifier_v1")
        .map_err(WaylandStartupError::Fatal)?;

    let timeout_ms = idle_timeout_secs.saturating_mul(1000);
    let mut state = WaylandState {
        event_tx,
        closed: false,
        timeout_ms,
        notifier: Some(notifier),
        seats: HashMap::new(),
        tracker: SeatTracker::new(),
    };

    let initial_seats: Vec<(u32, u32)> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|global| global.interface == "wl_seat")
            .map(|global| (global.name, global.version))
            .collect()
    });
    for (name, version) in initial_seats {
        state.bind_seat(globals.registry(), name, version, &qh);
    }
    if state.seats.is_empty() {
        return Err(WaylandStartupError::Fatal(anyhow::anyhow!(
            "Wayland compositor does not advertise wl_seat"
        )));
    }

    event_queue
        .roundtrip(&mut state)
        .context("failed to register ext_idle_notification_v1")
        .map_err(WaylandStartupError::Fatal)?;

    Ok(WaylandHandles {
        event_queue,
        state,
        _globals: globals,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_tracker_aggregates_multiple_seats_and_hotplug() {
        let mut tracker = SeatTracker::new();

        // Removing or idling when no seats exist emits nothing.
        assert_eq!(tracker.remove_seat(99), None);
        assert_eq!(tracker.set_idle(1, true), None);

        // Two seats: an idle virtual seat (1) must not mask an active seat (2).
        assert_eq!(tracker.add_seat(1), None);
        assert_eq!(tracker.add_seat(2), None);
        assert_eq!(tracker.set_idle(1, true), None);
        assert_eq!(tracker.set_idle(2, true), Some(WaylandEvent::Idled));
        assert_eq!(tracker.set_idle(2, true), None);

        // Hotplugging a new active seat wakes the aggregate state.
        assert_eq!(tracker.add_seat(3), Some(WaylandEvent::Resumed));
        assert_eq!(tracker.set_idle(3, true), Some(WaylandEvent::Idled));

        // Resuming seat 2 wakes aggregate state; removing it returns to Idled.
        assert_eq!(tracker.set_idle(2, false), Some(WaylandEvent::Resumed));
        assert_eq!(tracker.remove_seat(2), Some(WaylandEvent::Idled));

        // Removing the last remaining seats emits nothing spurious.
        assert_eq!(tracker.remove_seat(1), None);
        assert_eq!(tracker.remove_seat(3), None);
    }
}
