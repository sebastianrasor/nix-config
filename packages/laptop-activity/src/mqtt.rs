use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc::{
    AsyncClient, ConnectReturnCode, ConnectionError, Event, LastWill, MqttOptions, NetworkOptions,
    Packet, QoS,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::{
    CONNECT_TIMEOUT_SECS, KEEP_ALIVE_SECS, MQTT_PORT, MQTT_USERNAME, PAYLOAD_OFF, PAYLOAD_OFFLINE,
    PAYLOAD_ON, PAYLOAD_ONLINE, Topics, read_password_file,
};

const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);
const CHANNEL_CAPACITY: usize = 16;

#[derive(Debug, Clone)]
pub struct MqttConfig {
    pub client_id: String,
    pub broker_host: String,
    pub password_file: PathBuf,
    pub topics: Topics,
    pub discovery_payload: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttCommand {
    PublishConnectBurst { is_active: bool },
    PublishState { is_active: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttEventKind {
    Connected,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MqttEvent {
    pub generation: u64,
    pub kind: MqttEventKind,
}

pub const fn backoff_secs(attempt: u32) -> u64 {
    let shift = if attempt < 6 { attempt } else { 6 };
    let secs = 1u64 << shift;
    if secs < 60 { secs } else { 60 }
}

const fn state_payload(is_active: bool) -> &'static str {
    if is_active { PAYLOAD_ON } else { PAYLOAD_OFF }
}

/// Coalesces pending MQTT commands so rapid bursts never drop availability/discovery or latest state.
const fn coalesce_command(existing: Option<MqttCommand>, next: MqttCommand) -> MqttCommand {
    match (existing, next) {
        (
            Some(MqttCommand::PublishConnectBurst { .. }),
            MqttCommand::PublishState { is_active },
        ) => MqttCommand::PublishConnectBurst { is_active },
        (_, cmd) => cmd,
    }
}

#[derive(Debug)]
struct QueueState {
    pending: Option<MqttCommand>,
    closed: bool,
}

#[derive(Debug)]
struct CommandQueueInner {
    state: Mutex<QueueState>,
    notify: Notify,
}

#[derive(Debug)]
struct CommandSender(Arc<CommandQueueInner>);

impl CommandSender {
    fn send(&self, cmd: MqttCommand) {
        let mut state = self.0.state.lock().expect("MQTT command mutex poisoned");
        state.pending = Some(coalesce_command(state.pending, cmd));
        drop(state);
        self.0.notify.notify_one();
    }
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.closed = true;
            drop(state);
            self.0.notify.notify_one();
        }
    }
}

struct CommandReceiver(Arc<CommandQueueInner>);

impl CommandReceiver {
    fn clear(&self) {
        let mut state = self.0.state.lock().expect("MQTT command mutex poisoned");
        state.pending = None;
    }

