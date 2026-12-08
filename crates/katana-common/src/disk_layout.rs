use serde::{Deserialize, Serialize};

pub const MIB: u64 = 1024 * 1024;
pub const EFI_MIB: u64 = 256;
pub const META_MIB: u64 = 1;
pub const STATE_MIB: u64 = 256;
pub const MIN_EPHEMERAL_MIB: u64 = 512;
pub const PAYLOAD_PADDING_MIB: u64 = 16;
pub const GPT_ALIGNMENT_MIB: u64 = 32;

#[cfg(target_os = "linux")]
pub fn esp_device() -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;

    [
        "/dev/disk/by-partlabel/KATANA-EFI",
        "/dev/disk/by-partlabel/EFI",
    ]
    .into_iter()
    .find(|path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_block_device())
    })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskLayout {
    pub efi_mib: u64,
    pub root_mib: u64,
    pub verity_mib: u64,
    pub meta_mib: u64,
    pub state_mib: u64,
    pub minimum_ephemeral_mib: u64,
    pub gpt_alignment_mib: u64,
}

impl DiskLayout {
    pub fn for_payload(rootfs_bytes: u64, verity_bytes: u64) -> Self {
        Self {
            efi_mib: EFI_MIB,
            root_mib: ceil_mib(rootfs_bytes) + PAYLOAD_PADDING_MIB,
            verity_mib: ceil_mib(verity_bytes) + PAYLOAD_PADDING_MIB,
            meta_mib: META_MIB,
            state_mib: STATE_MIB,
            minimum_ephemeral_mib: MIN_EPHEMERAL_MIB,
            gpt_alignment_mib: GPT_ALIGNMENT_MIB,
        }
    }

    pub fn root_bytes(self) -> u64 {
        self.root_mib * MIB
    }

    pub fn verity_bytes(self) -> u64 {
        self.verity_mib * MIB
    }

    pub fn minimum_disk_bytes(self) -> u64 {
        (self.efi_mib
            + self.root_mib * 2
            + self.verity_mib * 2
            + self.meta_mib
            + self.state_mib
            + self.minimum_ephemeral_mib
            + self.gpt_alignment_mib)
            * MIB
    }

    pub fn shell_env(self) -> String {
        format!(
            "EFI_MIB={}\nSLOT_MIB={}\nVERITY_MIB={}\nMETA_MIB={}\nSTATE_MIB={}\nEPHEMERAL_MIB={}\nGPT_ALIGNMENT_MIB={}\nTOTAL_MIB={}\n",
            self.efi_mib,
            self.root_mib,
            self.verity_mib,
            self.meta_mib,
            self.state_mib,
            self.minimum_ephemeral_mib,
            self.gpt_alignment_mib,
            self.minimum_disk_bytes() / MIB,
        )
    }
}

fn ceil_mib(bytes: u64) -> u64 {
    bytes.div_ceil(MIB)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_sizes_payload_slots_identically_for_builders() {
        let layout = DiskLayout::for_payload(17 * MIB + 1, 2 * MIB);
        assert_eq!(layout.root_mib, 34);
        assert_eq!(layout.verity_mib, 18);
        assert!(layout.minimum_disk_bytes() >= layout.root_bytes() * 2);
        assert!(layout.shell_env().contains("SLOT_MIB=34\n"));
    }
}
