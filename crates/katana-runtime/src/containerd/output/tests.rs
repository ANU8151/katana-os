use super::*;

fn fixture(dir: &Path) -> TaskOutput {
    TaskOutput {
        dir: dir.join("pipes"),
        log: dir.join("workloads").join("test.log"),
    }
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
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        stdout.write_all(b"start").await?;
        stderr.write_all(b"start").await?;
        tokio::try_join!(write(stdout, b'o'), write(stderr, b'e'))
    })
    .await??;
    drop(keepers);
    drains.finish().await;
    let log = tokio::fs::read(&output.log).await?;
    assert_eq!(log.len(), 512 * 1024 + 10);
    assert_eq!(log.iter().filter(|&&byte| byte == b'o').count(), 256 * 1024);
    assert_eq!(log.iter().filter(|&&byte| byte == b'e').count(), 256 * 1024);
    output.remove().await?;
    assert!(!output.dir.exists());
    Ok(())
}

#[tokio::test]
async fn truncates_full_log_before_appending_new_output() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let output = fixture(dir.path());
    let initial = WorkloadLog::open(&output.log).await?;
    initial.file.set_len(MAX_LOG_BYTES).await?;
    drop(initial);

    let (keepers, drains) = output.prepare().await?;
    let mut stdout = PipeOptions::new().open_sender(output.stdout())?;
    stdout.write_all(b"latest output").await?;
    drop((stdout, keepers));
    drains.finish().await;

    assert_eq!(tokio::fs::read(&output.log).await?, b"latest output");
    Ok(())
}

#[tokio::test]
async fn drains_to_sink_when_opening_or_writing_the_log_fails() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut output = fixture(dir.path());
    output.log = dir.path().to_owned(); // A directory cannot be opened for appending.
    let (keepers, drains) = output.prepare().await?;
    let mut stdout = PipeOptions::new().open_sender(output.stdout())?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stdout.write_all(&vec![0; 256 * 1024]),
    )
    .await??;
    drop((stdout, keepers));
    drains.finish().await;
    output.remove().await?;

    output.log = PathBuf::from("/dev/full");
    let (keepers, drains) = output.prepare().await?;
    let mut stderr = PipeOptions::new().open_sender(output.stderr())?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stderr.write_all(&vec![0; 256 * 1024]),
    )
    .await??;
    drop((stderr, keepers));
    drains.finish().await;
    Ok(())
}
