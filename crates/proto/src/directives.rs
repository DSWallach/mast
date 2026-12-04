//! Directive ledger (instruction supersession, IS-T1): wire types for the
//! `directives`, `directiveCopies` and `directiveSetRevisions` registry kinds,
//! their `WorkOutlineMutate` operations, and the pure resolver every reader
//! shares.
//!
//! A directive is one focus, task, override or decision, stored once with an
//! identity, a source and a status (legacy rows also hold `rule` and
//! `preference`). Rows hold facts only; the status is derived at read time by
//! [`resolve_directives`] so devices converge without a background writer.
//!
//! Rows written with [`LEDGER_VERSION_2`] (D-87 to D-99, D-106):
//!
//! - an approval (user only) wins over any rejection, so a concurrent approve
//!   and reject reads as approved on every device;
//! - a verified `userMessage` source is approved at creation (no provisional
//!   window) and stays undoable until the user looks at it (`seen`);
//! - any other row (agent, import, failed citation) is in force unapproved,
//!   at the lowest [`DirectiveWeight`]; an unapproved override has no effect;
//! - `supersedes` links act only once their source is approved, and only the
//!   source's rejection withdraws them;
//! - the lapse is stored as data in `expiresWhen` (see [`default_lapse`]):
//!   `itemCompleted` for an item-scoped row, else `at`.
//!
//! Older rows ([`DirectiveRecord::ledger_version`] below 2) keep the first
//! model: a verified user source is provisional for
//! [`limits::AUTO_CONFIRM_MS`], and any other unreviewed proposal is never in
//! force and reads as rejected (unreviewed) after
//! [`limits::UNREVIEWED_EXPIRY_MS`]. The ledger migration (T5) rewrites the
//! ones in force or pending as v2 rows; a legacy `rule` or `preference` in
//! force then waits for the user's choice ([`DirectiveView::migration_choice`]):
//! make it an instruction, keep it as an override, or retire it. Until then
//! an approved one stays in force at approved weight (the migration writes
//! it no lapse, so only a lapse the user set or its item's completion ends
//! it, D-99); an
//! agent's or an import's proposal is in force at unapproved weight and
//! lapses 7 days after it was recorded.
//!
//! Model and rules: `docs/internal/directives.md`. All enums are lenient.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::work_outline::WorkOutlineActor;

pub mod limits {
    /// Directive text, in Unicode scalar values.
    pub const MAX_TEXT_CHARS: usize = 400;
    /// Topic slug (`cargo.slots`), ASCII.
    pub const MAX_TOPIC_CHARS: usize = 64;
    /// Rationale and rejection reason.
    pub const MAX_REASON_CHARS: usize = 400;
    /// Stored excerpt of a cited user message.
    pub const MAX_EXCERPT_CHARS: usize = 200;
    /// Copy locator (path, artifact id, URL).
    pub const MAX_LOCATOR_CHARS: usize = 512;
    /// `supersedes` links per directive.
    pub const MAX_SUPERSEDES: usize = 16;
    /// Copies of one directive that are retired; later ones read `overCap`.
    pub const MAX_COPIES_PER_DIRECTIVE: usize = 32;
    /// An `At` expiry counts for copy retirement only this long after it,
    /// on the local clock (device clock skew margin).
    pub const EXPIRY_MARGIN_MS: i64 = 10 * 60 * 1000;
    /// Decisions in one `reviewDirectives` call.
    pub const MAX_DECISIONS: usize = 64;
    /// Entries in one set revision (in force plus proposed).
    pub const MAX_REVISION_ENTRIES: usize = 60;
    /// A verified user-cited directive confirms itself after 24 hours.
    pub const AUTO_CONFIRM_MS: i64 = 24 * 60 * 60 * 1000;
    /// An unreviewed agent proposal reads as rejected after 7 days.
    pub const UNREVIEWED_EXPIRY_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    /// Ledger v2: a directive not tied to a work item lapses this long after
    /// approval (or creation); Renew extends it by the same (D-99).
    pub const LAPSE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    /// Ledger v2: an approved override lapses this long after approval unless
    /// the user sets another time; Renew extends it by the same (D-106).
    pub const OVERRIDE_LAPSE_MS: i64 = 24 * 60 * 60 * 1000;
    /// The shortest directive lifetime a setting may hold (T15, D5).
    pub const MIN_LIFETIME_MS: i64 = 60 * 60 * 1000;
    /// The longest directive lifetime a setting may hold (T15, D5). There is
    /// no "never": directives are temporary by design (D-87).
    pub const MAX_LIFETIME_MS: i64 = 90 * 24 * 60 * 60 * 1000;
    /// Ledger v2 write gate: a paired device counts only if it was seen this
    /// recently (or is the writing device), so an abandoned device row cannot
    /// hold the new kinds back for ever.
    pub const LEDGER_GATE_RECENT_DEVICE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
    /// Quoted instruction text an override names.
    pub const MAX_OVERRIDE_QUOTE_CHARS: usize = 400;
    /// T16 (R9): a Manager may keep a directive in its own project's set
    /// (`keepHere`) only while the set holds fewer in-force rows than this.
    pub const KEEP_HERE_MAX_IN_FORCE: usize = 20;
    /// T16 (R6): the hand-off packet's "Directives routed to sub-projects"
    /// section, in Unicode scalar values.
    pub const ROUTED_SECTION_CHARS: usize = 600;
}

/// The `ledgerVersion` of rows written under the focus/task/override/decision
/// model. Older rows carry none (read as 1).
pub const LEDGER_VERSION_2: u32 = 2;

/// Registry id roles for [`crate::work_outline::derive_id`].
pub mod roles {
    pub const DIRECTIVE: &str = "directive";
    pub const COPY: &str = "directiveCopy";
    pub const SET_REVISION: &str = "directiveSetRevision";
}

/// The `reason` of the set revision the ledger migration records (D-98).
pub const MIGRATION_REVISION_REASON: &str = "migration";
/// The operation-id seed of the ledger migration: the pass of one project's
/// set is `derive_id("<space>/<project or space>/ledger-v2", ..)`.
pub const LEDGER_MIGRATION_SEED: &str = "ledger-v2";
/// The expiry reason of a legacy row made an instruction.
pub const MADE_INSTRUCTION_REASON: &str = "made an instruction";
/// The expiry reason of a legacy row re-recorded as an override.
pub const KEPT_AS_OVERRIDE_REASON: &str = "kept as an override";

/// The reason an unreviewed agent proposal reads as rejected.
pub const UNREVIEWED_REASON: &str = "unreviewed";

/// Dedupe key prefix of a project's directive review card (a Needs You
/// request): `directives:<projectItemId>`.
pub const DIRECTIVE_CARD_KEY_PREFIX: &str = "directives:";
/// Dedupe key prefix of the notice that lists directives that confirmed
/// themselves: `directive-autoconfirm:<projectItemId>`.
pub const DIRECTIVE_AUTOCONFIRM_NOTICE_PREFIX: &str = "directive-autoconfirm:";
/// Dedupe key prefix of the notice that lists proposals that lapsed
/// unreviewed: `directive-lapsed:<projectItemId>`.
pub const DIRECTIVE_LAPSED_NOTICE_PREFIX: &str = "directive-lapsed:";
/// Card fact whose value is the earliest auto-confirm instant, as a decimal
/// UTC epoch in milliseconds. Viewers format it in their own time zone.
pub const CARD_FACT_AUTO_CONFIRMS_AT: &str = "Auto-confirms at";
pub const CARD_FACT_NEW: &str = "New";
pub const CARD_FACT_DROPPED: &str = "Dropped";
pub const CARD_FACT_CHANGED: &str = "Changed";
pub const CARD_FACT_AGENT_PROPOSALS: &str = "Agent proposals";
/// Legacy rules waiting for the migration choice (T5).
pub const CARD_FACT_LEGACY_RULES: &str = "Legacy rules";
/// Directives of the set with an open route proposal to a sub-project (T16).
pub const CARD_FACT_ROUTE_PROPOSALS: &str = "Route to sub-projects";
/// Pending directives of the set that an upper Manager routed here (T16).
pub const CARD_FACT_ROUTED_IN: &str = "Routed from above";

/// Lenient: an unknown kind reads as `unknown` (mutators reject it).
/// `rule` and `preference` are legacy: readable, no longer proposable (D-98).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveKind {
    /// The immediate focus for work.
    Focus,
    /// An ongoing task.
    Task,
    /// A temporary override of one instruction (names it in `overrides` and
    /// lapses; S-4).
    Override,
    /// What was chosen.
    #[default]
    Decision,
    /// Legacy: how to work.
    Rule,
    /// Legacy: taste or default.
    Preference,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

