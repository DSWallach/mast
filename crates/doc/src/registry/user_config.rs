//! User-config rows (D-97): Mast-global instructions, skills and hooks in
//! the per-user registry room, next to `preferences`. Contract:
//! [`mast_proto::user_config`]; doc: `docs/internal/user-config.md`.
//!
//! Write rules:
//! - the actor rule ([`check_writer`]) is the first check of every mutation,
//!   so a non-user write to `userInstructions` is refused before any
//!   validation or engine policy runs;
//! - creation is one `upsert` with an id derived from the operation id and
//!   never revives a tombstone; later edits are `update` ops;
//! - every touched row is observed into the local HLC before clocks are
//!   minted, every op passes the size gate before anything is enqueued, and
//!   one logical mutation is one `enqueue_ops` call;
//! - a skill file whose content does not fit one op is split: the file row
//!   carries the first chunk, continuation rows `{fileId}.{hash16}.{n}`
//!   (same kind, `chunkOf` set) carry the rest. Chunk ids include the content
//!   hash, so concurrent edits never mix chunks; readers reassemble and check
//!   the hash, and show a file as incomplete until every chunk has synced.
//!
//! Rows are never deleted by an archive; only a skill rewrite deletes the
//! file and chunk rows it replaced. Older peers (without
//! `user-config-v1`) keep the rows they receive and re-seed them unchanged;
//! none of their delete paths name these kinds.

use std::collections::{BTreeMap, BTreeSet};

use mast_proto::user_config::{
    CreateUserHookParams, CreateUserInstructionParams, DeviceScope, HarnessScope,
    KIND_USER_HOOKS, KIND_USER_INSTRUCTIONS, KIND_USER_SKILL_FILES, KIND_USER_SKILLS,
    PutUserSkillParams, UpdateUserHookParams, UpdateUserInstructionParams, UpdateUserSkillParams,
    UserConfigMeta, UserConfigSource, UserConfigTarget, UserHook, UserInstruction, UserSkill,
    UserSkillFile, check_writer, limits, roles, skill_file_too_large, skill_too_large,
};
use mast_proto::work_outline::{
    WorkOutlineActor, WorkOutlineError, WorkOutlineErrorCode, derive_id,
};
use mast_proto::work_outline_order::order_key_between;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::work_outline::actor_row_value;
use super::*;

type Outcome<T> = Result<T, WorkOutlineError>;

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
    if ids.iter().any(|id| id.trim().is_empty() || id.len() > 256) {
        return Err(invalid(format!("{what} has an empty or over-long id")));
    }
    Ok(())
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
            check_chars("The import locator", locator, 1_024, true)?;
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
        || path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..");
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

/// UTF-16 units `c` takes inside a JSON string (serde_json escaping).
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

fn chunk_id(file_id: &str, hash: &str, index: usize) -> String {
    format!("{file_id}.{}.{index}", &hash[..16])
}

fn skill_file_id(skill_id: &str, path: &str) -> String {
    derive_id(&format!("{skill_id}/{path}"), roles::USER_SKILL_FILE)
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
        Self { kind, id: id.to_owned(), op: OpKind::Upsert, set: Some(set) }
    }
    fn update(kind: &'static str, id: &str, set: BTreeMap<String, Value>) -> Self {
        Self { kind, id: id.to_owned(), op: OpKind::Update, set: Some(set) }
    }
    fn delete(kind: &'static str, id: &str) -> Self {
        Self { kind, id: id.to_owned(), op: OpKind::Delete, set: None }
    }
}

fn set_of<const N: usize>(pairs: [(&str, Value); N]) -> BTreeMap<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Provenance fields written once, on creation.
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

impl RegistryDoc {
    /// Observe, mint, size-gate and enqueue one logical mutation.
    fn commit_user_config(&mut self, plan: Vec<Write>) -> Outcome<()> {
        for w in &plan {
            self.observe_row(w.kind, &w.id);
        }
        let mut ops = Vec::with_capacity(plan.len());
        for w in plan {
            let hlc = self.next_hlc();
            ops.push(RowOp { kind: w.kind.to_owned(), id: w.id, op: w.op, set: w.set, hlc, clocks: None });
        }
        for op in &ops {
            if let Err(e) = check_op_size(op) {
                return Err(err(WorkOutlineErrorCode::LimitExceeded, e.to_string()));
            }
        }
        self.enqueue_ops(ops);
        Ok(())
    }

    fn live_user_row(&self, kind: &str, id: &str, what: &str) -> Outcome<RegistryRow> {
        self.overlay_row(kind, id)
            .ok_or_else(|| not_found(format!("{what} {id} not found")))
    }

