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
    assert!(publish(&path, &audit, &mut release).is_err());
    release.artifacts.pop();
    release.artifacts[1].format = "iso".into();
    assert!(publish(&path, &audit, &mut release).is_err());
    for idx in 0..4 {
        let mut incomplete = request("stable");
        incomplete.artifacts[idx].verified = false;
        assert!(publish(&path, &audit, &mut incomplete).is_err());
    }
    assert!(!path.exists() && !audit.exists());
}

#[test]
fn damaged_state_or_unavailable_audit_preserves_old_channels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("channels.json");
    let audit = dir.path().join("audit.log");
    let mut release = request("stable");
    for input in ["{", "{}", r#"{"channels":[{"name":"","version":""}]}"#] {
        fs::write(&path, input).unwrap();
        assert!(publish(&path, &audit, &mut release).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), input);
        assert!(!audit.exists());
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(publish(&path, &audit, &mut release).is_err());
    assert!(!audit.exists());
    fs::remove_dir(&path).unwrap();
    let old = r#"{"channels":[]}"#;
    fs::write(&path, old).unwrap();
    fs::create_dir(&audit).unwrap();
    assert!(publish(&path, &audit, &mut release).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    fs::remove_dir(&audit).unwrap();
    publish(&path, &audit, &mut release).unwrap();
    publish(&path, &audit, &mut release).unwrap();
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
                let mut request = request(channel);
                barrier.wait();
                publish(path, audit, &mut request).unwrap();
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
        let mut release = request("stable");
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
        let original_digest = release.manifest_digest.clone();
        release.source_integrity.catalog_sha256 = "updated".into();
        digest_manifest(&mut release).unwrap();
        publish(&path, &audit, &mut release).unwrap();
        assert_eq!(release.manifest_digest, original_digest);
        assert_eq!(release.source_integrity.catalog_sha256, "catalog");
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
    let mut promotion = request("stable");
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
    publish(&path, &audit, &mut promotion).unwrap();
    publish(&path, &audit, &mut promotion).unwrap();
    assert_eq!(fs::read_to_string(audit).unwrap().lines().count(), 1);
    assert_eq!(read_state(&path).unwrap()[0].version, promotion.version);
}

fn isolated_factory() -> Option<(AppState, String, Schematic)> {
    // Isolate the factory's environment-backed configuration from parallel tests.
    const CHILD: &str = "KATANA_PROMOTION_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let key = "11".repeat(32);
        let public = katana_common::installer_artifact::public_key_hex(&key).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .env_clear()
            .env(CHILD, "1")
            .env("KATANA_FACTORY_WORKSPACE_ROOT", dir.path())
            .env("KATANA_FACTORY_OBJECT_STORE_DIR", dir.path().join("store"))
            .env(
                "KATANA_FACTORY_CHANNELS_FILE",
                dir.path().join("channels.json"),
            )
            .env("KATANA_FACTORY_ENABLE_CHANNEL_MUTATION", "1")
            .env("KATANA_FACTORY_VERSIONS", "v1.0.0,v2.0.0")
            .env("KATANA_FACTORY_SIGNING_KEY_HEX", key)
            .env("KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX", public)
            .status()
            .unwrap();
        assert!(status.success());
        return None;
    }

    let schematic: Schematic = serde_json::from_str(r#"{"customization":{}}"#).unwrap();
    let id = schematic_id(&schematic).unwrap();
    let state = AppState {
        schematics: Arc::new(RwLock::new(HashMap::from([(
            id.clone(),
            schematic.clone(),
        )]))),
        build_locks: Arc::new(Mutex::new(HashMap::new())),
        artifact_store: ArtifactStore::from_env(),
        jobs: JobStore::new(),
        policy: SecurityPolicy::from_env().unwrap(),
    };
    Some((state, id, schematic))
}