    async fn recv(&self) -> Option<MqttCommand> {
        loop {
            let notified = self.0.notify.notified();
            {
                let mut state = self.0.state.lock().expect("MQTT command mutex poisoned");
                if let Some(cmd) = state.pending.take() {
                    return Some(cmd);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

fn command_channel() -> (CommandSender, CommandReceiver) {
    let inner = Arc::new(CommandQueueInner {
        state: Mutex::new(QueueState {
            pending: None,
            closed: false,
        }),
        notify: Notify::new(),
    });
    (CommandSender(Arc::clone(&inner)), CommandReceiver(inner))
}

struct ErrorRateLimiter {
    last_logged: Option<Instant>,
    suppressed: u64,
}

impl ErrorRateLimiter {
    const fn new() -> Self {
        Self {
            last_logged: None,
            suppressed: 0,
        }
    }

    const fn had_error(&self) -> bool {
        self.last_logged.is_some()
    }

    fn should_log(&mut self, now: Instant) -> Option<u64> {
        match self.last_logged {
            None => {
                self.last_logged = Some(now);
                Some(0)
            }
            Some(last) if now.duration_since(last) >= ERROR_LOG_INTERVAL => {
                self.last_logged = Some(now);
                let suppressed = std::mem::take(&mut self.suppressed);
                Some(suppressed)
            }
            Some(_) => {
                self.suppressed = self.suppressed.saturating_add(1);
                None
            }
        }
    }

    fn warn(&mut self, message: &str, detail: impl std::fmt::Display) {
        if let Some(suppressed) = self.should_log(Instant::now()) {
            if suppressed > 0 {
                tracing::warn!(detail = %detail, suppressed, "{message}");
            } else {
                tracing::warn!(detail = %detail, "{message}");
            }
        }
    }

    const fn reset(&mut self) {
        self.last_logged = None;
        self.suppressed = 0;
    }
}

#[derive(Debug)]
pub struct MqttRunner {
    config: MqttConfig,
    event_tx: mpsc::Sender<MqttEvent>,
    cmd_tx: Option<CommandSender>,
    task: Option<JoinHandle<()>>,
    generation: u64,
}

impl MqttRunner {
    pub const fn new(config: MqttConfig, event_tx: mpsc::Sender<MqttEvent>) -> Self {
        Self {
            config,
            event_tx,
            cmd_tx: None,
            task: None,
            generation: 0,
        }
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub fn connect(&mut self) {
        self.disconnect();
        let (cmd_tx, cmd_rx) = command_channel();
        let session = SessionLoop {
            generation: self.generation,
            config: self.config.clone(),
            event_tx: self.event_tx.clone(),
            cmd_rx,
            attempt: 0,
            error_limiter: ErrorRateLimiter::new(),
        };
        self.cmd_tx = Some(cmd_tx);
        self.task = Some(tokio::spawn(session.run()));
    }

    pub fn disconnect(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.cmd_tx = None;
    }

    pub fn send(&self, cmd: MqttCommand) {
        if let Some(tx) = &self.cmd_tx {
            tx.send(cmd);
        }
    }
}

impl Drop for MqttRunner {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Reconnect,
    Stop,
}

enum HandshakeOutcome {
    Connected,
    Finish(SessionOutcome),
}

struct SessionLoop {
    generation: u64,
    config: MqttConfig,
    event_tx: mpsc::Sender<MqttEvent>,
    cmd_rx: CommandReceiver,
    attempt: u32,
    error_limiter: ErrorRateLimiter,
}

impl SessionLoop {
    async fn run(mut self) {
        loop {
            let password = match read_password_file(&self.config.password_file) {
                Ok(password) => password,
                Err(err) => {
                    self.error_limiter
                        .warn("failed to read MQTT password file", format!("{err:#}"));
                    if self.emit_disconnected_and_backoff().await == SessionOutcome::Stop {
                        return;
                    }
                    continue;
                }
            };

            let mut options =
                MqttOptions::new(&self.config.client_id, &self.config.broker_host, MQTT_PORT);
            options.set_clean_session(true);
            options.set_keep_alive(Duration::from_secs(KEEP_ALIVE_SECS));
            options.set_credentials(MQTT_USERNAME, password.expose_secret());
            options.set_last_will(LastWill::new(
                &self.config.topics.availability,
                PAYLOAD_OFFLINE,
                QoS::AtLeastOnce,
                true,
            ));

            let (client, mut eventloop) = AsyncClient::new(options, CHANNEL_CAPACITY);
            let mut network_options = NetworkOptions::new();
            network_options.set_connection_timeout(CONNECT_TIMEOUT_SECS);
            eventloop.set_network_options(network_options);

            let outcome = self.run_session(&client, &mut eventloop).await;
            drop(eventloop);
            drop(client);

            match outcome {
                SessionOutcome::Stop => return,
                SessionOutcome::Reconnect => {
                    if self.emit_disconnected_and_backoff().await == SessionOutcome::Stop {
                        return;
                    }
                }
            }
        }
    }

    async fn emit_disconnected_and_backoff(&mut self) -> SessionOutcome {
        if self
            .event_tx
            .send(MqttEvent {
                generation: self.generation,
                kind: MqttEventKind::Disconnected,
            })
            .await
            .is_err()
        {
            return SessionOutcome::Stop;
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs(self.attempt))).await;
        self.attempt = self.attempt.saturating_add(1);
        SessionOutcome::Reconnect
    }

    async fn run_session(
        &mut self,
        client: &AsyncClient,
        eventloop: &mut rumqttc::EventLoop,
    ) -> SessionOutcome {
        match self.wait_connack(eventloop).await {
            HandshakeOutcome::Connected => self.drive_connected(client, eventloop).await,
            HandshakeOutcome::Finish(outcome) => outcome,
        }
    }

    async fn wait_connack(&mut self, eventloop: &mut rumqttc::EventLoop) -> HandshakeOutcome {
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(ack)))
                    if ack.code == ConnectReturnCode::Success =>
                {
                    if self.error_limiter.had_error() {
                        tracing::info!(
                            broker = %self.config.broker_host,
                            "reconnected to MQTT broker after prior failure"
                        );
                    } else {
                        tracing::info!(
                            broker = %self.config.broker_host,
                            "connected to MQTT broker"
                        );
                    }
                    self.attempt = 0;
                    self.error_limiter.reset();
                    self.cmd_rx.clear();
                    if self
                        .event_tx
                        .send(MqttEvent {
                            generation: self.generation,
                            kind: MqttEventKind::Connected,
                        })
                        .await
                        .is_err()
                    {
                        return HandshakeOutcome::Finish(SessionOutcome::Stop);
                    }
                    return HandshakeOutcome::Connected;
                }
                Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                    self.error_limiter.warn(
                        "MQTT broker returned non-success CONNACK",
                        format!("{:?}", ack.code),
                    );
                    return HandshakeOutcome::Finish(SessionOutcome::Reconnect);
                }
                Ok(_) => {}
                Err(ConnectionError::ConnectionRefused(code)) => {
                    self.error_limiter
                        .warn("MQTT connection refused by broker", format!("{code:?}"));
                    return HandshakeOutcome::Finish(SessionOutcome::Reconnect);
                }
                Err(err) => {
                    self.error_limiter.warn("MQTT connection error", err);
                    return HandshakeOutcome::Finish(SessionOutcome::Reconnect);
                }
            }
        }
    }

