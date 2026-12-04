//! User config wire contract (version 1): Mast-global instructions, skills
//! and hooks, synced across a user's paired devices (D-97).
//!
//! Doc: `docs/internal/user-config.md`. The rows live in the per-user
//! registry room (the room that holds `preferences`), never in a Space:
//! [`KIND_USER_INSTRUCTIONS`], [`KIND_USER_SKILLS`],
//! [`KIND_USER_SKILL_FILES`] and [`KIND_USER_HOOKS`]. Every row carries
//! `createdBy`, `createdAt`, `updatedAt`, `archivedAt?` and `source`.
//!
//! Write rules (enforced in `mast_doc::registry::user_config`):
//! - `userInstructions` are written only by the user actor (D-86); agents,
//!   with or without an admin grant, may only propose. The actor check runs
//!   first, before any validation or engine policy ([`check_writer`]).
//! - Skills and hooks are written by the user, or by the system only when it
//!   applies an import the user approved (D-93). Agents never write them.
//! - Skill files are UTF-8, at most [`limits::MAX_SKILL_FILE_BYTES`] each and
//!   [`limits::MAX_SKILL_BYTES`] per skill; a refusal names the size.
//!
//! Wire conventions follow `work_outline.rs`: camelCase fields, every
//! non-identity field decodes when absent, enums are lenient.

use serde::{Deserialize, Serialize};

use crate::work_outline::{
    WorkOutlineActor, WorkOutlineActorKind, WorkOutlineError, WorkOutlineErrorCode,
};

/// Mast-global instruction rows.
pub const KIND_USER_INSTRUCTIONS: &str = "userInstructions";
/// Skill rows (metadata and the current revision's manifest; content lives
/// in [`KIND_USER_SKILL_FILES`]).
pub const KIND_USER_SKILLS: &str = "userSkills";
/// Skill file rows, plus continuation chunk rows of large files.
pub const KIND_USER_SKILL_FILES: &str = "userSkillFiles";
/// Hook rows.
pub const KIND_USER_HOOKS: &str = "userHooks";
/// Every user-config kind.
pub const USER_CONFIG_KINDS: [&str; 4] = [
    KIND_USER_INSTRUCTIONS,
    KIND_USER_SKILLS,
    KIND_USER_SKILL_FILES,
    KIND_USER_HOOKS,
];

/// The capability a device advertises when it reads and writes the
/// user-config kinds. A peer without it ignores the kinds; none of its
/// writes target them, so it cannot delete them.
pub const USER_CONFIG_CAPABILITY_V1: &str = "user-config-v1";

/// Derive-id roles.
pub mod roles {
    pub const USER_INSTRUCTION: &str = "userInstruction";
    pub const USER_SKILL: &str = "userSkill";
    pub const USER_SKILL_FILE: &str = "userSkillFile";
    pub const USER_HOOK: &str = "userHook";
}

