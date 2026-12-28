use super::*;

fn enroll(root: &Path) -> Result<tpm::StateEnrollment> {
    let dir = root.join("usr/share/katana/fde");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("handle"), "0x81010020\n")?;
    fs::write(dir.join("policy.bin"), [1; 32])?;
    fs::write(
        dir.join("ak-registry.json"),
        format!(r#"{{"ak_public_sha256":"sha256:{}"}}"#, "01".repeat(32)),
    )?;
    for tool in [
        "usr/local/bin/tpm2_readpublic",
        "usr/local/bin/tpm2_unseal",
        "usr/sbin/cryptsetup",
        "usr/sbin/losetup",
    ] {
        let path = root.join(tool);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"test fixture")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    tpm::image_state_enrollment(root)
}

#[test]
fn production_preflight_rejects_missing_or_different_target_before_writes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let live = enroll(&root.join("live"))?;
    let check = || check_root(root, Some(&live), &[]);
    assert!(check().is_err());
    let dir = root.join("usr/share/katana/fde");
    let other_ak = format!(r#"{{"ak_public_sha256":"sha256:{}"}}"#, "02".repeat(32));
    for (file, contents) in [
        ("handle", "0x81010021".as_bytes()),
        ("policy.bin", &[2; 32]),
        ("ak-registry.json", other_ak.as_bytes()),
    ] {
        enroll(root)?;
        assert_eq!(check()?, "");
        fs::remove_file(dir.join(file))?;
        assert!(check().is_err());
        fs::write(dir.join(file), contents)?;
        assert!(check().is_err());
    }
    enroll(root)?;
    fs::remove_file(root.join("usr/local/bin/tpm2_readpublic"))?;
    assert!(check().is_err());
    Ok(())
}

#[test]
fn only_matching_development_boot_and_target_retain_plaintext_flags() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let live = enroll(root)?;
    assert!(dev_boot(DEV_ARGS, root).is_err());
    assert!(check_root(root, None, &[]).is_err());
    assert!(check_root(root, Some(&live), &[DEV_ARGS.into()]).is_err());
    fs::write(root.join(MARKER), [])?;
    assert!(check_root(root, Some(&live), &[]).is_err());
    assert!(dev_boot("katana.state.encrypt=0", root).is_err());
    assert!(!dev_boot("katana.dev=1", root)?);
    let slot_args = check_root(root, None, &["console=tty0".into()])?;
    assert!(dev_boot(slot_args, root)?);
    for forbidden in [
        "katana.state.key=secret",
        "katana.state.recovery=1",
        "katana.dev=0",
        "katana.state.encrypt=1",
    ] {
        assert!(check_root(root, None, &[forbidden.into()]).is_err());
    }
    Ok(())
}
