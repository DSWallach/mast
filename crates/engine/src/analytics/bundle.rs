//! Private, immutable-on-write bundle directories with a fixed file inventory.
use super::schema::{Manifest, SCHEMA_VERSION, Snapshot, TurnMeasurement};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::{fs::DirBuilderExt, fs::OpenOptionsExt},
    path::Path,
};

const MANIFEST: &str = "manifest.json";
const SNAPSHOT: &str = "snapshot.json";
const CSV: &str = "turns.csv";
const CHECKSUMS: &str = "SHA256SUMS";
const DATA_FILES: [&str; 3] = [MANIFEST, SNAPSHOT, CSV];

pub struct Bundle {
    pub manifest: Manifest,
    pub snapshot: Snapshot,
}

pub(super) fn write(dir: &Path, manifest: &Manifest, snapshot: &Snapshot) -> Result<()> {
    validate(manifest, snapshot)?;
    let files = [
        json(manifest)?,
        json(snapshot)?,
        turns_csv(&snapshot.turns).into_bytes(),
    ];
    let checksums = checksum_text(files.each_ref().map(Vec::as_slice));

    // Reserve a fresh destination. Readers require the last file, so a
    // failed publication can never appear to be a complete verified export.
    DirBuilder::new().mode(0o700).create(dir)?;
    for (name, contents) in DATA_FILES.into_iter().zip(files) {
        write_file(dir, name, &contents)?;
    }
    write_file(dir, CHECKSUMS, checksums.as_bytes())?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn read(dir: &Path) -> Result<Bundle> {
    let checksums = read_file(dir, CHECKSUMS)?;
    let [manifest, snapshot, csv] = DATA_FILES.map(|name| read_file(dir, name));
    let (manifest, snapshot, csv) = (manifest?, snapshot?, csv?);
    let expected = checksum_text([&manifest, &snapshot, &csv]);
    ensure!(checksums == expected.as_bytes(), "bundle checksum mismatch");

    let envelope: serde_json::Value = serde_json::from_slice(&manifest)?;
    ensure!(
        envelope
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            == Some(u64::from(SCHEMA_VERSION)),
        "unsupported analytics bundle schema"
    );
    let manifest = serde_json::from_slice(&manifest)?;
    let snapshot: Snapshot = serde_json::from_slice(&snapshot)?;
    validate(&manifest, &snapshot)?;
    ensure!(
        csv == turns_csv(&snapshot.turns).as_bytes(),
        "turns.csv disagrees with snapshot.json"
    );
    Ok(Bundle { manifest, snapshot })
}

fn validate(manifest: &Manifest, snapshot: &Snapshot) -> Result<()> {
    ensure!(
        manifest.schema_version == SCHEMA_VERSION,
        "unsupported analytics bundle schema"
    );
    ensure!(
        !manifest.instance_id.is_empty(),
        "missing instance identity"
    );
    ensure!(
        manifest.counts == snapshot.counts(),
        "bundle count mismatch"
    );
    unique(
        snapshot.work_items.iter().map(|r| r.id.as_str()),
        "work item",
    )?;
    unique(snapshot.chats.iter().map(|r| r.id.as_str()), "chat")?;
    unique(
        snapshot.outcomes.iter().map(|r| r.observation_id.as_str()),
        "outcome",
    )?;
    for row in &snapshot.outcomes {
        if let Some(quota) = &row.quota {
            let mut seen = BTreeSet::new();
            ensure!(
                quota.iter().all(|q| seen.insert((&q.provider, &q.unit))),
                "duplicate provider and unit in outcome quota"
            );
        }
    }
    Ok(())
}

fn unique<'a>(ids: impl Iterator<Item = &'a str>, kind: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for id in ids {
        ensure!(!id.is_empty(), "empty {kind} identity");
        ensure!(seen.insert(id), "duplicate {kind} identity");
    }
    Ok(())
}

fn json(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn checksum_text(files: [&[u8]; 3]) -> String {
    let mut checksums = String::new();
    for (name, bytes) in DATA_FILES.into_iter().zip(files) {
        writeln!(checksums, "{:x}  {name}", Sha256::digest(bytes)).unwrap();
    }
    checksums
}

fn write_file(dir: &Path, name: &str, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn read_file(dir: &Path, name: &str) -> Result<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))?;
    ensure!(
        file.metadata()?.is_file(),
        "bundle member must be a regular file"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn turns_csv(rows: &[TurnMeasurement]) -> String {
    let mut out = String::from(
        "turn_id,chat_id,item_id,at_ms,harness,model,measurement_role,scope,input,output,cache_read,cache_write,reasoning,build,build_revision\r\n",
    );
    for row in rows {
        let at = row.at_ms.to_string();
        let input = row.input.to_string();
        let output = row.output.to_string();
        let cache_read = csv_count(row.cache_read);
        let cache_write = csv_count(row.cache_write);
        let reasoning = csv_count(row.reasoning);
        let fields = [
            row.turn_id.as_str(),
            row.chat_id.as_str(),
            row.item_id.as_deref().unwrap_or_default(),
            &at,
            row.harness.as_deref().unwrap_or_default(),
            &row.model,
            &row.measurement_role,
            &row.scope,
            &input,
            &output,
            &cache_read,
            &cache_write,
            &reasoning,
            row.build.version.as_deref().unwrap_or_default(),
            row.build.revision.as_deref().unwrap_or_default(),
        ];
        for (index, field) in fields.into_iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            if field.contains([',', '"', '\r', '\n']) {
                out.push('"');
                out.push_str(&field.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(field);
            }
        }
        out.push_str("\r\n");
    }
    out
}

fn csv_count(count: Option<u64>) -> String {
    count.map(|value| value.to_string()).unwrap_or_default()
}
