use super::*;
use std::cell::Cell;

#[test]
fn rejected_policy_never_reaches_disk_mutation_or_recovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let disk = tmp.path().join("disk");
    let efi = tmp.path().join("efi");
    fs::write(&efi, [1; 36])?;
    let supplied = format!(
        "katana.state.recovery=1 katana.state.key={}",
        "01".repeat(32)
    );
    for (existing, args) in [
        (false, ""),
        (true, ""),
        (true, &supplied),
        (true, "katana.state.recovery=1"),
    ] {
        let mut original = vec![0; 8192];
        if existing {
            original[..8].copy_from_slice(b"LUKS\xba\xbe\x00\x02");
        }
        for missing in [
            "handle",
            "PCR policy",
            "AK registry",
            "TPM",
            "software fallback",
        ] {
            fs::write(&disk, &original)?;
            let result = StateAccess::prepare_boot(
                disk.to_str().unwrap(),
                |encrypted| {
                    assert_eq!(existing, encrypted);
                    StateAccess::production(
                        encrypted,
                        args,
                        &efi,
                        || anyhow::bail!("missing {missing}"),
                        |()| panic!("unexpected TPM access"),
                    )
                },
                |_, _, _| -> Result<()> { panic!("unexpected disk activation") },
            );
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("missing {missing}")
            );
            assert_eq!(fs::read(&disk)?, original);
        }
    }
    Ok(())
}

#[test]
fn validated_boot_distinguishes_blank_unlock_and_explicit_recovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let disk = tmp.path().join("disk");
    let efi = tmp.path().join("efi");
    fs::write(&efi, [2; 36])?;
    let supplied = format!(
        "katana.state.recovery=1 katana.state.key={}",
        "01".repeat(32)
    );
    for (fresh, args, expected) in [
        (true, "", 3),
        (false, "", 3),
        (false, &supplied, 1),
        (false, "katana.state.recovery=1", 2),
    ] {
        let mut image = vec![0; 8192];
        if !fresh {
            image[..8].copy_from_slice(b"LUKS\xba\xbe\x00\x02");
        }
        fs::write(&disk, &image)?;
        let validated = Cell::new(false);
        StateAccess::prepare_boot(
            disk.to_str().unwrap(),
            |encrypted| {
                StateAccess::production(
                    encrypted,
                    args,
                    &efi,
                    || {
                        validated.set(true);
                        Ok(())
                    },
                    |()| {
                        assert!(validated.get());
                        Ok(Zeroizing::new(vec![3; 32]))
                    },
                )
            },
            |access, _, format| {
                assert!(validated.get());
                assert_eq!(fresh, format);
                assert_eq!(access.key.as_deref().unwrap().as_slice(), &[expected; 32]);
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
fn unknown_media_and_failed_unseal_never_trigger_formatting() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let disk = tmp.path().join("unknown");
    let mut image = vec![0; 8192];
    image[8191] = 1;
    for failed in [true, false] {
        fs::write(&disk, &image)?;
        let result = StateAccess::prepare_boot(
            disk.to_str().unwrap(),
            |encrypted| {
                StateAccess::production(
                    encrypted,
                    "",
                    &disk,
                    || Ok(()),
                    |()| {
                        ensure!(!failed, "unseal failed");
                        Ok(Zeroizing::new(vec![1; 32]))
                    },
                )
            },
            |_, _, _| -> Result<()> { panic!("must leave STATE untouched") },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&disk)?, image);
    }
    Ok(())
}
