mod logind;
mod mqtt;
mod state;
mod wayland;

use std::fmt;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use serde::Serialize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::{Instant, Sleep};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, UtcTime};

use crate::mqtt::{MqttCommand, MqttConfig, MqttEventKind, MqttRunner};
use crate::state::{Action, ActivityStateMachine, Event};
use crate::wayland::{WaylandEvent, WaylandStartupError};

pub(crate) const MQTT_PORT: u16 = 1883;
pub(crate) const MQTT_USERNAME: &str = "laptop-activity";
const TOPIC_PREFIX: &str = "laptop_activity";
const DISCOVERY_PREFIX: &str = "homeassistant";
pub(crate) const KEEP_ALIVE_SECS: u64 = 30;
const WAKE_GRACE_SECS: u64 = 5;
pub(crate) const CONNECT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_BROKER_HOST: &str = "homeassistant.ts.rasor.us";
const DEFAULT_IDLE_TIMEOUT_SECS: u32 = 180;
pub(crate) const PAYLOAD_ON: &str = "ON";
pub(crate) const PAYLOAD_OFF: &str = "OFF";
pub(crate) const PAYLOAD_ONLINE: &str = "online";
pub(crate) const PAYLOAD_OFFLINE: &str = "offline";

#[derive(Debug, Parser)]
#[command(name = "laptop-activity")]
struct Cli {
    #[arg(long, value_parser = parse_host_name)]
    host_name: String,

    #[arg(long, default_value = DEFAULT_BROKER_HOST)]
    broker_host: String,

    #[arg(long, required_unless_present = "dry_run")]
    password_file: Option<PathBuf>,

    #[arg(
        long,
        default_value_t = DEFAULT_IDLE_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u32).range(10..=86400)
    )]
    idle_timeout_secs: u32,

    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone)]
pub(crate) struct SecretString(String);

impl SecretString {
    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Topics {
    pub(crate) discovery: String,
    pub(crate) availability: String,
    pub(crate) state: String,
}

impl Topics {
    fn for_slug(slug: &str) -> Self {
        Self {
            discovery: format!("{DISCOVERY_PREFIX}/device/{TOPIC_PREFIX}_{slug}/config"),
            availability: format!("{TOPIC_PREFIX}/{slug}/availability"),
            state: format!("{TOPIC_PREFIX}/{slug}/activity/state"),
        }
    }
}

#[derive(Serialize)]
struct DiscoveryPayload<'a> {
    dev: DeviceInfo<'a>,
    o: OriginInfo<'a>,
    availability: [AvailabilityEntry<'a>; 1],
    cmps: Components<'a>,
}

#[derive(Serialize)]
struct DeviceInfo<'a> {
    ids: [String; 1],
    name: String,
    mdl: &'a str,
    sw: &'a str,
}

#[derive(Serialize)]
struct OriginInfo<'a> {
    name: &'a str,
    sw: &'a str,
}

#[derive(Serialize)]
struct AvailabilityEntry<'a> {
    t: &'a str,
    pl_avail: &'a str,
    pl_not_avail: &'a str,
}

#[derive(Serialize)]
struct Components<'a> {
    activity: ActivityComponent<'a>,
}

#[derive(Serialize)]
struct ActivityComponent<'a> {
    p: &'a str,
    name: &'a str,
    default_entity_id: String,
    uniq_id: String,
    ic: &'a str,
    stat_t: &'a str,
    pl_on: &'a str,
    pl_off: &'a str,
}

fn parse_host_name(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("host-name must not be empty".to_string());
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("host-name must match ^[a-z0-9-]+$".to_string());
    }
    Ok(value.to_string())
}

fn ha_slug(host_name: &str) -> String {
    host_name.replace('-', "_")
}

fn client_id(host_name: &str) -> String {
    format!("laptop-activity-{host_name}")
}

fn device_display_name(host_name: &str) -> String {
    let mut chars = host_name.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(host_name.len());
    out.push(first.to_ascii_uppercase());
    out.push_str(chars.as_str());
    out
}

pub(crate) fn read_password_file(path: impl AsRef<Path>) -> anyhow::Result<SecretString> {
    let path = path.as_ref();
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read password file {}", path.display()))?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        anyhow::bail!("password file {} is empty", path.display());
    }
    Ok(SecretString(trimmed.to_string()))
}

