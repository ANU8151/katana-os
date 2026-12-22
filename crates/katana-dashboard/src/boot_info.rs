use katana_bootloader::Slot;
use katana_common::boot_meta::{BootMetaPartition, BootMetaRecord};

/// Identity of the running OS, refreshed alongside the other system info.
#[derive(Debug, Clone, Default)]
pub struct BootInfo {
    version: Option<String>,
    slot: Option<Slot>,
    confirmed: bool,
    short_hash: Option<String>,
}

impl BootInfo {
    pub fn read() -> Self {
        let os_release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        let build_info: serde_json::Value = std::fs::read("/etc/katana/build-info.json")
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let running_verity = cmdline
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix("katana.verity_root="));
        let meta = BootMetaPartition::canonical().read().ok();
        let slot = katana_bootloader::current_boot_slot();
        let confirmed_slot = katana_bootloader::confirmed_boot_slot();
        Self::from_sources(
            &os_release,
            &build_info,
            meta.as_ref(),
            slot,
            confirmed_slot,
            running_verity,
        )
    }

    fn from_sources(
        os_release: &str,
        build_info: &serde_json::Value,
        meta: Option<&BootMetaRecord>,
        slot: Option<Slot>,
        confirmed_slot: Option<Slot>,
        running_verity: Option<&str>,
    ) -> Self {
        // META describes the latest installed payload, which may be on the
        // other slot after an upgrade or rollback. Match its verity root to
        // the running boot before using the artifact identity.
        let running_meta =
            meta.filter(
                |record| match (running_verity, record.verity_root_hash.as_deref()) {
                    (Some(running), Some(installed)) => running.eq_ignore_ascii_case(installed),
                    _ => slot.is_some_and(|slot| {
                        let slot = slot.to_string();
                        record.active_slot.eq_ignore_ascii_case(&slot)
                            && record.next_slot.eq_ignore_ascii_case(&slot)
                    }),
                },
            );
        let version = os_release
            .lines()
            .find_map(|line| line.trim().strip_prefix("VERSION_ID="))
            .and_then(normalize_version)
            .or_else(|| {
                build_info
                    .get("version")?
                    .as_str()
                    .and_then(normalize_version)
            })
            .or_else(|| normalize_version(running_meta?.installed_version.as_deref()?));
        let short_hash = running_meta
            .and_then(|record| record.rootfs_sha256.as_deref())
            .and_then(short_sha256)
            .or_else(|| short_sha256(build_info.get("rootfs_sha256")?.as_str()?));
        Self {
            version,
            slot,
            confirmed: slot.is_some() && slot == confirmed_slot,
            short_hash,
        }
    }

    pub fn title(&self) -> String {
        let mut title = "Katana".to_string();
        if let Some(version) = &self.version {
            title.push_str(&format!(" v{version}"));
        }
        match (self.slot, &self.short_hash) {
            (Some(slot), Some(hash)) => {
                title.push_str(&format!(
                    " [Slot {} · {hash}]",
                    slot.to_string().to_uppercase()
                ));
            }
            (Some(slot), None) => {
                title.push_str(&format!(" [Slot {}]", slot.to_string().to_uppercase()));
            }
            (None, Some(hash)) => title.push_str(&format!(" [{hash}]")),
            (None, None) => {}
        }
        title
    }

    pub fn slot_status(&self) -> String {
        match self.slot {
            Some(slot) => format!(
                "{} ({})",
                slot.to_string().to_uppercase(),
                if self.confirmed {
                    "confirmed"
                } else {
                    "unconfirmed"
                }
            ),
            None => "N/A".into(),
        }
    }
}

fn normalize_version(value: &str) -> Option<String> {
    let version = value
        .trim()
        .trim_matches(['\'', '"'])
        .trim_start_matches('v');
    (!version.is_empty() && version != "0.0.0").then(|| version.to_string())
}

