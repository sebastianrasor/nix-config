use std::future::{Future, ready};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deploy_agent::recovery::UnitHealthRecord;
use deploy_agent::state::{
    ActiveDeploymentRecord, find_previous_generation, list_pending_reports, read_active_deployment,
    remove_active_deployment, remove_pending_report, write_active_deployment, write_pending_report,
};
use deploy_agent::switch::{
    HostRole, InhibitGuard, RollbackMode, SleepInhibit, SwitchAction, SwitchConfig, SwitchKind,
    SwitchOps, SwitchPolicy, execute_switch, read_target_critical_units,
};
use deploy_protocol::{DeployPhase, PhaseReport};

struct MockState {
    realise_attempts: usize,
    realise_fail_times: usize,
    switch_test_fail_paths: Vec<String>,
    boot_fail_paths: Vec<String>,
    set_profile_fail_paths: Vec<String>,
    verify_ok: bool,
    units_ok: bool,
    active_system: String,
    profile_target: Option<String>,
    now_instant: Instant,
    checked_units: Vec<Vec<String>>,
    phases: Vec<DeployPhase>,
    actions: Vec<(String, SwitchAction)>,
    profile_sets: Vec<String>,
    deleted_gens: Vec<String>,
    gcroots_pinned: Vec<(String, String)>,
    gcroots_cleaned: bool,
    inhibit_modes: Vec<SleepInhibit>,
    submitted: Option<PhaseReport>,
}

impl MockState {
    fn new(current: &str) -> Self {
        Self {
            realise_attempts: 0,
            realise_fail_times: 0,
            switch_test_fail_paths: Vec::new(),
            boot_fail_paths: Vec::new(),
            set_profile_fail_paths: Vec::new(),
            verify_ok: true,
            units_ok: true,
            active_system: current.to_owned(),
            profile_target: Some(current.to_owned()),
            now_instant: Instant::now(),
            checked_units: Vec::new(),
            phases: Vec::new(),
            actions: Vec::new(),
            profile_sets: Vec::new(),
            deleted_gens: Vec::new(),
            gcroots_pinned: Vec::new(),
            gcroots_cleaned: false,
            inhibit_modes: Vec::new(),
            submitted: None,
        }
    }
}

#[derive(Clone)]
struct FakeOps {
    state: Arc<Mutex<MockState>>,
    prev_gen: Option<String>,
    target_critical_units: Option<Vec<String>>,
}

impl FakeOps {
    fn new(current: &str) -> (Self, Arc<Mutex<MockState>>) {
        let state = Arc::new(Mutex::new(MockState::new(current)));
        (
            Self {
                state: Arc::clone(&state),
                prev_gen: Some("/nix/store/aaaa-nixos-system-prev".to_owned()),
                target_critical_units: None,
            },
            state,
        )
    }
}

fn healthy_record(unit: &str) -> UnitHealthRecord {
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
        main_pid: 42,
        invocation_id: "inv-1".to_owned(),
    }
}

fn failed_record(unit: &str) -> UnitHealthRecord {
    UnitHealthRecord {
        active_state: "failed".to_owned(),
        sub_state: "failed".to_owned(),
        result: "exit-code".to_owned(),
        exec_main_status: 1,
        main_pid: 0,
        ..healthy_record(unit)
    }
}