/// Whether `name` can name a skill: 1 to 64 ASCII letters, digits, `-`, `_`
/// or `.`, not starting with `.`. Delivery writes the name as a directory
/// name (`skills/<name>/`), so the store refuses any other name at entry and
/// delivery skips one that is already stored. The settings page (S4 T13)
/// should check names with this as they are typed.
pub fn valid_skill_name(name: &str) -> bool {
    (1..=limits::MAX_SKILL_NAME_CHARS).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The message for a name [`valid_skill_name`] refuses.
pub fn invalid_skill_name_message(name: &str) -> String {
    format!(
        "The skill name \"{name}\" must be 1 to {} letters, digits, '-', '_' or '.', and not start with '.'",
        limits::MAX_SKILL_NAME_CHARS
    )
}

impl UserHook {
    /// Whether the hook runs on `device_id` for the harness with store id
    /// `harness`: enabled, unarchived, and both scopes include them.
    pub fn runs_on(&self, device_id: &str, harness: &str) -> bool {
        self.enabled
            && self.meta.archived_at.is_none()
            && self.devices.includes(device_id)
            && self.harnesses.includes(harness)
    }
}

pub mod limits {
    /// Instruction text, in Unicode scalar values.
    pub const MAX_INSTRUCTION_CHARS: usize = 1_000;
    /// One skill file, in UTF-8 bytes.
    pub const MAX_SKILL_FILE_BYTES: usize = 128 * 1024;
    /// All files of one skill, in UTF-8 bytes.
    pub const MAX_SKILL_BYTES: usize = 1024 * 1024;
    /// Files in one skill.
    pub const MAX_SKILL_FILES: usize = 64;
    /// Skill name, in Unicode scalar values.
    pub const MAX_SKILL_NAME_CHARS: usize = 64;
    /// Skill description, in Unicode scalar values.
    pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 1_024;
    /// A skill file's relative path, in bytes.
    pub const MAX_SKILL_PATH_BYTES: usize = 256;
    /// Hook event name, in Unicode scalar values.
    pub const MAX_HOOK_EVENT_CHARS: usize = 64;
    /// Hook matcher, in Unicode scalar values.
    pub const MAX_HOOK_MATCHER_CHARS: usize = 256;
    /// Hook command, in Unicode scalar values.
    pub const MAX_HOOK_COMMAND_CHARS: usize = 4_000;
    /// Hook command, in UTF-16 units after JSON escaping (a control
    /// character escapes to 6 units).
    pub const MAX_HOOK_COMMAND_UTF16_UNITS: usize = 6_000;
    /// Longest hook timeout.
    pub const MAX_HOOK_TIMEOUT_SECS: u32 = 3_600;
    /// Harness or device ids in one scope list.
    pub const MAX_SCOPE_IDS: usize = 16;
    /// One harness or device id: ASCII letters, digits, `.`, `_`, `:` or
    /// `-`. Also the longest actor id (device, chat, message) a row stores.
    pub const MAX_SCOPE_ID_CHARS: usize = 64;
    /// Longest device id assumed in a clock when bounding a merged row.
    pub const MAX_CLOCK_DEVICE_CHARS: usize = 64;
    /// Longest instruction order key; a longer key re-keys the list.
    pub const MAX_ORDER_KEY_CHARS: usize = 64;
    /// Content carried by one file or chunk row, in UTF-16 units after JSON
    /// escaping. Leaves room under the 15,000-unit op cap for the row's
    /// other fields, the per-field clocks a server-reset re-seed adds, and
    /// [`SEED_RESERVE_UNITS_PER_FIELD`].
    pub const MAX_CHUNK_UTF16_UNITS: usize = 9_000;
    /// Headroom per field when a write is checked against its re-seed
    /// encoding: a later writer with a longer device id lengthens that
    /// field's clock.
    pub const SEED_RESERVE_UNITS_PER_FIELD: usize = 64;
    /// An import locator, in Unicode scalar values.
    pub const MAX_IMPORT_LOCATOR_CHARS: usize = 512;
}

/// Where a row came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum UserConfigSource {
    /// Written by hand.
    #[default]
    User,
    /// Imported from an agents file (D-90): `locator` names the file,
    /// `contentHash` is the hex SHA-256 of the imported content.
    #[serde(rename_all = "camelCase")]
    Import {
        locator: String,
        content_hash: String,
    },
    /// Written by a newer peer with a source this build does not know.
    #[serde(other)]
    Unknown,
}

/// Which harnesses a skill or hook applies to. On the wire: `"all"` or a
/// list of harness ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HarnessScope {
    /// Every harness that supports the feature (the default).
    #[default]
    All,
    /// Only these harness ids.
    Only(Vec<String>),
}

