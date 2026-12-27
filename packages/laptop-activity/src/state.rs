#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Awake,
    Sleeping,
    Waking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    WaylandIdled,
    WaylandResumed,
    WaylandDisconnected,
    PrepareForSleep(bool),
    WakeGraceElapsed,
    MqttConnected,
    MqttDisconnected,
    SigTerm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ConnectMqtt,
    DisconnectMqtt,
    PublishConnectBurst { is_active: bool },
    PublishState { is_active: bool },
    StartWakeGrace,
    CancelWakeGrace,
    ExitZero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityStateMachine {
    mode: Mode,
    is_active: bool,
    mqtt_connected: bool,
}

impl Default for ActivityStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityStateMachine {
    pub const fn new() -> Self {
        Self {
            mode: Mode::Awake,
            is_active: true,
            mqtt_connected: false,
        }
    }

    pub fn handle(&mut self, event: Event) -> Vec<Action> {
        match (self.mode, event) {
            (_, Event::WaylandIdled) => self.update_activity(false),
            (_, Event::WaylandResumed) => self.update_activity(true),
            (Mode::Awake, Event::MqttConnected) => {
                self.mqtt_connected = true;
                vec![Action::PublishConnectBurst {
                    is_active: self.is_active,
                }]
            }
            (Mode::Awake, Event::MqttDisconnected) => {
                self.mqtt_connected = false;
                Vec::new()
            }
            (Mode::Awake, Event::PrepareForSleep(true)) => {
                self.mode = Mode::Sleeping;
                self.mqtt_connected = false;
                vec![Action::DisconnectMqtt]
            }
            (Mode::Awake, Event::SigTerm | Event::WaylandDisconnected) => {
                self.mqtt_connected = false;
                vec![Action::DisconnectMqtt, Action::ExitZero]
            }
            (Mode::Sleeping, Event::PrepareForSleep(false)) => {
                self.mode = Mode::Waking;
                vec![Action::StartWakeGrace]
            }
            (Mode::Sleeping, Event::SigTerm | Event::WaylandDisconnected) => {
                vec![Action::ExitZero]
            }
            (Mode::Waking, Event::PrepareForSleep(true)) => {
                self.mode = Mode::Sleeping;
                vec![Action::CancelWakeGrace]
            }
            (Mode::Waking, Event::WakeGraceElapsed) => {
                self.mode = Mode::Awake;
                vec![Action::ConnectMqtt]
            }
            (Mode::Waking, Event::SigTerm | Event::WaylandDisconnected) => {
                vec![Action::CancelWakeGrace, Action::ExitZero]
            }
            _ => Vec::new(),
        }
    }

