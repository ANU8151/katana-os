use super::*;

#[test]
fn loader_conf_switches_both_directions_and_preserves_other_settings() {
    let temp = tempfile::tempdir().unwrap();
    let esp = temp.path();
    fs::create_dir_all(esp.join("loader/entries")).unwrap();
    for slot in ["a", "b"] {
        fs::write(
            esp.join(format!("loader/entries/katana-{slot}.conf")),
            format!("title Katana {slot}\nefi /EFI/Linux/katana-{slot}.efi\n"),
        )
        .unwrap();
    }
    let conf = esp.join(LOADER_CONF);
    fs::write(
        &conf,
        "# Keep this comment\n  default\tkatana-a.conf\ntimeout 3\ndefault katana-a.conf\neditor no\n",
    )
    .unwrap();

    for (slot, entry) in [(Slot::B, "katana-b.conf"), (Slot::A, "katana-a.conf")] {
        assert_eq!(commit_loader_default(esp, slot).unwrap(), entry);
        let text = fs::read_to_string(&conf).unwrap();
        assert_eq!(
            text,
            format!("# Keep this comment\ndefault {entry}\ntimeout 3\neditor no\n")
        );
        assert_eq!(
            text.lines()
                .find_map(default_entry)
                .and_then(slot_for_entry),
            Some(slot)
        );
    }
}

#[test]
fn loader_conf_can_be_created_for_a_type_2_uki() {
    let temp = tempfile::tempdir().unwrap();
    let esp = temp.path();
    fs::create_dir_all(esp.join("EFI/Linux")).unwrap();
    fs::write(esp.join("EFI/Linux/katana-b.efi"), "uki fixture").unwrap();
    assert_eq!(commit_loader_default(esp, Slot::B).unwrap(), "katana-b.efi");
    assert_eq!(
        fs::read_to_string(esp.join(LOADER_CONF)).unwrap(),
        "default katana-b.efi\n"
    );
    assert!(commit_loader_default(esp, Slot::A).is_err());
    assert_eq!(
        fs::read_to_string(esp.join(LOADER_CONF)).unwrap(),
        "default katana-b.efi\n"
    );
}

#[test]
fn efi_selection_encodes_the_entry_and_updates_only_an_existing_default_override() {
    let temp = tempfile::tempdir().unwrap();
    let vars = temp.path();
    let oneshot = vars.join(LOADER_ONESHOT);
    write_efi_entry(&oneshot, "katana-b.efi").unwrap();
    let data = fs::read(&oneshot).unwrap();
    assert_eq!(&data[..4], &7_u32.to_le_bytes());
    assert_eq!(&data[4..], b"k\0a\0t\0a\0n\0a\0-\0b\0.\0e\0f\0i\0\0\0");

    update_default_override(vars, "katana-b.efi").unwrap();
    assert!(!vars.join(LOADER_DEFAULT).exists());

    write_efi_entry(&vars.join(LOADER_DEFAULT), "katana-a.efi").unwrap();
    assert_eq!(read_default_override(vars).unwrap(), Some(Slot::A));
    update_default_override(vars, "katana-b.efi").unwrap();
    assert_eq!(read_default_override(vars).unwrap(), Some(Slot::B));
    assert_eq!(fs::read(&oneshot).unwrap(), data);
}
