use std::{num::NonZeroUsize, os::unix::fs::PermissionsExt, path::Path};

use esphome_builder::{
    build::{RunConfig, hash_device_inputs, run},
    publish::{FIRMWARE_FILENAME, MANIFEST_FILENAME, VERSION_FILENAME, md5_file},
    types::{
        BaseUrl, ChipFamily, DeviceName, DeviceSpec, FirmwareVersion, FleetSecrets, Manifest,
        TargetSelection, UrlToken,
    },
};
use tempfile::TempDir;

struct Fixture {
    _root: TempDir,
    config_dir: std::path::PathBuf,
    secrets_file: std::path::PathBuf,
    token_file: std::path::PathBuf,
    output_dir: std::path::PathBuf,
    work_dir: std::path::PathBuf,
    ca_cert: std::path::PathBuf,
    emporia_dir: std::path::PathBuf,
    stub_esphome: std::path::PathBuf,
    call_log: std::path::PathBuf,
}

impl Fixture {
    fn new(token: &str) -> Self {
        let root = TempDir::new().unwrap();
        let config_dir = root.path().join("config");
        std::fs::create_dir_all(config_dir.join("common")).unwrap();
        std::fs::write(
            config_dir.join("garage-door.yaml"),
            "esphome:\n  name: garage-door\n",
        )
        .unwrap();
        std::fs::write(
            config_dir.join("rack-sensor.yaml"),
            "esphome:\n  name: rack-sensor\n",
        )
        .unwrap();
        std::fs::write(config_dir.join("common/base.yaml"), "logger:\n").unwrap();

        let secrets_file = root.path().join("secrets.json");
        std::fs::write(
            &secrets_file,
            r#"{"api_encryption_key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","wifi_ssid":"0123"}"#,
        )
        .unwrap();

        let token_file = root.path().join("token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();

        let ca_cert = root.path().join("ca.pem");
        std::fs::write(
            &ca_cert,
            "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        let emporia_dir = root.path().join("emporia-components");
        std::fs::create_dir_all(&emporia_dir).unwrap();

        let call_log = root.path().join("calls.log");
        let stub_esphome = write_stub_esphome(root.path(), &call_log);

        Self {
            output_dir: root.path().join("out"),
            work_dir: root.path().join("work"),
            _root: root,
            config_dir,
            secrets_file,
            token_file,
            ca_cert,
            emporia_dir,
            stub_esphome,
            call_log,
        }
    }

    fn run_config(&self, selection: TargetSelection, toolchain_id: &str) -> RunConfig {
        RunConfig {
            config_dir: self.config_dir.clone(),
            secrets_file: self.secrets_file.clone(),
            token_file: self.token_file.clone(),
            base_url: "https://esphome.lan.example.test:8443/".parse().unwrap(),
            output_dir: self.output_dir.clone(),
            work_dir: self.work_dir.clone(),
            esphome_bin: self.stub_esphome.clone(),
            ca_cert_path: self.ca_cert.clone(),
            emporia_vue_components_dir: self.emporia_dir.clone(),
            toolchain_id: toolchain_id.to_owned(),
            selection,
            jobs: NonZeroUsize::new(2),
        }
    }
}

fn write_stub_esphome(root: &Path, call_log: &Path) -> std::path::PathBuf {
    let stub_esphome = root.join("stub-esphome");
    let script = format!(
        r#"#!/bin/sh
set -eu
fw_ver=""
ca=""
emporia=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -s)
      key="$2"
      val="$3"
      shift 3
      case "$key" in
        firmware_version) fw_ver="$val" ;;
        ca_cert_path) ca="$val" ;;
        emporia_vue_components_dir) emporia="$val" ;;
      esac
      ;;
    compile)
      cfg="$2"
      break
      ;;
    *)
      shift
      ;;
  esac
done

cfg_dir="$(dirname "$cfg")"
cfg_name="$(basename "$cfg")"
stem="${{cfg_name%.yaml}}"

test -f "$cfg_dir/$ca"
test -L "$cfg_dir/$emporia"
test -f "$cfg_dir/secrets.yaml"
mode="$(stat -c '%a' "$cfg_dir/secrets.yaml")"
test "$mode" = "600"

printf '%s|%s|%s|%s\n' "$stem" "$fw_ver" "$SOURCE_DATE_EPOCH" "$(cat "$cfg_dir/secrets.yaml")" >> "{call_log}"

build_root="$ESPHOME_DATA_DIR/build/$stem"
mkdir -p "$build_root/build" "$ESPHOME_DATA_DIR/storage"
printf 'BIN-%s-%s' "$stem" "$fw_ver" > "$build_root/build/firmware.ota.bin"

