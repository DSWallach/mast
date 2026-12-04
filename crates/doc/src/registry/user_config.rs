//! User-config rows (D-97): Mast-global instructions, skills and hooks in
//! the per-user registry room, next to `preferences`. Contract:
//! [`mast_proto::user_config`]; doc: `docs/internal/user-config.md`.
//!
//! Write rules:
//! - the actor rule ([`check_writer`]) is the first check of every mutation,
//!   so a non-user write to `userInstructions` is refused before any
//!   validation or engine policy runs;
//! - creation is one `upsert` with an id derived from the operation id and
//!   never revives a tombstone; a retried create (same operation id, same
//!   inputs) writes nothing, so it cannot undo a later edit; a skill put is
//!   detected as retried by its own put record row, not a shared list;
//! - every touched row is observed into the local HLC before clocks are
//!   minted; every op passes the size gate, and so does the row it produces
//!   in its server-reset re-seed encoding (fields plus per-field clocks plus
//!   a reserve), before anything is enqueued; one logical mutation is one
//!   `enqueue_ops` call.
//!
//! Skills are revisioned. Every put that changes the file set writes a new
//! revision: file rows keyed by `(skillId, revision, path)` and the skill
//! row's manifest (`revision`, `fileCount`, `totalSize`, `manifestHash`) in
//! one op. Readers show only the files of the manifest's revision and mark
//! the skill incomplete until all of them (and their chunks) have synced, so
//! concurrent puts never merge into a mixed or over-cap file set: one whole
//! revision wins. Each revision id derives from its operation id and a
//! writer nonce (device id plus a fresh HLC), so no
//! revision is rewritten by a different put. A retried put finds its put
//! record and writes nothing; only a retry after the record's tombstone was
//! collected (30 days) could write a revision again. A put deletes only the
//! rows of revisions that are provably superseded (see
//! `superseded_revisions`); an unconfirmed peer revision is kept, so an
//! incomplete winner shows as incomplete and never loses its files.
//!
//! Every field has a size limit, so any per-field merge of concurrent
//! writes stays within the op cap in its re-seed encoding (tested per kind
//! with every field at its limit).
//!
//! A file whose content does not fit one op is split: the file row carries
//! the first chunk; continuation rows `{fileId}.{n}` (same kind, `chunkOf`
//! set) carry the rest. Readers join the chunks and check the hash.
//!
//! Older peers (without `user-config-v1`) keep the rows they receive and
//! re-seed them unchanged; none of their delete paths name these kinds.

use std::collections::{BTreeMap, BTreeSet};

use mast_proto::user_config::{
    CreateUserHookParams, CreateUserInstructionParams, DeviceScope, HarnessScope, KIND_USER_HOOKS,
    KIND_USER_INSTRUCTIONS, KIND_USER_SKILL_FILES, KIND_USER_SKILLS, PutUserSkillParams,
    UpdateUserHookParams, UpdateUserInstructionParams, UpdateUserSkillParams, UserConfigMeta,
    UserConfigSource, UserConfigTarget, UserHook, UserInstruction, UserSkill, UserSkillFile,
    check_writer, limits, roles, skill_file_too_large, skill_too_large,
};
use mast_proto::work_outline::{
    WorkOutlineActor, WorkOutlineError, WorkOutlineErrorCode, derive_id,
};
use mast_proto::work_outline_order::{order_key_between, order_keys_between};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::work_outline::{actor_row_value, inputs_hash};
use super::*;

type Outcome<T> = Result<T, WorkOutlineError>;

/// A row write joined into a user-config commit: kind, row id, op and fields.
pub(crate) type JoinedWrite = (&'static str, String, OpKind, Option<BTreeMap<String, Value>>);

/// Additive schema version stamped on every user-config row (`v`).
pub const USER_CONFIG_ROW_VERSION: u32 = 1;

const MODE_EXECUTABLE: u32 = 0o755;
const MODE_REGULAR: u32 = 0o644;

fn err(code: WorkOutlineErrorCode, message: impl Into<String>) -> WorkOutlineError {
    WorkOutlineError::new(code, message)
}

fn invalid(message: impl Into<String>) -> WorkOutlineError {
    err(WorkOutlineErrorCode::Invalid, message)
}

fn not_found(message: impl Into<String>) -> WorkOutlineError {
    err(WorkOutlineErrorCode::NotFound, message)
}

fn conflict(what: &str) -> WorkOutlineError {
    err(
        WorkOutlineErrorCode::OperationConflict,
        format!("This operationId already created a different {what}"),
    )
}

fn check_chars(what: &str, value: &str, max: usize, required: bool) -> Outcome<()> {
    if required && value.trim().is_empty() {
        return Err(invalid(format!("{what} is required")));
    }
    let count = value.chars().count();
    if count > max {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!("{what} is {count} characters, over the {max} character limit"),
        ));
    }
    Ok(())
}

fn check_operation_id(id: &str) -> Outcome<()> {
    if id.trim().is_empty() || id.len() > 128 {
        return Err(invalid("operationId must be a non-empty UUID"));
    }
    Ok(())
}

fn check_scope_ids(what: &str, ids: &[String]) -> Outcome<()> {
    if ids.len() > limits::MAX_SCOPE_IDS {
        return Err(err(
            WorkOutlineErrorCode::LimitExceeded,
            format!("{what} lists at most {} ids", limits::MAX_SCOPE_IDS),
        ));
    }
    if ids.iter().any(|id| !scope_id_ok(id)) {
        return Err(invalid(format!(
            "{what} ids are 1 to {} letters, digits, '.', '_', ':' or '-'",
            limits::MAX_SCOPE_ID_CHARS
        )));
    }
    Ok(())
}

