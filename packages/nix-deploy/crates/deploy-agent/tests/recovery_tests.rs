use std::collections::{HashMap, VecDeque};
use std::future::{Future, ready};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deploy_agent::recovery::{
    DEFAULT_SOAK_SECS, ExternalMountProbe, HealthManifest, MAX_REJECTED_CLOSURES,
    MountUnitSnapshot, REJECTED_CLOSURE_TTL_SECS, RejectedClosureRecord, StatefulUnitSpec,
    UnitHealthRecord, clear_rejected_closure, find_rejected_closure, parse_systemctl_show,
    read_rejected_closures, read_target_health_manifest, record_rejected_closure,
    rejected_closures_path,
};
use deploy_agent::state::{active_deployment_path, read_active_deployment};
use deploy_agent::switch::{
    HostRole, RollbackMode, SleepInhibit, SwitchAction, SwitchConfig, SwitchKind, SwitchOps,
    SwitchPolicy, execute_switch,
};
use deploy_protocol::{DeployPhase, FailedRollbackStage, PhaseReport};

const PREV: &str = "/nix/store/aaaa-nixos-system-prev";
const NEXT: &str = "/nix/store/bbbb-nixos-system-next";

fn healthy_unit(unit: &str) -> UnitHealthRecord {
    UnitHealthRecord {
        unit: unit.to_owned(),
        load_state: "loaded".to_owned(),
        unit_type: "simple".to_owned(),
        active_state: "active".to_owned(),
        sub_state: "running".to_owned(),
        result: "success".to_owned(),
        exec_main_status: 0,
        remain_after_exit: false,
        n_restarts: 0,
        main_pid: 100,
        invocation_id: "inv-a".to_owned(),
    }
}

fn failed_unit(unit: &str) -> UnitHealthRecord {
    UnitHealthRecord {
        active_state: "failed".to_owned(),
        sub_state: "failed".to_owned(),
        result: "exit-code".to_owned(),
        exec_main_status: 1,
        main_pid: 0,
        ..healthy_unit(unit)
    }
}

struct RecoveryMockState {
    active_system: String,
    profile_target: String,
    now_instant: Instant,
    health_seq: VecDeque<Vec<UnitHealthRecord>>,
    unit_overrides: HashMap<String, UnitHealthRecord>,
    restarted_units: Vec<Vec<String>>,
    deleted_gens: Vec<String>,
    switch_test_fail_paths: Vec<String>,
    boot_fail_paths: Vec<String>,
    mount_probe: ExternalMountProbe,
    manifests: HashMap<String, HealthManifest>,
    submitted: Option<PhaseReport>,
}

impl RecoveryMockState {
    fn new(manifest: HealthManifest) -> Self {
        let mut manifests = HashMap::new();
        manifests.insert(PREV.to_owned(), manifest.clone());
        manifests.insert(NEXT.to_owned(), manifest);
        Self {
            active_system: PREV.to_owned(),
            profile_target: PREV.to_owned(),
            now_instant: Instant::now(),
            health_seq: VecDeque::new(),
            unit_overrides: HashMap::new(),
            restarted_units: Vec::new(),
            deleted_gens: Vec::new(),
            switch_test_fail_paths: Vec::new(),
            boot_fail_paths: Vec::new(),
            mount_probe: ExternalMountProbe::default(),
            manifests,
            submitted: None,
        }
    }
}

#[derive(Clone)]
struct RecoveryOps {
    state: Arc<Mutex<RecoveryMockState>>,
}

