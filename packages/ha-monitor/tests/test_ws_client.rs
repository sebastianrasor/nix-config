//! Integration tests for Home Assistant WebSocket alias syncing and live refresh.

use std::collections::{HashMap, VecDeque};

use ha_monitor::state::EntitiesEvent;
use ha_monitor::ws_client::{
    SyncPhase, WsCommand, WsError, WsFrame, WsSession, drive_ws_session, extract_active_entity_ids,
    extract_entity_aliases, should_refresh_aliases,
};
use serde_json::{Value, json};
use tokio::sync::watch;

fn ev(val: Value) -> EntitiesEvent {
    serde_json::from_value(val).unwrap()
}

struct FakeWebSocket<F>
where
    F: FnMut(&Value, &mut VecDeque<WsFrame>) + Send,
{
    frames: VecDeque<WsFrame>,
    sent: Vec<Value>,
    on_send: F,
}

impl<F> FakeWebSocket<F>
where
    F: FnMut(&Value, &mut VecDeque<WsFrame>) + Send,
{
    fn new(frames: Vec<WsFrame>, on_send: F) -> Self {
        Self {
            frames: frames.into_iter().collect(),
            sent: Vec::new(),
            on_send,
        }
    }
}

impl<F> WsSession for FakeWebSocket<F>
where
    F: FnMut(&Value, &mut VecDeque<WsFrame>) + Send,
{
    fn send_command(
        &mut self,
        command: &WsCommand<'_>,
    ) -> impl std::future::Future<Output = Result<(), WsError>> + Send {
        let payload = serde_json::to_value(command).unwrap();
        (self.on_send)(&payload, &mut self.frames);
        self.sent.push(payload);
        std::future::ready(Ok(()))
    }

    fn recv_frame(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<WsFrame>, WsError>> + Send {
        std::future::ready(Ok(self.frames.pop_front()))
    }
}

fn text(val: &Value) -> WsFrame {
    WsFrame::Text(val.to_string())
}

#[test]
fn test_extract_active_entity_ids() {
    let entries = json!([
        {"entity_id": "sensor.ct_1", "disabled_by": null},
        {"entity_id": "sensor.disabled", "disabled_by": "integration"},
        {"entity_id": "sensor.ct_1", "disabled_by": null},
        {"entity_id": "", "disabled_by": null},
        "not-a-dict",
        {"entity_id": "sensor.ct_2"},
        {"entity_id": "sensor.ct_3", "disabled_by": null},
    ]);
    assert_eq!(
        extract_active_entity_ids(&entries),
        vec!["sensor.ct_1", "sensor.ct_2", "sensor.ct_3"]
    );
}

#[test]
fn test_extract_entity_aliases_list_and_dict() {
    let list_entries = json!([
        {
            "entity_id": "sensor.ct_1",
            "aliases": [null, "  Washer GFCI Power ", "Washer GFCI Power", "", "   ", "Breaker 23 Power"],
        },
        {"entity_id": "sensor.no_aliases", "aliases": [null]},
        {"entity_id": "sensor.empty_list", "aliases": []},
        {"entity_id": "", "aliases": ["ignored"]},
        {"entity_id": "sensor.bad_aliases", "aliases": "not-a-list"},
    ]);
    let mut expected_list = HashMap::new();
    expected_list.insert(
        "sensor.ct_1".to_owned(),
        vec![
            "Washer GFCI Power".to_owned(),
            "Breaker 23 Power".to_owned(),
        ],
    );
    assert_eq!(extract_entity_aliases(&list_entries), expected_list);

    let dict_entries = json!({
        "sensor.ct_1": {
            "entity_id": "sensor.ct_1",
            "aliases": [null, "Washer GFCI Power", "Breaker 23 Power"],
        },
        "sensor.ct_2": {
            "aliases": [null, " Microwave Power ", "Microwave Power"],
        },
        "sensor.missing": null,
        "sensor.empty": {"entity_id": "sensor.empty", "aliases": [null]},
    });
    let mut expected_dict = HashMap::new();
    expected_dict.insert(
        "sensor.ct_1".to_owned(),
        vec![
            "Washer GFCI Power".to_owned(),
            "Breaker 23 Power".to_owned(),
        ],
    );
    expected_dict.insert("sensor.ct_2".to_owned(), vec!["Microwave Power".to_owned()]);
    assert_eq!(extract_entity_aliases(&dict_entries), expected_dict);
}

#[test]
fn test_should_refresh_aliases() {
    assert!(should_refresh_aliases(
        &json!({"data": {"action": "create"}})
    ));
    assert!(should_refresh_aliases(
        &json!({"data": {"action": "remove"}})
    ));
    assert!(should_refresh_aliases(&json!({
        "data": {"action": "update", "entity_id": "sensor.new", "old_entity_id": "sensor.old"}
    })));
    assert!(should_refresh_aliases(&json!({
        "data": {"action": "update", "changes": {"aliases": ["a"]}}
    })));
    assert!(should_refresh_aliases(&json!({
        "data": {"action": "update", "changes": {"entity_id": "sensor.b"}}
    })));
    assert!(!should_refresh_aliases(&json!({
        "data": {"action": "update", "changes": {"icon": "mdi:flash"}}
    })));
    assert!(!should_refresh_aliases(
        &json!({"data": {"action": "unknown"}})
    ));
    assert!(!should_refresh_aliases(&json!({})));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end WebSocket handshake, batching, and live refresh scenario"
)]
async fn drive_ws_session_syncs_refreshes_and_coalesces() {
    let mut seen_aliases: Vec<HashMap<String, Vec<String>>> = Vec::new();
    let mut seen_events: Vec<(EntitiesEvent, SyncPhase)> = Vec::new();
    let mut refresh_list_ids: Vec<u64> = Vec::new();
    let mut refresh_batch_calls: Vec<Vec<String>> = Vec::new();

    let partial_list = json!([
        {"entity_id": "sensor.ct_1", "disabled_by": null},
        {"entity_id": "sensor.disabled", "disabled_by": "user"},
        {"entity_id": "sensor.ct_2", "disabled_by": null},
        {"entity_id": "sensor.ct_3", "disabled_by": null},
    ]);
    let registry_sub_id = 4u64;
    let entities_sub_id = 5u64;

    let frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": true, "result": partial_list})),
        text(&json!({
            "id": 2,
            "type": "result",
            "success": true,
            "result": {
                "sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [null, "Washer GFCI Power", "Breaker 23 Power"]},
                "sensor.ct_2": {"entity_id": "sensor.ct_2", "aliases": [null, "Microwave Power"]},
            },
        })),
        text(&json!({
            "id": 3,
            "type": "result",
            "success": true,
            "result": {
                "sensor.ct_3": {"entity_id": "sensor.ct_3", "aliases": [null, "Fridge Power"]},
            },
        })),
        text(&json!({"id": registry_sub_id, "type": "result", "success": true, "result": null})),
        text(&json!({
            "id": registry_sub_id,
            "type": "event",
            "event": {"data": {"action": "create"}},
        })),
        text(&json!({"id": entities_sub_id, "type": "result", "success": true, "result": null})),
        text(&json!({"id": entities_sub_id, "type": "event", "event": {"a": {"sensor.ct_1": {}}}})),
        text(&json!({"id": entities_sub_id, "type": "event", "event": {"c": {"sensor.ct_1": {}}}})),
        text(&json!({
            "id": registry_sub_id,
            "type": "event",
            "event": {"data": {"action": "update", "changes": {"icon": "mdi:zap"}}},
        })),
    ];

    let list_copy = partial_list;
    let mut ws = FakeWebSocket::new(frames, |payload, queue| {
        let msg_type = payload.get("type").and_then(Value::as_str);
        let msg_id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
        if msg_type == Some("config/entity_registry/list") && msg_id >= 6 {
            refresh_list_ids.push(msg_id);
            if refresh_list_ids.len() == 1 {
                queue.push_back(text(&json!({
                    "id": registry_sub_id,
                    "type": "event",
                    "event": {"data": {"action": "update", "changes": {"aliases": ["Second"]}}},
                })));
                queue.push_back(text(&json!({
                    "id": registry_sub_id,
                    "type": "event",
                    "event": {"data": {"action": "update", "changes": {"aliases": ["Third"]}}},
                })));
            }
            queue.push_back(text(&json!({
                "id": msg_id,
                "type": "result",
                "success": true,
                "result": list_copy,
            })));
        } else if msg_type == Some("config/entity_registry/get_entries") && msg_id >= 6 {
            let entity_ids: Vec<String> = payload["entity_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            refresh_batch_calls.push(entity_ids.clone());
            let mut result_map = serde_json::Map::new();
            for eid in &entity_ids {
                let entry = if refresh_list_ids.len() == 1 {
                    match eid.as_str() {
                        "sensor.ct_1" => {
                            json!({"entity_id": "sensor.ct_1", "aliases": [null, "Updated One"]})
                        }
                        "sensor.ct_2" => {
                            json!({"entity_id": "sensor.ct_2", "aliases": [null, "Updated Two"]})
                        }
                        _ => Value::Null,
                    }
                } else {
                    match eid.as_str() {
                        "sensor.ct_1" => {
                            json!({"entity_id": "sensor.ct_1", "aliases": [null, "Final Alias"]})
                        }
                        "sensor.ct_2" => json!({"entity_id": "sensor.ct_2", "aliases": [null]}),
                        _ => json!({"entity_id": "sensor.ct_3", "aliases": [null, "Final Three"]}),
                    }
                };
                result_map.insert(eid.clone(), entry);
            }
            queue.push_back(text(&json!({
                "id": msg_id,
                "type": "result",
                "success": true,
                "result": Value::Object(result_map),
            })));
            if refresh_list_ids.len() == 2 && entity_ids == vec!["sensor.ct_3"] {
                queue.push_back(WsFrame::Closed);
            }
        }
    });

    let (_tx, mut stop_rx) = watch::channel(false);
    let mut on_aliases = |aliases: HashMap<String, Vec<String>>| seen_aliases.push(aliases);
    drive_ws_session(
        &mut ws,
        "tok",
        |ev, phase| seen_events.push((ev, phase)),
        &mut stop_rx,
        Some(&mut on_aliases),
        2,
    )
    .await
    .unwrap();

    let startup_batches: Vec<Vec<String>> = ws
        .sent
        .iter()
        .filter(|m| {
            m.get("type").and_then(Value::as_str) == Some("config/entity_registry/get_entries")
                && m.get("id").and_then(Value::as_u64).unwrap_or(99) < 6
        })
        .map(|m| {
            m["entity_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    assert_eq!(
        startup_batches,
        vec![vec!["sensor.ct_1", "sensor.ct_2"], vec!["sensor.ct_3"]]
    );
    assert_eq!(refresh_list_ids.len(), 2);
    assert_eq!(
        refresh_batch_calls,
        vec![
            vec!["sensor.ct_1", "sensor.ct_2"],
            vec!["sensor.ct_3"],
            vec!["sensor.ct_1", "sensor.ct_2"],
            vec!["sensor.ct_3"],
        ]
    );
    assert_eq!(seen_aliases.len(), 3);
    assert_eq!(
        seen_aliases[0]["sensor.ct_1"],
        vec!["Washer GFCI Power", "Breaker 23 Power"]
    );
    assert_eq!(seen_aliases[0]["sensor.ct_2"], vec!["Microwave Power"]);
    assert_eq!(seen_aliases[0]["sensor.ct_3"], vec!["Fridge Power"]);
    assert_eq!(seen_aliases[1].len(), 2);
    assert_eq!(seen_aliases[1]["sensor.ct_1"], vec!["Updated One"]);
    assert_eq!(seen_aliases[1]["sensor.ct_2"], vec!["Updated Two"]);
    assert_eq!(seen_aliases[2].len(), 2);
    assert_eq!(seen_aliases[2]["sensor.ct_1"], vec!["Final Alias"]);
    assert_eq!(seen_aliases[2]["sensor.ct_3"], vec!["Final Three"]);
    assert_eq!(
        seen_events,
        vec![
            (ev(json!({"a": {"sensor.ct_1": {}}})), SyncPhase::Initial),
            (ev(json!({"c": {"sensor.ct_1": {}}})), SyncPhase::Live),
        ]
    );
}

#[tokio::test]
async fn drive_ws_session_falls_back_when_registry_list_fails() {
    let mut seen_aliases = Vec::new();
    let mut seen_events = Vec::new();
    let frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(
            &json!({"id": 1, "type": "result", "success": false, "error": {"code": "unauthorized"}}),
        ),
        text(&json!({"id": 2, "type": "result", "success": true, "result": null})),
        text(&json!({"id": 3, "type": "result", "success": true, "result": null})),
        text(&json!({"id": 3, "type": "event", "event": {"a": {"sensor.x": {}}}})),
        WsFrame::Closed,
    ];
    let mut ws = FakeWebSocket::new(frames, |_, _| {});
    let (_tx, mut stop_rx) = watch::channel(false);
    let mut on_aliases = |aliases: HashMap<String, Vec<String>>| seen_aliases.push(aliases);
    drive_ws_session(
        &mut ws,
        "tok",
        |ev, phase| seen_events.push((ev, phase)),
        &mut stop_rx,
        Some(&mut on_aliases),
        250,
    )
    .await
    .unwrap();
    assert_eq!(seen_aliases, [] as [HashMap<String, Vec<String>>; 0]);
    assert_eq!(
        seen_events,
        vec![(ev(json!({"a": {"sensor.x": {}}})), SyncPhase::Initial)]
    );
}

#[tokio::test]
async fn drive_ws_session_skips_partial_aliases_when_get_entries_fails() {
    let mut seen_aliases = Vec::new();
    let mut seen_events = Vec::new();
    let partial_list = json!([
        {"entity_id": "sensor.ct_1", "disabled_by": null},
        {"entity_id": "sensor.ct_2", "disabled_by": null},
    ]);
    let frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": true, "result": partial_list})),
        text(&json!({
            "id": 2,
            "type": "result",
            "success": true,
            "result": {"sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [null, "Partial"]}},
        })),
        text(
            &json!({"id": 3, "type": "result", "success": false, "error": {"code": "unknown_command"}}),
        ),
        text(&json!({"id": 4, "type": "result", "success": true, "result": null})),
        text(&json!({"id": 5, "type": "result", "success": true, "result": null})),
        text(&json!({"id": 5, "type": "event", "event": {"a": {"sensor.ct_1": {}}}})),
        text(&json!({
            "id": 4,
            "type": "event",
            "event": {"data": {"action": "update", "changes": {"aliases": ["x"]}}},
        })),
    ];
    let list_copy = partial_list;
    let mut ws = FakeWebSocket::new(frames, |payload, queue| {
        let msg_type = payload.get("type").and_then(Value::as_str);
        let msg_id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
        if msg_type == Some("config/entity_registry/list") && msg_id >= 6 {
            queue.push_back(text(&json!({
                "id": msg_id,
                "type": "result",
                "success": true,
                "result": list_copy,
            })));
        } else if msg_type == Some("config/entity_registry/get_entries") && msg_id >= 6 {
            if payload["entity_ids"] == json!(["sensor.ct_1"]) {
                queue.push_back(text(&json!({
                    "id": msg_id,
                    "type": "result",
                    "success": true,
                    "result": {
                        "sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [null, "Partial Refresh"]},
                    },
                })));
            } else {
                queue.push_back(text(&json!({
                    "id": msg_id,
                    "type": "result",
                    "success": false,
                    "error": {"code": "failed"},
                })));
                queue.push_back(text(&json!({
                    "id": 5,
                    "type": "event",
                    "event": {"c": {"sensor.ct_1": {}}},
                })));
                queue.push_back(WsFrame::Closed);
            }
        }
    });
    let (_tx, mut stop_rx) = watch::channel(false);
    let mut on_aliases = |aliases: HashMap<String, Vec<String>>| seen_aliases.push(aliases);
    drive_ws_session(
        &mut ws,
        "tok",
        |ev, phase| seen_events.push((ev, phase)),
        &mut stop_rx,
        Some(&mut on_aliases),
        1,
    )
    .await
    .unwrap();
    assert_eq!(seen_aliases, [] as [HashMap<String, Vec<String>>; 0]);
    assert_eq!(
        seen_events,
        vec![
            (ev(json!({"a": {"sensor.ct_1": {}}})), SyncPhase::Initial),
            (ev(json!({"c": {"sensor.ct_1": {}}})), SyncPhase::Live),
        ]
    );
}

#[tokio::test]
async fn drive_ws_session_returns_error_on_ws_frame_error() {
    let frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": true, "result": null})),
        WsFrame::Error("protocol reset".to_owned()),
    ];
    let mut ws = FakeWebSocket::new(frames, |_, _| {});
    let (_tx, mut stop_rx) = watch::channel(false);
    let err = drive_ws_session(
        &mut ws,
        "tok",
        |_, _| {},
        &mut stop_rx,
        None::<&mut fn(HashMap<String, Vec<String>>)>,
        250,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, WsError::Frame(msg) if msg == "protocol reset"));
}