fn short_sha256(value: &str) -> Option<String> {
    let hash = value.trim();
    (hash.len() == 64
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && hash.bytes().any(|byte| byte != b'0'))
    .then(|| hash[..8].to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::{layout::DashboardLayout, panels};
    use crate::system_info::{MachineStage, SystemInfoData};
    use ratatui::{backend::TestBackend, Terminal};
    use serde_json::json;

    fn sample_meta() -> BootMetaRecord {
        BootMetaRecord {
            active_slot: "b".into(),
            next_slot: "b".into(),
            installed_version: Some("v0.1.1".into()),
            rootfs_sha256: Some(format!("d30e4b2e{}", "ab".repeat(28))),
            verity_root_hash: Some("cd".repeat(32)),
            ..Default::default()
        }
    }

    #[test]
    fn formats_full_running_boot_metadata() {
        let meta = sample_meta();
        let info = BootInfo::from_sources(
            "NAME=Katana\nVERSION_ID=\"0.1.1\"\n",
            &json!({}),
            Some(&meta),
            Some(Slot::B),
            Some(Slot::B),
            meta.verity_root_hash.as_deref(),
        );
        assert_eq!(info.title(), "Katana v0.1.1 [Slot B · d30e4b2e]");
        assert_eq!(info.slot_status(), "B (confirmed)");
    }

    #[test]
    fn formats_missing_version_slot_and_hash_without_defaults() {
        let empty = json!({});
        let info = BootInfo::from_sources("", &empty, None, None, None, None);
        assert_eq!(info.title(), "Katana");
        assert_eq!(info.slot_status(), "N/A");

        let info = BootInfo::from_sources(
            "VERSION_ID='v0.1.1'",
            &empty,
            None,
            Some(Slot::A),
            None,
            None,
        );
        assert_eq!(info.title(), "Katana v0.1.1 [Slot A]");
        assert_eq!(info.slot_status(), "A (unconfirmed)");

        let info = BootInfo::from_sources(
            "",
            &json!({"rootfs_sha256": format!("44aa5caa{}", "ef".repeat(28))}),
            None,
            None,
            None,
            None,
        );
        assert_eq!(info.title(), "Katana [44aa5caa]");
        assert_eq!(info.slot_status(), "N/A");

        let info = BootInfo::from_sources(
            "",
            &json!({"version": "0.1.1", "rootfs_sha256": "computed-after-squashfs"}),
            None,
            None,
            None,
            None,
        );
        assert_eq!(info.title(), "Katana v0.1.1");
        assert_eq!(short_sha256(&"0".repeat(64)), None);
        assert_eq!(short_sha256("d30e4b2e"), None);
    }

    #[test]
    fn running_slot_and_verity_take_precedence_over_pending_metadata() {
        let mut meta = sample_meta();
        meta.active_slot = "a".into();
        let info = BootInfo::from_sources(
            "",
            &json!({}),
            Some(&meta),
            Some(Slot::B),
            None,
            meta.verity_root_hash.as_deref(),
        );
        assert_eq!(info.title(), "Katana v0.1.1 [Slot B · d30e4b2e]");
        assert_eq!(info.slot_status(), "B (unconfirmed)");

        let info = BootInfo::from_sources(
            "VERSION_ID=0.1.0",
            &json!({}),
            Some(&meta),
            Some(Slot::A),
            Some(Slot::A),
            Some(&"ab".repeat(32)),
        );
        assert_eq!(info.title(), "Katana v0.1.0 [Slot A]");
        assert_eq!(info.slot_status(), "A (confirmed)");
    }

    #[test]
    fn boot_identity_and_unconfirmed_slot_fit_an_80_column_console() {
        let meta = sample_meta();
        let info = SystemInfoData {
            boot: BootInfo::from_sources(
                "VERSION_ID=0.1.1",
                &json!({}),
                Some(&meta),
                Some(Slot::B),
                None,
                meta.verity_root_hash.as_deref(),
            ),
            stage: MachineStage::Running,
            cpu_count: 8,
            cpu_freq_mhz: 2400,
            total_ram_gib: 16.0,
            used_ram_gib: 4.0,
            uptime_secs: 600,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                let layout = DashboardLayout::compute(frame.area());
                panels::top_bar::render(frame, layout.top_bar, &info);
                panels::info_panels::render_left(frame, layout.info_left, &info, &[]);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(row(0).contains("Katana v0.1.1 [Slot B · d30e4b2e]"));
        assert!(row(0).contains("STAGE: RUNNING"));
        assert!(row(4).contains("SLOT       B (unconfirmed)"));
    }
}