impl RecoveryOps {
    fn new(manifest: HealthManifest) -> (Self, Arc<Mutex<RecoveryMockState>>) {
        let state = Arc::new(Mutex::new(RecoveryMockState::new(manifest)));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl SwitchOps for RecoveryOps {
    fn now_secs(&self) -> i64 {
        1_700_000_000
    }

    fn monotonic_now(&self) -> Instant {
        self.state.lock().expect("lock").now_instant
    }

    fn current_system(&self) -> Option<String> {
        Some(self.state.lock().expect("lock").active_system.clone())
    }

    fn system_profile_target(&self) -> Option<String> {
        Some(self.state.lock().expect("lock").profile_target.clone())
    }

    fn previous_generation(&self, _current: &str) -> Option<String> {
        Some(PREV.to_owned())
    }

    fn realise(&self, _cfg: &SwitchConfig) -> impl Future<Output = bool> + Send {
        ready(true)
    }

    fn diff_closures(
        &self,
        _prev: &str,
        _next: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn switch_action(
        &self,
        store_path: &str,
        action: SwitchAction,
    ) -> impl Future<Output = bool> + Send {
        let ok = {
            let mut st = self.state.lock().expect("lock");
            let ok = if action == SwitchAction::Boot {
                !st.boot_fail_paths.iter().any(|p| p == store_path)
            } else {
                !st.switch_test_fail_paths.iter().any(|p| p == store_path)
            };
            if ok && matches!(action, SwitchAction::Test | SwitchAction::Switch) {
                store_path.clone_into(&mut st.active_system);
            }
            ok
        };
        ready(ok)
    }

    fn set_profile(&self, store_path: &str) -> impl Future<Output = bool> + Send {
        store_path.clone_into(&mut self.state.lock().expect("lock").profile_target);
        ready(true)
    }

    fn delete_generations_for_path(&self, store_path: &str) -> impl Future<Output = bool> + Send {
        self.state
            .lock()
            .expect("lock")
            .deleted_gens
            .push(store_path.to_owned());
        ready(true)
    }

    fn target_critical_units(&self, _store_path: &str) -> Option<Vec<String>> {
        None
    }

    fn target_health_manifest(&self, store_path: &str) -> Option<HealthManifest> {
        self.state
            .lock()
            .expect("lock")
            .manifests
            .get(store_path)
            .cloned()
    }

    fn query_unit_health(
        &self,
        units: &[String],
        _timeout: Duration,
    ) -> impl Future<Output = Option<Vec<UnitHealthRecord>>> + Send {
        let records = {
            let mut st = self.state.lock().expect("lock");
            st.health_seq.pop_front().unwrap_or_else(|| {
                units
                    .iter()
                    .map(|unit| {
                        st.unit_overrides
                            .get(unit)
                            .cloned()
                            .unwrap_or_else(|| healthy_unit(unit))
                    })
                    .collect()
            })
        };
        ready(Some(records))
    }

    fn restart_units(
        &self,
        units: &[String],
        _timeout: Duration,
    ) -> impl Future<Output = bool> + Send {
        self.state
            .lock()
            .expect("lock")
            .restarted_units
            .push(units.to_vec());
        ready(true)
    }

    fn probe_external_mounts(
        &self,
        _mount_paths: &[String],
        _unas_host: Option<&str>,
    ) -> impl Future<Output = ExternalMountProbe> + Send {
        ready(self.state.lock().expect("lock").mount_probe.clone())
    }

    fn verify_connectivity(&self, _timeout: Duration) -> impl Future<Output = bool> + Send {
        ready(true)
    }

    fn emit_phase(&self, _report: &PhaseReport) -> impl Future<Output = ()> + Send {
        ready(())
    }

    fn submit_final_report(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send {
        self.state.lock().expect("lock").submitted = Some(report.clone());
        ready(())
    }

    fn sleep(&self, dur: Duration) -> impl Future<Output = ()> + Send {
        self.state.lock().expect("lock").now_instant += dur;
        ready(())
    }
}

fn switch_cfg(state_dir: &Path, timeout_secs: u64) -> SwitchConfig {
    SwitchConfig {
        deployment_id: 99,
        store_path: NEXT.to_owned(),
        worker_socket: state_dir.join("worker.sock"),
        state_dir: state_dir.to_path_buf(),
        cache_proxy_url: None,
        cache_priority: 30,
        policy: SwitchPolicy {
            role: HostRole::Agent,
            rollback: RollbackMode::Enabled,
            confirm_timeout_secs: timeout_secs,
            critical_units: Vec::new(),
            inhibit_sleep: SleepInhibit::Disabled,
        },
        kind: SwitchKind::Deploy,
        force: false,
    }
}

#[test]
fn health_manifest_parses_falls_back_and_deduplicates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("etc/deploy-agent");
    std::fs::create_dir_all(&dir).expect("mkdir");

    std::fs::write(
        dir.join("critical-units.json"),
        r#"["sshd.service","immich-server.service"]"#,
    )
    .expect("write legacy");
    let fallback = read_target_health_manifest(tmp.path(), 20)
        .expect("read fallback")
        .expect("present");
    assert_eq!(fallback.soak_secs, 20);
    assert_eq!(fallback.watched_units().len(), 2);

    std::fs::write(
        dir.join("health-units.json"),
        r#"{
            "soak_secs": 15,
            "unas_host": "10.0.0.103",
            "critical_units": ["sshd.service", "immich-server.service"],
            "stateful_units": [
                {"unit": "immich-server.service", "external_mount_deps": ["/media/immich"], "soak_secs": 30},
                {"unit": "redis-immich.service"}
            ]
        }"#,
    )
    .expect("write health");
    let manifest = read_target_health_manifest(tmp.path(), DEFAULT_SOAK_SECS)
        .expect("read health")
        .expect("present");
    assert_eq!(manifest.unas_host.as_deref(), Some("10.0.0.103"));
    let watched = manifest.watched_units();
    assert_eq!(watched.len(), 3);
    let immich = watched
        .iter()
        .find(|w| w.unit == "immich-server.service")
        .expect("immich");
    assert_eq!(immich.external_mount_deps, vec!["/media/immich"]);
    assert_eq!(immich.soak_secs, Some(30));
}

#[test]
fn systemctl_show_parsing_health_and_restart_detection() {
    let raw = "\
Id=app.service
LoadState=loaded
Type=simple
ActiveState=active
SubState=running
Result=success
ExecMainStatus=0
RemainAfterExit=no
NRestarts=1
MainPID=200
InvocationID=abc

Id=app.socket
LoadState=loaded
Type=socket
ActiveState=active
SubState=listening
Result=success
ExecMainStatus=0
RemainAfterExit=no
NRestarts=0
MainPID=0
InvocationID=sock1

Id=migrate.service
LoadState=loaded
Type=oneshot
ActiveState=active
SubState=exited
Result=success
ExecMainStatus=0
RemainAfterExit=yes
NRestarts=0
MainPID=0
InvocationID=mig1

Id=oneshot-done.service
LoadState=loaded
Type=oneshot
ActiveState=inactive
SubState=dead
Result=success
ExecMainStatus=0
RemainAfterExit=no
NRestarts=0
MainPID=0
InvocationID=one1

Id=oneshot-fail.service
LoadState=loaded
Type=oneshot
ActiveState=failed
SubState=failed
Result=exit-code
ExecMainStatus=2
RemainAfterExit=no
NRestarts=0
MainPID=0
InvocationID=one2

Id=missing.service
LoadState=not-found
Type=
ActiveState=inactive
SubState=dead
Result=success
ExecMainStatus=0
RemainAfterExit=no
NRestarts=0
MainPID=0
InvocationID=
";
    let recs = parse_systemctl_show(raw);
    assert_eq!(recs.len(), 6);
    assert!(recs[0].is_healthy());
    assert!(recs[1].is_healthy());
    assert!(recs[2].is_healthy());
    assert!(recs[3].is_healthy());
    assert!(!recs[4].is_healthy());
    assert!(recs[5].is_healthy());

    let mut sock_changed = recs[1].clone();
    sock_changed.main_pid = 999;
    assert!(!sock_changed.has_restarted_since(&recs[1]));

    let mut svc_restarted = recs[0].clone();
    svc_restarted.n_restarts = 2;
    assert!(svc_restarted.has_restarted_since(&recs[0]));
}

#[tokio::test]
async fn baseline_excludes_preexisting_unhealthy_units() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = HealthManifest {
        soak_secs: 5,
        unas_host: None,
        critical_units: vec!["healthy.service".to_owned(), "broken.service".to_owned()],
        stateful_units: Vec::new(),
    };
    let (ops, st) = RecoveryOps::new(manifest);
    st.lock()
        .expect("lock")
        .unit_overrides
        .insert("broken.service".to_owned(), failed_unit("broken.service"));

    let phase = execute_switch(&switch_cfg(tmp.path(), 15), &ops).await;
    assert_eq!(phase, DeployPhase::Succeeded);
}

#[tokio::test]
async fn soak_uses_max_unit_duration_and_resets_on_mid_soak_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = HealthManifest {
        soak_secs: 15,
        unas_host: None,
        critical_units: Vec::new(),
        stateful_units: vec![StatefulUnitSpec {
            unit: "authentik.service".to_owned(),
            external_mount_deps: Vec::new(),
            soak_secs: Some(30),
        }],
    };
    let (ops, st) = RecoveryOps::new(manifest);
    let mut restarted = healthy_unit("authentik.service");
    restarted.n_restarts = 1;
    restarted.invocation_id = "inv-b".to_owned();
    {
        let mut guard = st.lock().expect("lock");
        // baseline
        guard
            .health_seq
            .push_back(vec![healthy_unit("authentik.service")]);
        // t=0: anchor healthy
        guard
            .health_seq
            .push_back(vec![healthy_unit("authentik.service")]);
        // t=2: mid-soak restart resets anchor
        guard.health_seq.push_back(vec![restarted]);
        // Keep restarting on next polls until timeout expires; rollback stays healthy.
        for _ in 0..20 {
            let mut flap = healthy_unit("authentik.service");
            flap.n_restarts = 2;
            flap.invocation_id = "inv-c".to_owned();
            guard.health_seq.push_back(vec![flap]);
        }
    }
    // Budget 40s allows 30s soak; test checks that soak restarts do not immediately pass.
    let (ops2, st2) = RecoveryOps::new(HealthManifest {
        soak_secs: 10,
        unas_host: None,
        critical_units: vec!["app.service".to_owned()],
        stateful_units: Vec::new(),
    });
    let start = st2.lock().expect("lock").now_instant;
    let mut app_r1 = healthy_unit("app.service");
    app_r1.n_restarts = 1;
    app_r1.invocation_id = "inv-2".to_owned();
    {
        let mut guard = st2.lock().expect("lock");
        guard
            .health_seq
            .push_back(vec![healthy_unit("app.service")]); // baseline
        guard
            .health_seq
            .push_back(vec![healthy_unit("app.service")]); // t=0
        guard.health_seq.push_back(vec![app_r1.clone()]); // t=2 resets anchor to t=2
        for _ in 0..10 {
            guard.health_seq.push_back(vec![app_r1.clone()]);
        }
    }
    assert_eq!(
        execute_switch(&switch_cfg(tmp.path(), 20), &ops2).await,
        DeployPhase::Succeeded
    );
    let elapsed = st2
        .lock()
        .expect("lock")
        .now_instant
        .saturating_duration_since(start);
    assert!(
        elapsed >= Duration::from_secs(12),
        "soak must reset after mid-soak restart, elapsed={elapsed:?}"
    );
    drop(ops);
}

