use super::*;
use std::os::unix::fs::symlink;

#[test]
fn reconcile_preserves_links_and_dns_precedence_across_renewal_and_apply() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let run = root.path().join("run");
    let etc = root.path().join("etc");
    let kernel = root.path().join("kernel");
    fs::create_dir_all(run.join("katana"))?;
    fs::create_dir(&etc)?;
    fs::write(&kernel, "old")?;
    for file in ["resolv.conf", "hostname"] {
        symlink(run.join(file), etc.join(file))?;
    }
    fs::set_permissions(&etc, Permissions::from_mode(0o555))?;
    let resolv = etc.join("resolv.conf");
    let reconcile =
        |digest: &str, servers: &[&str], lease: &str, request| -> anyhow::Result<String> {
            let mut state = DeclarativeNetworkState {
                dns_servers: servers.iter().map(|s| s.to_string()).collect(),
                search_domains: vec!["lan".into()],
                hostname: Some("node".into()),
                ..Default::default()
            };
            apply(
                &run,
                &kernel,
                digest,
                &mut state,
                &[lease.to_string()],
                request,
            )?;
            assert!(resolv.is_symlink());
            assert_eq!(fs::read_to_string(&kernel)?, "node");
            assert_eq!(fs::read_to_string(etc.join("hostname"))?, "node\n");
            Ok(fs::read_to_string(&resolv)?)
        };
    let configured = &["192.0.2.1"];
    let set = || {
        Some(Request::SetDns(Dns {
            nameservers: vec!["2001:db8::1".into()],
            search_domains: vec!["override.test".into()],
        }))
    };
    let fixed = "nameserver 192.0.2.1\nsearch lan\n";
    let temporary = "nameserver 2001:db8::1\nsearch override.test\n";
    assert_eq!(
        reconcile("a", configured, "192.0.2.2", Some(Request::ApplyConfig))?,
        fixed
    );
    assert_eq!(reconcile("a", configured, "192.0.2.3", None)?, fixed);
    assert_eq!(reconcile("a", configured, "192.0.2.3", set())?, temporary);
    fs::write(&kernel, "drift")?;
    assert_eq!(reconcile("a", configured, "192.0.2.4", None)?, temporary);
    assert_eq!(
        reconcile("a", configured, "192.0.2.4", Some(Request::ApplyConfig))?,
        fixed
    );
    reconcile("a", configured, "192.0.2.4", set())?;
    assert_eq!(
        reconcile("b", &[], "192.0.2.5", None)?,
        "nameserver 192.0.2.5\nsearch lan\n"
    );
    assert_eq!(reconcile("a", configured, "192.0.2.6", None)?, fixed);
    fs::set_permissions(&etc, Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn invalid_override_cannot_inject_resolver_directives() {
    for (ip, domain) in [
        ("192.0.2.1\noptions debug", "example.org"),
        ("::1", "local\nnameserver 192.0.2.1"),
    ] {
        assert!(Dns {
            nameservers: vec![ip.into()],
            search_domains: vec![domain.into()]
        }
        .validate()
        .is_err());
    }
}

#[test]
fn removing_a_hostname_restores_boot_identity_and_dns_only_never_writes_hostname(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let run = temp.path();
    fs::create_dir(run.join("katana"))?;
    let kernel = run.join("kernel");
    fs::write(&kernel, "boot-node\n")?;
    let mut state = DeclarativeNetworkState {
        hostname: Some("managed".into()),
        ..Default::default()
    };
    apply(run, &kernel, "a", &mut state, &[], None)?;
    assert_eq!(fs::read_to_string(&kernel)?, "managed");
    let mut restarted = DeclarativeNetworkState::default();
    apply(
        run,
        &kernel,
        "b",
        &mut restarted,
        &[],
        Some(Request::ApplyConfig),
    )?;
    assert_eq!(fs::read_to_string(&kernel)?, "boot-node");
    assert_eq!(fs::read_to_string(run.join("hostname"))?, "boot-node\n");
    assert_eq!(restarted.hostname.as_deref(), Some("boot-node"));

    let dns = Dns {
        nameservers: vec!["192.0.2.42".into()],
        ..Default::default()
    };
    apply(
        run,
        &run.join("unavailable-kernel"),
        "b",
        &mut state,
        &[],
        Some(Request::SetDns(dns)),
    )?;
    assert_eq!(fs::read_to_string(&kernel)?, "boot-node");
    Ok(())
}

#[test]
fn failed_resolver_publication_preserves_existing_override_and_corruption_recovers(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let run = temp.path();
    fs::create_dir(run.join("katana"))?;
    let kernel = run.join("kernel");
    fs::write(&kernel, "test")?;
    let resolver = run.join("resolv.conf");
    let saved = run.join("katana/dns-override.json");
    let set = |ip: &str| {
        Some(Request::SetDns(Dns {
            nameservers: vec![ip.into()],
            ..Default::default()
        }))
    };
    let reconcile = |request| {
        apply(
            run,
            &kernel,
            "same",
            &mut DeclarativeNetworkState::default(),
            &["192.0.2.3".into()],
            request,
        )
    };
    reconcile(set("192.0.2.1"))?;
    let original = fs::read(&saved)?;
    fs::remove_file(&resolver)?;
    fs::create_dir(&resolver)?;
    assert!(reconcile(set("192.0.2.2")).is_err());
    assert_eq!(fs::read(&saved)?, original);
    fs::remove_dir(&resolver)?;
    reconcile(None)?;
    assert_eq!(fs::read_to_string(&resolver)?, "nameserver 192.0.2.1\n");
    for data in [
        r#"{"truncated": "#,
        r#"["same",{"nameservers":["192.0.2.2"],"search_domains":["lan\noptions debug"]}]"#,
    ] {
        fs::write(&saved, data)?;
        reconcile(None)?;
        assert_eq!(fs::read_to_string(&resolver)?, "nameserver 192.0.2.3\n");
        assert!(!saved.exists());
    }
    Ok(())
}

#[test]
fn same_content_replacement_invalidates_override_even_without_a_socket() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let run = temp.path();
    fs::create_dir(run.join("katana"))?;
    let kernel = run.join("kernel");
    fs::write(&kernel, "test")?;
    let config = run.join("machine.yaml");
    fs::write(&config, "machine: {}\n")?;
    let digest = "same-machine-config";
    let reconcile = |request| {
        apply(
            run,
            &kernel,
            &revision(&config, digest),
            &mut DeclarativeNetworkState::default(),
            &["192.0.2.3".into()],
            request,
        )
    };
    let resolver = run.join("resolv.conf");
    reconcile(Some(Request::SetDns(Dns {
        nameservers: vec!["192.0.2.1".into()],
        ..Default::default()
    })))?;
    reconcile(None)?;
    assert_eq!(fs::read_to_string(&resolver)?, "nameserver 192.0.2.1\n");
    let replacement = run.join("replacement");
    fs::copy(&config, &replacement)?;
    fs::rename(replacement, &config)?;
    reconcile(None)?;
    assert_eq!(fs::read_to_string(&resolver)?, "nameserver 192.0.2.3\n");
    Ok(())
}