impl SwitchOps for FakeOps {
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
        self.state.lock().expect("lock").profile_target.clone()
    }

    fn previous_generation(&self, _current: &str) -> Option<String> {
        self.prev_gen.clone()
    }

    fn realise(&self, _cfg: &SwitchConfig) -> impl Future<Output = bool> + Send {
        let ok = {
            let mut st = self.state.lock().expect("lock");
            st.realise_attempts += 1;
            st.realise_attempts > st.realise_fail_times
        };
        ready(ok)
    }

    fn pin_gc_root(&self, name: &str, store_path: &str) -> impl Future<Output = bool> + Send {
        self.state
            .lock()
            .expect("lock")
            .gcroots_pinned
            .push((name.to_owned(), store_path.to_owned()));
        ready(true)
    }

    fn cleanup_gc_roots(&self) {
        self.state.lock().expect("lock").gcroots_cleaned = true;
    }

    fn acquire_inhibit_guard(
        &self,
        mode: SleepInhibit,
    ) -> impl Future<Output = InhibitGuard> + Send {
        self.state.lock().expect("lock").inhibit_modes.push(mode);
        ready(InhibitGuard::noop())
    }

    fn diff_closures(
        &self,
        _prev: &str,
        _next: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(Some("pkg: 1.0 -> 2.0\n".to_owned()))
    }

    fn switch_action(
        &self,
        store_path: &str,
        action: SwitchAction,
    ) -> impl Future<Output = bool> + Send {
        let ok = {
            let mut st = self.state.lock().expect("lock");
            st.actions.push((store_path.to_owned(), action));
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
        let ok = {
            let mut st = self.state.lock().expect("lock");
            st.profile_sets.push(store_path.to_owned());
            let ok = !st.set_profile_fail_paths.iter().any(|p| p == store_path);
            if ok {
                st.profile_target = Some(store_path.to_owned());
            }
            ok
        };
        ready(ok)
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
        self.target_critical_units.clone()
    }

    fn query_unit_health(
        &self,
        units: &[String],
        _timeout: Duration,
    ) -> impl Future<Output = Option<Vec<UnitHealthRecord>>> + Send {
        let units_ok = {
            let mut st = self.state.lock().expect("lock");
            st.checked_units.push(units.to_vec());
            st.units_ok
        };
        let records = units
            .iter()
            .map(|unit| {
                if units_ok {
                    healthy_record(unit)
                } else {
                    failed_record(unit)
                }
            })
            .collect();
        ready(Some(records))
    }

    fn verify_connectivity(&self, _timeout: Duration) -> impl Future<Output = bool> + Send {
        let ok = self.state.lock().expect("lock").verify_ok;
        ready(ok)
    }

    fn emit_phase(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send {
        self.state.lock().expect("lock").phases.push(report.phase);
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

fn base_cfg(tmp: &Path, rollback: RollbackMode, kind: SwitchKind) -> SwitchConfig {
    SwitchConfig {
        deployment_id: 7,
        store_path: "/nix/store/bbbb-nixos-system-next".to_owned(),
        worker_socket: tmp.join("worker.sock"),
        state_dir: tmp.to_path_buf(),
        cache_proxy_url: Some("http://127.0.0.1:50000".to_owned()),
        cache_priority: 30,
        policy: SwitchPolicy {
            role: HostRole::Agent,
            rollback,
            confirm_timeout_secs: 5,
            critical_units: vec!["systemd-networkd.service".to_owned()],
            inhibit_sleep: SleepInhibit::Disabled,
        },
        kind,
        force: false,
    }
}

#[tokio::test]
async fn rollback_flow_test_verify_commit_succeeds() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    let final_phase = execute_switch(&cfg, &ops).await;
    assert_eq!(final_phase, DeployPhase::Succeeded);
    let st = st.lock().expect("lock");
    assert_eq!(
        st.phases,
        vec![
            DeployPhase::Realising,
            DeployPhase::Switching,
            DeployPhase::Verifying,
            DeployPhase::Committing,
        ]
    );
    assert_eq!(
        st.actions,
        vec![
            (cfg.store_path.clone(), SwitchAction::Test),
            (cfg.store_path.clone(), SwitchAction::Boot),
        ]
    );
    assert_eq!(st.profile_sets, vec![cfg.store_path]);
    assert!(st.gcroots_cleaned);
    assert_eq!(
        st.submitted.as_ref().map(|r| r.phase),
        Some(DeployPhase::Succeeded)
    );
}

#[tokio::test]
async fn rollback_flow_reverts_when_verify_times_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    st.lock().expect("lock").verify_ok = false;
    let mut cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    cfg.policy.inhibit_sleep = SleepInhibit::Enabled;
    let final_phase = execute_switch(&cfg, &ops).await;
    assert_eq!(final_phase, DeployPhase::RolledBack);
    let st = st.lock().expect("lock");
    assert!(st.phases.contains(&DeployPhase::RollingBack));
    assert_eq!(st.profile_sets, Vec::<String>::new());
    assert_eq!(st.inhibit_modes, vec![SleepInhibit::Enabled]);
    assert_eq!(
        st.actions.last(),
        Some(&(
            "/nix/store/aaaa-nixos-system-prev".to_owned(),
            SwitchAction::Test,
        ))
    );
}

#[tokio::test]
async fn rollback_flow_reverts_when_test_fails() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    st.lock()
        .expect("lock")
        .switch_test_fail_paths
        .push(cfg.store_path.clone());
    let final_phase = execute_switch(&cfg, &ops).await;
    assert_eq!(final_phase, DeployPhase::RolledBack);
    let profiles = st.lock().expect("lock").profile_sets.clone();
    assert_eq!(profiles, Vec::<String>::new());
}

