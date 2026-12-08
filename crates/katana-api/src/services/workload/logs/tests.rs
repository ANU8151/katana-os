use super::*;
use futures::StreamExt;
use tokio::io::AsyncWriteExt;

const TIME: &str = "2026-12-08T16:38:58.231Z";

#[test]
fn parses_stream_headers_and_passes_legacy_output_through() {
    assert_eq!(
        parse_record(format!("{TIME} stderr   error "), true),
        WorkloadLogEntry {
            timestamp: TIME.into(),
            stream: "stderr".into(),
            message: "  error ".into(),
        },
    );
    assert_eq!(
        parse_record(format!("{TIME} stdout "), false),
        WorkloadLogEntry {
            stream: "stdout".into(),
            ..Default::default()
        },
    );
    let legacy = "ordinary stdout without a timestamp";
    assert_eq!(parse_record(legacy.into(), true).message, legacy);
}

#[tokio::test]
async fn tails_complete_lines_and_legacy_output_across_read_boundaries() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.log");
    let (_, deleted) = watch::channel(false);
    for (contents, tail, expected) in [
        (String::new(), None, vec![]),
        ("only one".into(), Some(10), vec!["only one"]),
        ("one\ntwo\nthree".into(), Some(2), vec!["two", "three"]),
        ("one\ntwo\n\n".into(), Some(1), vec![""]),
        ("one\ntwo\n".into(), Some(0), vec![]),
        (
            format!("{}\nlast\n", "a".repeat(16384)),
            Some(1),
            vec!["last"],
        ),
    ] {
        tokio::fs::write(&path, contents).await?;
        let request = WorkloadLogsRequest {
            tail,
            ..Default::default()
        };
        let lines = stream(path.clone(), deleted.clone(), request)
            .map(|entry| entry.unwrap().message)
            .collect::<Vec<_>>()
            .await;
        assert_eq!(lines, expected);
    }
    tokio::fs::write(&path, "line\n".repeat(120)).await?;
    assert_eq!(
        stream(path, deleted, WorkloadLogsRequest::default())
            .count()
            .await,
        100,
    );
    Ok(())
}

#[tokio::test]
async fn follow_waits_for_output_survives_rotation_and_stops_on_deletion() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.log");
    let (deleted_tx, deleted) = watch::channel(false);
    let mut logs = stream(
        path.clone(),
        deleted,
        WorkloadLogsRequest {
            tail: Some(0),
            follow: true,
            timestamps: true,
            ..Default::default()
        },
    );
    assert!(tokio::time::timeout(Duration::from_millis(25), logs.next())
        .await
        .is_err());

    tokio::fs::write(&path, format!("{TIME} stdout first\n{TIME} stderr par")).await?;
    let first = tokio::time::timeout(Duration::from_secs(2), logs.next())
        .await?
        .unwrap()?;
    assert_eq!(
        (first.timestamp.as_str(), first.message.as_str()),
        (TIME, "first")
    );
    assert!(tokio::time::timeout(Duration::from_millis(25), logs.next())
        .await
        .is_err());
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await?;
    file.write_all(b"tial\n").await?;
    file.flush().await?;
    let rotated = temp.path().join("rotated.log");
    tokio::fs::write(&rotated, format!("{TIME} stdout next\n")).await?;
    tokio::fs::rename(rotated, path).await?;

    for expected in ["partial", "next"] {
        let line = tokio::time::timeout(Duration::from_secs(2), logs.next())
            .await?
            .unwrap()?;
        assert_eq!(line.message, expected);
    }
    deleted_tx.send_replace(true);
    assert!(tokio::time::timeout(Duration::from_secs(2), logs.next())
        .await?
        .is_none());
    Ok(())
}

fn summary(id: &str, tenant: &str, workload: &str) -> WorkloadSummary {
    WorkloadSummary {
        vm_id: id.into(),
        tenant: tenant.into(),
        workload_name: workload.into(),
        image: String::new(),
        state: "Failed".into(),
        vcpus: 1,
        memory_mb: 256,
        vsock_cid: None,
        started_at_unix: None,
        volume_ids: vec![],
        ip: String::new(),
        ports: vec![],
    }
}

#[test]
fn resolves_failed_workloads_by_name_or_id_only_inside_the_tenant() {
    let workloads = [
        summary("id-one", "demo", "app"),
        summary("id-two", "other", "app"),
        summary("id-three", "tenant-uuid", "legacy"),
    ];
    for (target, expected) in [
        ("app", "id-one"),
        ("id-one", "id-one"),
        ("legacy", "id-three"),
    ] {
        assert_eq!(
            resolve_target(&workloads, "demo", "tenant-uuid", target).unwrap(),
            expected
        );
    }
    assert_eq!(
        resolve_target(&workloads, "demo", "tenant-uuid", "id-two")
            .unwrap_err()
            .code(),
        tonic::Code::NotFound,
    );
}