fn build_discovery_payload(host_name: &str, topics: &Topics) -> anyhow::Result<String> {
    let slug = ha_slug(host_name);
    let device_id = format!("{TOPIC_PREFIX}_{slug}");
    let payload = DiscoveryPayload {
        dev: DeviceInfo {
            ids: [device_id.clone()],
            name: device_display_name(host_name),
            mdl: "NixOS COSMIC Laptop",
            sw: env!("CARGO_PKG_VERSION"),
        },
        o: OriginInfo {
            name: "laptop-activity",
            sw: env!("CARGO_PKG_VERSION"),
        },
        availability: [AvailabilityEntry {
            t: &topics.availability,
            pl_avail: PAYLOAD_ONLINE,
            pl_not_avail: PAYLOAD_OFFLINE,
        }],
        cmps: Components {
            activity: ActivityComponent {
                p: "binary_sensor",
                name: "Activity",
                default_entity_id: format!("binary_sensor.{slug}_activity"),
                uniq_id: format!("{device_id}_activity"),
                ic: "mdi:laptop",
                stat_t: &topics.state,
                pl_on: PAYLOAD_ON,
                pl_off: PAYLOAD_OFF,
            },
        },
    };
    serde_json::to_string(&payload).context("failed to serialize discovery payload")
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_timer(UtcTime::rfc_3339())
        .with_writer(std::io::stderr)
        .init();
}

fn format_utc_rfc3339() -> String {
    let mut buf = String::new();
    let timer = UtcTime::rfc_3339();
    let _ = timer.format_time(&mut Writer::new(&mut buf));
    buf
}

async fn wait_wake_grace(wake_grace: &mut Option<Pin<Box<Sleep>>>) {
    match wake_grace.as_mut() {
        Some(sleep) => sleep.await,
        None => std::future::pending().await,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing();

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "fatal error");
            ExitCode::FAILURE
        }
    }
}

enum StartupOutcome {
    Ready,
    NoCompositor,
}

async fn await_wayland_startup(
    startup_rx: tokio::sync::oneshot::Receiver<Result<(), WaylandStartupError>>,
) -> anyhow::Result<StartupOutcome> {
    match startup_rx.await {
        Ok(Ok(())) => Ok(StartupOutcome::Ready),
        Ok(Err(WaylandStartupError::NoCompositor)) => {
            tracing::warn!("no Wayland compositor found; exiting cleanly");
            Ok(StartupOutcome::NoCompositor)
        }
        Ok(Err(WaylandStartupError::Fatal(err))) => Err(err),
        Err(_) => anyhow::bail!("Wayland startup channel closed unexpectedly"),
    }
}

fn logind_exit_error(
    join_res: Result<anyhow::Result<()>, tokio::task::JoinError>,
) -> anyhow::Error {
    match join_res {
        Ok(Err(err)) => err,
        Ok(Ok(())) => anyhow::anyhow!("logind task exited unexpectedly"),
        Err(err) => anyhow::Error::new(err).context("logind task panicked"),
    }
}

