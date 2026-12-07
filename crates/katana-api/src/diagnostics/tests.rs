use super::*;
use katana_gateway::{control::LoadedMarker, GatewayConfig};

#[test]
fn gateway_check_is_ok_only_while_the_loaded_marker_exists() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(check_gateway_loaded(temp.path()).1, CheckStatus::Warn);

    let marker = LoadedMarker::publish(temp.path(), &GatewayConfig::default()).unwrap();
    assert_eq!(check_gateway_loaded(temp.path()).1, CheckStatus::Ok);

    drop(marker);
    assert_eq!(check_gateway_loaded(temp.path()).1, CheckStatus::Warn);
}
