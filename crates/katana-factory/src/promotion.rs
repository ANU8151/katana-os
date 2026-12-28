//! Immutable release matrix and serialized channel publication.
use super::*;
use anyhow::{ensure, Context};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};

const REQUIRED: [&str; 4] = ["iso", "uki", "raw", "installer-oci"];

pub(super) fn formats(requested: &[String]) -> Result<Vec<String>, FactoryError> {
    if !requested.is_empty()
        && (requested.len() != REQUIRED.len()
            || !REQUIRED
                .iter()
                .all(|format| requested.iter().any(|item| item == format)))
    {
        return Err(FactoryError::bad_request(
            "promotion requires exactly one each of iso, uki, raw and installer-oci".into(),
        ));
    }
    Ok(REQUIRED.map(str::to_string).to_vec())
}

pub(super) fn digest_manifest(response: &mut PromoteReleaseResponse) -> Result<(), FactoryError> {
    // Hash the final state and paths with only the self-referential field blank.
    response.manifest_digest.clear();
    response.manifest_digest = json_sha256(response)?;
    Ok(())
}

pub(super) fn read_state(path: &FsPath) -> anyhow::Result<Vec<FactoryChannel>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(vec![])
        }
        Err(error) => return Err(error.into()),
    };
    let state: ChannelStateFile = serde_json::from_slice(&data)?;
    ensure!(
        state.schema_version == channel_state_schema_version(),
        "unsupported channel state schema"
    );
    let mut names = std::collections::HashSet::new();
    for entry in &state.channels {
        ensure!(
            catalog::validate_version(&entry.name).is_ok()
                && catalog::validate_version(&entry.version).is_ok()
                && names.insert(&entry.name),
            "invalid or duplicate channel in state"
        );
    }
    Ok(state.channels)
}

fn audit_event(promotion: &PromoteReleaseResponse) -> serde_json::Value {
    serde_json::json!({
        "schema_version": "katana.io/factory-channel-promotion-audit/v1alpha1",
        "committed_at_unix": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
        "transaction_id": promotion.transaction_id,
        "channel": promotion.channel,
        "version": promotion.version,
        "schematic_id": promotion.schematic_id,
        "artifact_matrix_digest": promotion.artifact_matrix_digest,
        "manifest_digest": promotion.manifest_digest,
        "source_integrity": promotion.source_integrity,
    })
}

fn parent(path: &FsPath) -> &FsPath {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(FsPath::new("."))
}

fn replace(path: &FsPath, data: &[u8]) -> anyhow::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(parent(path))?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(parent(path))?.sync_all()?;
    Ok(())
}

// A durable write-ahead record bridges the two files. The channel pointer
// becomes visible only after its audit record is durable. Retrying a request
// reuses the original event, including its timestamp, after an interrupted write.
#[derive(Deserialize, serde::Serialize)]
struct Pending {
    audit: PathBuf,
    offset: u64,
    event: serde_json::Value,
    state: ChannelStateFile,
}

fn finish(
    pending: &Pending,
    path: &FsPath,
    journal: &FsPath,
    log: &mut File,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(&pending.event)?;
    line.push(b'\n');
    let end = log.metadata()?.len();
    ensure!(
        end >= pending.offset && end - pending.offset <= line.len() as u64,
        "unexpected promotion audit length"
    );
    log.seek(SeekFrom::Start(pending.offset))?;
    let mut tail = Vec::new();
    log.read_to_end(&mut tail)?;
    ensure!(line.starts_with(&tail), "conflicting promotion audit entry");
    log.write_all(&line[tail.len()..])?;
    log.sync_all()?;
    File::open(parent(&pending.audit))?.sync_all()?;
    replace(path, &serde_json::to_vec_pretty(&pending.state)?)?;
    fs::remove_file(journal)?;
    File::open(parent(path))?.sync_all()?;
    Ok(())
}

pub(super) fn publish(
    path: &FsPath,
    audit: &FsPath,
    promotion: &mut PromoteReleaseResponse,
) -> anyhow::Result<()> {
    ensure!(path != audit, "channel and audit files must differ");
    let formats: Vec<_> = promotion
        .artifacts
        .iter()
        .map(|a| a.format.clone())
        .collect();
    ensure!(
        !formats.is_empty()
            && self::formats(&formats).is_ok()
            && promotion.artifacts.iter().all(|a| a.verified),
        "incomplete or unverified release matrix"
    );
    fs::create_dir_all(parent(path))?;
    let name = path
        .file_name()
        .context("invalid channel path")?
        .to_string_lossy();
    let journal = path.with_file_name(format!(".{name}.pending"));
    let lock_path = path.with_file_name(format!(".{name}.lock"));
    ensure!(
        audit != journal && audit != lock_path,
        "audit path overlaps channel transaction files"
    );
    // Keep a stable advisory lock across read/modify/rename, including other processes.
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .open(lock_path)?;
    lock.lock()?;
    ensure!(
        !path.is_symlink() && !audit.is_symlink(),
        "channel state and audit must be regular files"
    );
    let mut channels = read_state(path)?;
    fs::create_dir_all(parent(audit))?;
    let mut log = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(audit)?;
    log.lock()?;
    ensure!(log.metadata()?.is_file(), "invalid promotion audit file");
    if journal.try_exists()? {
        let pending: Pending = serde_json::from_slice(&fs::read(&journal)?)?;
        ensure!(
            pending.audit == audit,
            "recover with the original channel audit path"
        );
        finish(&pending, path, &journal, &mut log)?;
        channels = pending.state.channels;
    }
    let mut by_name: BTreeMap<_, _> = merge_channel_defaults(channels)
        .into_iter()
        .map(|channel| (channel.name.clone(), channel))
        .collect();
    // The deterministic transaction ID makes retries idempotent, including
    // when the client missed a successful response.
    if by_name
        .get(&promotion.channel)
        .is_some_and(|c| c.version == promotion.version)
    {
        log.rewind()?;
        let mut previous = None;
        for row in std::io::BufRead::lines(std::io::BufReader::new(&log)) {
            let event: serde_json::Value = serde_json::from_str(&row?)?;
            if event["channel"] == promotion.channel {
                previous = Some(event);
            }
        }
        if let Some(event) =
            previous.filter(|event| event["transaction_id"] == promotion.transaction_id)
        {
            // Publication itself changes the catalog. Reconstruct the committed
            // manifest with its original inputs, even after journal recovery.
            ensure!(
                event["version"] == promotion.version
                    && event["schematic_id"] == promotion.schematic_id
                    && event["artifact_matrix_digest"] == promotion.artifact_matrix_digest,
                "promotion does not match audited transaction"
            );
            promotion.source_integrity = serde_json::from_value(event["source_integrity"].clone())?;
            digest_manifest(promotion).map_err(|error| anyhow::anyhow!(error.message))?;
            ensure!(
                event["manifest_digest"] == promotion.manifest_digest,
                "cannot reproduce audited promotion manifest"
            );
            return Ok(());
        }
    }
    by_name.insert(
        promotion.channel.clone(),
        FactoryChannel {
            name: promotion.channel.clone(),
            version: promotion.version.clone(),
        },
    );
    let pending = Pending {
        audit: audit.into(),
        offset: log.metadata()?.len(),
        event: audit_event(promotion),
        state: ChannelStateFile {
            schema_version: channel_state_schema_version(),
            channels: by_name.into_values().collect(),
        },
    };
    replace(&journal, &serde_json::to_vec(&pending)?)?;
    finish(&pending, path, &journal, &mut log)
}

#[cfg(test)]
mod tests;