impl DirectiveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Task => "task",
            Self::Override => "override",
            Self::Decision => "decision",
            Self::Rule => "rule",
            Self::Preference => "preference",
            Self::Unknown => "unknown",
        }
    }

    /// The kinds a new directive may have.
    pub const PROPOSABLE: [DirectiveKind; 4] = [Self::Focus, Self::Task, Self::Override, Self::Decision];

    /// Parse a proposable kind's wire name.
    pub fn parse_proposable(value: &str) -> Option<Self> {
        Self::PROPOSABLE.into_iter().find(|kind| kind.as_str() == value)
    }

    pub fn is_proposable(self) -> bool {
        Self::PROPOSABLE.contains(&self)
    }

    /// `rule` and `preference`: stored by the first ledger model only.
    pub fn is_legacy(self) -> bool {
        matches!(self, Self::Rule | Self::Preference)
    }
}

/// What an `override` directive overrides: one instruction by id, or a scope
/// plus the quoted instruction text. Lenient: unknown reads as `unknown`
/// (mutators reject it; the resolver gives such an override no effect).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DirectiveOverrides {
    Instruction {
        instruction_id: String,
    },
    Text {
        #[serde(default)]
        scope: DirectiveScope,
        #[serde(default)]
        quote: String,
    },
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// Where an in-force directive sits on the precedence ladder (D-88, D-96,
/// S-4), lowest first: approved override > instructions > approved
/// focus/task/decision > unapproved. `Instruction` is the rung instructions
/// sit on; a directive never has it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveWeight {
    /// Out of force (rejected, superseded, lapsed, or a legacy proposal).
    #[default]
    None,
    /// An unapproved override: shown, no effect until approved.
    Inert,
    /// In force unapproved: never displaces an instruction.
    Unapproved,
    /// Approved focus, task or decision (and legacy in-force rows).
    Approved,
    /// The instruction rung.
    Instruction,
    /// An approved override that names its target and carries an `at`
    /// lapse: outranks the instruction it names.
    Override,
}

impl DirectiveWeight {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Inert => "inert",
            Self::Unapproved => "unapproved",
            Self::Approved => "approved",
            Self::Instruction => "instruction",
            Self::Override => "override",
        }
    }

    /// Whether it outranks instructions.
    pub fn outranks_instructions(self) -> bool {
        self > Self::Instruction
    }
}

/// The lapse a ledger-v2 directive gets when it is created (`approved` false)
/// or approved at `at` (D-99, D-106) under the built-in lifetime: see
/// [`default_lapse_for`].
pub fn default_lapse(kind: DirectiveKind, scope: &DirectiveScope, approved: bool, at: i64) -> DirectiveExpiry {
    default_lapse_for(kind, scope, approved, at, limits::LAPSE_MS)
}

/// The lapse a ledger-v2 directive gets when it is created (`approved` false)
/// or approved at `at`: an item-scoped row lapses when the item completes
/// (D-99); an approved override `OVERRIDE_LAPSE_MS` after approval (D-106,
/// whatever the lifetime); any other row `lifetime_ms` (the resolved
/// directive lifetime, T15) after approval or creation. An unapproved
/// override keeps the built-in 7 days.
pub fn default_lapse_for(
    kind: DirectiveKind,
    scope: &DirectiveScope,
    approved: bool,
    at: i64,
    lifetime_ms: i64,
) -> DirectiveExpiry {
    if kind == DirectiveKind::Override {
        let window = if approved { limits::OVERRIDE_LAPSE_MS } else { limits::LAPSE_MS };
        return DirectiveExpiry::At { at: at.saturating_add(window) };
    }
    match (&scope.scope, &scope.work_item_id) {
        (DirectiveScopeKind::WorkItem, Some(item)) => {
            DirectiveExpiry::ItemCompleted { work_item_id: item.clone() }
        }
        _ => DirectiveExpiry::At { at: at.saturating_add(lifetime_ms) },
    }
}

/// The lapse in effect for `record`.
///
/// A row with a `lapseBasis` (T15) reads as stored: a `default` row's `at`
/// is kept at anchor plus the resolved lifetime by the writer and the host's
/// reconcile, and an `explicit` date was chosen on purpose, even when it
/// equals the creation default. Any other ledger-v2 row approved on a device that does not write
/// the approval-time lapse (a ledger-v1 device writes only the approval)
/// still stores its creation default; it reads as the default from the
/// approval instead, so an approved override still lapses 24 hours after
/// approval and any other row 7 days after it. Legacy rows are as stored.
pub fn effective_expiry(record: &DirectiveRecord) -> Option<DirectiveExpiry> {
    let stored = record.expires_when.clone();
    if !record.is_v2() || matches!(record.lapse_basis, Some(LapseBasis::Default { .. } | LapseBasis::Explicit)) {
        return stored;
    }
    let Some(approval) = &record.approval else { return stored };
    if stored.as_ref() == Some(&default_lapse(record.kind, &record.scope, false, record.created_at)) {
        return Some(default_lapse(record.kind, &record.scope, true, approval.at));
    }
    stored
}

/// The `at` to store on an approved ledger-v2 row so a reader without
/// `lapseBasis` (before T15) reads the same date. Such a reader takes a
/// stored creation default on an approved row for "not re-dated at
/// approval" and reads the approval default instead (see
/// [`effective_expiry`]). When `at` equals the creation default but means
/// another date than the approval default (a 5-day lifetime approved 2 days
/// after creation stores creation + 7 days), it is stored 1 ms earlier.
/// `approval_at` is the approval in effect once the write lands.
pub fn old_reader_safe_at(
    kind: DirectiveKind,
    scope: &DirectiveScope,
    created_at: i64,
    approval_at: Option<i64>,
    at: i64,
) -> i64 {
    let Some(approval_at) = approval_at else { return at };
    let stored = DirectiveExpiry::At { at };
    if default_lapse(kind, scope, false, created_at) != stored || default_lapse(kind, scope, true, approval_at) == stored {
        return at;
    }
    at.saturating_sub(1)
}

/// Renew under the built-in lifetime: see [`renewed_lapse_for`].
pub fn renewed_lapse(kind: DirectiveKind, current_at: i64) -> i64 {
    renewed_lapse_for(kind, current_at, limits::LAPSE_MS)
}

/// Renew: the `at` lapse moved one window later: `lifetime_ms` (the resolved
/// directive lifetime, T15), or `OVERRIDE_LAPSE_MS` for an override (D-106).
pub fn renewed_lapse_for(kind: DirectiveKind, current_at: i64, lifetime_ms: i64) -> i64 {
    let window = if kind == DirectiveKind::Override { limits::OVERRIDE_LAPSE_MS } else { lifetime_ms };
    current_at.saturating_add(window)
}

/// How a row's `at` lapse was chosen (T15, `lapseBasis`). Lenient: an
/// unknown basis reads as `unknown` and is treated like no basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LapseBasis {
    /// On the configured lifetime: `at = anchor + lifetime`, where `anchor`
    /// is the approval, creation, renewal or migration time. A change of the
    /// lifetime moves `at`.
    Default { anchor: i64 },
    /// The date was set on purpose (by David, an agent's bound date, a renew
    /// before T15) or the row is an override: a lifetime change leaves it.
    Explicit,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

impl LapseBasis {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default { .. } => "default",
            Self::Explicit => "explicit",
            Self::Unknown => "unknown",
        }
    }
}

/// One routing step of a directive (T16, R4): an upper Manager wrote it into
/// a sub-project's set, or the user moved it there. Appended, never edited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutedBy {
    /// The routing Manager's chat; absent when the user moved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    /// The project the directive came from (absent: the Space root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_project_item_id: Option<String>,
    #[serde(default)]
    pub at: i64,
}

/// Lenient: unknown reads as `unknown`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RouteResolutionAction {
    /// The directive was moved to the proposal's target.
    Moved,
    /// The user kept it where it was.
    KeptHere,
    #[doc(hidden)]
    #[default]
    #[serde(other)]
    Unknown,
}

/// How the user answered a route proposal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteResolution {
    #[serde(default)]
    pub action: RouteResolutionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub at: i64,
}

/// A Manager's proposal to move an existing directive into a sub-project's
/// set (T16, R5). One last-writer-wins field on the directive; the user
/// answers it with Move or Keep here on the directive card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteProposal {
    /// The work item the directive would be scoped to.
    #[serde(default)]
    pub target_work_item_id: String,
    /// The project whose set the directive would join (absent: the target
    /// sits outside every project).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_project_item_id: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub proposed_at: i64,
    #[serde(default)]
    pub operation_id: String,
    /// Set once the user answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<RouteResolution>,
}

impl RouteProposal {
    /// Waiting for the user.
    pub fn is_open(&self) -> bool {
        self.resolution.is_none()
    }
}

/// Which level a resolved directive lifetime comes from (T15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LifetimeSource {
    /// Nothing set: the built-in 7 days.
    Builtin,
    /// The user's global setting.
    Global,
    /// The Space setting.
    Space,
    /// The nearest work item on the path from the directive's item up.
    Item { work_item_id: String },
}

