use super::*;

fn fixture(dir: &Path) -> TaskOutput {
    TaskOutput {
        dir: dir.join("pipes"),
        log: dir.join("workloads").join("test.log"),
    }
}

fn records(log: &str, stream: &str) -> Vec<String> {
    log.lines()
        .filter_map(|record| {
            let (timestamp, rest) = record.split_once(' ').unwrap();
            chrono::DateTime::parse_from_rfc3339(timestamp).unwrap();
            let (tag, line) = rest.split_once(' ').unwrap();
            assert!(matches!(tag, "stdout" | "stderr"));
            (tag == stream).then(|| line.to_owned())
        })
        .collect()
}

#[tokio::test]
async fn drains_both_streams_before_start_and_flushes_at_eof() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let output = fixture(dir.path());
    let (keepers, drains) = output.prepare().await?;
    let open = PipeOptions::new();
    let mut stdout = open.open_sender(output.stdout())?;
    let mut stderr = open.open_sender(output.stderr())?;
    let write =
        |mut pipe: Sender, byte| async move { pipe.write_all(&vec![byte; 256 * 1024]).await };

    // Fill both pipes beyond their capacity while the startup keepers are held.
    tokio::time::timeout(Duration::from_secs(5), async {
        stdout.write_all(b"st").await?;
        stdout.write_all(b"art\r\n").await?;
        stderr.write_all(b"error\n\n").await?;
        tokio::try_join!(write(stdout, b'o'), write(stderr, b'e'))
    })
    .await??;
    drop(keepers);
    drains.finish().await;
    let log = tokio::fs::read_to_string(&output.log).await?;
    let stdout = records(&log, "stdout");
    let stderr = records(&log, "stderr");
    assert_eq!(stdout[0], "start");
    assert_eq!(stderr[..2], ["error", ""]);
    assert_eq!(stdout[1..].concat(), "o".repeat(256 * 1024));
    assert_eq!(stderr[2..].concat(), "e".repeat(256 * 1024));

    output.remove_fifos().await?;
    assert!(!output.dir.exists());
    let (keepers, drains) = output.prepare().await?;
    let mut stderr = open.open_sender(output.stderr())?;
    stderr.write_all(b"after restart").await?;
    drop((stderr, keepers));
    drains.finish().await;
    let restarted = tokio::fs::read_to_string(&output.log).await?;
    assert!(restarted.starts_with(&log));
    assert_eq!(
        records(&restarted, "stderr").last().unwrap(),
        "after restart"
    );

    output.remove_log().await?;
    assert!(!output.log.exists());
    Ok(())
}

#[tokio::test]
async fn rotates_at_the_size_cap_and_keeps_the_latest_segment() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir()?;
    let output = fixture(dir.path());
    let mut initial = WorkloadLog::open(output.log.clone()).await?;
    initial.file.set_len(MAX_LOG_BYTES - 1).await?;
    initial.bytes = MAX_LOG_BYTES - 1;
    initial.append(b"\n").await?;
    let filled = initial.file.metadata().await?;
    assert_eq!(filled.len(), MAX_LOG_BYTES);
    initial.append(b"latest output\n").await?;
    initial.append(b"more output\n").await?;

    let rotated = initial.file.metadata().await?;
    assert_ne!(rotated.ino(), filled.ino());
    assert_eq!(
        tokio::fs::read(&output.log).await?,
        b"latest output\nmore output\n"
    );
    Ok(())
}

#[tokio::test]
async fn separates_new_records_from_untagged_output_from_previous_releases() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("workload.log");
    tokio::fs::write(&path, "old output").await?;
    let mut log = WorkloadLog::open(path.clone()).await?;
    let mut record = Vec::new();
    append_record(&mut record, "stdout", b"new output");
    log.append(&record).await?;
    let output = tokio::fs::read(path).await?;
    assert_eq!(output, [b"old output\n".as_slice(), &record].concat());
    Ok(())
}

#[tokio::test]
async fn drains_to_sink_when_opening_or_writing_the_log_fails() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut output = fixture(dir.path());
    for path in [dir.path(), Path::new("/dev/full")] {
        output.log = path.to_owned();
        let (keepers, drains) = output.prepare().await?;
        let mut stdout = PipeOptions::new().open_sender(output.stdout())?;
        tokio::time::timeout(
            Duration::from_secs(5),
            stdout.write_all(&vec![0; 256 * 1024]),
        )
        .await??;
        drop((stdout, keepers));
        drains.finish().await;
        output.remove_fifos().await?;
    }
    Ok(())
}