fn scope_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= limits::MAX_SCOPE_ID_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Ids a row stores in `createdBy` stay within [`limits::MAX_SCOPE_ID_CHARS`]
/// so every row's size is bounded by construction.
fn check_actor_ids(actor: &WorkOutlineActor) -> Outcome<()> {
    let ids = [
        Some(&actor.device_id),
        actor.chat_id.as_ref(),
        actor.message_id.as_ref(),
    ];
    if ids
        .into_iter()
        .flatten()
        .any(|id| id.len() > limits::MAX_SCOPE_ID_CHARS)
    {
        return Err(invalid("Actor ids are at most 64 characters"));
    }
    Ok(())
}

/// No control characters (they escape to 6 UTF-16 units each).
fn check_no_controls(what: &str, value: &str) -> Outcome<()> {
    if value.chars().any(char::is_control) {
        return Err(invalid(format!("{what} cannot contain control characters")));
    }
    Ok(())
}

/// UTF-16 units `value` takes as a JSON string body.
fn escaped_len(value: &str) -> usize {
    value.chars().map(escaped_units).sum()
}

fn check_harnesses(scope: &HarnessScope) -> Outcome<()> {
    match scope {
        HarnessScope::All => Ok(()),
        HarnessScope::Only(ids) => check_scope_ids("The harness list", ids),
    }
}

fn check_devices(scope: &DeviceScope) -> Outcome<()> {
    match scope {
        DeviceScope::All => Ok(()),
        DeviceScope::Only(ids) if ids.is_empty() => {
            Err(invalid("A hook runs on at least one device"))
        }
        DeviceScope::Only(ids) => check_scope_ids("The device list", ids),
    }
}

fn check_source(source: &UserConfigSource) -> Outcome<()> {
    match source {
        UserConfigSource::User => Ok(()),
        UserConfigSource::Import {
            locator,
            content_hash,
        } => {
            check_chars(
                "The import locator",
                locator,
                limits::MAX_IMPORT_LOCATOR_CHARS,
                true,
            )?;
            check_no_controls("The import locator", locator)?;
            if content_hash.len() != 64 || !content_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid("An import contentHash is a hex SHA-256"));
            }
            Ok(())
        }
        UserConfigSource::Unknown => Err(invalid("Unknown source kind")),
    }
}

/// A skill file path: relative, `/`-separated, no empty, `.` or `..`
/// segments, no backslashes or control characters.
fn check_skill_path(path: &str) -> Outcome<()> {
    let bad = path.is_empty()
        || path.len() > limits::MAX_SKILL_PATH_BYTES
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..");
    if bad {
        return Err(invalid(format!(
            "Skill file path \"{path}\" must be a relative path inside the skill"
        )));
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// UTF-16 units `c` takes inside a JSON string (serde_json and
/// `JSON.stringify` escape alike for these).
fn escaped_units(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf16(),
    }
}

/// Split `content` at char boundaries into pieces of at most
/// [`limits::MAX_CHUNK_UTF16_UNITS`] escaped units each (at least one piece).
pub fn split_chunks(content: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut units = 0usize;
    for (at, c) in content.char_indices() {
        let u = escaped_units(c);
        if units + u > limits::MAX_CHUNK_UTF16_UNITS {
            chunks.push(&content[start..at]);
            start = at;
            units = 0;
        }
        units += u;
    }
    chunks.push(&content[start..]);
    chunks
}

fn chunk_id(file_id: &str, index: usize) -> String {
    format!("{file_id}.{index}")
}

fn skill_file_id(skill_id: &str, revision: &str, path: &str) -> String {
    derive_id(
        &format!("{skill_id}/{revision}/{path}"),
        roles::USER_SKILL_FILE,
    )
}

/// A revision id, unique per writer and put: the operation id plus a nonce
/// (the writer's device id and a fresh local HLC). File and chunk ids derive
/// from it, so two writers never share a row id.
fn skill_revision(skill_id: &str, operation_id: &str, nonce: &str) -> String {
    derive_id(
        &format!("{skill_id}/{operation_id}/{nonce}"),
        "userSkillRevision",
    )[..24]
        .to_owned()
}

/// The put record of `(skill, operation)`: a `userSkillFiles` row with
/// `putOf` set, written after the skill row. Its presence (live or
/// tombstoned) is how a retried operation is detected, per operation, so
/// concurrent puts cannot forget each other's records.
fn skill_put_id(skill_id: &str, operation_id: &str) -> String {
    derive_id(&format!("{skill_id}/{operation_id}"), "userSkillPut")
}

/// Hash of the file set (sorted paths, content hashes, modes).
fn manifest_hash(files: &[(String, String, u32)]) -> String {
    let mut sorted: Vec<_> = files.iter().collect();
    sorted.sort();
    sha256_hex(
        serde_json::to_string(&sorted)
            .unwrap_or_default()
            .as_bytes(),
    )
}

fn field<T: DeserializeOwned>(row: &RegistryRow, key: &str) -> Option<T> {
    row.fields
        .get(key)
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn decode_meta(row: &RegistryRow) -> UserConfigMeta {
    UserConfigMeta {
        created_by: field(row, "createdBy").unwrap_or_default(),
        created_at: field(row, "createdAt").unwrap_or(0),
        updated_at: field(row, "updatedAt").unwrap_or(0),
        archived_at: field(row, "archivedAt"),
        source: field(row, "source").unwrap_or_default(),
    }
}

/// One planned write; clocks are minted at commit.
struct Write {
    kind: &'static str,
    id: String,
    op: OpKind,
    set: Option<BTreeMap<String, Value>>,
}

impl Write {
    fn upsert(kind: &'static str, id: &str, set: BTreeMap<String, Value>) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Upsert,
            set: Some(set),
        }
    }
    fn update(kind: &'static str, id: &str, set: BTreeMap<String, Value>) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Update,
            set: Some(set),
        }
    }
    fn delete(kind: &'static str, id: &str) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            op: OpKind::Delete,
            set: None,
        }
    }
}

