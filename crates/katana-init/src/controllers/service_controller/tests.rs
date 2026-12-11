use super::render_ntpd_config;
use katana_common::machine_config::TimeSpec;

#[test]
fn ntpd_is_configured_for_enabled_servers_only() {
    let mut time = TimeSpec::default();
    assert_eq!(render_ntpd_config(&time).unwrap(), None);
    time.servers = vec!["0.pool.ntp.org".into(), "::1".into()];
    let config = render_ntpd_config(&time).unwrap().unwrap();
    assert!(config.contains("port 0\n"));
    assert!(config.contains("server 0.pool.ntp.org iburst\n"));
    assert!(config.contains("server ::1 iburst\n"));

    time.disabled = true;
    assert_eq!(render_ntpd_config(&time).unwrap(), None);
    time.disabled = false;
    time.servers.push("server.example\nallow all".into());
    assert!(render_ntpd_config(&time).is_err());
}