struct HangingWs;

impl WsSession for HangingWs {
    fn send_command(
        &mut self,
        _command: &WsCommand<'_>,
    ) -> impl std::future::Future<Output = Result<(), WsError>> + Send {
        std::future::ready(Ok(()))
    }

    fn recv_frame(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<WsFrame>, WsError>> + Send {
        std::future::pending()
    }
}

#[tokio::test(start_paused = true)]
async fn drive_ws_session_times_out_when_handshake_hangs() {
    let mut ws = HangingWs;
    let (_tx, mut stop_rx) = watch::channel(false);
    let err = drive_ws_session(
        &mut ws,
        "tok",
        |_, _| {},
        &mut stop_rx,
        None::<&mut fn(HashMap<String, Vec<String>>)>,
        250,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, WsError::Timeout(_)));
}

#[tokio::test]
async fn drive_ws_session_isolates_malformed_entities_and_advances_initial_phase() {
    let frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": true, "result": null})),
        text(&json!({
            "id": 1,
            "type": "event",
            "event": {
                "a": {
                    "sensor.ok": {"s": "on"},
                    "sensor.bad": {"a": "not-a-map"}
                },
                "r": [null, "sensor.gone"]
            }
        })),
        text(&json!({
            "id": 1,
            "type": "event",
            "event": {
                "c": {
                    "sensor.ok": {"+": {"s": "off"}}
                }
            }
        })),
    ];
    let mut seen_events = Vec::new();
    let mut ws = FakeWebSocket::new(frames, |_, _| {});
    let (_tx, mut stop_rx) = watch::channel(false);
    drive_ws_session(
        &mut ws,
        "tok",
        |ev, phase| seen_events.push((ev, phase)),
        &mut stop_rx,
        None::<&mut fn(HashMap<String, Vec<String>>)>,
        250,
    )
    .await
    .unwrap();
    assert_eq!(
        seen_events,
        vec![
            (
                ev(json!({"a": {"sensor.ok": {"s": "on"}}, "r": ["sensor.gone"]})),
                SyncPhase::Initial
            ),
            (
                ev(json!({"c": {"sensor.ok": {"+": {"s": "off"}}}})),
                SyncPhase::Live
            ),
        ]
    );
}

