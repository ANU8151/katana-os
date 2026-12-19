use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom};
use uuid::Uuid;

pub const MIB: u64 = 1024 * 1024;
pub const EFI_MIB: u64 = 256;
pub const META_MIB: u64 = 1;
pub const STATE_MIB: u64 = 256;
pub const MIN_EPHEMERAL_MIB: u64 = 512;
pub const PAYLOAD_PADDING_MIB: u64 = 16;
pub const GPT_ALIGNMENT_MIB: u64 = 32;

/// Read the ext4 filesystem UUID directly from an already-open block device
/// or filesystem image. The UUID is stored as 16 bytes in network byte order.
pub fn read_ext4_uuid(mut device: impl Read + Seek) -> io::Result<Option<Uuid>> {
    // The superblock starts at byte 1024; s_magic and s_uuid are at offsets
    // 56 and 104 within it, respectively.
    device.seek(SeekFrom::Start(1080))?;
    let mut magic = [0; 2];
    device.read_exact(&mut magic)?;
    if u16::from_le_bytes(magic) != 0xEF53 {
        return Ok(None);
    }

    device.seek(SeekFrom::Start(1128))?;
    let mut bytes = [0; 16];
    device.read_exact(&mut bytes)?;
    let uuid = Uuid::from_bytes(bytes);
    Ok((!uuid.is_nil()).then_some(uuid))
}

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

    #[test]
    fn ext4_uuid_probe_validates_magic_and_preserves_filesystem_byte_order() {
        let expected = Uuid::parse_str("72f3775e-9891-461a-862e-b496d60517ba").unwrap();
        let mut image = vec![0; 2048];
        image[1128..1144].copy_from_slice(expected.as_bytes());
        assert_eq!(read_ext4_uuid(std::io::Cursor::new(&image)).unwrap(), None);
        image[1080..1082].copy_from_slice(&0xEF53u16.to_le_bytes());
        assert_eq!(
            read_ext4_uuid(std::io::Cursor::new(&image)).unwrap(),
            Some(expected)
        );
        image[1128..1144].fill(0);
        assert_eq!(read_ext4_uuid(std::io::Cursor::new(&image)).unwrap(), None);
        assert!(read_ext4_uuid(std::io::Cursor::new(&image[..1130])).is_err());
    }
}
