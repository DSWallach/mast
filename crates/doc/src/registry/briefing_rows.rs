//! Daily Briefing rows (`mast_proto::briefing`) as size-safe registry rows.
//!
//! A registry op may not exceed `MAX_OP_UTF16_UNITS` (15,000 UTF-16 units),
//! and a batch the edge rejects wedges sync for good. A feed row with 96 runs
//! or an edition at its 64 KB cap does not fit one op, so each logical row is
//! stored as a **head** row plus, when needed, ordered **part** rows of the
//! same kind:
//!
//! - head `id`: the caller's index fields plus either `payload` (the typed
//!   value as a JSON string, when it fits one chunk) or `parts` + `hash`
//!   (how many parts, and the SHA-256 of the whole payload);
//! - part `id#i`: `partOf`, `index`, `hash` and `chunk`, the i-th slice of
//!   the payload. Each chunk is at most [`CHUNK_UNITS`] once JSON-escaped.
//!
//! The head and every part go out in one batch, so peers see a write whole.
//! A reader that still finds parts that do not match the head (a part
//! missing, or from another write) reports the row as torn, never as a
//! shorter value. Part rows use the same kind so the edge sees no new kind.

use super::*;
use serde::de::DeserializeOwned;

/// Index field naming the briefing (`BriefingScope::key`) on edition and
/// feed rows. The Space cascade finds a Space's editions by it.
pub const INDEX_BRIEFING: &str = "briefing";

/// JSON-escaped UTF-16 budget of one chunk (and of an inline payload).
pub const CHUNK_UNITS: usize = 10_000;
/// Longest accepted row id, in characters. Ids are built from device, task
/// and Space ids plus a date (about 130 characters).
pub const MAX_ROW_ID_CHARS: usize = 200;
/// Parts per row (300,000 escaped units). Together with [`CHUNK_UNITS`]
/// this keeps one row's ops inside a single batch, so a write is never split.
pub const MAX_PARTS: usize = 30;
/// Index fields a caller may add to a head row, and their total size.
const MAX_INDEX_UNITS: usize = 1_000;
/// Field names, the kind, the HLC and JSON punctuation of one op, with room
/// to spare (a part op uses under 300 plus its chunk and id).
const OP_OVERHEAD_UNITS: usize = 600;

/// The largest op this module can emit: a chunk, the id twice (row id and
/// `partOf`, each escaped at most 6×), the index fields and the overhead.
const MAX_ROW_OP_UNITS: usize = CHUNK_UNITS + 2 * 6 * MAX_ROW_ID_CHARS + MAX_INDEX_UNITS + OP_OVERHEAD_UNITS;
const _: () = assert!(MAX_ROW_OP_UNITS < mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS);
// One row (head, parts and surplus-part deletes) fits one batch.
const _: () = assert!(
    (MAX_PARTS + 1) * MAX_ROW_OP_UNITS + MAX_PARTS * (6 * MAX_ROW_ID_CHARS + OP_OVERHEAD_UNITS)
        < MAX_BATCH_UTF16_UNITS
);
const _: () = assert!(2 * MAX_PARTS < MAX_OPS_PER_BATCH);

const PART_SEPARATOR: char = '#';

/// UTF-16 units `c` takes inside a JSON string, as serde_json writes it.
fn escaped_units(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf16(),
    }
}

/// UTF-16 units of `text` once written as a JSON string body.
pub fn escaped_len(text: &str) -> usize {
    text.chars().map(escaped_units).sum()
}

/// `text` cut into slices of at most `budget` escaped units each.
fn chunks(text: &str, budget: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (at, c) in text.char_indices() {
        let cost = escaped_units(c);
        if units + cost > budget {
            out.push(&text[start..at]);
            start = at;
            units = 0;
        }
        units += cost;
    }
    if start < text.len() || out.is_empty() {
        out.push(&text[start..]);
    }
    out
}

/// How many part rows `payload` needs: 0 when it fits inline.
pub fn parts_needed(payload: &str) -> usize {
    if escaped_len(payload) <= CHUNK_UNITS { 0 } else { chunks(payload, CHUNK_UNITS).len() }
}

fn part_id(id: &str, index: usize) -> String {
    format!("{id}{PART_SEPARATOR}{index}")
}