fn set_of<const N: usize>(pairs: [(&str, Value); N]) -> BTreeMap<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Provenance fields of a new row.
fn creation_fields(
    set: &mut BTreeMap<String, Value>,
    actor: &WorkOutlineActor,
    now_ms: i64,
    source: &UserConfigSource,
) {
    set.insert("createdBy".to_owned(), actor_row_value(actor));
    set.insert("createdAt".to_owned(), json!(now_ms));
    set.insert("updatedAt".to_owned(), json!(now_ms));
    set.insert(
        "source".to_owned(),
        serde_json::to_value(source).unwrap_or(Value::Null),
    );
    set.insert("v".to_owned(), json!(USER_CONFIG_ROW_VERSION));
}

fn archive_field(set: &mut BTreeMap<String, Value>, archived: Option<bool>, now_ms: i64) {
    match archived {
        Some(true) => {
            set.insert("archivedAt".to_owned(), json!(now_ms));
        }
        Some(false) => {
            set.insert("archivedAt".to_owned(), Value::Null);
        }
        None => {}
    }
}

/// Units the row would take as a server-reset re-seed op, plus the clock
/// reserve per field.
pub fn seed_units_with_reserve(row: &RegistryRow) -> usize {
    op_utf16_units(&row_to_seed_op(row))
        + (row.fields.len() + 1) * limits::SEED_RESERVE_UNITS_PER_FIELD
}

/// Where an approved Mast-global instruction came from: the row records the
/// proposal or the directive under its own field.
#[derive(Debug, Clone, Copy)]
pub(crate) enum InstructionOrigin<'a> {
    /// An instruction proposal (`sourceProposalId`).
    Proposal(&'a str),
    /// A legacy directive made an instruction by its migration choice
    /// (`sourceDirectiveId`).
    Directive(&'a str),
}

impl InstructionOrigin<'_> {
    fn field(self) -> &'static str {
        match self {
            Self::Proposal(_) => "sourceProposalId",
            Self::Directive(_) => "sourceDirectiveId",
        }
    }

    fn id(self) -> String {
        match self {
            Self::Proposal(id) | Self::Directive(id) => id.to_owned(),
        }
    }
}

impl RegistryDoc {
    /// Observe, mint, size-gate (op and re-seed form) and enqueue one
    /// logical mutation.
    fn commit_user_config(&mut self, plan: Vec<Write>) -> Outcome<()> {
        for w in &plan {
            self.observe_row(w.kind, &w.id);
        }
        let mut ops = Vec::with_capacity(plan.len());
        for w in plan {
            let hlc = self.next_hlc();
            ops.push(RowOp {
                kind: w.kind.to_owned(),
                id: w.id,
                op: w.op,
                set: w.set,
                hlc,
                clocks: None,
            });
        }
        let cap = mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS;
        for op in &ops {
            if let Err(e) = check_op_size(op) {
                return Err(err(WorkOutlineErrorCode::LimitExceeded, e.to_string()));
            }
            // Rows of other kinds joined into the commit (a proposal's
            // review, T2) keep their own module's gate: op size only.
            if op.op == OpKind::Delete
                || ![
                    KIND_USER_INSTRUCTIONS,
                    KIND_USER_SKILLS,
                    KIND_USER_SKILL_FILES,
                    KIND_USER_HOOKS,
                ]
                .contains(&op.kind.as_str())
            {
                continue;
            }
            let current = self.overlay_row_any(&op.kind, &op.id);
            if let (Some(row), _) = apply_op(current.as_ref(), op) {
                let units = seed_units_with_reserve(&row);
                if units > cap {
                    return Err(err(
                        WorkOutlineErrorCode::LimitExceeded,
                        format!(
                            "The {} row is too large to save ({units} of {cap} units with its clocks)",
                            op.kind
                        ),
                    ));
                }
            }
        }
        self.enqueue_ops(ops);
        Ok(())
    }

    fn live_user_row(&self, kind: &str, id: &str, what: &str) -> Outcome<RegistryRow> {
        self.overlay_row(kind, id)
            .ok_or_else(|| not_found(format!("{what} {id} not found")))
    }

    /// Create-if-absent for an id derived from an operation id: `Some(id)`
    /// when the same inputs already created it (write nothing), an error for
    /// different inputs or a tombstone, `None` when the caller should create.
    fn replayed_create(
        &self,
        kind: &str,
        id: &str,
        hash: &str,
        what: &str,
    ) -> Outcome<Option<String>> {
        match self.row_state(kind, id) {
            RowState::Absent => Ok(None),
            RowState::Tombstoned => Err(not_found(format!("That {what} was deleted"))),
            RowState::Live => {
                let row = self.live_user_row(kind, id, what)?;
                if field::<String>(&row, "inputsHash").as_deref() == Some(hash) {
                    Ok(Some(id.to_owned()))
                } else {
                    Err(conflict(what))
                }
            }
        }
    }

    // ── instructions ────────────────────────────────────────────────────────