#[tokio::test]
async fn partial_commit_boot_failure_reverts_profile_and_boot() {
    let prev = "/nix/store/aaaa-nixos-system-prev";
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new(prev);
    let mut cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    cfg.policy.inhibit_sleep = SleepInhibit::Enabled;
    st.lock()
        .expect("lock")
        .boot_fail_paths
        .push(cfg.store_path.clone());

    let final_phase = execute_switch(&cfg, &ops).await;
    assert_eq!(final_phase, DeployPhase::RolledBack);
    let st = st.lock().expect("lock");
    assert_eq!(
        st.profile_sets,
        vec![cfg.store_path.clone(), prev.to_owned()]
    );
    assert_eq!(st.deleted_gens, vec![cfg.store_path.clone()]);
    assert_eq!(
        st.actions,
        vec![
            (cfg.store_path.clone(), SwitchAction::Test),
            (cfg.store_path.clone(), SwitchAction::Boot),
            (prev.to_owned(), SwitchAction::Boot),
            (prev.to_owned(), SwitchAction::Test),
        ]
    );
    assert!(st.gcroots_cleaned);
    drop(st);
}

#[tokio::test]
async fn partial_commit_revert_failure_reports_failed_rollback() {
    let prev = "/nix/store/aaaa-nixos-system-prev";
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new(prev);
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    {
        let mut guard = st.lock().expect("lock");
        guard.boot_fail_paths.push(cfg.store_path.clone());
        guard.boot_fail_paths.push(prev.to_owned());
    }

    assert_eq!(
        execute_switch(&cfg, &ops).await,
        DeployPhase::FailedRollback
    );
}

#[tokio::test]
async fn partial_commit_boot_and_rollback_test_failure_still_reverts_profile() {
    let prev = "/nix/store/aaaa-nixos-system-prev";
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new(prev);
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    {
        let mut guard = st.lock().expect("lock");
        guard.boot_fail_paths.push(cfg.store_path.clone());
        guard.switch_test_fail_paths.push(prev.to_owned());
    }

    assert_eq!(
        execute_switch(&cfg, &ops).await,
        DeployPhase::FailedRollback
    );
    let st = st.lock().expect("lock");
    assert_eq!(
        st.profile_sets,
        vec![cfg.store_path.clone(), prev.to_owned()]
    );
    assert_eq!(
        st.actions.last(),
        Some(&(prev.to_owned(), SwitchAction::Test))
    );
}

#[tokio::test]
async fn execute_deploy_rejects_unsafe_store_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    let mut cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    cfg.store_path = "/nix/store/../etc/passwd".to_owned();

    assert_eq!(execute_switch(&cfg, &ops).await, DeployPhase::FailedSwitch);
    let (realise_attempts, actions, profile_sets) = {
        let guard = st.lock().expect("lock");
        (
            guard.realise_attempts,
            guard.actions.clone(),
            guard.profile_sets.clone(),
        )
    };
    assert_eq!(realise_attempts, 0);
    assert_eq!(actions, Vec::<(String, SwitchAction)>::new());
    assert_eq!(profile_sets, Vec::<String>::new());
}

#[tokio::test]
async fn realise_failure_leaves_system_untouched() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    st.lock().expect("lock").realise_fail_times = 10;
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);
    assert_eq!(execute_switch(&cfg, &ops).await, DeployPhase::FailedRealise);
    let (attempts, actions) = {
        let guard = st.lock().expect("lock");
        (guard.realise_attempts, guard.actions.clone())
    };
    assert_eq!(attempts, 6);
    assert_eq!(actions, Vec::<(String, SwitchAction)>::new());
}

