//! Integration tests for externalized, hot-reloadable monitor rules.

use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use ha_monitor::filter::TelemetryFilter;
use ha_monitor::rules::{MonitorRules, RulesError, RulesLoader};
use ha_monitor::state::{EntityState, HouseholdContext, ShadowState, StateChange};
use ha_monitor::watchdog::SyntheticWatchdog;
use serde_json::{Map, Value, json};
use tempfile::tempdir;

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

#[test]
fn partial_json_overrides_preserve_defaults_and_reject_unknown_or_invalid_values() {
    let empty = MonitorRules::from_json_str("{}").unwrap();
    assert_eq!(empty, MonitorRules::default());

    let custom = MonitorRules::from_json_str(
        &json!({
            "filter": {
                "branch_power_deadband": 250.0,
                "non_security_cover_suffixes": ["_desk", "_blinds"]
            },
            "watchdog": {
                "door_dwell_seconds": 900.0,
                "urgent_repeat_cooldown_seconds": 1200.0,
                "skip_flatline_substrings": ["custom_sensor"]
            },
            "watch": {
                "persist_promote_seconds": 600.0,
                "repeat_promote_count": 4
            },
            "household": {
                "sleep_state_entity": "input_select.custom_sleep"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!((custom.filter.branch_power_deadband - 250.0).abs() < f64::EPSILON);
    assert!((custom.filter.temp_deadband - 2.0).abs() < f64::EPSILON);
    assert!((custom.watchdog.door_dwell_seconds - 900.0).abs() < f64::EPSILON);
    assert!((custom.watchdog.urgent_repeat_cooldown_seconds - 1200.0).abs() < f64::EPSILON);
    assert!((custom.watch.persist_promote_seconds - 600.0).abs() < f64::EPSILON);
    assert_eq!(custom.watch.repeat_promote_count, 4);
    assert_eq!(
        custom.household.sleep_state_entity,
        "input_select.custom_sleep"
    );

    // Unknown field is rejected.
    let unknown = MonitorRules::from_json_str(r#"{"filter": {"typo_key": 1}}"#).unwrap_err();
    assert!(matches!(unknown, RulesError::Json(_)));

    // Non-positive deadband and invalid watch repeat count are rejected.
    let invalid = MonitorRules::from_json_str(r#"{"filter": {"temp_deadband": 0}}"#).unwrap_err();
    assert!(matches!(
        invalid,
        RulesError::InvalidValue {
            field: "filter.temp_deadband",
            ..
        }
    ));
    let invalid_watch =
        MonitorRules::from_json_str(r#"{"watch": {"repeat_promote_count": 1}}"#).unwrap_err();
    assert!(matches!(
        invalid_watch,
        RulesError::InvalidValue {
            field: "watch.repeat_promote_count",
            ..
        }
    ));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end hot-reload integration across filter, shadow, and watchdog"
)]
fn rules_loader_hot_reloads_and_preserves_filter_and_watchdog_state() {
    let tmp = tempdir().unwrap();
    let rules_path = tmp.path().join("monitor-rules.json");

    // Missing file uses defaults cleanly.
    let mut loader = RulesLoader::new(&rules_path);
    let initial = loader.load_initial();
    assert_eq!(initial, MonitorRules::default());
    assert!(loader.reload_if_changed().is_none());

    // Write valid override file and trigger reload.
    fs::write(
        &rules_path,
        json!({
            "filter": { "temp_deadband": 5.0 },
            "watchdog": { "door_dwell_seconds": 1200.0 },
            "household": { "sleep_state_entity": "input_select.my_sleep" }
        })
        .to_string(),
    )
    .unwrap();
    let f = fs::OpenOptions::new()
        .write(true)
        .open(&rules_path)
        .unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000))
        .unwrap();
    drop(f);

    let updated = loader.reload_if_changed().unwrap();
    assert!((updated.filter.temp_deadband - 5.0).abs() < f64::EPSILON);
    assert!(loader.reload_if_changed().is_none());

    // Apply to TelemetryFilter preserving baseline numeric reading.
    let mut filter = TelemetryFilter::new();
    let ctx = HouseholdContext {
        persons: BTreeMap::new(),
        sleep_state: "Awake".to_owned(),
        alarms: BTreeMap::new(),
        climate_actions: BTreeMap::new(),
    };
    let mut attrs = Map::new();
    attrs.insert(
        "device_class".to_owned(),
        Value::String("temperature".to_owned()),
    );
    attrs.insert(
        "unit_of_measurement".to_owned(),
        Value::String("°F".to_owned()),
    );
    let seed_entity = EntityState {
        entity_id: "sensor.room_temp".to_owned(),
        state: "70.0".to_owned(),
        attributes: attrs.clone(),
        last_changed: ts(100),
        last_updated: ts(100),
        aliases: vec![],
    };
    let seed_change = StateChange {
        entity_id: "sensor.room_temp".to_owned(),
        old_state: None,
        new_state: "70.0".to_owned(),
        added: true,
        timestamp: ts(100),
        attribute: None,
    };
    assert!(
        filter
            .process(&seed_change, &seed_entity, &ctx, |_| false)
            .is_none()
    );

    // Hot-apply 5.0°F deadband: 3.0°F change is now suppressed, 5.5°F passes.
    filter.apply_rules(updated.filter);
    let small_entity = EntityState {
        state: "73.0".to_owned(),
        ..seed_entity.clone()
    };
    let small_change = StateChange {
        old_state: Some("70.0".to_owned()),
        new_state: "73.0".to_owned(),
        added: false,
        ..seed_change.clone()
    };
    assert!(
        filter
            .process(&small_change, &small_entity, &ctx, |_| false)
            .is_none()
    );
    let big_entity = EntityState {
        state: "75.5".to_owned(),
        ..seed_entity
    };
    let big_change = StateChange {
        old_state: Some("73.0".to_owned()),
        new_state: "75.5".to_owned(),
        added: false,
        ..seed_change
    };
    assert!(
        filter
            .process(&big_change, &big_entity, &ctx, |_| false)
            .is_some()
    );

    // Apply custom household sleep entity and watchdog dwell.
    let mut shadow = ShadowState::with_rules(updated.household);
    shadow.insert_entity(EntityState::new("input_select.my_sleep", "Asleep"));
    assert_eq!(shadow.household_context().sleep_state, "Asleep");

    let mut wd = SyntheticWatchdog::with_rules(updated.watchdog);
    let mut door_attrs = Map::new();
    door_attrs.insert("device_class".to_owned(), Value::String("door".to_owned()));
    shadow.insert_entity(EntityState {
        entity_id: "binary_sensor.front_door".to_owned(),
        state: "on".to_owned(),
        attributes: door_attrs,
        last_changed: ts(1000),
        last_updated: ts(1000),
        aliases: vec![],
    });
    // 800s open < 1200s custom dwell -> no event yet; 1250s -> fires.
    assert_eq!(wd.scan(&shadow, ts(1800)), []);
    assert_eq!(wd.scan(&shadow, ts(2250)).len(), 1);

    // Invalid file edit is safely ignored on hot reload.
    fs::write(&rules_path, "{ not valid json").unwrap();
    let f2 = fs::OpenOptions::new()
        .write(true)
        .open(&rules_path)
        .unwrap();
    f2.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_001))
        .unwrap();
    drop(f2);
    assert!(loader.reload_if_changed().is_none());
}

#[test]
fn validates_empty_substrings_extreme_floats_syncs_suffixes_and_reverts_on_delete() {
    assert!(matches!(
        MonitorRules::from_json_str(r#"{"filter":{"ignored_substrings":[""]}}"#).unwrap_err(),
        RulesError::InvalidValue {
            field: "filter.ignored_substrings",
            ..
        }
    ));
    assert!(matches!(
        MonitorRules::from_json_str(r#"{"watchdog":{"skip_flatline_substrings":[""]}}"#)
            .unwrap_err(),
        RulesError::InvalidValue {
            field: "watchdog.skip_flatline_substrings",
            ..
        }
    ));
    assert!(matches!(
        MonitorRules::from_json_str(r#"{"filter":{"temp_deadband":1e300}}"#).unwrap_err(),
        RulesError::InvalidValue {
            field: "filter.temp_deadband",
            ..
        }
    ));

    let synced = MonitorRules::from_json_str(
        r#"{"filter":{"non_security_cover_suffixes":["_desk","_shade"]}}"#,
    )
    .unwrap();
    assert_eq!(
        synced.household.non_security_cover_suffixes,
        vec!["_desk", "_shade"]
    );
    assert!(
        MonitorRules::from_json_str(
            r#"{"filter":{"non_security_cover_suffixes":["_a"]},"household":{"non_security_cover_suffixes":["_b"]}}"#
        )
        .is_err()
    );

    // Deleting the rules file reverts to built-in defaults; same-tick rewrite reloads via hash.
    let tmp = tempdir().unwrap();
    let rules_path = tmp.path().join("monitor-rules.json");
    fs::write(&rules_path, r#"{"filter":{"temp_deadband":9.0}}"#).unwrap();
    let mut loader = RulesLoader::new(&rules_path);
    assert!((loader.load_initial().filter.temp_deadband - 9.0).abs() < f64::EPSILON);

    fs::write(&rules_path, r#"{"filter":{"temp_deadband":4.0}}"#).unwrap();
    let updated = loader.reload_if_changed().unwrap();
    assert!((updated.filter.temp_deadband - 4.0).abs() < f64::EPSILON);

    fs::remove_file(&rules_path).unwrap();
    let reverted = loader.reload_if_changed().unwrap();
    assert_eq!(reverted, MonitorRules::default());
    assert!(loader.reload_if_changed().is_none());
}