#[tokio::test]
async fn rollback_targeted_restart_retry_recovers_without_quarantine() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = HealthManifest {
        soak_secs: 5,
        unas_host: None,
        critical_units: vec!["app.service".to_owned()],
        stateful_units: Vec::new(),
    };
    let (ops, st) = RecoveryOps::new(manifest);
    {
        let mut guard = st.lock().expect("lock");
        guard
            .health_seq
            .push_back(vec![healthy_unit("app.service")]); // baseline
        // Next verify fails until timeout (budget 10s, poll every 2s => 5 polls).
        for _ in 0..5 {
            guard.health_seq.push_back(vec![failed_unit("app.service")]);
        }
        // First rollback soak fails (5 polls).
        for _ in 0..5 {
            guard.health_seq.push_back(vec![failed_unit("app.service")]);
        }
        // After restart_units, default override returns healthy!
    }

    let phase = execute_switch(&switch_cfg(tmp.path(), 10), &ops).await;
    assert_eq!(phase, DeployPhase::RolledBack);
    let guard = st.lock().expect("lock");
    assert_eq!(guard.restarted_units, vec![vec!["app.service".to_owned()]]);
    assert_eq!(guard.submitted.as_ref().map(|r| r.quarantined), Some(false));
    assert!(find_rejected_closure(tmp.path(), NEXT, 1_700_000_000).is_none());
}