    // ── instructions ────────────────────────────────────────────────────────

    /// Live (and, with `include_archived`, archived) Mast-global
    /// instructions in order.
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

    /// The order key between `after` and `before` among live instructions
    /// (`None` ends).
    fn instruction_key_between(
        &self,
        moving: Option<&str>,
        after: Option<&str>,
        before: Option<&str>,
    ) -> Outcome<String> {
        let list: Vec<UserInstruction> = self
            .user_instructions(false)
            .into_iter()
            .filter(|i| Some(i.id.as_str()) != moving)
            .collect();
        let key_of = |id: &str| -> Outcome<String> {
            list.iter()
                .find(|i| i.id == id)
                .map(|i| i.order_key.clone())
                .ok_or_else(|| not_found(format!("Instruction {id} not found")))
        };
        let (lower, upper) = match (after, before) {
            (Some(a), _) => {
                let lower = key_of(a)?;
                let pos = list.iter().position(|i| i.id == a).unwrap_or(0);
                (Some(lower), list.get(pos + 1).map(|i| i.order_key.clone()))
            }
            (None, Some(b)) => {
                let upper = key_of(b)?;
                let pos = list.iter().position(|i| i.id == b).unwrap_or(0);
                let lower = pos.checked_sub(1).map(|p| list[p].order_key.clone());
                (lower, Some(upper))
            }
            (None, None) => (list.last().map(|i| i.order_key.clone()), None),
        };
        order_key_between(lower.as_deref(), upper.as_deref())
            .map_err(|e| invalid(format!("Cannot place the instruction: {e:?}")))
    }

    /// Create a Mast-global instruction. User actor only.
    pub fn create_user_instruction(
        &mut self,
        p: &CreateUserInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_writer(UserConfigTarget::Instruction, actor)?;
        check_operation_id(&p.operation_id)?;
        let text = p.text.trim();
        check_chars("The instruction", text, limits::MAX_INSTRUCTION_CHARS, true)?;
        let source = p.source.clone().unwrap_or_default();
        check_source(&source)?;
        let id = derive_id(&p.operation_id, roles::USER_INSTRUCTION);
        match self.row_state(KIND_USER_INSTRUCTIONS, &id) {
            RowState::Live => {
                let row = self.live_user_row(KIND_USER_INSTRUCTIONS, &id, "Instruction")?;
                return if field::<String>(&row, "text").as_deref() == Some(text) {
                    Ok(id)
                } else {
                    Err(err(
                        WorkOutlineErrorCode::OperationConflict,
                        "This operationId already created a different instruction",
                    ))
                };
            }
            RowState::Tombstoned => return Err(not_found("That instruction was deleted")),
            RowState::Absent => {}
        }
        let order_key = self.instruction_key_between(None, None, p.before_id.as_deref())?;
        let mut set = set_of([("text", json!(text)), ("orderKey", json!(order_key))]);
        creation_fields(&mut set, actor, now_ms, &source);
        self.commit_user_config(vec![Write::upsert(KIND_USER_INSTRUCTIONS, &id, set)])?;
        Ok(id)
    }