    /// Live (and, with `include_archived`, archived) Mast-global
    /// instructions in order: `(orderKey, id)`.
    pub fn user_instructions(&self, include_archived: bool) -> Vec<UserInstruction> {
        let mut out: Vec<UserInstruction> = self
            .overlay_rows(KIND_USER_INSTRUCTIONS)
            .iter()
            .map(|row| UserInstruction {
                id: row.id.clone(),
                text: field(row, "text").unwrap_or_default(),
                order_key: field(row, "orderKey").unwrap_or_default(),
                meta: decode_meta(row),
            })
            .filter(|i| include_archived || i.meta.archived_at.is_none())
            .collect();
        out.sort_by(|a, b| (&a.order_key, &a.id).cmp(&(&b.order_key, &b.id)));
        out
    }

    /// The order key that places `moving` after `after` / before `before`
    /// (`None`, `None` appends). When neighbours share a key (concurrent
    /// appends on two devices), the whole list is re-keyed in display order
    /// first; those writes join the same mutation.
    fn instruction_placement(
        &self,
        moving: Option<&str>,
        after: Option<&str>,
        before: Option<&str>,
        now_ms: i64,
    ) -> Outcome<(String, Vec<Write>)> {
        let mut list: Vec<(String, String)> = self
            .user_instructions(true)
            .into_iter()
            .filter(|i| Some(i.id.as_str()) != moving)
            .map(|i| (i.id, i.order_key))
            .collect();
        let pos_of = |list: &[(String, String)], id: &str| -> Outcome<usize> {
            list.iter()
                .position(|(i, _)| i == id)
                .ok_or_else(|| not_found(format!("Instruction {id} not found")))
        };
        // Insertion index in `list`.
        let at = match (after, before) {
            (Some(a), _) => pos_of(&list, a)? + 1,
            (None, Some(b)) => pos_of(&list, b)?,
            (None, None) => list.len(),
        };
        let bounds = |list: &[(String, String)]| {
            let lower = at.checked_sub(1).map(|p| list[p].1.clone());
            let upper = list.get(at).map(|(_, k)| k.clone());
            (lower, upper)
        };
        let (lower, upper) = bounds(&list);
        if let Ok(key) = order_key_between(lower.as_deref(), upper.as_deref())
            && key.len() <= limits::MAX_ORDER_KEY_CHARS
        {
            return Ok((key, Vec::new()));
        }
        // Tied, unusable or over-long keys: re-key everything in its
        // current order.
        let keys = order_keys_between(None, None, list.len())
            .map_err(|e| invalid(format!("Cannot re-key the instructions: {e:?}")))?;
        let mut rekeys = Vec::new();
        for ((id, key), fresh) in list.iter_mut().zip(keys) {
            if *key != fresh {
                *key = fresh.clone();
                rekeys.push(Write::update(
                    KIND_USER_INSTRUCTIONS,
                    id,
                    set_of([("orderKey", json!(fresh)), ("updatedAt", json!(now_ms))]),
                ));
            }
        }
        let (lower, upper) = bounds(&list);
        let key = order_key_between(lower.as_deref(), upper.as_deref())
            .map_err(|e| invalid(format!("Cannot place the instruction: {e:?}")))?;
        Ok((key, rekeys))
    }

    /// Create a Mast-global instruction. User actor only.
    pub fn create_user_instruction(
        &mut self,
        p: &CreateUserInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_writer(UserConfigTarget::Instruction, actor)?;
        check_actor_ids(actor)?;
        check_operation_id(&p.operation_id)?;
        let text = p.text.trim();
        check_chars("The instruction", text, limits::MAX_INSTRUCTION_CHARS, true)?;
        let source = p.source.clone().unwrap_or_default();
        check_source(&source)?;
        let id = derive_id(&p.operation_id, roles::USER_INSTRUCTION);
        let hash = inputs_hash(p);
        if let Some(id) = self.replayed_create(KIND_USER_INSTRUCTIONS, &id, &hash, "instruction")? {
            return Ok(id);
        }
        self.check_mast_global_budget_after(None, Some(text))?;
        let (order_key, mut plan) =
            self.instruction_placement(None, None, p.before_id.as_deref(), now_ms)?;
        let mut set = set_of([
            ("text", json!(text)),
            ("orderKey", json!(order_key)),
            ("inputsHash", json!(hash)),
        ]);
        creation_fields(&mut set, actor, now_ms, &source);
        plan.push(Write::upsert(KIND_USER_INSTRUCTIONS, &id, set));
        self.commit_user_config(plan)?;
        Ok(id)
    }

    /// The Mast-global budget (T2) over the live instructions after a
    /// change: `changed` replaces one row's text (`None` text: archived),
    /// `added` appends one. Over budget names the overflow; a change that
    /// does not grow an already over-budget list (after a merge) passes.
    pub(crate) fn check_mast_global_budget_after(
        &self,
        changed: Option<(&str, Option<&str>)>,
        added: Option<&str>,
    ) -> Outcome<()> {
        let live = self.user_instructions(false);
        let before: usize = live.iter().map(|i| i.text.chars().count()).sum();
        let mut texts: Vec<&str> = live
            .iter()
            .filter_map(|i| match changed {
                Some((id, text)) if id == i.id => text,
                _ => Some(i.text.as_str()),
            })
            .collect();
        if let Some((id, Some(text))) = changed
            && !live.iter().any(|i| i.id == id)
        {
            texts.push(text);
        }
        texts.extend(added);
        let after: usize = texts.iter().map(|t| t.chars().count()).sum();
        if after <= before && texts.len() <= live.len() {
            return Ok(());
        }
        mast_proto::check_mast_global_budget(texts)
    }