#[tokio::test]
async fn rollback_only_switches_to_previous_generation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (ops, st) = FakeOps::new("/nix/store/bbbb-nixos-system-cur");
    let mut cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::RollbackOnly);
    cfg.store_path.clear();
    let phase = execute_switch(&cfg, &ops).await;
    assert_eq!(phase, DeployPhase::RolledBack);
    let st = st.lock().expect("lock");
    assert_eq!(
        st.submitted.as_ref().map(|r| r.store_path.as_str()),
        Some("/nix/store/aaaa-nixos-system-prev")
    );
    assert_eq!(
        st.profile_sets,
        vec!["/nix/store/aaaa-nixos-system-prev".to_owned()]
    );
}

#[tokio::test]
async fn rollback_only_commit_failures_and_missing_prev_report_failed_rollback() {
    let prev = "/nix/store/aaaa-nixos-system-prev";
    let tmp = tempfile::tempdir().expect("tempdir");

    // set_profile fails
    let (ops, st) = FakeOps::new("/nix/store/bbbb-nixos-system-cur");
    st.lock()
        .expect("lock")
        .set_profile_fail_paths
        .push(prev.to_owned());
    let mut cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::RollbackOnly);
    cfg.store_path.clear();
    assert_eq!(
        execute_switch(&cfg, &ops).await,
        DeployPhase::FailedRollback
    );

    // Boot fails
    let (ops, st) = FakeOps::new("/nix/store/bbbb-nixos-system-cur");
    st.lock()
        .expect("lock")
        .boot_fail_paths
        .push(prev.to_owned());
    assert_eq!(
        execute_switch(&cfg, &ops).await,
        DeployPhase::FailedRollback
    );

    // Missing previous generation never reports empty store_path
    let (mut ops, st) = FakeOps::new("/nix/store/bbbb-nixos-system-cur");
    ops.prev_gen = None;
    assert_eq!(
        execute_switch(&cfg, &ops).await,
        DeployPhase::FailedRollback
    );
    assert_eq!(
        st.lock()
            .expect("lock")
            .submitted
            .as_ref()
            .map(|r| r.store_path.as_str()),
        Some("/nix/store/bbbb-nixos-system-cur")
    );
}

#[test]
fn pending_reports_and_active_deployment_round_trip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let r2 = PhaseReport {
        deployment_id: 20,
        store_path: "/nix/store/two".to_owned(),
        previous_path: None,
        phase: DeployPhase::FailedSwitch,
        started_at: 20,
        finished_at: Some(25),
        diff: None,
        recovery: None,
        quarantined: false,
    };
    let r1 = PhaseReport {
        deployment_id: 10,
        store_path: "/nix/store/one".to_owned(),
        previous_path: None,
        phase: DeployPhase::Succeeded,
        started_at: 10,
        finished_at: Some(15),
        diff: None,
        recovery: None,
        quarantined: false,
    };
    write_pending_report(tmp.path(), &r2).expect("write r2");
    write_pending_report(tmp.path(), &r1).expect("write r1");
    assert_eq!(list_pending_reports(tmp.path()), vec![r1, r2.clone()]);
    remove_pending_report(tmp.path(), 10);
    assert_eq!(list_pending_reports(tmp.path()), vec![r2]);
    remove_pending_report(tmp.path(), 20);
    assert_eq!(list_pending_reports(tmp.path()), Vec::<PhaseReport>::new());

    let rec = ActiveDeploymentRecord {
        deployment_id: 77,
        store_path: "/nix/store/active".to_owned(),
        previous_path: Some("/nix/store/prev".to_owned()),
        is_rollback: false,
        last_phase: Some(DeployPhase::Switching),
    };
    write_active_deployment(tmp.path(), &rec).expect("write active");
    assert_eq!(read_active_deployment(tmp.path()), Some(rec));
    remove_active_deployment(tmp.path());
    assert_eq!(read_active_deployment(tmp.path()), None);
}