fn hash_of(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_part(row: &RegistryRow) -> bool {
    row.fields.get("partOf").is_some_and(|v| !v.is_null())
}

fn part_count(row: &RegistryRow) -> usize {
    row.fields
        .get("parts")
        .and_then(Value::as_u64)
        .map_or(0, |n| usize::try_from(n).unwrap_or(0))
}

impl RegistryDoc {
    /// Write a briefing row: `false` when the stored payload already equals
    /// `value`. Refuses (writing nothing) a value too large for
    /// [`MAX_PARTS`] parts, an over-long id, oversized index fields, or any
    /// op over the edge's size cap.
    pub fn put_briefing_row<T: Serialize>(
        &mut self,
        kind: &str,
        id: &str,
        index: BTreeMap<String, Value>,
        value: &T,
    ) -> Result<bool, DocError> {
        if id.is_empty() || id.chars().count() > MAX_ROW_ID_CHARS || id.contains(PART_SEPARATOR) {
            return Err(DocError::Schema(format!("briefing row id {id:?} is not usable")));
        }
        let index_units: usize = index.iter().map(|(k, v)| escaped_len(k) + v.to_string().encode_utf16().count()).sum();
        if index_units > MAX_INDEX_UNITS
            || index.keys().any(|k| matches!(k.as_str(), "payload" | "parts" | "hash" | "partOf" | "index" | "chunk"))
        {
            return Err(DocError::Schema(format!("briefing row {id}: index fields are too large or reserved")));
        }
        let payload = serde_json::to_string(value)?;
        let old = self.overlay_row(kind, id);
        if let Some(old) = &old
            && self.assemble_payload(kind, old).ok().as_deref() == Some(payload.as_str())
            && index.iter().all(|(k, v)| old.fields.get(k) == Some(v))
        {
            return Ok(false);
        }
        let old_parts = old.as_ref().map_or(0, part_count);

        let pieces = if escaped_len(&payload) <= CHUNK_UNITS { Vec::new() } else { chunks(&payload, CHUNK_UNITS) };
        if pieces.len() > MAX_PARTS {
            return Err(DocError::Schema(format!(
                "briefing row {id} needs {} parts, over the {MAX_PARTS} part limit",
                pieces.len()
            )));
        }
        let hash = hash_of(&payload);
        let mut head = index;
        if pieces.is_empty() {
            head.insert("payload".into(), json!(payload));
            head.insert("parts".into(), Value::Null);
            head.insert("hash".into(), Value::Null);
        } else {
            head.insert("payload".into(), Value::Null);
            head.insert("parts".into(), json!(pieces.len()));
            head.insert("hash".into(), json!(hash));
        }

        // R3: every clock already on the head and its parts is beaten.
        self.observe_row(kind, id);
        for i in 0..old_parts.max(pieces.len()) {
            self.observe_row(kind, &part_id(id, i));
        }
        let hlc = self.next_hlc();
        let op = |row_id: String, op: OpKind, set: Option<BTreeMap<String, Value>>| RowOp {
            kind: kind.to_owned(),
            id: row_id,
            op,
            set,
            hlc: hlc.clone(),
            clocks: None,
        };
        let mut ops = vec![op(id.to_owned(), OpKind::Upsert, Some(head))];
        for (i, piece) in pieces.iter().enumerate() {
            let set = fields([
                ("partOf", json!(id)),
                ("index", json!(i)),
                ("hash", json!(hash)),
                ("chunk", json!(piece)),
            ]);
            ops.push(op(part_id(id, i), OpKind::Upsert, Some(set)));
        }
        for i in pieces.len()..old_parts {
            ops.push(op(part_id(id, i), OpKind::Delete, None));
        }
        // The hard gate: no op leaves here over the edge's cap.
        for op in &ops {
            check_op_size(op)?;
        }
        self.write_ops(ops)?;
        Ok(true)
    }

    /// Delete a briefing row and its parts. `false` when it was not live.
    pub fn delete_briefing_row(&mut self, kind: &str, id: &str) -> bool {
        let Some(row) = self.overlay_row(kind, id) else {
            return false;
        };
        let ids: Vec<String> = std::iter::once(id.to_owned())
            .chain((0..part_count(&row)).map(|i| part_id(id, i)))
            .collect();
        let keys: Vec<(&str, &str)> = ids.iter().map(|i| (kind, i.as_str())).collect();
        self.delete_row_ops(&keys);
        true
    }

    /// The briefing rows a Space's deletion takes with it: its settings row
    /// and every edition filed under it, each with all its parts (also parts
    /// a head no longer counts). Bindings and feeds are not here: they belong
    /// to their execution devices, whose briefing pass clears them once it
    /// sees the Space row tombstoned.
    pub(crate) fn briefing_rows_of_space(&self, space_id: &str) -> Vec<(&'static str, String)> {
        let key = mast_proto::briefing::BriefingScope::Space { home_device_id: String::new(), space_id: space_id.to_owned() }.key();
        let mut out = Vec::new();
        for kind in [KIND_BRIEFING_SETTINGS, KIND_BRIEFING_EDITION] {
            let rows = self.overlay_rows(kind);
            let heads: HashSet<&str> = rows
                .iter()
                .filter(|row| !is_part(row))
                .filter(|row| {
                    if kind == KIND_BRIEFING_SETTINGS {
                        row.id == key
                    } else {
                        row.fields.get(INDEX_BRIEFING).and_then(Value::as_str) == Some(key.as_str())
                    }
                })
                .map(|row| row.id.as_str())
                .collect();
            for row in &rows {
                let doomed = if is_part(row) {
                    row.fields.get("partOf").and_then(Value::as_str).is_some_and(|head| heads.contains(head))
                } else {
                    heads.contains(row.id.as_str())
                };
                if doomed {
                    out.push((kind, row.id.clone()));
                }
            }
        }
        out
    }

    /// One briefing row: `Ok(None)` when absent, an error when it exists but
    /// is torn or unreadable. Callers must not treat an error as absent.
    pub fn briefing_row<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>, String> {
        let Some(row) = self.overlay_row(kind, id) else {
            return Ok(None);
        };
        let payload = self.assemble_payload(kind, &row)?;
        serde_json::from_str(&payload)
            .map(Some)
            .map_err(|error| format!("briefing row {kind}/{id} is unreadable: {error}"))
    }

    /// Every live briefing head row of `kind` whose fields pass `filter`,
    /// decoded. Torn or unreadable rows are listed with their error.
    pub fn briefing_rows<T: DeserializeOwned>(
        &self,
        kind: &str,
        filter: impl Fn(&BTreeMap<String, Value>) -> bool,
    ) -> Vec<(String, Result<T, String>)> {
        let rows = self.overlay_rows(kind);
        let by_id: HashMap<&str, &RegistryRow> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut out: Vec<(String, Result<T, String>)> = rows
            .iter()
            .filter(|row| !is_part(row) && filter(&row.fields))
            .map(|row| {
                let value = assemble(row, |pid| by_id.get(pid).map(|r| (*r).clone())).and_then(|payload| {
                    serde_json::from_str(&payload)
                        .map_err(|error| format!("briefing row {kind}/{} is unreadable: {error}", row.id))
                });
                (row.id.clone(), value)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Ids of every live briefing head row of `kind` passing `filter`.
    pub fn briefing_row_ids(&self, kind: &str, filter: impl Fn(&BTreeMap<String, Value>) -> bool) -> Vec<String> {
        let mut ids: Vec<String> = self
            .overlay_rows(kind)
            .into_iter()
            .filter(|row| !is_part(row) && filter(&row.fields))
            .map(|row| row.id)
            .collect();
        ids.sort();
        ids
    }

    fn assemble_payload(&self, kind: &str, row: &RegistryRow) -> Result<String, String> {
        assemble(row, |pid| self.overlay_row(kind, pid))
    }

    /// Every op still queued for the room, oldest first (tests and size
    /// audits).
    pub fn pending_ops(&self) -> impl Iterator<Item = &RowOp> {
        self.pending.iter().flat_map(|batch| batch.ops.iter())
    }
}

/// A head row's payload, reassembled from its parts when it has any.
fn assemble(row: &RegistryRow, part: impl Fn(&str) -> Option<RegistryRow>) -> Result<String, String> {
    let name = format!("{}/{}", row.kind, row.id);
    if let Some(payload) = row.fields.get("payload").and_then(Value::as_str) {
        return Ok(payload.to_owned());
    }
    let parts = part_count(row);
    let hash = row.fields.get("hash").and_then(Value::as_str);
    let (true, Some(hash)) = (parts > 0, hash) else {
        return Err(format!("briefing row {name} has no payload"));
    };
    let mut payload = String::new();
    for i in 0..parts {
        let pid = part_id(&row.id, i);
        let chunk = part(&pid)
            .filter(|p| !p.deleted && p.fields.get("hash").and_then(Value::as_str) == Some(hash))
            .and_then(|p| p.fields.get("chunk").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| format!("briefing row {name} is torn: part {i} is missing or from another write"))?;
        payload.push_str(&chunk);
    }
    if hash_of(&payload) != hash {
        return Err(format!("briefing row {name} is torn: its parts do not match"));
    }
    Ok(payload)
}

#[cfg(test)]
#[path = "briefing_rows_tests.rs"]
mod tests;
