//! Operator and Hydra `RunCommand` CLI (`deploy`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::keys::{encode_secret_key, generate_keypair};
use deploy_protocol::{ControlEvent, ControlRequest};
use deploy_server::format::{detect_runlog_uuid, short_store_hash};
use deploy_server::notify::read_bounded_hydra_json_file;
use tokio::net::UnixStream;

const DEFAULT_CONTROL_SOCKET: &str = "/run/hydra-deploy/control.sock";

#[derive(Debug, Parser)]
#[command(name = "deploy", about = "Operate the Iroh NixOS deployment hub")]
struct Cli {
    #[arg(long, global = true, default_value = DEFAULT_CONTROL_SOCKET)]
    control_socket: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Dispatch deployments from a Hydra `RunCommand` hook.
    Notify {
        #[arg(long)]
        hydra_json: Option<PathBuf>,
        #[arg(long)]
        runlog_uuid: Option<String>,
    },
    /// Show fleet online status, path quality, and latest deployments.
    Status,
    /// Force-retry the latest deployment for a host.
    Retry { host: String },
    /// Trigger rollback to the previous NixOS generation on a host.
    Rollback { host: String },
    /// Print (or follow) deployment switch logs for a host.
    Logs {
        host: String,
        #[arg(long)]
        deployment_id: Option<u64>,
        #[arg(short, long)]
        follow: bool,
    },
    /// Generate Ed25519 Iroh secret keys and print declarative `EndpointIds`.
    Keygen {
        /// Comma-separated hostnames (e.g. `carbon,nephele,azalea,dahlia,sakura`).
        #[arg(long, value_delimiter = ',')]
        hosts: Vec<String>,
        /// Optional output directory for `<name>.key` files (prints secret hex when omitted).
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Also generate a `server` identity for `deploy-server`.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        include_server: bool,
    },
}