fn apply_actions(
    actions: Vec<Action>,
    mqtt: &mut MqttRunner,
    wake_grace: &mut Option<Pin<Box<Sleep>>>,
) -> ControlFlow<()> {
    for action in actions {
        match action {
            Action::ConnectMqtt => mqtt.connect(),
            Action::DisconnectMqtt => mqtt.disconnect(),
            Action::PublishConnectBurst { is_active } => {
                mqtt.send(MqttCommand::PublishConnectBurst { is_active });
            }
            Action::PublishState { is_active } => {
                mqtt.send(MqttCommand::PublishState { is_active });
            }
            Action::StartWakeGrace => {
                tracing::info!(secs = WAKE_GRACE_SECS, "StartWakeGrace");
                *wake_grace = Some(Box::pin(tokio::time::sleep_until(
                    Instant::now() + Duration::from_secs(WAKE_GRACE_SECS),
                )));
            }
            Action::CancelWakeGrace => {
                tracing::info!("CancelWakeGrace");
                *wake_grace = None;
            }
            Action::ExitZero => return ControlFlow::Break(()),
        }
    }
    ControlFlow::Continue(())
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let slug = ha_slug(&cli.host_name);
    let topics = Topics::for_slug(&slug);
    let discovery_payload = build_discovery_payload(&cli.host_name, &topics)?;

    if cli.dry_run {
        return run_dry(cli.idle_timeout_secs, &topics.discovery, &discovery_payload).await;
    }

    let password_file = cli
        .password_file
        .context("--password-file is required unless --dry-run is set")?;

    let (wayland_tx, mut wayland_rx) = mpsc::channel(32);
    let (startup_rx, wayland_thread) = wayland::spawn(cli.idle_timeout_secs, wayland_tx);
    match await_wayland_startup(startup_rx).await {
        Ok(StartupOutcome::Ready) => {}
        Ok(StartupOutcome::NoCompositor) => {
            wayland::join_thread(wayland_thread);
            return Ok(());
        }
        Err(err) => {
            wayland::join_thread(wayland_thread);
            return Err(err);
        }
    }

    let (logind_tx, mut logind_rx) = mpsc::channel(16);
    let mut logind_task = tokio::spawn(logind::run(logind_tx));

    let (mqtt_tx, mut mqtt_rx) = mpsc::channel(16);
    let mut mqtt = MqttRunner::new(
        MqttConfig {
            client_id: client_id(&cli.host_name),
            broker_host: cli.broker_host,
            password_file,
            topics,
            discovery_payload,
        },
        mqtt_tx,
    );

    let mut sm = ActivityStateMachine::new();
    mqtt.connect();

    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;
    let mut wake_grace: Option<Pin<Box<Sleep>>> = None;

    let mut wayland_thread = Some(wayland_thread);
    loop {
        let event = tokio::select! {
            wayland_ev = wayland_rx.recv() => match wayland_ev {
                Some(WaylandEvent::Idled) => Event::WaylandIdled,
                Some(WaylandEvent::Resumed) => Event::WaylandResumed,
                Some(WaylandEvent::Disconnected) => {
                    if let Some(handle) = wayland_thread.take() {
                        wayland::join_thread(handle);
                    }
                    Event::WaylandDisconnected
                }
                None => {
                    if let Some(handle) = wayland_thread.take() {
                        wayland::join_thread(handle);
                    }
                    mqtt.disconnect();
                    logind_task.abort();
                    anyhow::bail!("Wayland event thread exited unexpectedly");
                }
            },
            sleeping = logind_rx.recv() => if let Some(sleeping) = sleeping {
                tracing::info!(sleeping, "PrepareForSleep");
                Event::PrepareForSleep(sleeping)
            } else {
                mqtt.disconnect();
                return Err(logind_exit_error(logind_task.await));
            },
            join_res = &mut logind_task => {
                mqtt.disconnect();
                return Err(logind_exit_error(join_res));
            },
            mqtt_ev = mqtt_rx.recv() => match mqtt_ev {
                Some(ev) if ev.generation == mqtt.generation() => match ev.kind {
                    MqttEventKind::Connected => Event::MqttConnected,
                    MqttEventKind::Disconnected => Event::MqttDisconnected,
                },
                Some(_) => continue,
                None => {
                    logind_task.abort();
                    anyhow::bail!("MQTT event channel closed unexpectedly");
                }
            },
            () = wait_wake_grace(&mut wake_grace) => {
                wake_grace = None;
                tracing::info!("WakeGraceElapsed");
                Event::WakeGraceElapsed
            },
            _ = sigterm.recv() => Event::SigTerm,
            _ = sigint.recv() => Event::SigTerm,
        };

        if apply_actions(sm.handle(event), &mut mqtt, &mut wake_grace).is_break() {
            logind_task.abort();
            return Ok(());
        }
    }
}