#[tokio::test]
async fn catalog_and_aliases_report_unreadable_or_invalid_channel_state() {
    let Some((state, id, schematic)) = isolated_factory() else {
        return;
    };
    let path = channel_state_path().unwrap();
    let latest = format!("{}-installer/{id}/manifests/latest", schematic.platform);
    let assert_stable = |Json(catalog): Json<FactoryCatalog>, expected: &str| {
        let stable = catalog
            .channels
            .iter()
            .find(|c| c.name == "stable")
            .unwrap();
        assert_eq!(stable.version, expected);
    };
    // Bootstrap without a state file, then prefer the explicitly published version.
    assert_stable(catalog(State(state.clone())).await.unwrap(), "v2.0.0");
    let valid = r#"{"channels":[{"name":"stable","version":"v1.0.0"}]}"#;
    fs::write(&path, valid).unwrap();
    assert_stable(catalog(State(state.clone())).await.unwrap(), "v1.0.0");
    assert_eq!(latest_stable_version(&schematic).await.unwrap(), "v1.0.0");

    for contents in [
        Some("{"),
        Some(r#"{"schema_version":"unknown","channels":[]}"#),
        None,
    ] {
        if let Some(data) = contents {
            fs::write(&path, data).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        }
        for error in [
            catalog(State(state.clone())).await.unwrap_err(),
            resolve_version_reference("stable").await.unwrap_err(),
            registry_response(state.clone(), &latest, false)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(error.message.contains("release channel state"));
        }
        if let Some(data) = contents {
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        assert!(!channel_audit_path().unwrap().exists());
    }
}

#[tokio::test]
async fn signed_matrix_and_retries_through_promotion_handler() {
    let Some((state, id, schematic)) = isolated_factory() else {
        return;
    };
    let version = "v1.0.0";
    let channels = channel_state_path().unwrap();
    let audit = channel_audit_path().unwrap();
    let promote = |channel: &str| {
        promote_release(
            State(state.clone()),
            Json(PromoteReleaseRequest {
                channel: channel.to_string(),
                version: version.into(),
                schematic_id: id.clone(),
                formats: vec![],
                commit: true,
            }),
        )
    };
    let iso = artifact_path(&id, version, "iso");
    fs::create_dir_all(iso.parent().unwrap()).unwrap();
    for format in REQUIRED {
        let path = artifact_path(&id, version, format);
        fs::write(&path, format).unwrap();
        builder::write_factory_attestation(
            &id,
            version,
            &schematic.architecture,
            &schematic.platform,
            format,
            &path,
        )
        .await
        .unwrap();
    }
    let (_, alias_digest) = build_artifact_cached(&state, &id, version, "raw-disk")
        .await
        .unwrap();
    assert_eq!(alias_digest, format!("sha256:{}", hex_sha256(b"raw")));
    // Every file and signature is valid, but one signed slot is wrong.
    let other = "b".repeat(64);
    let arch = schematic.architecture.as_str();
    let platform = schematic.platform.as_str();
    for (signed_id, release, architecture, target, format) in [
        (id.as_str(), version, arch, platform, "uki"),
        (&other, version, arch, platform, "iso"),
        (&id, "v2.0.0", arch, platform, "iso"),
        (&id, version, "arm64", platform, "iso"),
        (&id, version, arch, "qemu", "iso"),
    ] {
        builder::write_factory_attestation(signed_id, release, architecture, target, format, &iso)
            .await
            .unwrap();
        let error = promote("preview").await.unwrap_err();
        assert!(
            error.message.contains("attestation does not match"),
            "{}",
            error.message
        );
        assert!(!channels.exists() && !audit.exists());
    }
    builder::write_factory_attestation(&id, version, arch, platform, "iso", &iso)
        .await
        .unwrap();

    let stores = [schematic_dir(), workspace_root().join("store")];
    for root in &stores {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join(".readyz"), b"unrelated").unwrap();
    }
    let (first, second, readiness) = tokio::join!(
        promote("preview"),
        promote("edge"),
        readyz(State(state.clone()))
    );
    let _ = readiness.unwrap();
    let first = first.unwrap().0;
    let second = second.unwrap().0;
    for root in stores {
        assert_eq!(fs::read(root.join(".readyz")).unwrap(), b"unrelated");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }
    let current = json_sha256(&catalog(State(state.clone())).await.unwrap().0).unwrap();
    assert_ne!(first.source_integrity.catalog_sha256, current);
    let retry = promote("preview").await.unwrap().0;
    assert_eq!(
        serde_json::to_value(&retry).unwrap(),
        serde_json::to_value(&first).unwrap()
    );
    let log = fs::read_to_string(&audit).unwrap();
    assert_eq!(log.lines().count(), 2);
    let entries = read_state(&channels).unwrap();
    for response in [&first, &second] {
        assert!(entries
            .iter()
            .any(|c| c.name == response.channel && c.version == version));
        assert_eq!(log.matches(&response.transaction_id).count(), 1);
        assert_eq!(log.matches(&response.manifest_digest).count(), 1);
    }

    let damaged = log.replace(&first.manifest_digest, "invalid");
    fs::write(&audit, &damaged).unwrap();
    let before = fs::read(&channels).unwrap();
    assert!(promote("preview").await.is_err());
    assert_eq!(fs::read(&channels).unwrap(), before);
    assert_eq!(fs::read_to_string(audit).unwrap(), damaged);
}
