use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use katana_gateway::maps::TenantVniEntry;
use katana_gateway::pinned::PinnedMaps;
use katana_gateway::rules::{Action, Direction, GatewayRule};
use katana_gateway::{published_ports, EbpfLoader, GatewayConfig, RuleEngine};
use nix::sched::{setns, CloneFlags};
use uuid::Uuid;

const VNI: u32 = 42;
const CLIENT: &str = "katana-bpf-test-client";
const WORKLOAD: &str = "katana-bpf-test-workload";
const UPLINK: &str = "kgtest0";
const VETH: &str = "ktwtest0";
const BRIDGE: &str = "ktb2a";
const PUBLISHED: &str = "192.0.2.1:8080";

#[tokio::test]
#[ignore = "requires an isolated privileged Linux VM with bpffs, iproute2 and nftables"]
async fn published_port_policy_populates_pinned_maps_and_drops_packets() {
    let id = Uuid::new_v4();
    let pins = PathBuf::from("/sys/fs/bpf").join(format!("katana_test_{}", id.simple()));
    let rule_state = PathBuf::from("/run").join(format!("gateway-test-{id}.json"));
    let _cleanup = Cleanup {
        id,
        pins: pins.clone(),
        rule_state: rule_state.clone(),
    };
    ip(&["netns", "add", CLIENT]);
    ip(&["netns", "add", WORKLOAD]);
    ip(&[
        "link", "add", UPLINK, "type", "veth", "peer", "name", "eth0", "netns", CLIENT,
    ]);
    ip(&["address", "add", "192.0.2.1/24", "dev", UPLINK]);
    ip(&["link", "set", UPLINK, "up"]);
    ip(&[
        "-n",
        CLIENT,
        "address",
        "add",
        "192.0.2.2/24",
        "dev",
        "eth0",
    ]);
    ip(&["-n", CLIENT, "link", "set", "eth0", "up"]);
    ip(&["link", "add", BRIDGE, "type", "bridge"]);
    ip(&["address", "add", "10.42.0.1/24", "dev", BRIDGE]);
    ip(&["link", "set", BRIDGE, "up"]);
    ip(&[
        "link", "add", VETH, "type", "veth", "peer", "name", "eth0", "netns", WORKLOAD,
    ]);
    ip(&["link", "set", VETH, "master", BRIDGE, "up"]);
    ip(&[
        "-n",
        WORKLOAD,
        "address",
        "add",
        "10.42.0.2/24",
        "dev",
        "eth0",
    ]);
    ip(&["-n", WORKLOAD, "link", "set", "eth0", "up"]);
    ip(&[
        "-n",
        WORKLOAD,
        "route",
        "add",
        "default",
        "via",
        "10.42.0.1",
    ]);

    let config = GatewayConfig {
        uplink_interface: UPLINK.into(),
        bpf_map_dir: pins.clone(),
        ..Default::default()
    };
    let (mut loader, maps) = EbpfLoader::load(&config).unwrap();
    let pinned = PinnedMaps::new(&pins);
    pinned
        .put_tenant(
            VNI,
            TenantVniEntry {
                tenant_id: [b'a'; 36],
                subnet_ip: u32::from(Ipv4Addr::new(10, 42, 0, 0)),
                subnet_mask: 0xffff_ff00,
                flags: 3,
            },
        )
        .unwrap();
    loader.reconcile_interfaces(&maps).await.unwrap();

    let bridge = ifindex(BRIDGE);
    let veth = ifindex(VETH);
    assert_eq!(
        pinned.inspect("TENANT_VNI_MAP", 0).unwrap().entries.len(),
        1
    );
    let indices = pinned.inspect("TENANT_IFINDEX_MAP", 0).unwrap();
    for index in [bridge, veth] {
        assert!(indices
            .entries
            .contains(&(index.to_ne_bytes().to_vec(), VNI.to_ne_bytes().to_vec())));
    }
    assert_eq!(
        pinned.inspect("TENANT_VNI_IFINDEX_MAP", 0).unwrap().entries,
        vec![(VNI.to_ne_bytes().to_vec(), bridge.to_ne_bytes().to_vec())]
    );

    published_ports::prepare().unwrap();
    published_ports::install(
        id,
        VNI,
        "10.42.0.2".parse().unwrap(),
        &["8080:80".parse().unwrap()],
    )
    .unwrap();
    let listener = in_namespace(WORKLOAD, || TcpListener::bind("10.42.0.2:80").unwrap());
    let mut client = open_connection().unwrap();
    let (mut server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    client.write_all(b"a").unwrap();
    server.read_exact(&mut [0]).unwrap();

    let engine = RuleEngine::open(rule_state.clone(), pinned.clone()).unwrap();
    let established_drop = engine
        .add_rule(VNI, packet_rule(Action::Drop, 8080, 100))
        .await
        .unwrap();
    client.write_all(b"b").unwrap();
    assert!(matches!(
        server.read_exact(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ));
    engine.remove_rule(&established_drop).await.unwrap();
    for port in [8080, 80] {
        let before = pinned.stats().unwrap();
        let rule = engine
            .add_rule(VNI, packet_rule(Action::Drop, port, 100))
            .await
            .unwrap();
        assert_eq!(pinned.active_rules().unwrap(), 1);
        assert_eq!(pinned.inspect("RULES_MAP", 0).unwrap().entries.len(), 1);
        assert!(!connect(), "DROP failed on port {port}");
        let after = pinned.stats().unwrap();
        assert!(after.packets_dropped > before.packets_dropped);
        assert!(after.packets_passed > 0);
        assert!(after.bytes_passed > 0);

        let allow = engine
            .add_rule(VNI, packet_rule(Action::Allow, 80, 1))
            .await
            .unwrap();
        assert!(connect(), "higher-priority ALLOW should take precedence");
        engine.remove_rule(&allow).await.unwrap();
        engine.remove_rule(&rule).await.unwrap();
        assert_eq!(pinned.active_rules().unwrap(), 0);
        assert!(connect(), "removing DROP should restore access");
    }
    assert_eq!(pinned.inspect("STATS_MAP", 0).unwrap().entries.len(), 3);
    assert!(!pinned.inspect("CONN_TRACK", 0).unwrap().entries.is_empty());

    let retained = engine
        .add_rule(VNI, packet_rule(Action::Drop, 8080, 100))
        .await
        .unwrap();
    drop(engine);
    drop(loader);
    drop(maps);
    let (mut loader, maps) = EbpfLoader::load(&config).unwrap();
    loader.reconcile_interfaces(&maps).await.unwrap();
    let engine = RuleEngine::open(rule_state, pinned.clone()).unwrap();
    assert_eq!(engine.list_rules(Some("test")).await[0].id, retained);
    assert!(
        !connect(),
        "restarting the gateway should reopen the pinned policy"
    );
    engine.remove_rule(&retained).await.unwrap();

    ip(&["link", "del", VETH]);
    loader.reconcile_interfaces(&maps).await.unwrap();
    assert_eq!(
        pinned
            .inspect("TENANT_IFINDEX_MAP", 0)
            .unwrap()
            .entries
            .len(),
        1
    );
    ip(&["link", "del", BRIDGE]);
    pinned.remove_tenant(VNI).unwrap();
    loader.reconcile_interfaces(&maps).await.unwrap();
    for name in [
        "TENANT_VNI_MAP",
        "TENANT_IFINDEX_MAP",
        "TENANT_VNI_IFINDEX_MAP",
        "RULES_MAP",
    ] {
        assert!(
            pinned.inspect(name, 0).unwrap().entries.is_empty(),
            "{name}"
        );
    }
}

fn packet_rule(action: Action, port: u16, priority: u32) -> GatewayRule {
    GatewayRule {
        id: String::new(),
        tenant: "test".into(),
        direction: Direction::Ingress,
        action,
        src_cidr: Some("192.0.2.0/24".into()),
        dst_cidr: Some("10.42.0.0/24".into()),
        proto: Some(6),
        port_range: Some((port, port)),
        priority,
    }
}

fn connect() -> bool {
    open_connection().is_ok()
}

fn open_connection() -> io::Result<TcpStream> {
    in_namespace(CLIENT, || {
        let addr: SocketAddr = PUBLISHED.parse().unwrap();
        TcpStream::connect_timeout(&addr, Duration::from_millis(500))
    })
}

fn in_namespace<T: Send + 'static>(
    name: &'static str,
    run: impl FnOnce() -> T + Send + 'static,
) -> T {
    std::thread::spawn(move || {
        let ns = File::open(format!("/run/netns/{name}")).unwrap();
        setns(ns, CloneFlags::CLONE_NEWNET).unwrap();
        run()
    })
    .join()
    .unwrap()
}

fn ifindex(name: &str) -> u32 {
    fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn ip(args: &[&str]) {
    let output = Command::new("ip").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "ip {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Cleanup {
    id: Uuid,
    pins: PathBuf,
    rule_state: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = published_ports::remove(self.id);
        for name in [CLIENT, WORKLOAD] {
            let _ = Command::new("ip").args(["netns", "del", name]).output();
        }
        let _ = Command::new("ip").args(["link", "del", BRIDGE]).output();
        let _ = fs::remove_dir_all(&self.pins);
        let _ = fs::remove_file(&self.rule_state);
    }
}