/// Which devices run a hook: `"all"` or a list of device ids. A new hook
/// defaults to the device that created (imported) it; the user widens it by
/// hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceScope {
    All,
    Only(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScopeWire {
    Word(String),
    Ids(Vec<String>),
}

macro_rules! scope_impls {
    ($ty:ident) => {
        impl $ty {
            pub fn includes(&self, id: &str) -> bool {
                match self {
                    Self::All => true,
                    Self::Only(ids) => ids.iter().any(|x| x == id),
                }
            }
            pub fn to_value(&self) -> serde_json::Value {
                match self {
                    Self::All => serde_json::json!("all"),
                    Self::Only(ids) => serde_json::json!(ids),
                }
            }
        }
        impl Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    Self::All => s.serialize_str("all"),
                    Self::Only(ids) => ids.serialize(s),
                }
            }
        }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                match ScopeWire::deserialize(d)? {
                    ScopeWire::Word(w) if w == "all" => Ok(Self::All),
                    ScopeWire::Word(w) => Err(serde::de::Error::custom(format!(
                        "expected \"all\" or a list of ids, got \"{w}\""
                    ))),
                    ScopeWire::Ids(ids) => Ok(Self::Only(ids)),
                }
            }
        }
    };
}
scope_impls!(HarnessScope);
scope_impls!(DeviceScope);

