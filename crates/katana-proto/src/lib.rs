#![deny(unsafe_code)]

pub mod machine {
    tonic::include_proto!("katana.machine.v1");
}

pub mod network {
    tonic::include_proto!("katana.network.v1");
}

pub mod workload {
    tonic::include_proto!("katana.workload.v1");
}

pub mod gateway {
    tonic::include_proto!("katana.gateway.v1");
}

pub mod tenant {
    tonic::include_proto!("katana.tenant.v1");
}

pub mod resource {
    tonic::include_proto!("katana.resource.v1");
}

pub mod storage {
    tonic::include_proto!("katana.storage.v1");
}

pub mod attestation {
    tonic::include_proto!("katana.attestation.v1");
}

pub mod secret {
    tonic::include_proto!("katana.secret.v1");
}

pub mod trustd {
    tonic::include_proto!("katana.trustd.v1");
}

pub mod events_sink {
    tonic::include_proto!("katana.events_sink.v1");
}

// Match the protobuf package hierarchy for the cross-package ApplyMode reference.
mod katana {
    pub mod machine {
        pub use crate::machine as v1;
    }

    pub mod maintenance {
        pub mod v1 {
            tonic::include_proto!("katana.maintenance.v1");
        }
    }
}

pub use katana::maintenance::v1 as maintenance;
