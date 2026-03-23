#![deny(unsafe_code)]

pub mod machine {
    tonic::include_proto!("ironkata.machine.v1");
}

pub mod network {
    tonic::include_proto!("ironkata.network.v1");
}

pub mod workload {
    tonic::include_proto!("ironkata.workload.v1");
}

pub mod gateway {
    tonic::include_proto!("ironkata.gateway.v1");
}

pub mod tenant {
    tonic::include_proto!("ironkata.tenant.v1");
}

pub mod resource {
    tonic::include_proto!("ironkata.resource.v1");
}

pub mod storage {
    tonic::include_proto!("ironkata.storage.v1");
}

pub mod attestation {
    tonic::include_proto!("ironkata.attestation.v1");
}

pub mod secret {
    tonic::include_proto!("ironkata.secret.v1");
}

pub mod trustd {
    tonic::include_proto!("ironkata.trustd.v1");
}

pub mod events_sink {
    tonic::include_proto!("ironkata.events_sink.v1");
}