    /// Edit, reorder, archive or restore an instruction. User actor only.
    pub fn update_user_instruction(
        &mut self,
        p: &UpdateUserInstructionParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<()> {
        check_writer(UserConfigTarget::Instruction, actor)?;
        self.live_user_row(KIND_USER_INSTRUCTIONS, &p.id, "Instruction")?;
        let mut set = set_of([("updatedAt", json!(now_ms))]);
        if let Some(text) = &p.text {
            let text = text.trim();
            check_chars("The instruction", text, limits::MAX_INSTRUCTION_CHARS, true)?;
            set.insert("text".to_owned(), json!(text));
        }
        if let Some(r) = &p.reorder {
            let key = self.instruction_key_between(
                Some(&p.id),
                r.after_id.as_deref(),
                r.before_id.as_deref(),
            )?;
            set.insert("orderKey".to_owned(), json!(key));
        }
        archive_field(&mut set, p.archived, now_ms);
        self.commit_user_config(vec![Write::update(KIND_USER_INSTRUCTIONS, &p.id, set)])
    }

    // ── skills ──────────────────────────────────────────────────────────────

    /// Every skill (archived ones included) with its files assembled.
    pub fn user_skills(&self) -> Vec<UserSkill> {
        let file_rows = self.overlay_rows(KIND_USER_SKILL_FILES);
        let chunks: BTreeMap<&str, &RegistryRow> = file_rows
            .iter()
            .filter(|r| r.fields.contains_key("chunkOf"))
            .map(|r| (r.id.as_str(), r))
            .collect();
        let mut files: BTreeMap<String, Vec<UserSkillFile>> = BTreeMap::new();
        for row in file_rows.iter().filter(|r| !r.fields.contains_key("chunkOf")) {
            let Some(skill_id) = field::<String>(row, "skillId") else { continue };
            let hash: String = field(row, "contentHash").unwrap_or_default();
            let count: usize = field(row, "chunkCount").unwrap_or(1);
            let mut content: Option<String> = field(row, "content");
            if hash.len() >= 16 {
                for n in 1..count {
                    let piece = chunks
                        .get(chunk_id(&row.id, &hash, n).as_str())
                        .and_then(|c| field::<String>(c, "content"));
                    content = match (content, piece) {
                        (Some(mut acc), Some(piece)) => {
                            acc.push_str(&piece);
                            Some(acc)
                        }
                        _ => None,
                    };
                }
            }
            let content = content.filter(|c| sha256_hex(c.as_bytes()) == hash);
            let mode: u32 = field(row, "mode").unwrap_or(MODE_REGULAR);
            files.entry(skill_id.clone()).or_default().push(UserSkillFile {
                id: row.id.clone(),
                skill_id,
                path: field(row, "path").unwrap_or_default(),
                content,
                size: field(row, "size").unwrap_or(0),
                content_hash: hash,
                executable: mode & 0o111 != 0,
                meta: decode_meta(row),
            });
        }
        let mut out: Vec<UserSkill> = self
            .overlay_rows(KIND_USER_SKILLS)
            .iter()
            .map(|row| {
                let mut files = files.remove(&row.id).unwrap_or_default();
                files.sort_by(|a, b| a.path.cmp(&b.path));
                UserSkill {
                    id: row.id.clone(),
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

    /// Create a skill, or replace an existing skill's metadata and whole
    /// file set. User or system (approved import) only. A skill over
    /// [`limits::MAX_SKILL_BYTES`] or a file over
    /// [`limits::MAX_SKILL_FILE_BYTES`] is refused with its size.
    pub fn put_user_skill(
        &mut self,
        p: &PutUserSkillParams,
        actor: &WorkOutlineActor,
        now_ms: i64,
    ) -> Outcome<String> {
        check_writer(UserConfigTarget::Skill, actor)?;
        check_operation_id(&p.operation_id)?;
        let name = p.name.trim();
        check_chars("The skill name", name, limits::MAX_SKILL_NAME_CHARS, true)?;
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

        let (skill_id, existing) = match &p.id {
            Some(id) => (id.clone(), Some(self.live_user_row(KIND_USER_SKILLS, id, "Skill")?)),
            None => {
                let id = derive_id(&p.operation_id, roles::USER_SKILL);
                match self.row_state(KIND_USER_SKILLS, &id) {
                    // A replayed create re-applies the same inputs.
                    RowState::Live => {
                        let row = self.live_user_row(KIND_USER_SKILLS, &id, "Skill")?;
                        (id, Some(row))
                    }
                    RowState::Tombstoned => return Err(not_found("That skill was deleted")),
                    RowState::Absent => (id, None),
                }
            }
        };

        // Current file and chunk rows of this skill.
        let file_rows: Vec<RegistryRow> = self
            .overlay_rows(KIND_USER_SKILL_FILES)
            .into_iter()
            .filter(|r| field::<String>(r, "skillId").as_deref() == Some(skill_id.as_str()))
            .collect();
        let mut keep: BTreeSet<String> = BTreeSet::new();
        let mut chunk_writes = Vec::new();
        let mut file_writes = Vec::new();
        for f in &p.files {
            let file_id = skill_file_id(&skill_id, &f.path);
            let hash = sha256_hex(f.content.as_bytes());
            let mode = if f.executable { MODE_EXECUTABLE } else { MODE_REGULAR };
            let pieces = split_chunks(&f.content);
            keep.insert(file_id.clone());
            for n in 1..pieces.len() {
                keep.insert(chunk_id(&file_id, &hash, n));
            }
            let current = file_rows.iter().find(|r| r.id == file_id);
            let unchanged = current.is_some_and(|r| {
                field::<String>(r, "contentHash").as_deref() == Some(hash.as_str())
                    && field::<u32>(r, "mode") == Some(mode)
            });
            if unchanged {
                continue;
            }
            for (n, piece) in pieces.iter().enumerate().skip(1) {
                chunk_writes.push(Write::upsert(
                    KIND_USER_SKILL_FILES,
                    &chunk_id(&file_id, &hash, n),
                    set_of([
                        ("chunkOf", json!(file_id)),
                        ("skillId", json!(skill_id)),
                        ("chunkIndex", json!(n)),
                        ("contentHash", json!(hash)),
                        ("content", json!(piece)),
                        ("v", json!(USER_CONFIG_ROW_VERSION)),
                    ]),
                ));
            }
            let mut set = set_of([
                ("skillId", json!(skill_id)),
                ("path", json!(f.path)),
                ("content", json!(pieces[0])),
                ("chunkCount", json!(pieces.len())),
                ("size", json!(f.content.len())),
                ("contentHash", json!(hash)),
                ("mode", json!(mode)),
            ]);
            if current.is_some() {
                set.insert("updatedAt".to_owned(), json!(now_ms));
                set.insert(
                    "source".to_owned(),
                    serde_json::to_value(&source).unwrap_or(Value::Null),
                );
            } else {
                creation_fields(&mut set, actor, now_ms, &source);
            }
            file_writes.push(Write::upsert(KIND_USER_SKILL_FILES, &file_id, set));
        }
        // Files no longer in the set, and chunks of replaced content.
        let deletes: Vec<Write> = file_rows
            .iter()
            .filter(|r| !keep.contains(&r.id))
            .map(|r| Write::delete(KIND_USER_SKILL_FILES, &r.id))
            .collect();

        let mut skill = set_of([
            ("name", json!(name)),
            ("description", json!(p.description)),
            ("enabled", json!(p.enabled)),
            ("harnesses", p.harnesses.to_value()),
            ("fileCount", json!(p.files.len())),
        ]);
        if existing.is_some() {
            skill.insert("updatedAt".to_owned(), json!(now_ms));
            skill.insert(
                "source".to_owned(),
                serde_json::to_value(&source).unwrap_or(Value::Null),
            );
        } else {
            creation_fields(&mut skill, actor, now_ms, &source);
        }
        // Chunks before files before the skill row, so a reader that sees a
        // file usually sees its chunks; the hash check covers the rest.
        let mut plan = chunk_writes;
        plan.extend(file_writes);
        plan.extend(deletes);
        plan.push(Write::upsert(KIND_USER_SKILLS, &skill_id, skill));
        self.commit_user_config(plan)?;
        Ok(skill_id)
    }

    /// Enable, scope, archive or restore a skill. User or system only.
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
        out.sort_by(|a, b| (&a.event, &a.meta.created_at, &a.id).cmp(&(&b.event, &b.meta.created_at, &b.id)));
        out
    }

    /// Enabled, unarchived hooks that run on `device_id` for `harness`.
    pub fn user_hooks_for(&self, device_id: &str, harness: &str) -> Vec<UserHook> {
        self.user_hooks()
            .into_iter()
            .filter(|h| {
                h.enabled
                    && h.meta.archived_at.is_none()
                    && h.devices.includes(device_id)
                    && h.harnesses.includes(harness)
            })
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
        check_operation_id(&p.operation_id)?;
        check_chars("The hook event", &p.event, limits::MAX_HOOK_EVENT_CHARS, true)?;
        if let Some(m) = &p.matcher {
            check_chars("The hook matcher", m, limits::MAX_HOOK_MATCHER_CHARS, false)?;
        }
        check_chars("The hook command", &p.command, limits::MAX_HOOK_COMMAND_CHARS, true)?;
        if p.timeout_secs.is_some_and(|t| t == 0 || t > limits::MAX_HOOK_TIMEOUT_SECS) {
            return Err(invalid(format!(
                "A hook timeout is 1 to {} seconds",
                limits::MAX_HOOK_TIMEOUT_SECS
            )));
        }
        check_harnesses(&p.harnesses)?;
        let device = if actor.device_id.is_empty() { self.device_id.clone() } else { actor.device_id.clone() };
        let devices = p.devices.clone().unwrap_or(DeviceScope::Only(vec![device]));
        check_devices(&devices)?;
        let source = p.source.clone().unwrap_or_default();
        check_source(&source)?;
        let id = derive_id(&p.operation_id, roles::USER_HOOK);
        match self.row_state(KIND_USER_HOOKS, &id) {
            RowState::Live => return Ok(id),
            RowState::Tombstoned => return Err(not_found("That hook was deleted")),
            RowState::Absent => {}
        }
        let mut set = set_of([
            ("event", json!(p.event)),
            ("command", json!(p.command)),
            ("enabled", json!(p.enabled)),
            ("harnesses", p.harnesses.to_value()),
            ("devices", devices.to_value()),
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
