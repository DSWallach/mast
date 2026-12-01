//! Read-only projection of local snapshots into the exchange format.
use super::{bundle, schema::*};
use anyhow::{Context, Result, ensure};
use mast_doc::registry::{REGISTRY_DOC_ID, RegistryDoc, work_outline::materialize_work_outline};
use mast_proto::work_outline::{WorkItemChatAssignmentState, WorkItemStatus};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::Path,
    time::Duration,
};

/// Export from a local registry and token database. The caller reads ledger
/// outcomes with `ledger::read_ledger` before invoking the exporter; `None`
/// records that the ledger was unavailable.
/// For a frozen cutoff across stores, pass databases from the same quiesced capture.
pub fn export_local(
    destination: &Path,
    instance_id: &str,
    docs_db: &Path,
    usage_db: &Path,
    outcomes: Option<Vec<OutcomeProjection>>,
) -> Result<()> {
    export_local_with_gaps(destination, instance_id, docs_db, usage_db, outcomes, Vec::new())
}

/// `export_local` plus the gaps the ledger projection found, such as conflicting evidence.
pub fn export_local_with_gaps(
    destination: &Path,
    instance_id: &str,
    docs_db: &Path,
    usage_db: &Path,
    outcomes: Option<Vec<OutcomeProjection>>,
    outcome_gaps: Vec<Gap>,
) -> Result<()> {
    let registry = open_snapshot(docs_db).context("open local registry snapshot")?;
    let (registry_bytes, registry_device): (Vec<u8>, String) = registry.query_row(
        "SELECT bytes,json_extract(CAST(bytes AS TEXT),'$.deviceId') FROM snapshots WHERE doc_id=?1",
        [REGISTRY_DOC_ID],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(
        registry_device == instance_id,
        "registry snapshot belongs to a different Mast installation"
    );
    let doc = RegistryDoc::from_bytes(&registry_bytes, instance_id)
        .context("decode local registry snapshot")?;
    let mut snapshot = project_registry(&doc, instance_id)?;
    match usage_db.metadata() {
        Ok(_) => {
            let usage = open_snapshot(usage_db).context("open local usage snapshot")?;
            snapshot.turns = read_usage(&usage, crate::token_usage::BILLING_FILTER)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => snapshot.gaps.push(Gap {
            kind: GapKind::MissingUsage,
            subject_id: None,
        }),
        Err(error) => return Err(error).context("inspect local usage snapshot"),
    }
    match outcomes {
        Some(mut outcomes) => {
            // The ledger knows work item ids; the registry knows their task code and branch.
            let items: BTreeMap<&str, &TaskEvidence> = snapshot
                .work_items
                .iter()
                .map(|item| (item.id.as_str(), &item.evidence))
                .collect();
            // A conflict leaves the branch unknown on purpose, so the registry must not refill it.
            let conflicted: BTreeSet<&str> = outcome_gaps
                .iter()
                .filter(|gap| gap.kind == GapKind::ConflictingOutcome)
                .filter_map(|gap| gap.subject_id.as_deref())
                .collect();
            for outcome in &mut outcomes {
                if let Some(item) = outcome.item_id.as_deref().and_then(|id| items.get(id)) {
                    outcome.evidence.w_task = outcome.evidence.w_task.take().or(item.w_task.clone());
                    if !outcome.item_id.as_deref().is_some_and(|id| conflicted.contains(id)) {
                        outcome.evidence.branch =
                            outcome.evidence.branch.take().or(item.branch.clone());
                    }
                }
            }
            snapshot.outcomes = outcomes;
            snapshot.gaps.extend(outcome_gaps);
        }
        None => snapshot.gaps.push(Gap {
            kind: GapKind::OutcomeProjectionUnavailable,
            subject_id: None,
        }),
    }
    write_snapshot(
        destination,
        instance_id,
        chrono::Utc::now().timestamp_millis(),
        Build {
            version: Some(env!("CARGO_PKG_VERSION").into()),
            revision: Some(env!("MAST_USAGE_BUILD_REVISION").into()),
        },
        SnapshotSource::LocalReadSnapshot,
        snapshot,
    )
}

pub fn write_snapshot(
    destination: &Path,
    instance_id: &str,
    exported_at_ms: i64,
    exporter_build: Build,
    source: SnapshotSource,
    mut snapshot: Snapshot,
) -> Result<()> {
    ensure!(safe_id(instance_id), "invalid analytics instance id");
    sanitize(&mut snapshot)?;
    let mut exporter_build = exporter_build;
    clean_build(&mut exporter_build);
    snapshot.work_items.sort_by(|a, b| a.id.cmp(&b.id));
    snapshot.chats.sort_by(|a, b| a.id.cmp(&b.id));
    snapshot.turns.sort();
    snapshot
        .outcomes
        .sort_by(|a, b| a.observation_id.cmp(&b.observation_id));
    snapshot.gaps.sort();
    snapshot.gaps.dedup();
    bundle::write(
        destination,
        &Manifest {
            schema_version: SCHEMA_VERSION,
            instance_id: instance_id.into(),
            exported_at_ms,
            exporter_build,
            counts: snapshot.counts(),
            source,
        },
        &snapshot,
    )
}

fn open_snapshot(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch("PRAGMA query_only=ON; BEGIN")?;
    Ok(db)
}

pub(super) fn read_usage(db: &Connection, filter: &str) -> Result<Vec<TurnMeasurement>> {
    let sql = format!(
        "SELECT t.id,t.chat,json_extract(t.context,'$.workItemId'),t.at,
                json_extract(t.context,'$.harness'),m.model,m.role,m.scope,
                m.input,m.output,m.cache_read,m.cache_write,m.reasoning,
                json_extract(t.context,'$.build'),json_extract(t.context,'$.buildRevision')
         {filter}
         ORDER BY t.id,m.source"
    );
    let mut statement = db.prepare(&sql)?;
    let missing = Option::<&str>::None;
    let rows = statement.query_map(params![missing, missing, missing, missing, missing], |r| {
        Ok(TurnMeasurement {
            turn_id: r.get(0)?,
            chat_id: r.get(1)?,
            item_id: r.get(2)?,
            at_ms: r.get(3)?,
            harness: r.get(4)?,
            model: r.get(5)?,
            measurement_role: r.get(6)?,
            scope: r.get(7)?,
            input: r.get(8)?,
            output: r.get(9)?,
            cache_read: r.get(10)?,
            cache_write: r.get(11)?,
            reasoning: r.get(12)?,
            build: Build {
                version: r.get(13)?,
                revision: r.get(14)?,
            },
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn project_registry(doc: &RegistryDoc, instance_id: &str) -> Result<Snapshot> {
    // Project the local persisted registry only. Chats owned by another
    // instance can be joined via their own export.
    let mut chats = doc.read_chats()?;
    chats.retain(|chat| chat.device_id == instance_id);
    let mut assignments = BTreeMap::new();
    let mut items = Vec::new();
    let mut classes = BTreeMap::new();
    for space in doc
        .read_spaces()?
        .into_iter()
        .filter(|space| space.device_id == instance_id)
    {
        let inputs = doc.work_outline_inputs(&space.id, false);
        let outline = materialize_work_outline(&space.id, &inputs);
        for row in inputs.items.iter().filter(|row| {
            !row.deleted
                && row.fields.get("spaceId").and_then(|id| id.as_str()) == Some(space.id.as_str())
        }) {
            // Read the field directly so a legacy spec cannot supply a default class.
            if let Some(class) = row
                .fields
                .get("taskSpec")
                .and_then(|spec| spec.get("taskClass"))
                .and_then(|class| {
                    serde_json::from_value::<mast_proto::TaskClass>(class.clone()).ok()
                })
            {
                classes.insert(row.id.clone(), class);
            }
        }
        for assignment in outline.assignments {
            if assignment.state == WorkItemChatAssignmentState::Associated {
                if let Some(item) = assignment.work_item_id {
                    assignments.insert(assignment.chat_id, item);
                }
            }
        }
        items.extend(outline.items);
    }
    let mut branches: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut successors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for chat in &chats {
        if let Some((item, branch)) = assignments.get(&chat.id).zip(chat.branch.as_deref()) {
            branches.entry(item).or_default().insert(branch);
        }
        if let Some(from) = &chat.hand_off_from {
            successors.entry(from).or_default().insert(&chat.id);
        }
    }
    let work_items = items
        .into_iter()
        .map(|item| WorkItem {
            id: item.id.clone(),
            parent_id: item.parent_work_item_id,
            title: item.title.clone(),
            status: match item.status {
                WorkItemStatus::Active => ItemStatus::Active,
                WorkItemStatus::Completed => ItemStatus::Done,
                WorkItemStatus::Pending => ItemStatus::Pending,
            },
            class: classes.get(item.id.as_str()).map(|&class| ClassEvidence {
                class,
                source: ClassSource::Recorded,
            }),
            evidence: TaskEvidence {
                w_task: task_code(&item.title),
                branch: only(branches.get(item.id.as_str())).map(str::to_owned),
                // A checkout or tested SHA alone does not establish a landing.
                landing_sha: None,
            },
        })
        .collect();
    let chats = chats
        .iter()
        .map(|chat| {
            let config = chat.config.as_ref();
            let context_window = config
                .and_then(|c| c.model_options.get("contextWindow"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|n| *n > 0);
            Ok(Chat {
                id: chat.id.clone(),
                item_id: assignments.get(&chat.id).cloned(),
                role: assignments
                    .get(&chat.id)
                    .and_then(|item| classes.get(item))
                    .map(|class| class.role),
                // Match the harness spelling persisted in token usage contexts.
                harness: config.map(|c| format!("{:?}", c.harness)),
                model: chat
                    .actual_model
                    .clone()
                    .or_else(|| config.and_then(|c| c.model.clone())),
                effort: config
                    .and_then(|c| c.reasoning)
                    .map(enum_text)
                    .transpose()?,
                context_window,
                parent_id: chat.parent_chat_id.clone(),
                successor_id: chat
                    .standing_role_successor
                    .clone()
                    .or_else(|| only(successors.get(chat.id.as_str())).map(str::to_owned)),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Snapshot {
        work_items,
        chats,
        ..Snapshot::default()
    })
}

fn enum_text(value: impl serde::Serialize) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(value) => Ok(value),
        _ => anyhow::bail!("analytics enum must serialize as text"),
    }
}

fn only<'a>(values: Option<&BTreeSet<&'a str>>) -> Option<&'a str> {
    let values = values?;
    (values.len() == 1)
        .then(|| values.first().copied())
        .flatten()
}

pub(super) fn task_code(title: &str) -> Option<String> {
    let mut codes = title
        .split(|c: char| c != '-' && !c.is_ascii_alphanumeric())
        .filter(|word| {
            let Some((wave, task)) = word.strip_prefix('W').and_then(|s| s.split_once("-T")) else {
                return false;
            };
            let number = task.trim_end_matches(|c: char| c.is_ascii_lowercase());
            !wave.is_empty()
                && wave.bytes().all(|c| c.is_ascii_digit())
                && !number.is_empty()
                && number.bytes().all(|c| c.is_ascii_digit())
        });
    let first = codes.next()?;
    codes.all(|code| code == first).then(|| first.to_owned())
}

fn sanitize(snapshot: &mut Snapshot) -> Result<()> {
    for item in &mut snapshot.work_items {
        validate_id(&item.id)?;
        clean_id(&mut item.parent_id);
        if item.title.contains(['/', '\\', '@']) || sensitive_marker(&item.title) {
            item.title = "[redacted]".into();
        }
        clean_evidence(&mut item.evidence);
    }
    for chat in &mut snapshot.chats {
        validate_id(&chat.id)?;
        clean_id(&mut chat.item_id);
        clean_id(&mut chat.parent_id);
        clean_id(&mut chat.successor_id);
        clean_label(&mut chat.harness);
        clean_label(&mut chat.model);
        clean_label(&mut chat.effort);
    }
    for turn in &mut snapshot.turns {
        validate_id(&turn.turn_id)?;
        validate_id(&turn.chat_id)?;
        clean_id(&mut turn.item_id);
        clean_label(&mut turn.harness);
        for label in [&mut turn.model, &mut turn.measurement_role, &mut turn.scope] {
            if !safe_label(label) {
                *label = "unknown".into();
            }
        }
        clean_build(&mut turn.build);
    }
    for outcome in &mut snapshot.outcomes {
        validate_id(&outcome.observation_id)?;
        clean_id(&mut outcome.item_id);
        clean_evidence(&mut outcome.evidence);
        clean_build(&mut outcome.build);
        if outcome.quota.as_ref().is_some_and(|quota| {
            quota
                .iter()
                .any(|q| !safe_label(&q.provider) || !safe_label(&q.unit))
        }) {
            outcome.quota = None;
        }
    }
    for gap in &mut snapshot.gaps {
        clean_id(&mut gap.subject_id);
    }
    Ok(())
}

fn clean_evidence(evidence: &mut TaskEvidence) {
    clean_label(&mut evidence.w_task);
    clean_label(&mut evidence.branch);
    clean_label(&mut evidence.landing_sha);
}

fn clean_build(build: &mut Build) {
    clean_label(&mut build.version);
    clean_label(&mut build.revision);
}

fn validate_id(value: &str) -> Result<()> {
    ensure!(safe_id(value), "invalid opaque id in analytics projection");
    Ok(())
}

fn clean_id(value: &mut Option<String>) {
    if value.as_deref().is_some_and(|v| !safe_id(v)) {
        *value = None;
    }
}

fn clean_label(value: &mut Option<String>) {
    if value.as_deref().is_some_and(|v| !safe_label(v)) {
        *value = None;
    }
}

pub(super) fn safe_id(value: &str) -> bool {
    safe_label(value) && !value.contains('/')
}

fn safe_label(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['/', '.', '-', '+'])
        && !value.contains("..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._/:".contains(&c))
        && !sensitive_marker(value)
}

fn sensitive_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        ".env",
        ".ssh",
        ".aws",
        ".netrc",
        "credential",
        "bearer ",
        "api_key",
        "apikey",
        "api-key",
        "password",
        "secret",
        "peer_token",
        "peer-token",
        "peer token",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| word.starts_with("sk-"))
}
