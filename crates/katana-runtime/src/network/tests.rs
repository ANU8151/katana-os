use super::*;

#[test]
fn allocation_skips_gateway_and_assigned_ips_and_detects_exhaustion() {
    let subnet = "10.100.0.0/29".parse().unwrap();
    let used = (2..=5).map(|n| Ipv4Addr::new(10, 100, 0, n)).collect();
    let network = WorkloadNetwork::allocate(42, subnet, &used).unwrap();
    assert_eq!(network.ip, Ipv4Addr::new(10, 100, 0, 6));
    assert!(WorkloadNetwork::allocate(42, "10.100.0.0/30".parse().unwrap(), &used).is_err());
}
