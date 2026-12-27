use super::*;

fn request(channel: &str) -> PromoteReleaseResponse {
    let mut response = PromoteReleaseResponse {
        schema_version: "test",
        transaction_id: format!("tx-{channel}"),
        promotion_state: "committed",
        committed: true,
        channel: channel.into(),
        version: "v1.0.0".into(),
        schematic_id: "a".repeat(64),
        artifact_matrix_digest: "matrix".into(),
        manifest_digest: String::new(),
        channel_state_path: None,
        audit_path: None,
        source_integrity: PromotionSourceIntegrity {
            catalog_sha256: "catalog".into(),
            readyz_sha256: "ready".into(),
        },
        artifacts: REQUIRED
            .iter()
            .map(|format| PromotionArtifact {
                format: format.to_string(),
                digest: "sha256:42".into(),
                download_url: String::new(),
                cached: true,
                verified: true,
            })
            .collect(),
    };
    digest_manifest(&mut response).unwrap();
    response
}

#[test]
fn only_the_complete_verified_matrix_can_publish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("channels.json");
    let audit = dir.path().join("audit.log");
    let all = formats(&[]).unwrap();
    let mut reversed = all.clone();
    reversed.reverse();
    assert_eq!(formats(&reversed).unwrap(), all);
    assert!(formats(&all[..1]).is_err());
    let mut release = request("stable");
    release.artifacts.push(release.artifacts[0].clone());
    assert!(publish(&path, &audit, &release).is_err());
    release.artifacts.pop();
    release.artifacts[1].format = "iso".into();
    assert!(publish(&path, &audit, &release).is_err());
    for idx in 0..4 {
        let mut incomplete = request("stable");
        incomplete.artifacts[idx].verified = false;
        assert!(publish(&path, &audit, &incomplete).is_err());
    }
    assert!(!path.exists() && !audit.exists());
}

#[test]
fn damaged_state_or_unavailable_audit_preserves_old_channels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("channels.json");
    let audit = dir.path().join("audit.log");
    let release = request("stable");
    for input in ["{", "{}", r#"{"channels":[{"name":"","version":""}]}"#] {
        fs::write(&path, input).unwrap();
        assert!(publish(&path, &audit, &release).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), input);
        assert!(!audit.exists());
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(publish(&path, &audit, &release).is_err());
    assert!(!audit.exists());
    fs::remove_dir(&path).unwrap();
    let old = r#"{"channels":[]}"#;
    fs::write(&path, old).unwrap();
    fs::create_dir(&audit).unwrap();
    assert!(publish(&path, &audit, &release).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    fs::remove_dir(&audit).unwrap();
    publish(&path, &audit, &release).unwrap();
    publish(&path, &audit, &release).unwrap();
    assert_eq!(fs::read_to_string(audit).unwrap().lines().count(), 1);
}

#[test]
fn concurrent_commits_preserve_both_channels_and_log_each_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("channels.json");
    let audit = dir.path().join("audit.log");
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for channel in ["stable", "edge"] {
            let (path, audit, barrier) = (&path, &audit, &barrier);
            scope.spawn(move || {
                let request = request(channel);
                barrier.wait();
                publish(path, audit, &request).unwrap();
            });
        }
    });
    let state = read_state(&path).unwrap();
    let log = fs::read_to_string(audit).unwrap();
    assert_eq!(log.lines().count(), 2);
    for name in ["stable", "edge"] {
        assert!(state
            .iter()
            .any(|c| c.name == name && c.version == "v1.0.0"));
        assert_eq!(log.matches(&format!("tx-{name}")).count(), 1);
    }
}

#[test]
fn torn_audit_and_interrupted_state_rename_recover_exactly_once() {
    for written in [0, 5, usize::MAX] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("channels.json");
        let audit = dir.path().join("audit.log");
        let journal = dir.path().join(".channels.json.pending");
        let release = request("stable");
        let pending = Pending {
            audit: audit.clone(),
            offset: 0,
            event: audit_event(&release),
            state: ChannelStateFile {
                schema_version: channel_state_schema_version(),
                channels: vec![FactoryChannel {
                    name: "stable".into(),
                    version: release.version.clone(),
                }],
            },
        };
        replace(&journal, &serde_json::to_vec(&pending).unwrap()).unwrap();
        let mut bytes = serde_json::to_vec(&pending.event).unwrap();
        bytes.push(b'\n');
        fs::write(&audit, &bytes[..written.min(bytes.len())]).unwrap();
        publish(&path, &audit, &release).unwrap();
        assert_eq!(fs::read(audit).unwrap(), bytes);
        assert_eq!(read_state(&path).unwrap()[0].version, release.version);
        assert!(!journal.exists());
    }
}

#[test]
fn append_error_after_prepare_keeps_old_state_then_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("channels.json");
    let audit = dir.path().join("audit.log");
    let journal = dir.path().join(".channels.json.pending");
    let promotion = request("stable");
    let pending = Pending {
        audit: audit.clone(),
        offset: 0,
        event: audit_event(&promotion),
        state: ChannelStateFile {
            schema_version: channel_state_schema_version(),
            channels: vec![FactoryChannel {
                name: "stable".into(),
                version: promotion.version.clone(),
            }],
        },
    };
    let old = br#"{"channels":[]}"#;
    fs::write(&path, old).unwrap();
    replace(&journal, &serde_json::to_vec(&pending).unwrap()).unwrap();
    fs::write(&audit, []).unwrap();
    let mut read_only = File::open(&audit).unwrap();
    assert!(finish(&pending, &path, &journal, &mut read_only).is_err());
    assert_eq!(fs::read(&path).unwrap(), old);
    assert_eq!(fs::metadata(&audit).unwrap().len(), 0);
    assert!(journal.exists());
    publish(&path, &audit, &promotion).unwrap();
    publish(&path, &audit, &promotion).unwrap();
    assert_eq!(fs::read_to_string(audit).unwrap().lines().count(), 1);
    assert_eq!(read_state(&path).unwrap()[0].version, promotion.version);
}