#[test]
fn find_previous_generation_avoids_oscillation_after_rollback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let g1 = tmp.path().join("gen1");
    let g2 = tmp.path().join("gen2");
    let g3 = tmp.path().join("gen3");
    for dir in [&g1, &g2, &g3] {
        std::fs::create_dir_all(dir).expect("create gen dir");
    }
    let profiles = tmp.path().join("profiles");
    std::fs::create_dir_all(&profiles).expect("profiles");
    std::os::unix::fs::symlink(&g1, profiles.join("system-1-link")).expect("sym1");
    std::os::unix::fs::symlink(&g2, profiles.join("system-2-link")).expect("sym2");
    std::os::unix::fs::symlink(&g3, profiles.join("system-3-link")).expect("sym3");

    // Unbooted newer generation g3 must be ignored when currently running g2.
    assert_eq!(
        find_previous_generation(&profiles, g2.to_str().expect("utf8")).as_deref(),
        g1.to_str()
    );

    // After rolling back from g3 to g2, nix-env --set appends system-4-link -> g2.
    // Rolling back again from g2 must select g1, not oscillate back to g3.
    std::os::unix::fs::symlink(&g2, profiles.join("system-4-link")).expect("sym4");
    assert_eq!(
        find_previous_generation(&profiles, g2.to_str().expect("utf8")).as_deref(),
        g1.to_str()
    );

    // When current is absent from profiles_dir, fall back to highest differing generation.
    assert_eq!(
        find_previous_generation(&profiles, "/nix/store/absent").as_deref(),
        g2.to_str()
    );

    // Rolling back from g1 when g1 is the earliest generation returns None.
    std::os::unix::fs::symlink(&g1, profiles.join("system-5-link")).expect("sym5");
    assert_eq!(
        find_previous_generation(&profiles, g1.to_str().expect("utf8")),
        None
    );
}

#[test]
fn read_target_critical_units_handles_absent_valid_empty_and_malformed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        read_target_critical_units(tmp.path()).expect("absent manifest"),
        None
    );

    let dir = tmp.path().join("etc/deploy-agent");
    std::fs::create_dir_all(&dir).expect("create manifest dir");
    let manifest = dir.join("critical-units.json");

    std::fs::write(&manifest, r#"["NetworkManager.service","sshd.service"]"#)
        .expect("write valid manifest");
    assert_eq!(
        read_target_critical_units(tmp.path()).expect("valid manifest"),
        Some(vec![
            "NetworkManager.service".to_owned(),
            "sshd.service".to_owned(),
        ])
    );

    std::fs::write(&manifest, "[]").expect("write empty manifest");
    assert_eq!(
        read_target_critical_units(tmp.path()).expect("empty manifest"),
        Some(Vec::new())
    );

    std::fs::write(&manifest, "{not-json").expect("write malformed manifest");
    assert!(read_target_critical_units(tmp.path()).is_err());
}

#[tokio::test]
async fn verify_generation_prefers_target_critical_units_and_falls_back_when_absent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = base_cfg(tmp.path(), RollbackMode::Enabled, SwitchKind::Deploy);

    // Target manifest overrides daemon policy (e.g., disabling systemd-networkd.service).
    let (mut ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    ops.target_critical_units = Some(vec!["NetworkManager.service".to_owned()]);
    assert_eq!(execute_switch(&cfg, &ops).await, DeployPhase::Succeeded);
    let checked = st.lock().expect("lock").checked_units.clone();
    assert_ne!(checked, Vec::<Vec<String>>::new());
    assert!(
        checked
            .iter()
            .all(|list| list == &vec!["NetworkManager.service".to_owned()])
    );

    // Explicit empty target manifest must not fall back to daemon policy.
    let (mut ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    ops.target_critical_units = Some(Vec::new());
    assert_eq!(execute_switch(&cfg, &ops).await, DeployPhase::Succeeded);
    assert_eq!(
        st.lock().expect("lock").checked_units,
        Vec::<Vec<String>>::new()
    );

    // Absent target manifest (older generation) falls back to daemon policy.
    let (ops, st) = FakeOps::new("/nix/store/aaaa-nixos-system-prev");
    assert_eq!(execute_switch(&cfg, &ops).await, DeployPhase::Succeeded);
    let checked = st.lock().expect("lock").checked_units.clone();
    assert_ne!(checked, Vec::<Vec<String>>::new());
    assert!(
        checked
            .iter()
            .all(|list| list == &cfg.policy.critical_units)
    );
}
