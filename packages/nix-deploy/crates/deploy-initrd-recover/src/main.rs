//! Stage-1 `systemd`-initrd Btrfs state recovery entrypoint.
//!
//! Always exits with status `0` so recovery faults never block boot or trigger an emergency shell.

use std::fs::OpenOptions;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use deploy_recovery::INITRD_RECOVERY_VERSION;

#[derive(Debug, Parser)]
#[command(
    name = "deploy-initrd-recover",
    about = "Stage-1 initrd Btrfs state recovery tool"
)]
struct Args {
    /// Block device holding the Btrfs filesystem (required outside `--mount-point` mode).
    #[arg(long, required_unless_present = "mount_point")]
    btrfs_device: Option<PathBuf>,

    /// Existing mount point of the Btrfs top-level (`subvolid=5`) for testing.
    #[arg(long)]
    mount_point: Option<PathBuf>,

    /// Kernel log sink for Stage-1 recovery messages.
    #[arg(long, default_value = "/dev/kmsg")]
    kmsg_path: PathBuf,

    /// Optional path to the `plymouth` binary for splash status updates.
    #[arg(long)]
    plymouth_bin: Option<PathBuf>,
}

fn log_message(kmsg_path: &Path, msg: &str) {
    eprintln!("deploy-initrd-recover: {msg}");
    if let Ok(mut file) = OpenOptions::new().write(true).open(kmsg_path) {
        let _ = writeln!(file, "deploy-initrd-recover: {msg}");
    }
}

fn run(args: &Args) {
    let target = args
        .mount_point
        .as_deref()
        .or(args.btrfs_device.as_deref())
        .map_or_else(|| "<unset>".to_owned(), |p| p.display().to_string());
    log_message(
        &args.kmsg_path,
        &format!(
            "protocol v{INITRD_RECOVERY_VERSION} CLI stub invoked for {target}; no Btrfs actions performed"
        ),
    );
}

fn main() -> ExitCode {
    let args = Args::parse();
    if catch_unwind(AssertUnwindSafe(|| run(&args))).is_err() {
        log_message(&args.kmsg_path, "fail-open panic caught");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_requires_device_or_mount_point() {
        assert!(Args::try_parse_from(["deploy-initrd-recover"]).is_err());

        let dev = Args::try_parse_from([
            "deploy-initrd-recover",
            "--btrfs-device",
            "/dev/disk/by-partlabel/disk-main-btrfs",
        ])
        .expect("parse with btrfs-device");
        assert_eq!(dev.kmsg_path, PathBuf::from("/dev/kmsg"));
        assert!(dev.mount_point.is_none());
        assert!(dev.plymouth_bin.is_none());

        let mount = Args::try_parse_from([
            "deploy-initrd-recover",
            "--mount-point",
            "/tmp/mnt",
            "--kmsg-path",
            "/tmp/kmsg",
            "--plymouth-bin",
            "/bin/plymouth",
        ])
        .expect("parse with mount-point");
        assert_eq!(mount.mount_point, Some(PathBuf::from("/tmp/mnt")));
        assert_eq!(mount.kmsg_path, PathBuf::from("/tmp/kmsg"));
        assert_eq!(mount.plymouth_bin, Some(PathBuf::from("/bin/plymouth")));
    }
}