#[tokio::test]
async fn ws_hardening_redacts_token_delays_connected_and_handles_null_success_and_malformed_frame()
{
    use std::time::Duration;

    use ha_monitor::ws_client::{
        HEALTHY_SESSION_THRESHOLD, drive_ws_session_async, should_reset_backoff,
    };

    // WsCommand::Auth Debug output redacts the access token.
    let cmd = WsCommand::Auth {
        access_token: "TOP_SECRET_HA_TOKEN",
    };
    assert!(!format!("{cmd:?}").contains("TOP_SECRET_HA_TOKEN"));

    // Backoff resets only after healthy session uptime threshold.
    assert!(!should_reset_backoff(
        Duration::from_millis(1),
        HEALTHY_SESSION_THRESHOLD
    ));
    assert!(!should_reset_backoff(
        Duration::from_secs(59),
        HEALTHY_SESSION_THRESHOLD
    ));
    assert!(should_reset_backoff(
        HEALTHY_SESSION_THRESHOLD,
        HEALTHY_SESSION_THRESHOLD
    ));

    // should_refresh_aliases triggers on disabled_by transitions.
    assert!(should_refresh_aliases(&json!({
        "data": {"action": "update", "changes": {"disabled_by": "user"}}
    })));

    // connected_tx stays false when subscribe_entities fails (including "success": null).
    let fail_frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": null})),
    ];
    let mut fail_ws = FakeWebSocket::new(fail_frames, |_, _| {});
    let (_stop_tx, mut stop_rx) = watch::channel(false);
    let (conn_tx, conn_rx) = watch::channel(false);
    let mut subscribed_at = None;
    let err = drive_ws_session_async(
        &mut fail_ws,
        "tok",
        |_, _| std::future::ready(true),
        &mut stop_rx,
        None::<&mut fn(HashMap<String, Vec<String>>) -> std::future::Ready<bool>>,
        0,
        Some(&conn_tx),
        &mut subscribed_at,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, WsError::SubscribeFailed(_)));
    assert!(!*conn_rx.borrow());
    assert!(subscribed_at.is_none());

    // Handshake is immediately interrupted by stop_rx.
    let mut hanging_ws = HangingWs;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let stop_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = cancel_tx.send(true);
    });
    let mut sub_cancel = None;
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        drive_ws_session_async(
            &mut hanging_ws,
            "tok",
            |_, _| std::future::ready(true),
            &mut cancel_rx,
            None::<&mut fn(HashMap<String, Vec<String>>) -> std::future::Ready<bool>>,
            250,
            None,
            &mut sub_cancel,
        ),
    )
    .await
    .expect("handshake should exit promptly on stop_rx");
    assert!(res.is_ok());
    stop_handle.await.unwrap();
}