impl LifetimeSource {
    /// `builtin`, `global`, `space` or `item:<id>`.
    pub fn label(&self) -> String {
        match self {
            Self::Builtin => "builtin".to_owned(),
            Self::Global => "global".to_owned(),
            Self::Space => "space".to_owned(),
            Self::Item { work_item_id } => format!("item:{work_item_id}"),
        }
    }
}

/// A resolved directive lifetime and where it comes from (T15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveLifetime {
    pub ms: i64,
    pub source: LifetimeSource,
}

impl DirectiveLifetime {
    pub fn builtin() -> Self {
        Self { ms: limits::LAPSE_MS, source: LifetimeSource::Builtin }
    }
}

/// Refuse a lifetime outside 1 hour to 90 days (T15, D5).
pub fn check_lifetime_ms(ms: i64) -> Result<(), String> {
    if (limits::MIN_LIFETIME_MS..=limits::MAX_LIFETIME_MS).contains(&ms) {
        Ok(())
    } else {
        Err(format!(
            "A directive lifetime must be between 1 hour and 90 days (got {})",
            format_duration_ms(ms)
        ))
    }
}

/// A short duration: `90 d`, `36 h`, `45 min` (whole units, largest first).
pub fn format_duration_ms(ms: i64) -> String {
    const MIN: i64 = 60 * 1000;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;
    if ms != 0 && ms % DAY == 0 {
        format!("{} d", ms / DAY)
    } else if ms != 0 && ms % HOUR == 0 {
        format!("{} h", ms / HOUR)
    } else if ms % MIN == 0 {
        format!("{} min", ms / MIN)
    } else {
        format!("{ms} ms")
    }
}

/// Lenient: unknown (or missing) reads as `unknown`, which applies nowhere;
/// mutators reject it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveScopeKind {
    SpaceRoot,
    /// The item and its descendants.
    WorkItem,
    #[doc(hidden)]
    #[default]
    #[serde(other)]
    Unknown,
}

/// Where a directive applies: `{scope: "spaceRoot"}` or
/// `{scope: "workItem", workItemId}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveScope {
    #[serde(default)]
    pub scope: DirectiveScopeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
}

impl DirectiveScope {
    pub fn space_root() -> Self {
        Self { scope: DirectiveScopeKind::SpaceRoot, work_item_id: None }
    }

    pub fn work_item(id: impl Into<String>) -> Self {
        Self {
            scope: DirectiveScopeKind::WorkItem,
            work_item_id: Some(id.into()),
        }
    }
}

/// Where a directive came from. Only `userMessage` (verified by the engine
/// against the cited Chat's transcript) may be in force before review; `user`
/// is written by the user directly and is approved at creation. Lenient:
/// an unknown source reads as `unknown` and is treated like `agent`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DirectiveSource {
    UserMessage {
        chat_id: String,
        message_id: String,
        #[serde(default)]
        excerpt: String,
        /// `sha256` (hex) of the message's full text.
        #[serde(default)]
        content_hash: String,
    },
    Instruction {
        instruction_id: String,
    },
    Agent {
        #[serde(default)]
        chat_id: String,
    },
    Import {
        #[serde(default)]
        locator: String,
    },
    User {},
    #[doc(hidden)]
    #[default]
    #[serde(other)]
    Unknown,
}

/// Locator prefix of a row the Import Agents Files worker proposed.
pub const AGENTS_FILE_LOCATOR_PREFIX: &str = "agentsFile:";

impl DirectiveSource {
    pub fn is_user_message(&self) -> bool {
        matches!(self, Self::UserMessage { .. })
    }

    /// Proposed by the Import Agents Files worker. Such a row is a proposal
    /// David approves (D-93): neither in force nor rendered until approved,
    /// unlike a directive created in chat (D-88).
    pub fn is_agents_file_import(&self) -> bool {
        matches!(self, Self::Import { locator } if locator.starts_with(AGENTS_FILE_LOCATOR_PREFIX))
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::UserMessage { .. } => "userMessage",
            Self::Instruction { .. } => "instruction",
            Self::Agent { .. } => "agent",
            Self::Import { .. } => "import",
            Self::User {} => "user",
            Self::Unknown => "unknown",
        }
    }
}

/// When a directive stops applying on its own. Lenient: an unknown condition
/// never fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DirectiveExpiry {
    ItemCompleted { work_item_id: String },
    At { at: i64 },
    /// Recorded by the engine when the commit lands (an explicit expiry).
    CommitLanded { sha: String },
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// The derived status. Lenient: unknown reads as `proposed`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum DirectiveStatus {
    Active,
    Superseded {
        #[serde(default)]
        by: Vec<String>,
        #[serde(default)]
        at: i64,
    },
    Expired {
        #[serde(default)]
        reason: String,
    },
    Rejected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[default]
    #[serde(other)]
    Proposed,
}

impl DirectiveStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded { .. } => "superseded",
            Self::Expired { .. } => "expired",
            Self::Rejected { .. } => "rejected",
            Self::Proposed => "proposed",
        }
    }

    /// No longer applies and never will again without a new directive.
    pub fn is_retired(&self) -> bool {
        matches!(self, Self::Superseded { .. } | Self::Expired { .. })
    }
}

/// The user's approval: ONE last-writer-wins registry field. `text` replaces
/// the proposed wording; `supersedes` replaces the proposed links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveApproval {
    #[serde(default)]
    pub by: WorkOutlineActor,
    #[serde(default)]
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Vec<String>>,
}

/// A rejection or an explicit expiry: ONE registry field each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveMark {
    #[serde(default)]
    pub by: WorkOutlineActor,
    #[serde(default)]
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Lenient: unknown reads as `unknown`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveCopyKind {
    Instruction,
    ClaudeMemory,
    #[default]
    Artifact,
    RepoDoc,
    ChatPacket,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// Where a copy stands, as the data the UI renders (IS-T3 draws it).
/// Lenient: unknown reads as `unknown`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyStateKind {
    /// The directive applies; nothing to retire.
    #[default]
    Active,
    /// The directive is retired and the owning host has not finished.
    Pending,
    Retired,
    Owed,
    Refused,
    Missing,
    Unrelated,
    ChangedDuringWrite,
    EditedSinceRetire,
    OrphanedDevice,
    Dismissed,
    UnsupportedKind,
    OverCap,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// A copy's state with the device that owns it ("pending on <device>").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyState {
    #[serde(default)]
    pub kind: CopyStateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

/// What the owning host did about a copy (IS-T4). Lenient: unknown reads as
/// `unknown`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RetirementOutcome {
    /// Every step is done: the copy no longer carries the stale wording.
    Retired,
    /// The copy is a document that still holds the stale text; an owed-update
    /// row asks for the edit.
    Owed,
    Refused,
    Missing,
    Unrelated,
    ChangedDuringWrite,
    EditedSinceRetire,
    OrphanedDevice,
    /// The user chose to leave the copy as it is.
    Dismissed,
    UnsupportedKind,
    /// Beyond [`limits::MAX_COPIES_PER_DIRECTIVE`]; left alone.
    OverCap,
    #[doc(hidden)]
    #[default]
    #[serde(other)]
    Unknown,
}

impl RetirementOutcome {
    /// The outcomes that say a retirement happened (the row's `retiredAt`
    /// is set for these only when [`Self::Retired`]).
    pub fn is_done(self) -> bool {
        matches!(self, Self::Retired | Self::Owed)
    }
}

/// State of the replacement a retired copy points at. Lenient. An explicit
/// retirement reads as `expired`, as it does in the resolver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalState {
    InForce,
    Expired,
    #[doc(hidden)]
    #[default]
    #[serde(other)]
    Unknown,
}

/// The ONE last-writer-wins `retirement` value of a copy row, so the outcome
/// and its time are never torn. `at` is the write time; `op_id` is the
/// operation that wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRetirement {
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub by_device_id: String,
    #[serde(default)]
    pub outcome: RetirementOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The terminal replacement the retirement names (absent for an expiry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_state: Option<TerminalState>,
    #[serde(default)]
    pub op_id: String,
}

/// A known place the directive's text was copied to (one `directiveCopies`
/// row; IS-T4 retires them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveCopy {
    pub id: String,
    #[serde(default)]
    pub directive_id: String,
    #[serde(default)]
    pub kind: DirectiveCopyKind,
    #[serde(default)]
    pub locator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<i64>,
    /// What the owning host did (IS-T4); `retired_at` is set in the same
    /// write when the outcome is `retired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retirement: Option<CopyRetirement>,
    /// Derived at read time ([`copy_state`]); never stored.
    #[serde(default)]
    pub state: CopyState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub recorded_at: i64,
}