fn run_keygen(
    hosts: &[String],
    include_server: bool,
    out_dir: Option<&Path>,
) -> anyhow::Result<ExitCode> {
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    if include_server && seen.insert("server".to_owned()) {
        names.push("server".to_owned());
    }
    for host in hosts {
        if !deploy_protocol::is_safe_host(host) {
            anyhow::bail!("invalid host name for keygen: {host:?}");
        }
        if seen.insert(host.clone()) {
            names.push(host.clone());
        }
    }

    if let Some(dir) = out_dir {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .with_context(|| format!("create output dir {}", dir.display()))?;
    }

    println!(
        "# Add secret keys to sops (`deploy.irohKeys.<name>`) and EndpointIds to host configs:"
    );
    for name in names {
        let (secret, id) = generate_keypair();
        let hex_key = encode_secret_key(&secret);
        if let Some(dir) = out_dir {
            let key_path = dir.join(format!("{name}.key"));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&key_path)
                .with_context(|| format!("create {}", key_path.display()))?;
            file.write_all(format!("{hex_key}\n").as_bytes())
                .with_context(|| format!("write {}", key_path.display()))?;
            println!(
                "{name}: endpointId = \"{id}\"  (secret written to {})",
                key_path.display()
            );
        } else {
            println!("{name}:");
            println!("  endpointId: {id}");
            println!("  secretKey:  {hex_key}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn connect_with_retry(socket: &Path, retry_transient: bool) -> anyhow::Result<UnixStream> {
    let attempts = if retry_transient { 15 } else { 1 };
    let mut last_err = None;
    for attempt in 0..attempts {
        match UnixStream::connect(socket).await {
            Ok(stream) => return Ok(stream),
            Err(err)
                if retry_transient
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                    && attempt + 1 < attempts =>
            {
                last_err = Some(err);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("connect to control socket {}", socket.display()));
            }
        }
    }
    Err(last_err.map_or_else(
        || anyhow::anyhow!("control socket unavailable"),
        anyhow::Error::from,
    ))
    .with_context(|| format!("connect to control socket {}", socket.display()))
}

async fn send_request(
    socket: &Path,
    req: &ControlRequest,
    retry_connect: bool,
) -> anyhow::Result<ExitCode> {
    let mut stream = connect_with_retry(socket, retry_connect).await?;
    write_frame(&mut stream, req)
        .await
        .context("send control request")?;
    loop {
        let Some(event) = read_frame::<_, ControlEvent>(&mut stream)
            .await
            .context("read control event")?
        else {
            anyhow::bail!("control connection closed before completion");
        };
        match event {
            ControlEvent::LogLine { stderr, line } => {
                if stderr {
                    eprintln!("{line}");
                } else {
                    println!("{line}");
                }
            }
            ControlEvent::LogChunk { text } => {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
            ControlEvent::StatusSnapshot { hosts } => {
                println!(
                    "{:<12} {:<8} {:<8} {:<10} {:<10} PHASE",
                    "HOST", "LINK", "PATH", "CURRENT", "LATEST"
                );
                for h in hosts {
                    let cur = h
                        .current_system
                        .as_deref()
                        .map_or_else(|| "—".to_owned(), short_store_hash);
                    let dep = h
                        .latest_deployment_id
                        .map_or_else(|| "—".to_owned(), |id| format!("#{id}"));
                    let phase = h.phase.map_or("—", deploy_protocol::DeployPhase::as_str);
                    let mut extra = Vec::new();
                    if let Some(reason) = h.peer_hold_reason.as_deref().filter(|s| !s.is_empty()) {
                        extra.push(format!("hold={reason}"));
                    }
                    if let Some(snap) = h.forensic_snapshot.as_deref().filter(|s| !s.is_empty()) {
                        extra.push(format!("forensic={snap}"));
                    }
                    let suffix = if extra.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", extra.join("; "))
                    };
                    println!(
                        "{:<12} {:<8} {:<8} {:<10} {:<10} {phase}{suffix}",
                        h.host,
                        if h.online { "online" } else { "offline" },
                        h.path_kind.as_str(),
                        cur,
                        dep
                    );
                }
            }
            ControlEvent::Done { exit_code } => {
                return Ok(if exit_code == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                });
            }
            ControlEvent::Error { message } => {
                eprintln!("error: {message}");
                return Ok(ExitCode::FAILURE);
            }
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Keygen {
            hosts,
            out_dir,
            include_server,
        } => run_keygen(&hosts, include_server, out_dir.as_deref()),
        Commands::Notify {
            hydra_json,
            runlog_uuid,
        } => {
            let path = hydra_json.or_else(|| {
                std::env::var_os("HYDRA_JSON")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            });
            let Some(hydra_json_path) = path else {
                eprintln!("deploy notify: HYDRA_JSON or --hydra-json is required");
                return ExitCode::FAILURE;
            };
            let hydra_json = match read_bounded_hydra_json_file(&hydra_json_path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!("error: {err:#}");
                    return ExitCode::FAILURE;
                }
            };
            let uuid = runlog_uuid.or_else(|| detect_runlog_uuid(Path::new("/proc/self/fd/1")));
            send_request(
                &cli.control_socket,
                &ControlRequest::Notify {
                    hydra_json,
                    runlog_uuid: uuid,
                },
                true,
            )
            .await
        }
        Commands::Status => send_request(&cli.control_socket, &ControlRequest::Status, false).await,
        Commands::Retry { host } => {
            send_request(&cli.control_socket, &ControlRequest::Retry { host }, false).await
        }
        Commands::Rollback { host } => {
            send_request(
                &cli.control_socket,
                &ControlRequest::Rollback { host },
                false,
            )
            .await
        }
        Commands::Logs {
            host,
            deployment_id,
            follow,
        } => {
            send_request(
                &cli.control_socket,
                &ControlRequest::Logs {
                    host,
                    deployment_id,
                    follow,
                },
                false,
            )
            .await
        }
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