    /// Approve a Mast-global proposal (T2): the `row_id` instruction,
    /// appended last through [`Self::instruction_placement`], created by the
    /// approving user with its origin (`sourceProposalId` for a proposal,
    /// `sourceDirectiveId` for a legacy rule made an instruction) and
    /// `provenance` (the source chat, message and excerpt), committed in ONE
    /// [`Self::commit_user_config`] with the caller's `joined` writes (the
    /// proposal's review and supersede). The writer, character and budget
    /// checks run first; over budget nothing is written.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn approve_user_instruction_proposal(
        &mut self,
        row_id: &str,
        text: &str,
        origin: InstructionOrigin<'_>,
        provenance: Value,
        actor: &WorkOutlineActor,
        now_ms: i64,
        joined: Vec<JoinedWrite>,
    ) -> Outcome<()> {
        check_writer(UserConfigTarget::Instruction, actor)?;
        check_actor_ids(actor)?;
        let text = text.trim();
        check_chars("The instruction", text, limits::MAX_INSTRUCTION_CHARS, true)?;
        self.check_mast_global_budget_after(None, Some(text))?;
        let (order_key, mut plan) = self.instruction_placement(None, None, None, now_ms)?;
        let mut set = set_of([
            ("text", json!(text)),
            ("orderKey", json!(order_key)),
            (origin.field(), json!(origin.id())),
            ("provenance", provenance),
        ]);
        creation_fields(&mut set, actor, now_ms, &UserConfigSource::User);
        plan.push(Write::upsert(KIND_USER_INSTRUCTIONS, row_id, set));
        plan.extend(joined.into_iter().map(|(kind, id, op, set)| Write { kind, id, op, set }));
        self.commit_user_config(plan)
    }

    /// Edit, reorder, archive or restore an instruction. User actor only.
    pub fn update_user_instruction(
        &mut self,
        p: &UpdateUserInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_writer(UserConfigTarget::Instruction, actor)?;
        let row = self.live_user_row(KIND_USER_INSTRUCTIONS, &p.id, "Instruction")?;
        let mut plan = Vec::new();
        let mut set = set_of([("updatedAt", json!(now_ms))]);
        if let Some(text) = &p.text {
            let text = text.trim();
            check_chars("The instruction", text, limits::MAX_INSTRUCTION_CHARS, true)?;
            set.insert("text".to_owned(), json!(text));
        }
        // The Mast-global budget (T2) over the list after this edit.
        let archived = p
            .archived
            .unwrap_or_else(|| field::<i64>(&row, "archivedAt").is_some());
        let text_after = p
            .text
            .as_deref()
            .map(|t| t.trim().to_owned())
            .or_else(|| field::<String>(&row, "text"))
            .unwrap_or_default();
        self.check_mast_global_budget_after(
            Some((&p.id, (!archived).then_some(text_after.as_str()))),
            None,
        )?;
        if let Some(r) = &p.reorder {
            let (key, rekeys) = self.instruction_placement(
                Some(&p.id),
                r.after_id.as_deref(),
                r.before_id.as_deref(),
                now_ms,
            )?;
            plan = rekeys;
            set.insert("orderKey".to_owned(), json!(key));
        }
        archive_field(&mut set, p.archived, now_ms);
        plan.push(Write::update(KIND_USER_INSTRUCTIONS, &p.id, set));
        self.commit_user_config(plan)
    }

    // ── skills ──────────────────────────────────────────────────────────────

    /// A live authoritative (server-confirmed) row.
    fn confirmed_row(&self, kind: &str, id: &str) -> Option<&RegistryRow> {
        self.authoritative
            .get(kind)
            .and_then(|rows| rows.get(id))
            .filter(|r| !r.deleted)
    }

    /// Every skill (archived ones included) with the files of its current
    /// revision assembled and checked.
    pub fn user_skills(&self) -> Vec<UserSkill> {
        let file_rows = self.overlay_rows(KIND_USER_SKILL_FILES);
        let by_id: BTreeMap<&str, &RegistryRow> =
            file_rows.iter().map(|r| (r.id.as_str(), r)).collect();
        // (skillId, revision) -> files
        let mut files: BTreeMap<(String, String), Vec<UserSkillFile>> = BTreeMap::new();
        for row in file_rows
            .iter()
            .filter(|r| !r.fields.contains_key("chunkOf") && !r.fields.contains_key("putOf"))
        {
            let (Some(skill_id), Some(revision)) = (
                field::<String>(row, "skillId"),
                field::<String>(row, "revision"),
            ) else {
                continue;
            };
            let hash: String = field(row, "contentHash").unwrap_or_default();
            let size: usize = field(row, "size").unwrap_or(0);
            let count: usize = field(row, "chunkCount").unwrap_or(0);
            let mut content: Option<String> = field(row, "content").filter(|_| count >= 1);
            for n in 1..count {
                // A chunk counts only if it names this file, index and revision.
                let piece = by_id
                    .get(chunk_id(&row.id, n).as_str())
                    .filter(|c| {
                        field::<String>(c, "chunkOf").as_deref() == Some(row.id.as_str())
                            && field::<usize>(c, "chunkIndex") == Some(n)
                            && field::<String>(c, "revision").as_deref() == Some(revision.as_str())
                    })
                    .and_then(|c| field::<String>(c, "content"));
                content = match (content, piece) {
                    (Some(mut acc), Some(piece)) => {
                        acc.push_str(&piece);
                        Some(acc)
                    }
                    _ => None,
                };
            }
            let content = content.filter(|c| c.len() == size && sha256_hex(c.as_bytes()) == hash);
            let mode: u32 = field(row, "mode").unwrap_or(MODE_REGULAR);
            files
                .entry((skill_id.clone(), revision))
                .or_default()
                .push(UserSkillFile {
                    id: row.id.clone(),
                    skill_id,
                    path: field(row, "path").unwrap_or_default(),
                    content,
                    size,
                    content_hash: hash,
                    executable: mode & 0o111 != 0,
                    meta: decode_meta(row),
                });
        }
        let mut out: Vec<UserSkill> = self
            .overlay_rows(KIND_USER_SKILLS)
            .iter()
            .map(|row| {
                let revision: String = field(row, "revision").unwrap_or_default();
                let mut files = files
                    .remove(&(row.id.clone(), revision.clone()))
                    .unwrap_or_default();
                files.sort_by(|a, b| a.path.cmp(&b.path));
                let expected: usize = field(row, "fileCount").unwrap_or(0);
                let manifest: Option<String> = field(row, "manifestHash");
                let actual = manifest_hash(
                    &files
                        .iter()
                        .map(|f| {
                            let mode = if f.executable {
                                MODE_EXECUTABLE
                            } else {
                                MODE_REGULAR
                            };
                            (f.path.clone(), f.content_hash.clone(), mode)
                        })
                        .collect::<Vec<_>>(),
                );
                let complete = !revision.is_empty()
                    && files.len() == expected
                    && files.iter().all(|f| f.content.is_some())
                    && manifest.as_deref() == Some(actual.as_str());
                UserSkill {
                    id: row.id.clone(),
                    revision,
                    complete,
                    name: field(row, "name").unwrap_or_default(),
                    description: field(row, "description").unwrap_or_default(),
                    enabled: field(row, "enabled").unwrap_or(true),
                    harnesses: field(row, "harnesses").unwrap_or_default(),
                    files,
                    meta: decode_meta(row),
                }
            })
            .collect();
        out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        out
    }

    /// Revisions of `skill_id` that can never become current again, so
    /// their rows may be deleted. `naming` is the revision this put names.
    ///
    /// - the revision the skill row currently shows: this put's skill write
    ///   observed it and replaces it;
    /// - revisions this device put earlier: the same argument;
    /// - a peer's revision whose put record is server-confirmed while the
    ///   confirmed skill row names another revision: the record is queued
    ///   after that revision's skill write, so the write was already merged
    ///   and lost.
    ///
    /// A peer's revision without a confirmed record may still be on its way
    /// to winning; it is kept (a later put removes it once it is provably
    /// superseded).
    fn superseded_revisions(
        &self,
        skill_id: &str,
        current: Option<&str>,
        naming: &str,
    ) -> BTreeSet<String> {
        let mut dead = BTreeSet::new();
        if let Some(rev) = current {
            dead.insert(rev.to_owned());
        }
        let confirmed_current = self
            .confirmed_row(KIND_USER_SKILLS, skill_id)
            .and_then(|r| field::<String>(r, "revision"));
        for rec in self.overlay_rows(KIND_USER_SKILL_FILES) {
            if field::<String>(&rec, "putOf").as_deref() != Some(skill_id) {
                continue;
            }
            let Some(rev) = field::<String>(&rec, "revision") else {
                continue;
            };
            let own = field::<String>(&rec, "writer").as_deref() == Some(self.device_id.as_str());
            let lost = self.confirmed_row(KIND_USER_SKILL_FILES, &rec.id).is_some()
                && confirmed_current.as_deref().is_some_and(|c| c != rev);
            if own || lost {
                dead.insert(rev);
            }
        }
        dead.remove(naming);
        dead
    }

    /// Create a skill, or replace an existing skill's metadata and whole
    /// file set as a new revision. User, or system applying an approved
    /// import. A skill over [`limits::MAX_SKILL_BYTES`] or a file over
    /// [`limits::MAX_SKILL_FILE_BYTES`] is refused with its size. A retried
    /// operation id (its put record exists, live or deleted) writes nothing.
    pub fn put_user_skill(
        &mut self,
        p: &PutUserSkillParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_writer(UserConfigTarget::Skill, actor)?;
        check_actor_ids(actor)?;
        check_operation_id(&p.operation_id)?;
        let name = p.name.trim();
        check_chars("The skill name", name, limits::MAX_SKILL_NAME_CHARS, true)?;
        if !mast_proto::user_config::valid_skill_name(name) {
            return Err(invalid(mast_proto::user_config::invalid_skill_name_message(name)));
        }
        check_chars(
            "The skill description",
            &p.description,
            limits::MAX_SKILL_DESCRIPTION_CHARS,
            false,
        )?;
        check_harnesses(&p.harnesses)?;
        let source = p.source.clone().unwrap_or_default();
        check_source(&source)?;
        if p.files.len() > limits::MAX_SKILL_FILES {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!("A skill has at most {} files", limits::MAX_SKILL_FILES),
            ));
        }
        let total: usize = p.files.iter().map(|f| f.content.len()).sum();
        if total > limits::MAX_SKILL_BYTES {
            return Err(skill_too_large(name, total));
        }
        let mut paths = BTreeSet::new();
        for f in &p.files {
            check_skill_path(&f.path)?;
            if !paths.insert(f.path.as_str()) {
                return Err(invalid(format!("Skill file path {} appears twice", f.path)));
            }
            if f.content.len() > limits::MAX_SKILL_FILE_BYTES {
                return Err(skill_file_too_large(&f.path, f.content.len()));
            }
        }

        let hash = inputs_hash(p);
        let skill_id =
            p.id.clone()
                .unwrap_or_else(|| derive_id(&p.operation_id, roles::USER_SKILL));
        let put_id = skill_put_id(&skill_id, &p.operation_id);
        if self.row_state(KIND_USER_SKILL_FILES, &put_id) != RowState::Absent {
            // A deleted record (its revision was superseded) still proves
            // the operation committed.
            if let Some(rec) = self.overlay_row(KIND_USER_SKILL_FILES, &put_id)
                && field::<String>(&rec, "inputsHash").as_deref() != Some(hash.as_str())
            {
                return Err(conflict("skill"));
            }
            return Ok(skill_id);
        }
        let existing = match &p.id {
            Some(id) => Some(self.live_user_row(KIND_USER_SKILLS, id, "Skill")?),
            None => match self.row_state(KIND_USER_SKILLS, &skill_id) {
                RowState::Absent => None,
                RowState::Tombstoned => return Err(not_found("That skill was deleted")),
                RowState::Live => return Err(conflict("skill")),
            },
        };

        let entries: Vec<(String, String, u32)> = p
            .files
            .iter()
            .map(|f| {
                let mode = if f.executable {
                    MODE_EXECUTABLE
                } else {
                    MODE_REGULAR
                };
                (f.path.clone(), sha256_hex(f.content.as_bytes()), mode)
            })
            .collect();
        let manifest = manifest_hash(&entries);
        let current: Option<String> = existing.as_ref().and_then(|r| field(r, "revision"));
        let unchanged = existing.as_ref().is_some_and(|row| {
            field::<String>(row, "manifestHash").as_deref() == Some(manifest.as_str())
        }) && current.is_some();
        let clock = self.next_hlc();
        let nonce = format!("{}/{clock}", self.device_id);
        let revision = if unchanged {
            current.clone().unwrap_or_default()
        } else {
            skill_revision(&skill_id, &p.operation_id, &nonce)
        };

        let mut plan = Vec::new();
        let mut skill = set_of([
            ("name", json!(name)),
            ("description", json!(p.description)),
            ("enabled", json!(p.enabled)),
            ("harnesses", p.harnesses.to_value()),
        ]);
        if !unchanged {
            for (f, (_, content_hash, mode)) in p.files.iter().zip(&entries) {
                let file_id = skill_file_id(&skill_id, &revision, &f.path);
                let pieces = split_chunks(&f.content);
                for (n, piece) in pieces.iter().enumerate().skip(1) {
                    let mut set = set_of([
                        ("chunkOf", json!(file_id)),
                        ("skillId", json!(skill_id)),
                        ("revision", json!(revision)),
                        ("chunkIndex", json!(n)),
                        ("content", json!(piece)),
                    ]);
                    creation_fields(&mut set, actor, now_ms, &source);
                    plan.push(Write::upsert(
                        KIND_USER_SKILL_FILES,
                        &chunk_id(&file_id, n),
                        set,
                    ));
                }
                let mut set = set_of([
                    ("skillId", json!(skill_id)),
                    ("revision", json!(revision)),
                    ("path", json!(f.path)),
                    ("content", json!(pieces[0])),
                    ("chunkCount", json!(pieces.len())),
                    ("size", json!(f.content.len())),
                    ("contentHash", json!(content_hash)),
                    ("mode", json!(mode)),
                ]);
                creation_fields(&mut set, actor, now_ms, &source);
                plan.push(Write::upsert(KIND_USER_SKILL_FILES, &file_id, set));
            }
            skill.insert("revision".to_owned(), json!(revision));
            skill.insert("fileCount".to_owned(), json!(p.files.len()));
            skill.insert("totalSize".to_owned(), json!(total));
            skill.insert("manifestHash".to_owned(), json!(manifest));
        }
        if existing.is_some() {
            skill.insert("updatedAt".to_owned(), json!(now_ms));
            skill.insert(
                "source".to_owned(),
                serde_json::to_value(&source).unwrap_or(Value::Null),
            );
        } else {
            creation_fields(&mut skill, actor, now_ms, &source);
        }
        // Queue order: chunks and files, the skill row that makes them
        // current, then the put record. A peer that has the record has the
        // skill write too (see `superseded_revisions`).
        plan.push(Write::upsert(KIND_USER_SKILLS, &skill_id, skill));
        let mut record = set_of([
            ("putOf", json!(skill_id)),
            ("skillId", json!(skill_id)),
            ("revision", json!(revision)),
            ("writer", json!(self.device_id)),
            ("inputsHash", json!(hash)),
        ]);
        creation_fields(&mut record, actor, now_ms, &source);
        plan.push(Write::upsert(KIND_USER_SKILL_FILES, &put_id, record));
        let dead = self.superseded_revisions(&skill_id, current.as_deref(), &revision);
        if !dead.is_empty() {
            for row in self.overlay_rows(KIND_USER_SKILL_FILES) {
                let ours = field::<String>(&row, "skillId").as_deref() == Some(skill_id.as_str());
                let rev: Option<String> = field(&row, "revision");
                if ours && rev.is_some_and(|r| dead.contains(&r)) {
                    plan.push(Write::delete(KIND_USER_SKILL_FILES, &row.id));
                }
            }
        }
        self.commit_user_config(plan)?;
        Ok(skill_id)
    }

    /// Enable, scope, archive or restore a skill. User, or system applying
    /// an approved import.
    pub fn update_user_skill(
        &mut self,
        p: &UpdateUserSkillParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_writer(UserConfigTarget::Skill, actor)?;
        self.live_user_row(KIND_USER_SKILLS, &p.id, "Skill")?;
        let mut set = set_of([("updatedAt", json!(now_ms))]);
        if let Some(enabled) = p.enabled {
            set.insert("enabled".to_owned(), json!(enabled));
        }
        if let Some(h) = &p.harnesses {
            check_harnesses(h)?;
            set.insert("harnesses".to_owned(), h.to_value());
        }
        archive_field(&mut set, p.archived, now_ms);
        self.commit_user_config(vec![Write::update(KIND_USER_SKILLS, &p.id, set)])
    }

    // ── hooks ───────────────────────────────────────────────────────────────

    /// Every hook (archived ones included).
    pub fn user_hooks(&self) -> Vec<UserHook> {
        let mut out: Vec<UserHook> = self
            .overlay_rows(KIND_USER_HOOKS)
            .iter()
            .map(|row| {
                let meta = decode_meta(row);
                UserHook {
                    id: row.id.clone(),
                    event: field(row, "event").unwrap_or_default(),
                    matcher: field(row, "matcher"),
                    command: field(row, "command").unwrap_or_default(),
                    timeout_secs: field(row, "timeoutSecs"),
                    enabled: field(row, "enabled").unwrap_or(true),
                    harnesses: field(row, "harnesses").unwrap_or_default(),
                    // An unreadable scope narrows to the creating device.
                    devices: field(row, "devices").unwrap_or_else(|| {
                        DeviceScope::Only(vec![meta.created_by.device_id.clone()])
                    }),
                    meta,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.event, &a.meta.created_at, &a.id).cmp(&(&b.event, &b.meta.created_at, &b.id))
        });
        out
    }

    /// Enabled, unarchived hooks that run on `device_id` for `harness`.
    pub fn user_hooks_for(&self, device_id: &str, harness: &str) -> Vec<UserHook> {
        self.user_hooks()
            .into_iter()
            .filter(|h| h.runs_on(device_id, harness))
            .collect()
    }

    /// Create a hook. Its device scope defaults to the writing device.
    pub fn create_user_hook(
        &mut self,
        p: &CreateUserHookParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_writer(UserConfigTarget::Hook, actor)?;
        check_actor_ids(actor)?;
        check_operation_id(&p.operation_id)?;
        check_chars(
            "The hook event",
            &p.event,
            limits::MAX_HOOK_EVENT_CHARS,
            true,
        )?;
        check_no_controls("The hook event", &p.event)?;
        if let Some(m) = &p.matcher {
            check_chars("The hook matcher", m, limits::MAX_HOOK_MATCHER_CHARS, false)?;
            check_no_controls("The hook matcher", m)?;
        }
        check_chars(
            "The hook command",
            &p.command,
            limits::MAX_HOOK_COMMAND_CHARS,
            true,
        )?;
        let units = escaped_len(&p.command);
        if units > limits::MAX_HOOK_COMMAND_UTF16_UNITS {
            return Err(err(
                WorkOutlineErrorCode::LimitExceeded,
                format!(
                    "The hook command is {units} units once escaped, over the {} unit limit",
                    limits::MAX_HOOK_COMMAND_UTF16_UNITS
                ),
            ));
        }
        if p.timeout_secs
            .is_some_and(|t| t == 0 || t > limits::MAX_HOOK_TIMEOUT_SECS)
        {
            return Err(invalid(format!(
                "A hook timeout is 1 to {} seconds",
                limits::MAX_HOOK_TIMEOUT_SECS
            )));
        }
        check_harnesses(&p.harnesses)?;
        let device = if actor.device_id.is_empty() {
            self.device_id.clone()
        } else {
            actor.device_id.clone()
        };
        let devices = p.devices.clone().unwrap_or(DeviceScope::Only(vec![device]));
        check_devices(&devices)?;
        let source = p.source.clone().unwrap_or_default();
        check_source(&source)?;
        let id = derive_id(&p.operation_id, roles::USER_HOOK);
        let hash = inputs_hash(p);
        if let Some(id) = self.replayed_create(KIND_USER_HOOKS, &id, &hash, "hook")? {
            return Ok(id);
        }
        let mut set = set_of([
            ("event", json!(p.event)),
            ("command", json!(p.command)),
            ("enabled", json!(p.enabled)),
            ("harnesses", p.harnesses.to_value()),
            ("devices", devices.to_value()),
            ("inputsHash", json!(hash)),
        ]);
        if let Some(m) = p.matcher.as_ref().filter(|m| !m.is_empty()) {
            set.insert("matcher".to_owned(), json!(m));
        }
        if let Some(t) = p.timeout_secs {
            set.insert("timeoutSecs".to_owned(), json!(t));
        }
        creation_fields(&mut set, actor, now_ms, &source);
        self.commit_user_config(vec![Write::upsert(KIND_USER_HOOKS, &id, set)])?;
        Ok(id)
    }

    /// Enable, widen or narrow, archive or restore a hook.
    pub fn update_user_hook(
        &mut self,
        p: &UpdateUserHookParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_writer(UserConfigTarget::Hook, actor)?;
        self.live_user_row(KIND_USER_HOOKS, &p.id, "Hook")?;
        let mut set = set_of([("updatedAt", json!(now_ms))]);
        if let Some(enabled) = p.enabled {
            set.insert("enabled".to_owned(), json!(enabled));
        }
        if let Some(d) = &p.devices {
            check_devices(d)?;
            set.insert("devices".to_owned(), d.to_value());
        }
        if let Some(h) = &p.harnesses {
            check_harnesses(h)?;
            set.insert("harnesses".to_owned(), h.to_value());
        }
        archive_field(&mut set, p.archived, now_ms);
        self.commit_user_config(vec![Write::update(KIND_USER_HOOKS, &p.id, set)])
    }
}

#[cfg(test)]
#[path = "user_config/tests.rs"]
mod tests;