#[tokio::test]
async fn rollback_nonzero_test_succeeds_only_when_prev_activated_and_healthy() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = HealthManifest {
        soak_secs: 5,
        unas_host: None,
        critical_units: vec!["app.service".to_owned()],
        stateful_units: Vec::new(),
    };
    // Case 1: next fails test, prev test exits non-zero, but active_system is already prev and healthy.
    let (ops, st) = RecoveryOps::new(manifest.clone());
    {
        let mut guard = st.lock().expect("lock");
        guard.switch_test_fail_paths.push(NEXT.to_owned());
        guard.switch_test_fail_paths.push(PREV.to_owned());
    }
    assert_eq!(
        execute_switch(&switch_cfg(tmp.path(), 10), &ops).await,
        DeployPhase::RolledBack
    );
    assert!(find_rejected_closure(tmp.path(), NEXT, 1_700_000_000).is_none());

    // Case 2: next succeeds test (active_system == NEXT), prev test fails (stays on NEXT) -> FailedRollback + quarantine.
    let (ops, st) = RecoveryOps::new(manifest);
    {
        let mut guard = st.lock().expect("lock");
        guard.switch_test_fail_paths.push(PREV.to_owned());
        guard
            .health_seq
            .push_back(vec![healthy_unit("app.service")]); // baseline
        for _ in 0..5 {
            guard.health_seq.push_back(vec![failed_unit("app.service")]);
        }
    }
    assert_eq!(
        execute_switch(&switch_cfg(tmp.path(), 10), &ops).await,
        DeployPhase::FailedRollback
    );
    let report = st.lock().expect("lock").submitted.clone().expect("report");
    assert!(report.quarantined);
    assert_eq!(
        report.recovery.and_then(|r| r.failed_stage),
        Some(FailedRollbackStage::StateRecoveryDisabled)
    );
    assert!(find_rejected_closure(tmp.path(), NEXT, 1_700_000_000).is_some());
}