async fn run_dry(
    idle_timeout_secs: u32,
    discovery_topic: &str,
    discovery_payload: &str,
) -> anyhow::Result<()> {
    println!("{discovery_topic}");
    println!("{discovery_payload}");

    let (wayland_tx, mut wayland_rx) = mpsc::channel(32);
    let (startup_rx, wayland_thread) = wayland::spawn(idle_timeout_secs, wayland_tx);
    match await_wayland_startup(startup_rx).await {
        Ok(StartupOutcome::Ready) => {}
        Ok(StartupOutcome::NoCompositor) => {
            wayland::join_thread(wayland_thread);
            return Ok(());
        }
        Err(err) => {
            wayland::join_thread(wayland_thread);
            return Err(err);
        }
    }

    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;

    loop {
        tokio::select! {
            wayland_ev = wayland_rx.recv() => match wayland_ev {
                Some(WaylandEvent::Idled) => println!("{} idled", format_utc_rfc3339()),
                Some(WaylandEvent::Resumed) => println!("{} resumed", format_utc_rfc3339()),
                Some(WaylandEvent::Disconnected) => {
                    wayland::join_thread(wayland_thread);
                    return Ok(());
                }
                None => {
                    wayland::join_thread(wayland_thread);
                    anyhow::bail!("Wayland event thread exited unexpectedly");
                }
            },
            _ = sigterm.recv() => return Ok(()),
            _ = sigint.recv() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use serde_json::{Value, json};
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn host_name_validation_and_slug_normalization() {
        assert_eq!(parse_host_name("azalea").unwrap(), "azalea");
        assert_eq!(parse_host_name("my-laptop-2").unwrap(), "my-laptop-2");
        assert_eq!(ha_slug("my-laptop-2"), "my_laptop_2");

        for bad in ["", "Azalea", "my_laptop", "my laptop", "a/b", "a.b"] {
            assert!(parse_host_name(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn idle_timeout_boundaries() {
        for bad in ["9", "86401"] {
            assert!(
                Cli::try_parse_from([
                    "laptop-activity",
                    "--host-name",
                    "azalea",
                    "--dry-run",
                    "--idle-timeout-secs",
                    bad,
                ])
                .is_err(),
                "expected error for idle-timeout-secs={bad}"
            );
        }

        for good in ["10", "86400"] {
            let cli = Cli::try_parse_from([
                "laptop-activity",
                "--host-name",
                "azalea",
                "--dry-run",
                "--idle-timeout-secs",
                good,
            ])
            .unwrap();
            assert_eq!(cli.idle_timeout_secs, good.parse::<u32>().unwrap());
        }
    }

    #[test]
    fn dry_run_skips_password_file_requirement() {
        assert!(Cli::try_parse_from(["laptop-activity", "--host-name", "azalea"]).is_err());
        let cli =
            Cli::try_parse_from(["laptop-activity", "--host-name", "azalea", "--dry-run"]).unwrap();
        assert!(cli.dry_run);
        assert!(cli.password_file.is_none());
    }

    #[test]
    fn device_name_uppercases_only_leading_ascii_letter() {
        assert_eq!(device_display_name("azalea"), "Azalea");
        assert_eq!(device_display_name("42abc"), "42abc");
        assert_eq!(device_display_name("my-laptop"), "My-laptop");
    }

    #[test]
    fn password_file_trims_rejects_empty_and_redacts_debug() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "  super-secret-value  ").unwrap();
        let secret = read_password_file(file.path()).unwrap();
        assert_eq!(secret.expose_secret(), "super-secret-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");

        let mut empty = NamedTempFile::new().unwrap();
        writeln!(empty, "   \n\t ").unwrap();
        let err = read_password_file(empty.path()).unwrap_err();
        assert!(err.to_string().contains("empty"));

        let missing = file.path().with_file_name("does-not-exist-laptop-activity");
        assert!(read_password_file(&missing).is_err());
    }

    #[test]
    fn discovery_payload_matches_golden_schema() {
        let topics = Topics::for_slug(&ha_slug("azalea"));
        assert_eq!(
            topics.discovery,
            "homeassistant/device/laptop_activity_azalea/config"
        );
        let actual: Value =
            serde_json::from_str(&build_discovery_payload("azalea", &topics).unwrap()).unwrap();
        let expected = json!({
            "dev": {
                "ids": ["laptop_activity_azalea"],
                "name": "Azalea",
                "mdl": "NixOS COSMIC Laptop",
                "sw": "0.1.0"
            },
            "o": {
                "name": "laptop-activity",
                "sw": "0.1.0"
            },
            "availability": [{
                "t": "laptop_activity/azalea/availability",
                "pl_avail": "online",
                "pl_not_avail": "offline"
            }],
            "cmps": {
                "activity": {
                    "p": "binary_sensor",
                    "name": "Activity",
                    "default_entity_id": "binary_sensor.azalea_activity",
                    "uniq_id": "laptop_activity_azalea_activity",
                    "ic": "mdi:laptop",
                    "stat_t": "laptop_activity/azalea/activity/state",
                    "pl_on": "ON",
                    "pl_off": "OFF"
                }
            }
        });
        assert_eq!(actual, expected);
        assert_eq!(
            actual["cmps"]["activity"]["default_entity_id"],
            "binary_sensor.azalea_activity"
        );
        assert!(actual["cmps"]["activity"].get("object_id").is_none());
        assert!(actual["dev"].get("mf").is_none());
    }

    #[test]
    fn format_utc_rfc3339_ends_with_z() {
        let ts = format_utc_rfc3339();
        assert_ne!(ts, "");
        assert!(
            ts.ends_with('Z'),
            "expected UTC RFC3339 timestamp, got {ts}"
        );
    }
}