/// The stored facts of one `directives` row, before status resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveRecord {
    pub id: String,
    #[serde(default)]
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    /// The `n` of `D-n`, allocated per Space at creation.
    #[serde(default)]
    pub seq: u32,
    #[serde(default)]
    pub scope: DirectiveScope,
    #[serde(default)]
    pub kind: DirectiveKind,
    #[serde(default)]
    pub topic: String,
    /// The proposed text (immutable).
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub source: DirectiveSource,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_when: Option<DirectiveExpiry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<DirectiveApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<DirectiveMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<DirectiveMark>,
    /// [`LEDGER_VERSION_2`] for rows written under the current model; 0 or
    /// 1 for the first model.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ledger_version: u32,
    /// What an `override` overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<DirectiveOverrides>,
    /// The user looked at the row (ledger v2): a user-cited directive is no
    /// longer undoable. ONE last-writer-wins field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<DirectiveMark>,
    /// How the `at` lapse was chosen (T15). Absent on rows written before
    /// T15 until the upgrade pass, on item-tied rows and on legacy rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lapse_basis: Option<LapseBasis>,
    /// Routing steps (T16, R4), oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_by: Vec<RoutedBy>,
    /// Why an upper Manager kept the directive in its own set (T16, R3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    /// The latest route proposal (T16, R5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_proposal: Option<RouteProposal>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl DirectiveRecord {
    /// Written under the focus/task/override/decision model.
    pub fn is_v2(&self) -> bool {
        self.ledger_version >= LEDGER_VERSION_2
    }

    /// The links in effect: the approval's when it set them, else the
    /// proposed ones.
    pub fn effective_supersedes(&self) -> &[String] {
        self.approval
            .as_ref()
            .and_then(|a| a.supersedes.as_deref())
            .unwrap_or(&self.supersedes)
    }

    /// The wording in effect.
    pub fn effective_text(&self) -> &str {
        self.approval
            .as_ref()
            .and_then(|a| a.text.as_deref())
            .unwrap_or(&self.text)
    }
}

/// One resolved directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveView {
    pub id: String,
    /// `D-n`, or `D-n.<4 hex>` when two peers allocated the same `n`.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    #[serde(default)]
    pub scope: DirectiveScope,
    #[serde(default)]
    pub kind: DirectiveKind,
    #[serde(default)]
    pub topic: String,
    /// The wording in effect (the approved edit, else the proposal).
    #[serde(default)]
    pub text: String,
    /// The proposed wording, when an approval edited it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_text: Option<String>,
    #[serde(default)]
    pub source: DirectiveSource,
    #[serde(default)]
    pub status: DirectiveStatus,
    /// Legacy rows only: in force pending the user's confirmation (verified
    /// user source).
    #[serde(default)]
    pub provisional: bool,
    /// Approved: by the approval register, or (ledger v2) by a verified
    /// `userMessage` source at creation.
    #[serde(default)]
    pub approved: bool,
    /// Where the row sits on the precedence ladder now.
    #[serde(default)]
    pub weight: DirectiveWeight,
    /// Ledger v2: a user-cited row the user has not looked at; Undo
    /// (`reject`) still takes it back and restores what it replaced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undoable: bool,
    /// Ledger migration (T5, D-98): a legacy `rule` or `preference` in force
    /// that waits for the user's choice (make instruction, keep as override,
    /// or retire). Until then an approved one stays in force at approved
    /// weight with no lapse written by the migration (a lapse the user set
    /// still applies, and an item-scoped one lapses with its item, D-99); an
    /// agent's or an import's proposal is in force at
    /// unapproved weight and keeps its creation-time lapse. Approve and
    /// Accept all do not answer it, so an approval never starts a 7-day
    /// clock on a legacy kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub migration_choice: bool,
    /// What an `override` overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<DirectiveOverrides>,
    /// Older in-force directives with the same topic and scope that this
    /// approved one may replace: offered on the card, never applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered_supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ledger_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_when: Option<DirectiveExpiry>,
    /// How the `at` lapse was chosen (T15); see [`LapseBasis`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lapse_basis: Option<LapseBasis>,
    /// Routing steps (T16, R4), oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_by: Vec<RoutedBy>,
    /// Why an upper Manager kept the directive in its own set (T16, R3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    /// The latest route proposal (T16, R5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_proposal: Option<RouteProposal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<DirectiveCopy>,
    /// The user's approval, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<DirectiveApproval>,
    /// Set when a provisional directive confirmed itself after 24 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_confirmed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<DirectiveMark>,
    /// The explicit expiry mark (a retire), if any; a lapse by time or by
    /// item completion leaves it `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<DirectiveMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

impl DirectiveView {
    /// The route proposal waiting for the user, if any (T16).
    pub fn open_route_proposal(&self) -> Option<&RouteProposal> {
        self.route_proposal.as_ref().filter(|p| p.is_open())
    }

    /// The time the row lapses on its own, when it has a dated lapse (T15).
    pub fn lapses_at(&self) -> Option<i64> {
        match &self.expires_when {
            Some(DirectiveExpiry::At { at }) => Some(*at),
            _ => None,
        }
    }

    /// The kind of lapse: `at`, `itemCompleted`, `commitLanded`, or `None`
    /// (a legacy row with no lapse).
    pub fn lapse_kind(&self) -> Option<&'static str> {
        match &self.expires_when {
            Some(DirectiveExpiry::At { .. }) => Some("at"),
            Some(DirectiveExpiry::ItemCompleted { .. }) => Some("itemCompleted"),
            Some(DirectiveExpiry::CommitLanded { .. }) => Some("commitLanded"),
            Some(DirectiveExpiry::Unknown) | None => None,
        }
    }

    /// In force at any weight (an unapproved override is shown, but see
    /// [`Self::has_effect`]).
    pub fn in_force(&self) -> bool {
        self.status == DirectiveStatus::Active
    }

    /// In force and able to steer work: everything in force except an
    /// unapproved override.
    pub fn has_effect(&self) -> bool {
        self.weight > DirectiveWeight::Inert
    }

    /// Waiting for the user's review: a legacy proposal or provisional row,
    /// a ledger-v2 row in force unapproved or still undoable, or a migrated
    /// legacy rule waiting for its migration choice.
    pub fn awaits_review(&self) -> bool {
        match self.status {
            DirectiveStatus::Proposed => true,
            DirectiveStatus::Active => {
                self.provisional || self.unapproved() || self.undoable || self.migration_choice
            }
            _ => false,
        }
    }

    /// Ledger v2: in force without the user's approval (low weight). Legacy
    /// rows are never "unapproved": they are proposed or provisional.
    pub fn unapproved(&self) -> bool {
        self.ledger_version >= LEDGER_VERSION_2 && self.status == DirectiveStatus::Active && !self.approved
    }

    /// An agents-file import not approved yet: outside every set, the
    /// rendered block and the mint key until approved (D-93).
    pub fn is_pending_agents_file_import(&self) -> bool {
        self.status == DirectiveStatus::Proposed && self.source.is_agents_file_import()
    }

    /// The `(state, text hash)` this directive contributes to a set
    /// revision, or `None` when it is neither in force nor pending.
    /// A pending agents-file import (none counts toward a set: D-93).
    pub fn entry_state(&self) -> Option<DirectiveEntryState> {
        if self.is_pending_agents_file_import() {
            return None;
        }
        match self.status {
            DirectiveStatus::Active if self.provisional => Some(DirectiveEntryState::Provisional),
            DirectiveStatus::Active if self.unapproved() => Some(DirectiveEntryState::Unapproved),
            DirectiveStatus::Active => Some(DirectiveEntryState::InForce),
            DirectiveStatus::Proposed => Some(DirectiveEntryState::Proposed),
            _ => None,
        }
    }
}

impl DirectiveView {
    /// Whether the directive was ever in force, so its copies may be
    /// retired (IS-T4 D1): an approval is recorded, or the source is a
    /// verified user message, or it is superseded by an in-force directive
    /// and was not created by an agent (an imported rule a user-cited
    /// directive replaces). An agent-only directive never qualifies, however
    /// the resolver reads it: an unreviewed proposal with an `At` expiry
    /// reads `expired`, and a superseded agent proposal could be staged by an
    /// agent that controls both texts.
    pub fn ever_in_force(&self) -> bool {
        if self.review.is_some() || self.source.is_user_message() {
            return true;
        }
        matches!(self.status, DirectiveStatus::Superseded { .. })
            && matches!(
                self.source,
                DirectiveSource::Import { .. }
                    | DirectiveSource::Instruction { .. }
                    | DirectiveSource::User {}
            )
    }
}

/// The reason the resolver gives when an `At` expiry has passed.
pub const EXPIRY_TIME_REASON: &str = "expiry time reached";