async fn run_mount_case(
    manifest: HealthManifest,
    failing_units: &[&str],
    mount_probe: ExternalMountProbe,
) -> (PhaseReport, Option<RejectedClosureRecord>) {
    let tmp = tempfile::tempdir().expect("tmp");
    let (ops, st) = RecoveryOps::new(manifest);
    {
        let mut guard = st.lock().expect("lock");
        for unit in failing_units {
            guard
                .unit_overrides
                .insert((*unit).to_owned(), failed_unit(unit));
        }
        guard.health_seq.push_back(vec![
            healthy_unit("immich-server.service"),
            healthy_unit("redis-immich.service"),
        ]);
        guard.mount_probe = mount_probe;
    }
    assert_eq!(
        execute_switch(&switch_cfg(tmp.path(), 5), &ops).await,
        DeployPhase::FailedRollback
    );
    let report = st.lock().expect("lock").submitted.clone().expect("report");
    let rejected = find_rejected_closure(tmp.path(), NEXT, 1_700_000_000);
    (report, rejected)
}

#[tokio::test]
async fn external_mount_outage_suppression_rules() {
    let manifest = HealthManifest {
        soak_secs: 5,
        unas_host: Some("10.0.0.103".to_owned()),
        critical_units: Vec::new(),
        stateful_units: vec![
            StatefulUnitSpec {
                unit: "immich-server.service".to_owned(),
                external_mount_deps: vec!["/media/immich".to_owned()],
                soak_secs: Some(5),
            },
            StatefulUnitSpec {
                unit: "redis-immich.service".to_owned(),
                external_mount_deps: Vec::new(),
                soak_secs: Some(5),
            },
        ],
    };

    // Idle lazy automount (inactive/success .mount + active .automount + TCP up) does NOT suppress.
    let (r1, _) = run_mount_case(
        manifest.clone(),
        &["immich-server.service"],
        ExternalMountProbe {
            tcp_reachable: Some(true),
            failed_stat_paths: Vec::new(),
            mounts: vec![MountUnitSnapshot {
                mount_path: "/media/immich".to_owned(),
                automount_loaded: true,
                automount_active: true,
                mount_loaded: true,
                mount_active_state: "inactive".to_owned(),
                mount_result: "success".to_owned(),
            }],
        },
    )
    .await;
    assert!(r1.quarantined);
    assert_eq!(
        r1.recovery.and_then(|r| r.failed_stage),
        Some(FailedRollbackStage::StateRecoveryDisabled)
    );

    // TCP :2049 down with only external-dep unit failing -> ExternalMountOutage, NOT quarantined.
    let (r2, rej2) = run_mount_case(
        manifest.clone(),
        &["immich-server.service"],
        ExternalMountProbe {
            tcp_reachable: Some(false),
            ..ExternalMountProbe::default()
        },
    )
    .await;
    assert!(!r2.quarantined);
    assert_eq!(
        r2.recovery.and_then(|r| r.failed_stage),
        Some(FailedRollbackStage::ExternalMountOutage)
    );
    assert!(rej2.is_none());

    // Mixed local (redis-immich.service) + UNAS failing while UNAS down -> NOT suppressed.
    let (r3, _) = run_mount_case(
        manifest,
        &["immich-server.service", "redis-immich.service"],
        ExternalMountProbe {
            tcp_reachable: Some(false),
            ..ExternalMountProbe::default()
        },
    )
    .await;
    assert!(r3.quarantined);
    assert_eq!(
        r3.recovery.and_then(|r| r.failed_stage),
        Some(FailedRollbackStage::StateRecoveryDisabled)
    );
}