platform="ESP32"
if [ "$stem" = "garage-door" ]; then
  platform="ESP32C6"
fi

cat > "$ESPHOME_DATA_DIR/storage/$cfg_name.json" <<JSON
{{
  "name": "$stem",
  "friendly_name": "Friendly $stem",
  "esphome_version": "2026.12.1",
  "esp_platform": "$platform",
  "build_path": "$build_root"
}}
JSON
"#,
        call_log = call_log.display()
    );
    std::fs::write(&stub_esphome, script).unwrap();
    std::fs::set_permissions(&stub_esphome, std::fs::Permissions::from_mode(0o755)).unwrap();
    stub_esphome
}

fn mode_bits(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn url_token_validates_and_redacts_debug() {
    let secret = "super-secret-token_123";
    let token: UrlToken = secret.parse().unwrap();
    assert_eq!(format!("{token:?}"), "UrlToken([REDACTED])");
    assert!(!format!("{token:?}").contains(secret));

    for bad in ["", "bad/token", "bad..token", "bad token", "bad.token"] {
        let err = bad.parse::<UrlToken>().unwrap_err().to_string();
        if !bad.is_empty() {
            assert!(!err.contains(bad), "error leaked token input: {err}");
        }
    }
}

#[test]
fn device_name_rejects_unsafe_values() {
    assert!("garage-door".parse::<DeviceName>().is_ok());
    for bad in ["", "secrets", ".", "..", ".hidden", "a/b", "a\\b"] {
        assert!(
            bad.parse::<DeviceName>().is_err(),
            "expected error for {bad:?}"
        );
    }
}

#[test]
fn fleet_secrets_redacts_debug_and_rejects_invalid_json() {
    let secrets = FleetSecrets::from_json(r#"{"wifi_password":"hunter2","flag":"true"}"#).unwrap();
    let dbg = format!("{secrets:?}");
    assert!(!dbg.contains("hunter2"));
    assert!(!dbg.contains("wifi_password"));
    assert_eq!(
        String::from_utf8(secrets.to_device_json(None).unwrap()).unwrap(),
        r#"{"flag":"true","wifi_password":"hunter2"}"#
    );

    assert!(FleetSecrets::from_json("{}").is_err());
    assert!(FleetSecrets::from_json(r#"{"port":8443}"#).is_err());
    assert!(FleetSecrets::from_json(r#"{"firmware_manifest_url":"https://x"}"#).is_err());
    assert!("ftp://example.test".parse::<BaseUrl>().is_err());
    assert!("https://user:pass@example.test".parse::<BaseUrl>().is_err());
    assert!("https://example.test?a=1".parse::<BaseUrl>().is_err());
    assert_eq!(
        "https://esphome.lan.example.test:8443/"
            .parse::<BaseUrl>()
            .unwrap()
            .as_str(),
        "https://esphome.lan.example.test:8443"
    );
}

#[test]
fn chip_family_parses_sidecar_and_serializes_friendly() {
    assert_eq!(
        ChipFamily::from_esp_platform("ESP32C6").unwrap(),
        ChipFamily::Esp32C6
    );
    assert_eq!(
        serde_json::to_string(&ChipFamily::Esp32C6).unwrap(),
        "\"ESP32-C6\""
    );
    assert_eq!(
        serde_json::to_string(&ChipFamily::Esp32).unwrap(),
        "\"ESP32\""
    );
    assert!(ChipFamily::from_esp_platform("ESP8266").is_err());
}

#[test]
fn firmware_version_round_trips_and_hashes_inputs() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("common")).unwrap();
    let cfg = dir.path().join("node.yaml");
    std::fs::write(&cfg, "esphome:\n  name: node\n").unwrap();
    std::fs::write(dir.path().join("common/base.yaml"), "a: 1\n").unwrap();

    let spec = DeviceSpec {
        name: "node".parse().unwrap(),
        config_file: cfg,
    };
    let secrets = FleetSecrets::from_json(r#"{"k":"v1"}"#).unwrap();
    let token: UrlToken = "tok_1".parse().unwrap();
    let base: BaseUrl = "https://esphome.lan.example.test:8443".parse().unwrap();
    let url1 = token.manifest_url(&base, &spec.name);
    let v1 = hash_device_inputs(dir.path(), &spec, "tc-1", &secrets, &url1).unwrap();
    let v1_repeat = hash_device_inputs(dir.path(), &spec, "tc-1", &secrets, &url1).unwrap();
    assert_eq!(v1, v1_repeat);
    assert_eq!(v1.to_string().parse::<FirmwareVersion>().unwrap(), v1);
    assert!((1_704_067_200..1_798_761_600).contains(&v1.source_date_epoch()));

    let v_tc = hash_device_inputs(dir.path(), &spec, "tc-2", &secrets, &url1).unwrap();
    assert_ne!(v1, v_tc);

    let secrets2 = FleetSecrets::from_json(r#"{"k":"v2"}"#).unwrap();
    let v_sec = hash_device_inputs(dir.path(), &spec, "tc-1", &secrets2, &url1).unwrap();
    assert_ne!(v1, v_sec);

    let token2: UrlToken = "tok_2".parse().unwrap();
    let url2 = token2.manifest_url(&base, &spec.name);
    let v_tok = hash_device_inputs(dir.path(), &spec, "tc-1", &secrets, &url2).unwrap();
    assert_ne!(v1, v_tok);

    std::fs::write(dir.path().join("common/base.yaml"), "a: 2\n").unwrap();
    let v_common = hash_device_inputs(dir.path(), &spec, "tc-1", &secrets, &url1).unwrap();
    assert_ne!(v1, v_common);

    assert!("sha-1234ABCD".parse::<FirmwareVersion>().is_err());
    assert!("12345678".parse::<FirmwareVersion>().is_err());
}

#[test]
fn build_publish_skip_and_prune_work_end_to_end() {
    let fixture = Fixture::new("tok_alpha");

    let first = run(&fixture.run_config(TargetSelection::All, "tc-1")).unwrap();
    assert_eq!(first.published.len(), 2);
    assert_eq!(first.skipped, [] as [DeviceName; 0]);

    let garage_dir = fixture.output_dir.join("tok_alpha/garage-door");
    assert_eq!(mode_bits(&fixture.output_dir.join("tok_alpha")), 0o750);
    assert_eq!(mode_bits(&garage_dir), 0o750);
    assert_eq!(mode_bits(&garage_dir.join(FIRMWARE_FILENAME)), 0o640);
    assert_eq!(mode_bits(&garage_dir.join(MANIFEST_FILENAME)), 0o640);
    assert_eq!(mode_bits(&garage_dir.join(VERSION_FILENAME)), 0o640);

    let manifest: Manifest =
        serde_json::from_str(&std::fs::read_to_string(garage_dir.join(MANIFEST_FILENAME)).unwrap())
            .unwrap();
    let version: FirmwareVersion = std::fs::read_to_string(garage_dir.join(VERSION_FILENAME))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(manifest.version, version);
    assert_eq!(manifest.name, "Friendly garage-door");
    assert_eq!(manifest.builds[0].chip_family, ChipFamily::Esp32C6);
    assert_eq!(manifest.builds[0].ota.path, FIRMWARE_FILENAME);
    assert_eq!(
        manifest.builds[0].ota.md5,
        md5_file(garage_dir.join(FIRMWARE_FILENAME)).unwrap()
    );

    let calls = std::fs::read_to_string(&fixture.call_log).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.contains(
        r#"{"api_encryption_key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","firmware_manifest_url":"https://esphome.lan.example.test:8443/tok_alpha/garage-door/manifest.json","wifi_ssid":"0123"}"#
    ));

    // Second run skips both devices without calling stub esphome.
    let second = run(&fixture.run_config(TargetSelection::All, "tc-1")).unwrap();
    assert_eq!(second.published, [] as [DeviceName; 0]);
    assert_eq!(second.skipped.len(), 2);
    assert_eq!(
        std::fs::read_to_string(&fixture.call_log)
            .unwrap()
            .lines()
            .count(),
        2
    );

    // Filtered run rebuilds only the requested device and does not prune siblings.
    std::fs::remove_file(fixture.config_dir.join("rack-sensor.yaml")).unwrap();
    let only = run(&fixture.run_config(
        TargetSelection::Only(vec!["garage-door".parse().unwrap()]),
        "tc-2",
    ))
    .unwrap();
    assert_eq!(only.published.len(), 1);
    assert!(fixture.output_dir.join("tok_alpha/rack-sensor").exists());

    // Full run after token rotation prunes both the old token directory and removed device.
    std::fs::write(&fixture.token_file, "tok_beta\n").unwrap();
    let rotated = run(&fixture.run_config(TargetSelection::All, "tc-2")).unwrap();
    assert_eq!(rotated.published.len(), 1);
    assert!(!fixture.output_dir.join("tok_alpha").exists());
    assert!(fixture.output_dir.join("tok_beta/garage-door").exists());
    assert!(!fixture.output_dir.join("tok_beta/rack-sensor").exists());
}