/// Why a copy of a directive should read as retired, and what it should say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetireTarget {
    /// The terminal replacement (the earliest-created one when several
    /// remain); `None` when the directive expired instead of being replaced.
    pub terminal_id: Option<String>,
    pub terminal_state: Option<TerminalState>,
    /// Labels of every terminal replacement, sorted (for the banner).
    pub labels: Vec<String>,
    /// The terminal's wording, or the expiry reason for an expiry.
    pub text: String,
}

/// What `view`'s copies should show now, or `None` when they should show
/// nothing (the directive applies, was never in force, has no usable
/// replacement, or its `At` expiry is inside the clock-skew margin).
pub fn retire_target(views: &[DirectiveView], view: &DirectiveView, now_ms: i64) -> Option<RetireTarget> {
    if !view.status.is_retired() || !view.ever_in_force() {
        return None;
    }
    match &view.status {
        DirectiveStatus::Expired { reason } => {
            if reason == EXPIRY_TIME_REASON
                && let Some(DirectiveExpiry::At { at }) = &view.expires_when
                && now_ms < at.saturating_add(limits::EXPIRY_MARGIN_MS)
            {
                return None;
            }
            Some(RetireTarget {
                terminal_id: None,
                terminal_state: None,
                labels: Vec::new(),
                text: reason.clone(),
            })
        }
        DirectiveStatus::Superseded { by, .. } => {
            let mut frontier: Vec<&str> = by.iter().map(String::as_str).collect();
            let mut seen = BTreeSet::new();
            let mut terminals: Vec<&DirectiveView> = Vec::new();
            while let Some(id) = frontier.pop() {
                if !seen.insert(id) {
                    continue;
                }
                let Some(next) = views.iter().find(|v| v.id == id) else { continue };
                match &next.status {
                    DirectiveStatus::Superseded { by, .. } => {
                        frontier.extend(by.iter().map(String::as_str));
                    }
                    DirectiveStatus::Active | DirectiveStatus::Expired { .. } => terminals.push(next),
                    _ => {}
                }
            }
            terminals.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
            let first = terminals.first()?;
            let mut labels: Vec<String> = terminals.iter().map(|t| t.label.clone()).collect();
            labels.sort();
            labels.dedup();
            Some(RetireTarget {
                terminal_id: Some(first.id.clone()),
                terminal_state: Some(if first.status == DirectiveStatus::Active {
                    TerminalState::InForce
                } else {
                    TerminalState::Expired
                }),
                labels,
                text: first.text.clone(),
            })
        }
        _ => None,
    }
}

/// Where `copy` of `view` stands now. `device_id` is the copy's owner.
pub fn copy_state(views: &[DirectiveView], view: &DirectiveView, copy: &DirectiveCopy, now_ms: i64) -> CopyState {
    let wants_retired = retire_target(views, view, now_ms).is_some();
    // A restore leaves a tombstone (outcome `unknown`) that only carries the
    // operation id; it is not a recorded state.
    let recorded = copy.retirement.as_ref().filter(|r| r.outcome != RetirementOutcome::Unknown);
    let kind = match (recorded, wants_retired) {
        (Some(r), true) => match r.outcome {
            RetirementOutcome::Retired => CopyStateKind::Retired,
            RetirementOutcome::Owed => CopyStateKind::Owed,
            RetirementOutcome::Refused => CopyStateKind::Refused,
            RetirementOutcome::Missing => CopyStateKind::Missing,
            RetirementOutcome::Unrelated => CopyStateKind::Unrelated,
            RetirementOutcome::ChangedDuringWrite => CopyStateKind::ChangedDuringWrite,
            RetirementOutcome::EditedSinceRetire => CopyStateKind::EditedSinceRetire,
            RetirementOutcome::OrphanedDevice => CopyStateKind::OrphanedDevice,
            RetirementOutcome::Dismissed => CopyStateKind::Dismissed,
            RetirementOutcome::UnsupportedKind => CopyStateKind::UnsupportedKind,
            RetirementOutcome::OverCap => CopyStateKind::OverCap,
            RetirementOutcome::Unknown => CopyStateKind::Unknown,
        },
        // Restored, or restoring: the directive applies again.
        (Some(r), false) if r.outcome.is_done() => CopyStateKind::Pending,
        (_, true) => CopyStateKind::Pending,
        (_, false) => CopyStateKind::Active,
    };
    CopyState { kind, device_id: copy.device_id.clone() }
}

/// `D-n` for a sequence number.
pub fn label_for(seq: u32) -> String {
    format!("D-{seq}")
}

/// `sha256` (hex) of a text.
pub fn text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Whether `text` contains `excerpt`, comparing whitespace-collapsed forms.
pub fn contains_excerpt(text: &str, excerpt: &str) -> bool {
    let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let excerpt = collapse(excerpt);
    !excerpt.is_empty() && collapse(text).contains(&excerpt)
}

// ── resolution ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base {
    Approved,
    Provisional,
    /// Ledger v2: in force at the lowest weight.
    Unapproved,
    Proposed,
    Rejected,
}

fn base_of(record: &DirectiveRecord, now_ms: i64) -> (Base, Option<i64>) {
    if record.approval.is_some() {
        return (Base::Approved, None);
    }
    if record.rejection.is_some() {
        return (Base::Rejected, None);
    }
    if record.is_v2() {
        return if record.source.is_agents_file_import() {
            (Base::Proposed, None)
        } else if record.source.is_user_message() {
            (Base::Approved, None)
        } else {
            (Base::Unapproved, None)
        };
    }
    if record.source.is_user_message() {
        let due = record.created_at.saturating_add(limits::AUTO_CONFIRM_MS);
        return if now_ms >= due {
            (Base::Approved, Some(due))
        } else {
            (Base::Provisional, None)
        };
    }
    if now_ms >= record.created_at.saturating_add(limits::UNREVIEWED_EXPIRY_MS) {
        return (Base::Rejected, None);
    }
    (Base::Proposed, None)
}

/// Whether `from` reaches `to` over `edges` (source → targets).
fn reaches(edges: &BTreeMap<String, BTreeSet<String>>, from: &str, to: &str) -> bool {
    let mut stack = vec![from.to_owned()];
    let mut seen = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if node == to {
            return true;
        }
        if !seen.insert(node.clone()) {
            continue;
        }
        if let Some(next) = edges.get(&node) {
            stack.extend(next.iter().cloned());
        }
    }
    false
}

/// The first link of `new_links` (source, target) that would close a cycle
/// in the supersedes graph of `records` (rejected directives' links do not
/// count), or a self-link.
pub fn supersedes_cycle(
    records: &[DirectiveRecord],
    new_links: &[(String, String)],
    now_ms: i64,
) -> Option<(String, String)> {
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let replaced: BTreeSet<&str> = new_links.iter().map(|(s, _)| s.as_str()).collect();
    for record in records {
        if replaced.contains(record.id.as_str()) || base_of(record, now_ms).0 == Base::Rejected {
            continue;
        }
        for target in record.effective_supersedes() {
            edges.entry(record.id.clone()).or_default().insert(target.clone());
        }
    }
    for (source, target) in new_links {
        if source == target || reaches(&edges, target, source) {
            return Some((source.clone(), target.clone()));
        }
        edges.entry(source.clone()).or_default().insert(target.clone());
    }
    None
}