    fn update_activity(&mut self, is_active: bool) -> Vec<Action> {
        let changed = self.is_active != is_active;
        self.is_active = is_active;
        if self.mode == Mode::Awake && changed && self.mqtt_connected {
            vec![Action::PublishState { is_active }]
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine_in_mode(mode: Mode) -> ActivityStateMachine {
        let mut sm = ActivityStateMachine::new();
        match mode {
            Mode::Awake => {}
            Mode::Sleeping => {
                assert_eq!(
                    sm.handle(Event::PrepareForSleep(true)),
                    vec![Action::DisconnectMqtt]
                );
            }
            Mode::Waking => {
                assert_eq!(
                    sm.handle(Event::PrepareForSleep(true)),
                    vec![Action::DisconnectMqtt]
                );
                assert_eq!(
                    sm.handle(Event::PrepareForSleep(false)),
                    vec![Action::StartWakeGrace]
                );
            }
        }
        sm
    }

    #[test]
    fn initial_state_and_connect_burst() {
        let mut sm = ActivityStateMachine::new();
        assert_eq!(sm.mode, Mode::Awake);
        assert!(sm.is_active);
        assert!(!sm.mqtt_connected);

        assert_eq!(
            sm.handle(Event::MqttConnected),
            vec![Action::PublishConnectBurst { is_active: true }]
        );
        assert!(sm.mqtt_connected);
    }

    #[test]
    fn awake_edge_deduplication_and_mqtt_disconnect() {
        let mut sm = ActivityStateMachine::new();
        assert_eq!(sm.handle(Event::WaylandResumed), vec![]);
        assert_eq!(sm.handle(Event::WaylandIdled), vec![]);
        assert!(!sm.is_active);

        assert_eq!(
            sm.handle(Event::MqttConnected),
            vec![Action::PublishConnectBurst { is_active: false }]
        );
        assert_eq!(sm.handle(Event::WaylandIdled), vec![]);
        assert_eq!(
            sm.handle(Event::WaylandResumed),
            vec![Action::PublishState { is_active: true }]
        );
        assert_eq!(sm.handle(Event::WaylandResumed), vec![]);
        assert_eq!(
            sm.handle(Event::WaylandIdled),
            vec![Action::PublishState { is_active: false }]
        );

        assert_eq!(sm.handle(Event::MqttDisconnected), vec![]);
        assert!(!sm.mqtt_connected);
        assert_eq!(sm.handle(Event::WaylandResumed), vec![]);
        assert_eq!(
            sm.handle(Event::MqttConnected),
            vec![Action::PublishConnectBurst { is_active: true }]
        );
    }

    #[test]
    fn sleep_wake_cycle_caches_activity_and_handles_cancel() {
        let mut sm = ActivityStateMachine::new();
        sm.handle(Event::MqttConnected);

        assert_eq!(
            sm.handle(Event::PrepareForSleep(true)),
            vec![Action::DisconnectMqtt]
        );
        assert_eq!(sm.mode, Mode::Sleeping);
        assert!(!sm.mqtt_connected);

        assert_eq!(sm.handle(Event::WaylandIdled), vec![]);
        assert!(!sm.is_active);
        assert_eq!(
            sm.handle(Event::PrepareForSleep(false)),
            vec![Action::StartWakeGrace]
        );
        assert_eq!(sm.mode, Mode::Waking);

        // Quick RTC wake returning to sleep cancels wake grace without MQTT traffic.
        assert_eq!(
            sm.handle(Event::PrepareForSleep(true)),
            vec![Action::CancelWakeGrace]
        );
        assert_eq!(sm.mode, Mode::Sleeping);
        assert!(!sm.mqtt_connected);

        assert_eq!(
            sm.handle(Event::PrepareForSleep(false)),
            vec![Action::StartWakeGrace]
        );
        assert_eq!(sm.handle(Event::WaylandResumed), vec![]);
        assert!(sm.is_active);
        assert_eq!(
            sm.handle(Event::WakeGraceElapsed),
            vec![Action::ConnectMqtt]
        );
        assert_eq!(sm.mode, Mode::Awake);
        assert!(!sm.mqtt_connected);

        assert_eq!(
            sm.handle(Event::MqttConnected),
            vec![Action::PublishConnectBurst { is_active: true }]
        );
    }

    #[test]
    fn exit_events_in_all_modes() {
        for exit_event in [Event::SigTerm, Event::WaylandDisconnected] {
            let mut awake = machine_in_mode(Mode::Awake);
            awake.handle(Event::MqttConnected);
            assert_eq!(
                awake.handle(exit_event),
                vec![Action::DisconnectMqtt, Action::ExitZero]
            );
            assert!(!awake.mqtt_connected);

            let mut sleeping = machine_in_mode(Mode::Sleeping);
            assert_eq!(sleeping.handle(exit_event), vec![Action::ExitZero]);

            let mut waking = machine_in_mode(Mode::Waking);
            assert_eq!(
                waking.handle(exit_event),
                vec![Action::CancelWakeGrace, Action::ExitZero]
            );
        }
    }

    #[test]
    fn ignored_events_leave_state_unchanged() {
        let ignored = [
            (Mode::Awake, Event::PrepareForSleep(false)),
            (Mode::Awake, Event::WakeGraceElapsed),
            (Mode::Sleeping, Event::PrepareForSleep(true)),
            (Mode::Sleeping, Event::WakeGraceElapsed),
            (Mode::Sleeping, Event::MqttConnected),
            (Mode::Sleeping, Event::MqttDisconnected),
            (Mode::Waking, Event::PrepareForSleep(false)),
            (Mode::Waking, Event::MqttConnected),
            (Mode::Waking, Event::MqttDisconnected),
        ];

        for (mode, event) in ignored {
            let mut sm = machine_in_mode(mode);
            let before = sm;
            assert_eq!(sm.handle(event), vec![], "mode={mode:?} event={event:?}");
            assert_eq!(sm, before, "mode={mode:?} event={event:?}");
        }
    }
}
