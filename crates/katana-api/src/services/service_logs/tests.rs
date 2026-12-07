use super::*;
use std::io::Write;

fn append(path: &Path, message: &str, timestamp_ns: u64) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "message": message, "timestamp_ns": timestamp_ns, "level": "warn"
        })
    )
    .unwrap();
}

#[test]
fn filters_and_tails_globally_and_follows_through_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let dirs = [dir.path().to_str().unwrap()];
    let api = dir.path().join("katana-api.log");
    let containerd = dir.path().join("containerd.log");
    append(&api, "old", 1);
    append(&containerd, "container", 2);
    append(&api, "ready", 3);

    let mut reader = ServiceLogs::default();
    let events = reader.read(&dirs, "", Some(2)).unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.message.as_str())
            .collect::<Vec<_>>(),
        ["container", "ready"]
    );
    let filtered = reader.read(&dirs, "api", Some(1)).unwrap();
    assert_eq!(filtered[0].service, "katana-api");
    assert_eq!(filtered[0].level, LogLevel::Warn as i32);
    assert!(reader.read(&dirs, "../api", Some(1)).unwrap().is_empty());

    reader.read(&dirs, "api", Some(10)).unwrap();
    append(&api, "before rotate", 4);
    fs::rename(&api, dir.path().join("katana-api.log.1")).unwrap();
    append(&api, "after rotate", 5);
    let events = reader.read(&dirs, "api", None).unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.message.as_str())
            .collect::<Vec<_>>(),
        ["before rotate", "after rotate"]
    );
    assert!(reader.read(&dirs, "api", None).unwrap().is_empty());
}
