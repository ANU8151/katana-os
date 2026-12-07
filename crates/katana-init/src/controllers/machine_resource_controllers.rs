use crate::controllers::service_reconciler::{
    boot_measurement_resource, boot_meta_resource, connectivity_resource,
    factory_artifact_resource, machine_config_resource, network_address_resource,
    network_lease_resource, network_link_resource, pki_identity_resource, runtime_class_resource,
    runtime_status_resource, state_disk_resource, upgrade_health_policy_resource,
};

struct MachineConfigController;
struct BootMetadataController;
struct BootMeasurementController;
struct NetworkLinkController;
struct NetworkLeaseController;
struct NetworkAddressController;
struct ConnectivityController;
struct StateDiskController;
struct PkiIdentityController;
struct FactoryArtifactController;
struct UpgradeHealthPolicyController;
struct RuntimeClassController;
struct RuntimeStatusController;

impl crate::resources::ResourceController for MachineConfigController {
    fn name(&self) -> &'static str {
        "MachineConfigController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![machine_config_resource()]
    }
}

impl crate::resources::ResourceController for BootMetadataController {
    fn name(&self) -> &'static str {
        "BootMetadataController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        boot_meta_resource().into_iter().collect()
    }
}

impl crate::resources::ResourceController for BootMeasurementController {
    fn name(&self) -> &'static str {
        "BootMeasurementController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![boot_measurement_resource()]
    }
}

impl crate::resources::ResourceController for NetworkLinkController {
    fn name(&self) -> &'static str {
        "NetworkLinkController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_link_resource()]
    }
}

impl crate::resources::ResourceController for NetworkLeaseController {
    fn name(&self) -> &'static str {
        "NetworkLeaseController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_lease_resource()]
    }
}

impl crate::resources::ResourceController for NetworkAddressController {
    fn name(&self) -> &'static str {
        "NetworkAddressController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_address_resource()]
    }
}

impl crate::resources::ResourceController for ConnectivityController {
    fn name(&self) -> &'static str {
        "ConnectivityController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![connectivity_resource()]
    }
}

impl crate::resources::ResourceController for StateDiskController {
    fn name(&self) -> &'static str {
        "StateDiskController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![state_disk_resource()]
    }
}

impl crate::resources::ResourceController for PkiIdentityController {
    fn name(&self) -> &'static str {
        "PKIIdentityController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![pki_identity_resource()]
    }
}

impl crate::resources::ResourceController for FactoryArtifactController {
    fn name(&self) -> &'static str {
        "FactoryArtifactController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![factory_artifact_resource()]
    }
}

impl crate::resources::ResourceController for UpgradeHealthPolicyController {
    fn name(&self) -> &'static str {
        "UpgradeHealthPolicyController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![upgrade_health_policy_resource()]
    }
}

impl crate::resources::ResourceController for RuntimeClassController {
    fn name(&self) -> &'static str {
        "RuntimeClassController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![runtime_class_resource()]
    }
}

impl crate::resources::ResourceController for RuntimeStatusController {
    fn name(&self) -> &'static str {
        "RuntimeStatusController"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![runtime_status_resource()]
    }
}

pub(super) fn reconcile_typed_resources() -> Vec<crate::resources::MachineResource> {
    let controllers: [&dyn crate::resources::ResourceController; 13] = [
        &MachineConfigController,
        &BootMetadataController,
        &BootMeasurementController,
        &NetworkLinkController,
        &NetworkLeaseController,
        &NetworkAddressController,
        &ConnectivityController,
        &StateDiskController,
        &PkiIdentityController,
        &FactoryArtifactController,
        &UpgradeHealthPolicyController,
        &RuntimeClassController,
        &RuntimeStatusController,
    ];

    crate::resources::ResourceControllerRuntime::new(controllers).reconcile_all()
}