/// Resolve stored records into views (see the module docs). `completed`
/// holds the ids of completed work items; `copies` are matched by
/// `directiveId`. Deterministic for the same inputs on every device. Sorted
/// by `(seq, id)`.
pub fn resolve_directives(
    records: &[DirectiveRecord],
    copies: &[DirectiveCopy],
    completed: &BTreeSet<String>,
    now_ms: i64,
) -> Vec<DirectiveView> {
    let by_id: BTreeMap<&str, &DirectiveRecord> =
        records.iter().map(|r| (r.id.as_str(), r)).collect();
    let bases: BTreeMap<&str, (Base, Option<i64>)> = records
        .iter()
        .map(|r| (r.id.as_str(), base_of(r, now_ms)))
        .collect();
    // When each in-force source took effect (its links apply from then).
    let effective_from = |r: &DirectiveRecord| -> i64 {
        r.approval
            .as_ref()
            .map(|a| a.at)
            .filter(|_| !r.source.is_user_message())
            .unwrap_or(r.created_at)
    };

    // Links of in-force sources (approved or provisional, expired or not),
    // oldest source first; a link that would close a cycle (possible only
    // after concurrent edits on two peers) is dropped.
    let mut sources: Vec<&DirectiveRecord> = records
        .iter()
        .filter(|r| matches!(bases[r.id.as_str()].0, Base::Approved | Base::Provisional))
        .collect();
    sources.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut superseded_by: BTreeMap<&str, (Vec<String>, i64)> = BTreeMap::new();
    for source in &sources {
        let mut targets: Vec<&String> = source.effective_supersedes().iter().collect();
        targets.sort();
        targets.dedup();
        for target in targets {
            if target == &source.id || !by_id.contains_key(target.as_str()) {
                continue;
            }
            if reaches(&edges, target, &source.id) {
                continue;
            }
            edges.entry(source.id.clone()).or_default().insert(target.clone());
            let entry = superseded_by
                .entry(by_id[target.as_str()].id.as_str())
                .or_insert_with(|| (Vec::new(), i64::MAX));
            entry.0.push(source.id.clone());
            entry.1 = entry.1.min(effective_from(source));
        }
    }

    // Labels: `D-n`; on a cross-peer collision the earliest-created row keeps
    // the plain label.
    let mut by_seq: BTreeMap<(&str, u32), Vec<&DirectiveRecord>> = BTreeMap::new();
    for record in records {
        by_seq.entry((record.space_id.as_str(), record.seq)).or_default().push(record);
    }
    let mut labels: BTreeMap<&str, String> = BTreeMap::new();
    for ((_, seq), mut group) in by_seq {
        group.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        for (i, record) in group.iter().enumerate() {
            let label = if i == 0 {
                label_for(seq)
            } else {
                format!("{}.{}", label_for(seq), &record.id[..record.id.len().min(4)])
            };
            labels.insert(record.id.as_str(), label);
        }
    }

    let mut views: Vec<DirectiveView> = records
        .iter()
        .map(|record| {
            let (base, auto_confirmed_at) = bases[record.id.as_str()];
            let expires_when = effective_expiry(record);
            // D-99: a ledger-v2 row tied to a work item lapses when the item
            // completes, whatever its other lapse (an override's 24 hours).
            let scope_item_completed = record
                .is_v2()
                .then_some(record.scope.work_item_id.as_ref())
                .flatten()
                .filter(|item| record.scope.scope == DirectiveScopeKind::WorkItem && completed.contains(*item));
            let expiry_reason = record
                .expiry
                .as_ref()
                .map(|mark| mark.reason.clone().unwrap_or_else(|| "expired".to_owned()))
                .or_else(|| scope_item_completed.map(|item| format!("work item {item} completed")))
                .or_else(|| match &expires_when {
                    Some(DirectiveExpiry::ItemCompleted { work_item_id })
                        if completed.contains(work_item_id) =>
                    {
                        Some(format!("work item {work_item_id} completed"))
                    }
                    Some(DirectiveExpiry::At { at }) if now_ms >= *at => {
                        Some(EXPIRY_TIME_REASON.to_owned())
                    }
                    _ => None,
                });
            let status = match base {
                Base::Rejected => DirectiveStatus::Rejected {
                    reason: record
                        .rejection
                        .as_ref()
                        .map(|mark| mark.reason.clone())
                        .unwrap_or_else(|| Some(UNREVIEWED_REASON.to_owned())),
                },
                _ if expiry_reason.is_some() && base != Base::Proposed => {
                    DirectiveStatus::Expired { reason: expiry_reason.clone().unwrap_or_default() }
                }
                _ => match superseded_by.get(record.id.as_str()) {
                    Some((by, at)) => DirectiveStatus::Superseded { by: by.clone(), at: *at },
                    None if base == Base::Proposed => match &expiry_reason {
                        Some(reason) => DirectiveStatus::Expired { reason: reason.clone() },
                        None => DirectiveStatus::Proposed,
                    },
                    None => DirectiveStatus::Active,
                },
            };
            let text = record.effective_text().to_owned();
            let in_force = status == DirectiveStatus::Active;
            let approved = base == Base::Approved;
            let weight = if !in_force {
                DirectiveWeight::None
            } else if record.kind == DirectiveKind::Override {
                // S-4: only an approved override that names its target and
                // lapses at a set time outranks instructions.
                let checkable = matches!(
                    record.overrides,
                    Some(DirectiveOverrides::Instruction { .. } | DirectiveOverrides::Text { .. })
                ) && matches!(expires_when, Some(DirectiveExpiry::At { .. }));
                match base {
                    Base::Unapproved => DirectiveWeight::Inert,
                    _ if checkable => DirectiveWeight::Override,
                    _ => DirectiveWeight::Approved,
                }
            } else if base == Base::Unapproved {
                DirectiveWeight::Unapproved
            } else {
                DirectiveWeight::Approved
            };
            let undoable = record.is_v2()
                && in_force
                && record.source.is_user_message()
                && record.approval.is_none()
                && record.seen.is_none();
            let updated_at = [
                Some(record.created_at),
                record.approval.as_ref().map(|a| a.at),
                record.rejection.as_ref().map(|m| m.at),
                record.expiry.as_ref().map(|m| m.at),
                record.seen.as_ref().map(|m| m.at),
                auto_confirmed_at,
            ]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or_default();
            let mut own_copies: Vec<DirectiveCopy> = copies
                .iter()
                .filter(|copy| copy.directive_id == record.id)
                .cloned()
                .collect();
            own_copies.sort_by(|a, b| (a.recorded_at, &a.id).cmp(&(b.recorded_at, &b.id)));
            DirectiveView {
                id: record.id.clone(),
                label: labels.get(record.id.as_str()).cloned().unwrap_or_default(),
                space_id: record.space_id.clone(),
                project_item_id: record.project_item_id.clone(),
                scope: record.scope.clone(),
                kind: record.kind,
                topic: record.topic.clone(),
                proposed_text: (text != record.text).then(|| record.text.clone()),
                text,
                source: record.source.clone(),
                provisional: base == Base::Provisional && in_force,
                approved,
                weight,
                undoable,
                migration_choice: record.is_v2() && record.kind.is_legacy() && in_force,
                overrides: record.overrides.clone(),
                offered_supersedes: Vec::new(),
                ledger_version: record.ledger_version,
                status,
                supersedes: record.effective_supersedes().to_vec(),
                expires_when,
                lapse_basis: record.lapse_basis.clone(),
                routed_by: record.routed_by.clone(),
                routing_reason: record.routing_reason.clone(),
                route_proposal: record.route_proposal.clone(),
                copies: own_copies,
                review: record.approval.clone(),
                auto_confirmed_at,
                rejection: record.rejection.clone(),
                expiry: record.expiry.clone(),
                rationale: record.rationale.clone(),
                created_by: record.created_by.clone(),
                created_at: record.created_at,
                updated_at,
            }
        })
        .collect();
    views.sort_by(|a, b| {
        let seq = |v: &DirectiveView| by_id.get(v.id.as_str()).map_or(0, |r| r.seq);
        (seq(a), &a.id).cmp(&(seq(b), &b.id))
    });
    // D-87: an approved directive whose topic and scope match an older
    // in-force one's is offered as its replacement, never applied.
    let offers: Vec<Vec<String>> = views
        .iter()
        .map(|newer| {
            if !newer.approved || !newer.in_force() || newer.topic.is_empty() {
                return Vec::new();
            }
            views
                .iter()
                .filter(|older| {
                    older.id != newer.id
                        && older.in_force()
                        && older.topic == newer.topic
                        && older.scope == newer.scope
                        && (older.created_at, &older.id) < (newer.created_at, &newer.id)
                        && !newer.supersedes.contains(&older.id)
                })
                .map(|older| older.id.clone())
                .collect()
        })
        .collect();
    for (view, offer) in views.iter_mut().zip(offers) {
        view.offered_supersedes = offer;
    }
    // Copy states need every directive's status (a copy follows its
    // directive's terminal replacement).
    let snapshot = views.clone();
    for (view, shown) in views.iter_mut().zip(&snapshot) {
        let states: Vec<CopyState> = view
            .copies
            .iter()
            .map(|copy| copy_state(&snapshot, shown, copy, now_ms))
            .collect();
        for (copy, state) in view.copies.iter_mut().zip(states) {
            copy.state = state;
        }
    }
    views
}

/// The span of time around `now_ms` over which [`resolve_directives`] of
/// `records` (with any copies and completed items) gives the same views:
/// `[from, until)`. The resolver reads the clock only at these instants: a
/// legacy cited row's 24-hour confirmation, a legacy proposal's 7-day expiry,
/// an `At` lapse (as [`effective_expiry`] reads it) and the clock-skew margin
/// after it that copies wait out. A resolved ledger cached at `now_ms` holds
/// for any time inside the window (D-118 F5).
pub fn resolution_window(records: &[DirectiveRecord], now_ms: i64) -> (i64, i64) {
    let mut from = i64::MIN;
    let mut until = i64::MAX;
    let mut note = |instant: i64| {
        if instant <= now_ms {
            from = from.max(instant);
        } else {
            until = until.min(instant);
        }
    };
    for record in records {
        if !record.is_v2() && record.approval.is_none() && record.rejection.is_none() {
            note(record.created_at.saturating_add(limits::AUTO_CONFIRM_MS));
            note(record.created_at.saturating_add(limits::UNREVIEWED_EXPIRY_MS));
        }
        if let Some(DirectiveExpiry::At { at }) = effective_expiry(record) {
            note(at);
            note(at.saturating_add(limits::EXPIRY_MARGIN_MS));
        }
    }
    (from, until)
}