#[tokio::test]
async fn ws_skips_malformed_json_and_handles_zero_batch_size() {
    use ha_monitor::ws_client::drive_ws_session_async;

    let list = json!([{"entity_id": "sensor.ct_1", "disabled_by": null}]);
    let ok_frames = vec![
        text(&json!({"type": "auth_required"})),
        text(&json!({"type": "auth_ok"})),
        text(&json!({"id": 1, "type": "result", "success": true, "result": list})),
        text(&json!({
            "id": 2,
            "type": "result",
            "success": true,
            "result": {"sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": ["Fridge Power"]}},
        })),
        text(&json!({"id": 3, "type": "result", "success": true, "result": null})),
        text(&json!({"id": 4, "type": "result", "success": true, "result": null})),
        WsFrame::Text("not valid json".to_owned()),
        text(&json!({"id": 4, "type": "event", "event": {"a": {"sensor.ct_1": {"s": "10"}}}})),
        WsFrame::Closed,
    ];
    let mut ok_ws = FakeWebSocket::new(ok_frames, |_, _| {});
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (status_tx, status_rx) = watch::channel(false);
    let mut got_aliases = Vec::new();
    let mut got_events = Vec::new();
    let mut subscribed_at = None;
    let mut alias_cb = |a: HashMap<String, Vec<String>>| {
        got_aliases.push(a);
        std::future::ready(true)
    };
    drive_ws_session_async(
        &mut ok_ws,
        "tok",
        |e, p| {
            got_events.push((e, p));
            std::future::ready(true)
        },
        &mut shutdown_rx,
        Some(&mut alias_cb),
        0,
        Some(&status_tx),
        &mut subscribed_at,
    )
    .await
    .unwrap();
    assert!(*status_rx.borrow());
    assert!(subscribed_at.is_some());
    assert_eq!(got_aliases.len(), 1);
    assert_eq!(got_aliases[0]["sensor.ct_1"], vec!["Fridge Power"]);
    assert_eq!(got_events.len(), 1);
}
