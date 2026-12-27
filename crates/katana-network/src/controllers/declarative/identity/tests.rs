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