/// Provenance common to every user-config row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfigMeta {
    pub created_by: WorkOutlineActor,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    pub source: UserConfigSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInstruction {
    pub id: String,
    pub text: String,
    pub order_key: String,
    #[serde(flatten)]
    pub meta: UserConfigMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSkillFile {
    pub id: String,
    pub skill_id: String,
    pub path: String,
    /// The whole file; `None` while some of its chunks have not synced yet
    /// (or a chunk failed the content hash).
    pub content: Option<String>,
    pub size: usize,
    pub content_hash: String,
    /// The executable bit.
    pub executable: bool,
    #[serde(flatten)]
    pub meta: UserConfigMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSkill {
    pub id: String,
    /// The current file-set revision (one per put). Only files of this
    /// revision are shown.
    pub revision: String,
    /// Whether every file of the current revision has synced and matches its
    /// hash. An incomplete skill must not be installed.
    pub complete: bool,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub harnesses: HarnessScope,
    /// Live files, sorted by path.
    pub files: Vec<UserSkillFile>,
    #[serde(flatten)]
    pub meta: UserConfigMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserHook {
    pub id: String,
    /// Harness-neutral event name (for example `postToolUse`).
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: Option<u32>,
    pub enabled: bool,
    pub harnesses: HarnessScope,
    pub devices: DeviceScope,
    #[serde(flatten)]
    pub meta: UserConfigMeta,
}

// ── params ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserInstructionParams {
    pub operation_id: String,
    pub text: String,
    /// Place before this instruction; `None` appends.
    #[serde(default)]
    pub before_id: Option<String>,
    #[serde(default)]
    pub source: Option<UserConfigSource>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserInstructionParams {
    pub id: String,
    #[serde(default)]
    pub text: Option<String>,
    /// Move between these neighbours (either may be `None` for an end).
    #[serde(default)]
    pub reorder: Option<ReorderParams>,
    /// `Some(true)` archives, `Some(false)` restores.
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReorderParams {
    #[serde(default)]
    pub after_id: Option<String>,
    #[serde(default)]
    pub before_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillFileInput {
    /// Relative path inside the skill (`SKILL.md`, `scripts/run.sh`).
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub executable: bool,
}

/// Create or replace a skill and its whole file set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutUserSkillParams {
    /// Existing skill id to replace; `None` creates one from `operationId`.
    #[serde(default)]
    pub id: Option<String>,
    pub operation_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub harnesses: HarnessScope,
    pub files: Vec<SkillFileInput>,
    #[serde(default)]
    pub source: Option<UserConfigSource>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserSkillParams {
    pub id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub harnesses: Option<HarnessScope>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserHookParams {
    pub operation_id: String,
    pub event: String,
    #[serde(default)]
    pub matcher: Option<String>,
    pub command: String,
    #[serde(default)]
    pub timeout_secs: Option<u32>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub harnesses: HarnessScope,
    /// `None`: the writing (importing) device only.
    #[serde(default)]
    pub devices: Option<DeviceScope>,
    #[serde(default)]
    pub source: Option<UserConfigSource>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserHookParams {
    pub id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub devices: Option<DeviceScope>,
    #[serde(default)]
    pub harnesses: Option<HarnessScope>,
    #[serde(default)]
    pub archived: Option<bool>,
}

fn yes() -> bool {
    true
}

// ── write rules ─────────────────────────────────────────────────────────────

/// What a write targets, for [`check_writer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserConfigTarget {
    Instruction,
    Skill,
    Hook,
}

/// The actor rule, checked before any other validation and before the
/// engine's agent policy: only the user writes instructions; the user writes
/// skills and hooks, and the system does so only to apply an import the
/// user approved (D-93); agents only propose.
pub fn check_writer(
    target: UserConfigTarget,
    actor: &WorkOutlineActor,
) -> Result<(), WorkOutlineError> {
    let allowed = match target {
        UserConfigTarget::Instruction => actor.kind == WorkOutlineActorKind::User,
        UserConfigTarget::Skill | UserConfigTarget::Hook => matches!(
            actor.kind,
            WorkOutlineActorKind::User | WorkOutlineActorKind::System
        ),
    };
    if allowed {
        return Ok(());
    }
    let what = match target {
        UserConfigTarget::Instruction => "Mast-global instructions",
        UserConfigTarget::Skill => "skills",
        UserConfigTarget::Hook => "hooks",
    };
    Err(WorkOutlineError::unauthorized(format!(
        "Only the user writes {what}; an agent may only propose a change"
    )))
}

/// `"1.1 MiB (1153434 bytes)"`: sizes in refusals.
pub fn format_size(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    let human = if b >= KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    };
    format!("{human} ({bytes} bytes)")
}

/// Refusal for a skill over its total cap.
pub fn skill_too_large(name: &str, bytes: usize) -> WorkOutlineError {
    WorkOutlineError::new(
        WorkOutlineErrorCode::LimitExceeded,
        format!(
            "Skill \"{name}\" is {}, over the {} limit per skill",
            format_size(bytes),
            format_size(limits::MAX_SKILL_BYTES)
        ),
    )
}

/// Refusal for one file over its cap.
pub fn skill_file_too_large(path: &str, bytes: usize) -> WorkOutlineError {
    WorkOutlineError::new(
        WorkOutlineErrorCode::LimitExceeded,
        format!(
            "Skill file {path} is {}, over the {} limit per file",
            format_size(bytes),
            format_size(limits::MAX_SKILL_FILE_BYTES)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_config_scopes_round_trip() {
        for scope in [HarnessScope::All, HarnessScope::Only(vec!["claude".into()])] {
            let v = serde_json::to_value(&scope).unwrap();
            assert_eq!(serde_json::from_value::<HarnessScope>(v).unwrap(), scope);
        }
        let all: DeviceScope = serde_json::from_value(serde_json::json!("all")).unwrap();
        assert_eq!(all, DeviceScope::All);
        assert!(serde_json::from_value::<DeviceScope>(serde_json::json!("some")).is_err());
        assert_eq!(DeviceScope::All.to_value(), serde_json::json!("all"));
    }

    #[test]
    fn user_config_source_is_lenient() {
        let s: UserConfigSource =
            serde_json::from_value(serde_json::json!({"kind": "future"})).unwrap();
        assert_eq!(s, UserConfigSource::Unknown);
        let s = UserConfigSource::Import {
            locator: "~/.claude/CLAUDE.md".into(),
            content_hash: "ab".into(),
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["kind"], "import");
        assert_eq!(v["contentHash"], "ab");
    }

    #[test]
    fn user_config_writer_rule() {
        let mut actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::Agent,
            ..Default::default()
        };
        for target in [
            UserConfigTarget::Instruction,
            UserConfigTarget::Skill,
            UserConfigTarget::Hook,
        ] {
            assert!(check_writer(target, &actor).is_err());
        }
        actor.kind = WorkOutlineActorKind::System;
        assert!(check_writer(UserConfigTarget::Instruction, &actor).is_err());
        assert!(check_writer(UserConfigTarget::Skill, &actor).is_ok());
        actor.kind = WorkOutlineActorKind::User;
        assert!(check_writer(UserConfigTarget::Instruction, &actor).is_ok());
    }

    #[test]
    fn user_config_size_format() {
        assert_eq!(format_size(1_153_434), "1.1 MiB (1153434 bytes)");
        assert_eq!(format_size(131_072), "128.0 KiB (131072 bytes)");
    }
}