/// The in-force overrides that outrank the instructions they name (approved,
/// with a target and an `at` lapse that has not passed).
pub fn effective_overrides(views: &[DirectiveView]) -> Vec<&DirectiveView> {
    views.iter().filter(|v| v.weight == DirectiveWeight::Override).collect()
}

/// The override in effect for instruction `instruction_id`, the newest when
/// several name it. Overrides that quote text instead of naming an id are
/// matched by the renderer.
pub fn override_for_instruction<'a>(views: &'a [DirectiveView], instruction_id: &str) -> Option<&'a DirectiveView> {
    effective_overrides(views)
        .into_iter()
        .filter(|v| {
            matches!(&v.overrides, Some(DirectiveOverrides::Instruction { instruction_id: id }) if id == instruction_id)
        })
        .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
}

/// Find a directive by id or label (case-insensitive). A label two peers
/// both allocated is ambiguous: `Err` lists the matching ids.
pub fn find_directive<'a>(
    views: &'a [DirectiveView],
    reference: &str,
) -> Result<&'a DirectiveView, Vec<String>> {
    let reference = reference.trim();
    if let Some(view) = views.iter().find(|v| v.id == reference) {
        return Ok(view);
    }
    let matches: Vec<&DirectiveView> = views
        .iter()
        .filter(|v| v.label.eq_ignore_ascii_case(reference))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => {
            // `D-12` also names `D-12.ab12` rows when it is the only one.
            let prefixed: Vec<&DirectiveView> = views
                .iter()
                .filter(|v| {
                    v.label
                        .split_once('.')
                        .is_some_and(|(plain, _)| plain.eq_ignore_ascii_case(reference))
                })
                .collect();
            match prefixed.as_slice() {
                [one] => Ok(one),
                many => Err(many.iter().map(|v| v.id.clone()).collect()),
            }
        }
        many => Err(many.iter().map(|v| v.id.clone()).collect()),
    }
}

// ── set revisions and diffs ─────────────────────────────────────────────────

/// Lenient: unknown reads as `unknown` (ignored by diffs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveEntryState {
    #[default]
    InForce,
    Provisional,
    Proposed,
    /// Ledger v2: in force unapproved, at the lowest weight.
    Unapproved,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

impl DirectiveEntryState {
    /// Listed under "In force" in the block. An `Unapproved` row is in force
    /// at the lowest weight but is shown in its own section, so it is not.
    pub fn in_force(self) -> bool {
        matches!(self, Self::InForce | Self::Provisional)
    }
}

/// One directive in a set revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveRevEntry {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub text_hash: String,
    #[serde(default)]
    pub state: DirectiveEntryState,
}

/// An immutable snapshot of a project's directive set (one
/// `directiveSetRevisions` row). Each hand-off generation is tied to one, so
/// "what changed" is a set difference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveSetRevision {
    pub id: String,
    #[serde(default)]
    pub space_id: String,
    /// `None` = the Space-level set (Space-root directives only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    #[serde(default)]
    pub generation: u32,
    #[serde(default)]
    pub entries: Vec<DirectiveRevEntry>,
    /// `sha256` over the sorted entries ([`set_hash`]).
    #[serde(default)]
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<WorkOutlineActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<WorkOutlineActor>,
    #[serde(default)]
    pub created_at: i64,
    /// Why the revision was recorded when not by a hand-off or a review:
    /// [`MIGRATION_REVISION_REASON`] for the ledger migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Whether a directive belongs to the set of `project_item_id`: Space-root
/// directives belong to every set; item directives to their project's.
pub fn in_project_set(view: &DirectiveView, project_item_id: Option<&str>) -> bool {
    view.scope.scope == DirectiveScopeKind::SpaceRoot
        || (project_item_id.is_some() && view.project_item_id.as_deref() == project_item_id)
}

/// The entries of the current set of `project_item_id`, sorted by id.
pub fn current_entries(views: &[DirectiveView], project_item_id: Option<&str>) -> Vec<DirectiveRevEntry> {
    let mut entries: Vec<DirectiveRevEntry> = views
        .iter()
        .filter(|v| in_project_set(v, project_item_id))
        .filter_map(|v| {
            v.entry_state().map(|state| DirectiveRevEntry {
                id: v.id.clone(),
                label: v.label.clone(),
                text_hash: text_hash(&v.text),
                state,
            })
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
}

/// `sha256` over `id:textHash:state` lines of the entries sorted by id.
pub fn set_hash(entries: &[DirectiveRevEntry]) -> String {
    let mut sorted: Vec<&DirectiveRevEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let body = sorted
        .iter()
        .map(|e| {
            let state = serde_json::to_value(e.state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            format!("{}:{}:{}\n", e.id, e.text_hash, state)
        })
        .collect::<String>();
    text_hash(&body)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DroppedDirective {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub status: DirectiveStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedDirective {
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// The earlier wording when it is still known (the proposed text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default)]
    pub new_text: String,
}

/// What changed between two sets: ids sorted. `added` holds directives that
/// are newly in force or pending; `dropped` those that left the set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveDiff {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision_id: Option<String>,
    /// `None` = the current set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision_id: Option<String>,
    #[serde(default)]
    pub carried: Vec<String>,
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub dropped: Vec<DroppedDirective>,
    #[serde(default)]
    pub changed: Vec<ChangedDirective>,
}

impl DirectiveDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.dropped.is_empty() && self.changed.is_empty()
    }
}

/// Compare `base` (none = empty) with `target` entries, naming directives
/// from `views`.
pub fn diff_sets(
    base: &[DirectiveRevEntry],
    target: &[DirectiveRevEntry],
    views: &[DirectiveView],
) -> DirectiveDiff {
    let view = |id: &str| views.iter().find(|v| v.id == id);
    let base_by: BTreeMap<&str, &DirectiveRevEntry> =
        base.iter().map(|e| (e.id.as_str(), e)).collect();
    let target_by: BTreeMap<&str, &DirectiveRevEntry> =
        target.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut diff = DirectiveDiff::default();
    for (id, entry) in &target_by {
        match base_by.get(id) {
            None => diff.added.push((*id).to_owned()),
            Some(old) if old.state != entry.state && !(old.state.in_force() && entry.state.in_force()) => {
                diff.added.push((*id).to_owned())
            }
            Some(old) if old.text_hash != entry.text_hash => {
                let current = view(id);
                diff.changed.push(ChangedDirective {
                    id: (*id).to_owned(),
                    label: entry.label.clone(),
                    old_text: current
                        .and_then(|v| v.proposed_text.clone())
                        .filter(|t| text_hash(t) == old.text_hash),
                    new_text: current.map(|v| v.text.clone()).unwrap_or_default(),
                });
            }
            Some(_) => diff.carried.push((*id).to_owned()),
        }
    }
    for (id, entry) in &base_by {
        if !target_by.contains_key(id) {
            let current = view(id);
            diff.dropped.push(DroppedDirective {
                id: (*id).to_owned(),
                label: entry.label.clone(),
                text: current.map(|v| v.text.clone()).unwrap_or_default(),
                status: current.map(|v| v.status.clone()).unwrap_or_default(),
            });
        }
    }
    diff
}

// ── mutations (ops of `WorkOutlineMutate`) ─────────────────────────────────

/// `proposeDirective`. Reply: `directiveId` = `derive_id(operationId,
/// "directive")`. Writes a ledger-v2 row: a user actor's directive, or one
/// with a verified `userMessage` source, is approved at creation; any other
/// is in force unapproved. `kind` must be proposable (not `rule` or
/// `preference`); an `override` needs `overrides`. `supersedes` names
/// directives of the same Space (ids or labels resolved by the caller to
/// ids); a cycle is refused. Absent `expiresWhen` gets [`default_lapse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposeDirectiveParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// Absent: the Space root. (A stored row with no scope reads as
    /// `unknown` instead.)
    #[serde(default = "DirectiveScope::space_root")]
    pub scope: DirectiveScope,
    #[serde(default)]
    pub kind: DirectiveKind,
    #[serde(default)]
    pub topic: String,
    pub text: String,
    /// Absent: `agent` for an agent actor, `user` for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DirectiveSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_when: Option<DirectiveExpiry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    /// Required for (and only for) an `override`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<DirectiveOverrides>,
    /// T16 (R3): why an upper Manager keeps the directive in its own set
    /// although its project has sub-projects. Stored and shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    pub operation_id: String,
}

/// `proposeDirectiveRoute` (T16, R5; capability `directive-routing-v1`). A
/// Manager proposes moving an existing directive of its project's subtree
/// into a sub-project's set. Writes the directive's `routeProposal` (last
/// writer wins); the user answers with `move` or `keepHere`. A replay with
/// the same `operationId` is a no-op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposeDirectiveRouteParams {
    pub directive_id: String,
    pub target_work_item_id: String,
    pub reason: String,
    pub operation_id: String,
}