    async fn drive_connected(
        &mut self,
        client: &AsyncClient,
        eventloop: &mut rumqttc::EventLoop,
    ) -> SessionOutcome {
        loop {
            tokio::select! {
                poll_res = eventloop.poll() => {
                    match poll_res {
                        Ok(Event::Incoming(Packet::ConnAck(ack)))
                            if ack.code != ConnectReturnCode::Success =>
                        {
                            self.error_limiter.warn(
                                "MQTT broker returned non-success CONNACK",
                                format!("{:?}", ack.code),
                            );
                            return SessionOutcome::Reconnect;
                        }
                        Ok(_) => {}
                        Err(ConnectionError::ConnectionRefused(code)) => {
                            self.error_limiter.warn(
                                "MQTT connection refused by broker",
                                format!("{code:?}"),
                            );
                            return SessionOutcome::Reconnect;
                        }
                        Err(err) => {
                            self.error_limiter.warn("MQTT event loop error", err);
                            return SessionOutcome::Reconnect;
                        }
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(MqttCommand::PublishConnectBurst { is_active }) => {
                            if let Err(err) = publish_connect_burst(client, &self.config, is_active) {
                                self.error_limiter
                                    .warn("failed to queue MQTT connect burst", err);
                                return SessionOutcome::Reconnect;
                            }
                        }
                        Some(MqttCommand::PublishState { is_active }) => {
                            if let Err(err) = client.try_publish(
                                &self.config.topics.state,
                                QoS::AtLeastOnce,
                                true,
                                state_payload(is_active),
                            ) {
                                self.error_limiter
                                    .warn("failed to queue MQTT state publish", err);
                                return SessionOutcome::Reconnect;
                            }
                        }
                        None => return SessionOutcome::Stop,
                    }
                }
            }
        }
    }
}

fn publish_connect_burst(
    client: &AsyncClient,
    config: &MqttConfig,
    is_active: bool,
) -> Result<(), rumqttc::ClientError> {
    client.try_publish(
        &config.topics.discovery,
        QoS::AtLeastOnce,
        true,
        config.discovery_payload.as_bytes(),
    )?;
    client.try_publish(
        &config.topics.state,
        QoS::AtLeastOnce,
        true,
        state_payload(is_active),
    )?;
    client.try_publish(
        &config.topics.availability,
        QoS::AtLeastOnce,
        true,
        PAYLOAD_ONLINE,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_curve_matches_spec() {
        assert_eq!(backoff_secs(0), 1);
        assert_eq!(backoff_secs(1), 2);
        assert_eq!(backoff_secs(2), 4);
        assert_eq!(backoff_secs(5), 32);
        assert_eq!(backoff_secs(6), 60);
        assert_eq!(backoff_secs(64), 60);
    }

    #[test]
    fn error_rate_limiter_suppresses_within_interval_and_resets() {
        let mut limiter = ErrorRateLimiter::new();
        let t0 = Instant::now();

        assert!(!limiter.had_error());
        assert_eq!(limiter.should_log(t0), Some(0));
        assert!(limiter.had_error());

        assert_eq!(limiter.should_log(t0 + Duration::from_secs(10)), None);
        assert_eq!(limiter.should_log(t0 + Duration::from_secs(59)), None);
        assert_eq!(limiter.should_log(t0 + Duration::from_secs(60)), Some(2));

        limiter.reset();
        assert!(!limiter.had_error());
        assert_eq!(limiter.should_log(t0 + Duration::from_secs(61)), Some(0));
    }

    #[test]
    fn coalesce_command_preserves_connect_burst_and_latest_state() {
        assert_eq!(
            coalesce_command(None, MqttCommand::PublishState { is_active: false }),
            MqttCommand::PublishState { is_active: false }
        );
        assert_eq!(
            coalesce_command(
                Some(MqttCommand::PublishState { is_active: true }),
                MqttCommand::PublishConnectBurst { is_active: false },
            ),
            MqttCommand::PublishConnectBurst { is_active: false }
        );
        assert_eq!(
            coalesce_command(
                Some(MqttCommand::PublishConnectBurst { is_active: true }),
                MqttCommand::PublishState { is_active: false },
            ),
            MqttCommand::PublishConnectBurst { is_active: false }
        );
        assert_eq!(
            coalesce_command(
                Some(MqttCommand::PublishState { is_active: true }),
                MqttCommand::PublishState { is_active: false },
            ),
            MqttCommand::PublishState { is_active: false }
        );
    }

    #[tokio::test]
    async fn command_channel_coalesces_bursts_clears_and_closes() {
        let (tx, rx) = command_channel();

        // More than CHANNEL_CAPACITY rapid commands must never drop the connect burst or latest state.
        tx.send(MqttCommand::PublishConnectBurst { is_active: true });
        for i in 0..64 {
            tx.send(MqttCommand::PublishState {
                is_active: i % 2 == 0,
            });
        }
        assert_eq!(
            rx.recv().await,
            Some(MqttCommand::PublishConnectBurst { is_active: false })
        );

        tx.send(MqttCommand::PublishState { is_active: true });
        rx.clear();
        tx.send(MqttCommand::PublishState { is_active: false });
        assert_eq!(
            rx.recv().await,
            Some(MqttCommand::PublishState { is_active: false })
        );

        drop(tx);
        assert_eq!(rx.recv().await, None);
    }
}