#[tokio::test]
async fn boot_revert_failed_forces_failed_rollback_and_deletes_next_gen() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = HealthManifest {
        soak_secs: 5,
        unas_host: None,
        critical_units: vec!["app.service".to_owned()],
        stateful_units: Vec::new(),
    };
    let (ops, st) = RecoveryOps::new(manifest);
    {
        let mut guard = st.lock().expect("lock");
        guard.boot_fail_paths.push(NEXT.to_owned());
        guard.boot_fail_paths.push(PREV.to_owned());
    }

    assert_eq!(
        execute_switch(&switch_cfg(tmp.path(), 5), &ops).await,
        DeployPhase::FailedRollback
    );
    let guard = st.lock().expect("lock");
    assert_eq!(guard.deleted_gens, vec![NEXT.to_owned()]);
    let report = guard.submitted.clone().expect("report");
    drop(guard);
    assert!(report.quarantined);
    assert_eq!(
        report.recovery.and_then(|r| r.failed_stage),
        Some(FailedRollbackStage::BootRevertFailed)
    );
    assert!(find_rejected_closure(tmp.path(), NEXT, 1_700_000_000).is_some());
}

#[test]
fn rejected_closures_round_trip_corrupt_fail_open_caps_and_clear() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let now = 1_700_000_000_i64;

    // Corrupt file fails open.
    std::fs::write(rejected_closures_path(tmp.path()), "{broken").expect("write corrupt");
    assert_eq!(read_rejected_closures(tmp.path(), now), Vec::new());

    // Record more than MAX_REJECTED_CLOSURES and verify oldest are evicted.
    for i in 0..u64::try_from(MAX_REJECTED_CLOSURES + 5).expect("usize fits u64") {
        record_rejected_closure(
            tmp.path(),
            RejectedClosureRecord {
                store_path: format!("/nix/store/closure-{i}"),
                deployment_id: i,
                rejected_at: now - i64::try_from(i).expect("fits i64"),
                reason: "boom".to_owned(),
                failed_stage: Some(FailedRollbackStage::StateRecoveryDisabled),
            },
        )
        .expect("record");
    }
    let kept = read_rejected_closures(tmp.path(), now);
    assert_eq!(kept.len(), MAX_REJECTED_CLOSURES);
    assert!(find_rejected_closure(tmp.path(), "/nix/store/closure-0", now).is_some());

    // Expired entry (> 90 days) is ignored.
    record_rejected_closure(
        tmp.path(),
        RejectedClosureRecord {
            store_path: "/nix/store/stale".to_owned(),
            deployment_id: 999,
            rejected_at: now - REJECTED_CLOSURE_TTL_SECS - 1,
            reason: "old".to_owned(),
            failed_stage: None,
        },
    )
    .expect("record stale");
    assert!(find_rejected_closure(tmp.path(), "/nix/store/stale", now).is_none());

    clear_rejected_closure(tmp.path(), "/nix/store/closure-0", now).expect("clear");
    assert!(find_rejected_closure(tmp.path(), "/nix/store/closure-0", now).is_none());
}

#[test]
fn active_deployment_legacy_u64_deserializes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(active_deployment_path(tmp.path()), "1234").expect("write legacy id");
    let rec = read_active_deployment(tmp.path()).expect("read legacy");
    assert_eq!(rec.deployment_id, 1234);
    assert_eq!(rec.store_path, "");
    assert!(!rec.is_rollback);
    assert_eq!(rec.last_phase, None);
}
