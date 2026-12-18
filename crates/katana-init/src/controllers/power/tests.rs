use super::*;
use evdev::EventType;

#[test]
fn power_press_queues_once_and_ignores_release_repeat_and_other_keys() {
    let event = |key: KeyCode, value| InputEvent::new(EventType::KEY.0, key.0, value);
    assert!(!power_pressed([
        event(KeyCode::KEY_POWER, 0),
        event(KeyCode::KEY_POWER, 2),
        event(KeyCode::KEY_ENTER, 1),
    ]));
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    if power_pressed([event(KeyCode::KEY_POWER, 1), event(KeyCode::KEY_POWER, 1)]) {
        queue_poweroff(&tx);
    }
    assert_eq!(rx.try_recv().unwrap(), HostControlCommand::Poweroff);
    assert!(rx.try_recv().is_err());
}