/// Lenient: unknown reads as `unknown` (rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveDecisionAction {
    /// Approve a proposal or confirm a provisional directive.
    Approve,
    /// Approve with new wording (also edits an active directive).
    Edit,
    Reject,
    /// Retire an active directive (an explicit expiry).
    Retire,
    /// Ledger v2: move an `at` lapse one window later (D-99).
    Renew,
    /// Ledger v2: the user looked at a user-cited row; it is no longer
    /// undoable.
    Seen,
    /// Migration choice (T5): approve an instruction at the matching level
    /// (a Space-root row becomes a Space instruction, an item-scoped one an
    /// instruction on that item) and retire the legacy row, in one batch.
    /// `text` rewords it.
    MakeInstruction,
    /// Migration choice (T5): as [`Self::MakeInstruction`], but a Mast-global
    /// instruction (only when the user picks it).
    MakeGlobalInstruction,
    /// Migration choice (T5): re-record the legacy row as an approved
    /// override (default lapse 24 hours, or `expiresAt`), retiring the row.
    KeepAsOverride,
    /// T16: answer an open route proposal by re-scoping the directive in
    /// place to the proposal's target. Its lapse follows the new scope (R7).
    Move,
    /// T16: answer an open route proposal by keeping the directive where it
    /// is.
    KeepHere,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveDecision {
    pub directive_id: String,
    pub action: DirectiveDecisionAction,
    /// `edit`: the new wording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// `approve` / `edit`: replace the supersedes links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `approve` / `edit` of a ledger-v2 row: the lapse time the user sets
    /// (epoch ms) instead of the default (D-106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// Lenient: unknown reads as `unknown` (rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveAcceptScope {
    /// Approve every pending directive in the set.
    All,
    /// Confirm only user-cited ones (legacy provisional, or v2 still
    /// undoable); agent proposals stay.
    UserCited,
    #[doc(hidden)]
    #[serde(other)]
    Unknown,
}

/// `reviewDirectives` (user only). `acceptAll` approves the pending
/// directives of the Space (or of `projectItemId`'s set) that no decision
/// names; decisions apply first. One batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDirectivesParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    /// The Required Action this review answers (IS-T3), provenance only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<DirectiveDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_all: Option<DirectiveAcceptScope>,
    pub operation_id: String,
}

/// `recordDirectiveCopy`. Reply: `directiveCopyId` =
/// `derive_id(operationId, "directiveCopy")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordDirectiveCopyParams {
    pub directive_id: String,
    pub kind: DirectiveCopyKind,
    pub locator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    pub operation_id: String,
}

/// `retireDirectiveCopy` (system only, from the engine that owns the copy's
/// device; IS-T4). State based: the registry re-resolves the directive when it
/// applies, writes `retirement` and `retiredAt` in one batch, and a call that
/// changes nothing is a no-op. `clear` (a restore) removes both. The engine
/// derives `operationId` from the copy, the desired state and the previous
/// retirement's op id, so a retry replays and a later cycle is a new write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetireDirectiveCopyParams {
    pub copy_id: String,
    #[serde(default)]
    pub outcome: RetirementOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_state: Option<TerminalState>,
    /// The copy is restored: clear `retiredAt` and replace `retirement` with a
    /// tombstone (outcome `unknown`, this operation's id), which readers treat
    /// as absent and the engine chains the next operation id from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear: bool,
    pub operation_id: String,
}

/// `dismissDirectiveCopy` (user only): leave a copy as it is. Writes
/// `retirement.outcome = dismissed`; never touches a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissDirectiveCopyParams {
    pub copy_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub operation_id: String,
}

/// One side of a "which holds?" pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictSide {
    /// The directive row, when the side is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_id: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub text: String,
    /// Where the text came from (an import locator or an instruction id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
}

/// Two statements that may contradict, computed from the rows at read time
/// (never stored). IS-T3 draws the "which holds?" choice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictPair {
    #[serde(default)]
    pub left: ConflictSide,
    #[serde(default)]
    pub right: ConflictSide,
}

/// `ImportDirectives` (RPC, user triggers; the rows are written by the
/// system actor, so they land `proposed`). Reads this device's sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportDirectivesParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportDirectivesReply {
    /// Ids of the rows this call wrote.
    #[serde(default)]
    pub created: Vec<String>,
    /// Sources that were already imported at their current content.
    #[serde(default)]
    pub unchanged: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_pairs: Vec<ConflictPair>,
}

/// `DismissOwedUpdate` (RPC, user): drop the owed-update delta a retired
/// directive left on a document. Acts on the engine that hosts the document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissOwedUpdateParams {
    pub space_id: String,
    pub project_item_id: String,
    pub doc_id: String,
    /// The delta key (`directive:<directive id>`).
    pub key: String,
}

/// `recordDirectiveSetRevision` (user or system): snapshot the current set
/// of `projectItemId` as the next generation. Reply:
/// `directiveSetRevisionId` = `derive_id(operationId,
/// "directiveSetRevision")`. Every call writes; callers compare
/// [`DirectiveSetReply::current_hash`] with the latest revision first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordDirectiveSetRevisionParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_chat_id: Option<String>,
    /// Record the user as having approved this set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approved: bool,
    pub operation_id: String,
}

/// `expireDirective` (user or system, e.g. `commitLanded`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpireDirectiveParams {
    pub directive_id: String,
    pub reason: String,
    pub operation_id: String,
}

/// The level a directive lifetime is set at (T15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveLifetimeLevel {
    /// The user's global setting (the per-user `preferences` row): every
    /// Space without its own value.
    Global,
    /// The Space's `workOutlineSpaceSettings` row.
    Space,
    /// A work item row: the item and its descendants.
    Item,
}

/// `setDirectiveLifetime` (capability `directive-lifetime-v1`, T15): set or
/// clear (`lifetimeMs: null`, inherit) the directive lifetime at one level,
/// and in the same batch move every in-force row on the default basis that
/// resolves through it to `anchor + new lifetime` (R8). The user may call
/// it; an agent only with a verified `userMessage` citation of its own chat
/// (D3), which records the user as the author. A retried operation id
/// applies once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDirectiveLifetimeParams {
    /// The Space of a `space` or `item` change; for `global`, the Space the
    /// change was made from (its rows are re-dated with every other Space's).
    pub space_id: String,
    pub level: DirectiveLifetimeLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// 1 hour to 90 days; `None` clears the level (inherit).
    #[serde(default)]
    pub lifetime_ms: Option<i64>,
    /// An agent's authority: the user's message asking for the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation: Option<DirectiveSource>,
    pub operation_id: String,
}

/// `reconcileDirectiveLapses` (system only, T15 R9): the host re-stamps the
/// Space's default-basis rows whose `at` is not `anchor + resolved
/// lifetime` (a row a peer without `directive-lifetime-v1` wrote or
/// approved, an item moved under another lifetime) and writes `lapseBasis`
/// on rows that predate T15 (R13). Idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileDirectiveLapsesParams {
    pub space_id: String,
    pub operation_id: String,
}

// ── read RPCs ──────────────────────────────────────────────────────────────

/// `listDirectives`: the Space's directives, optionally those applying to
/// `workItemId` (Space root plus the item's ancestors and itself).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListDirectivesParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// `active`, `proposed`, `superseded`, `expired`, `rejected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListDirectivesReply {
    #[serde(default)]
    pub directives: Vec<DirectiveView>,
    /// "Which holds?" pairs among the listed rows and live instructions,
    /// computed at read time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_pairs: Vec<ConflictPair>,
    /// The latest recorded set revision of the requested project that the
    /// user approved. Absent when there is none (or on an older host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_base: Option<ApprovedBase>,
}

/// The base a project's "what changed" diff is taken against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedBase {
    #[serde(default)]
    pub revision_id: String,
    #[serde(default)]
    pub generation: u32,
    #[serde(default)]
    pub approved_at: i64,
}

/// `getDirectiveSet`: a stored revision, or (no `revisionId`) the current
/// set of `projectItemId` with its latest revision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetDirectiveSetParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectiveSetReply {
    /// The requested revision, or the latest one of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<DirectiveSetRevision>,
    /// The current entries (absent when a revision id was requested).
    #[serde(default)]
    pub current: Vec<DirectiveRevEntry>,
    #[serde(default)]
    pub current_hash: String,
}

/// `compareDirectiveSets`: `base` (none = the project's latest revision, or
/// empty when there is none) against `target` (none = the current set).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareDirectiveSetsParams {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision_id: Option<String>,
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod v2_tests;
