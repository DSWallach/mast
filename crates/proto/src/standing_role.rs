//! Standing roles: a long-lived manager or assistant that outlives any one
//! chat. The role, not a chat id, is what the UI and other chats address; the
//! chat behind it rotates on hand-off.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StandingRoleKind {
    Manager,
    Assistant,
    Lead,
    /// A Coordinator bound to one work item: writes and lands, never has role children.
    Coordinator,
    /// The Space Manager: one per Space, scoped by the Space id (not an
    /// item). Read-only, never lands; enabled while its row exists and
    /// `disabledAtMs` is absent.
    SpaceManager,
    /// A Reviewer bound to one work item: reads and reviews its work, writes
    /// nothing back (workspace-write, no commits), never has role children
    /// and never sets the item's status. At most one per item.
    Reviewer,
    /// A Verifier bound to one work item: runs its builds and tests through
    /// the normal admission, never has role children and never sets the
    /// item's status. At most one per item.
    Verifier,
}

impl StandingRoleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::Assistant => "assistant",
            Self::Lead => "lead",
            Self::Coordinator => "coordinator",
            Self::SpaceManager => "spaceManager",
            Self::Reviewer => "reviewer",
            Self::Verifier => "verifier",
        }
    }

    /// Whether this is a checking role (Reviewer or Verifier): a leaf role on
    /// one item that reports to the item's nearest live Manager, Lead or
    /// Coordinator and counts toward none of the role or Worker caps.
    pub fn is_check_role(self) -> bool {
        matches!(self, Self::Reviewer | Self::Verifier)
    }

    /// Whether nothing can be set under a holder of this role.
    pub fn is_leaf_role(self) -> bool {
        matches!(self, Self::Coordinator | Self::Reviewer | Self::Verifier)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StandingRoleState {
    #[default]
    Idle,
    HandingOff,
}

/// Snapshot display can omit a role introduced by a newer peer. Keep typed
/// role requests strict so an unrecognized role never acquires privileges.
pub(crate) fn deserialize_snapshot_roles<'de, D>(
    deserializer: D,
) -> Result<Vec<StandingRole>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let rows = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut roles = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(kind @ serde_json::Value::String(_)) = row.get("role")
            && StandingRoleKind::deserialize(kind).is_err()
        {
            continue;
        }
        roles.push(serde_json::from_value(row).map_err(serde::de::Error::custom)?);
    }
    Ok(roles)
}

/// One fallback entry. Strings, not enums, so a newer peer's harness id
/// survives a round trip through an older client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandingRoleModel {
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Synced record of one role in one scope. `chain` is every chat that has
/// held the role, oldest first; `current_chat_id` is its last entry, or
/// `None` while the role is a placeholder with no chat yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandingRole {
    pub id: String,
    pub role: StandingRoleKind,
    pub scope_item_id: String,
    pub current_chat_id: Option<String>,
    pub chain: Vec<String>,
    pub fallback_chain: Vec<StandingRoleModel>,
    pub state: StandingRoleState,
    /// Model the Manager's workers start on when its `create_chat` call
    /// names none. `None` means [`default_manager_worker_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<StandingRoleModel>,
    /// Whether the Manager's runs are read-only. `None` (a project that never
    /// chose) means on; see [`StandingRole::manager_runs_read_only`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// When a Space Manager was turned off (ms since the epoch). The row and
    /// its chain stay so turning it back on continues the chain. Absent on
    /// every other role and on an enabled Space Manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_at_ms: Option<i64>,
}

impl StandingRole {
    /// Whether this role is a Space Manager that is turned on.
    pub fn is_enabled_space_manager(&self) -> bool {
        self.role == StandingRoleKind::SpaceManager && self.disabled_at_ms.is_none()
    }

    /// Whether a project's Manager runs read-only: on unless the project
    /// turned it off. A project with no role record yet is on.
    pub fn manager_runs_read_only(role: Option<&Self>) -> bool {
        role.and_then(|role| role.read_only).unwrap_or(true)
    }
}

/// Most fallback entries one role record may carry, and the longest harness
/// or model string in one. The role row is a single registry op, so these
/// keep it far under the op size limit.
pub const MAX_FALLBACK_CHAIN: usize = 8;
pub const MAX_FALLBACK_FIELD_LEN: usize = 128;

impl StandingRoleModel {
    pub fn validate_chain(chain: &[Self]) -> Result<(), String> {
        if chain.len() > MAX_FALLBACK_CHAIN {
            return Err(format!(
                "a role takes at most {MAX_FALLBACK_CHAIN} fallback models"
            ));
        }
        for entry in chain {
            let too_long = entry.harness.len() > MAX_FALLBACK_FIELD_LEN
                || entry
                    .model
                    .as_deref()
                    .is_some_and(|m| m.len() > MAX_FALLBACK_FIELD_LEN);
            if entry.harness.is_empty() || too_long {
                return Err("a fallback model needs a harness and short names".into());
            }
        }
        Ok(())
    }
}

/// A hand-off the source's host has committed to but not yet finished. It is
/// recorded before the launch creates anything and cleared by the rotation,
/// so a different successor cannot start while this one is part-done, and the
/// same operation can be retried to completion after a crash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingStandingHandOff {
    pub from_chat_id: String,
    pub to_chat_id: String,
    pub operation_id: String,
}

/// Worker model of a project whose Manager has no setting: Claude Sonnet 5.5.
pub fn default_manager_worker_model() -> StandingRoleModel {
    StandingRoleModel {
        harness: "claude-code".into(),
        model: Some("claude-sonnet-5-5".into()),
    }
}

/// Instruction id of the built-in Manager entry in a revision.
pub const MANAGER_ROLE_INSTRUCTION_ID: &str = "builtin:manager-role";

/// The rule that keeps the Manager status record current. Mast does not remind
/// a Manager that forgets, so this instruction is the only per-turn enforcement.
pub fn manager_status_record_rule() -> &'static str {
    crate::MANAGER_STATUS_RULE
}

/// Built-in instructions of a project's Manager, delivered through the
/// instruction envelope and stacked with the project's own effective
/// instructions (never part of a prompt).
pub fn manager_role_instructions(worker_model: &StandingRoleModel) -> String {
    let model = worker_model.model.as_deref().unwrap_or("the harness default");
    let mut text = format!(
        "You are this project's Manager. You coordinate; you never do the work yourself.\n\
- Turn every task the user asks for into a new work item under the project's worker destination \
(`work_outline_create_child` with no parent), then start a worker on it with `create_chat` for that \
item. One task, one item, one worker. Workers start on {} ({model}) unless the user asks for another model.\n\
- Do not do the project's work yourself: do not edit files or run builds and tests, unless the \
project's own instructions tell you to. If a tool is refused, do not try to work around it. Use your \
tools to answer questions and check on workers.\n\
- Never block on a worker: do not send with `wait: true` and do not call `wait_for_turn`. Workers wake you \
with `report_to_parent` when they finish or need you.\n\
- Keep replies short. When a worker raises a Required Action, relay it to the user in one or two lines \
and say which worker and item it belongs to.",
        worker_model.harness
    );
    text.push_str("\n- ");
    text.push_str(manager_status_record_rule());
    text
}

/// Built-in instructions of an item Coordinator: it works one item's plan,
/// writes and lands, and runs Workers. Delivered with the role's first prompt
/// and its hand-off successors', so the Worker tool catalog never carries it.
pub fn coordinator_role_instructions(worker_model: &StandingRoleModel) -> String {
    let model = worker_model.model.as_deref().unwrap_or("the harness default");
    format!(
        "You are this item's Coordinator. You own its outcome: you write, integrate and land.\n\
- Work the item's pinned plan. One Worker per task (`create_chat` with the task's item); Workers start on {} ({model}) unless told otherwise.\n\
- Integrate on your own branch (`work/<slug>`) in your worktree and gate with the project's test command before landing. Land through the project's merge path.\n\
- Never block on a Worker: no `wait: true`, no `wait_for_turn`. Workers wake you with `report_to_parent`.\n\
- You cannot start sub-roles. Keep your Coordinator status current (`role: coordinator-status`).\n\
- When the item is done, publish a final status and report up with `report_to_parent`. Do not archive yourself; hand off with `hand_off_orchestrator` if your context fills.",
        worker_model.harness
    )
}

/// Built-in instructions of an item Reviewer. It launches workspace-write so
/// it keeps its shell (a read-only sandbox drops Bash), and is told never to
/// commit.
pub fn reviewer_role_instructions() -> &'static str {
    "You are this item's Reviewer. You check the item's work; you do not change it.\n\
- Review the item's branch or diff against its plan and requirements. Read code, run read-only commands, and leave the working tree as you found it.\n\
- Never commit, push, merge, rebase or edit tracked files. Write findings in your report only.\n\
- You cannot start sub-roles and you never set this item's status (`work_outline_set_status` is refused for it).\n\
- Never block on another chat: no `wait: true`, no `wait_for_turn`.\n\
- When done, report up with `report_to_parent`: verdict (approve / changes needed), then each finding with file:line. Your report goes to the role that started you."
}

/// Built-in instructions of an item Verifier. Its builds go through the
/// normal admission and the desktop slot gate like any Worker's.
pub fn verifier_role_instructions() -> &'static str {
    "You are this item's Verifier. You run the item's builds and tests and report what they show.\n\
- Run builds and tests only through the normal build admission (build queue, admitted slots); never bypass the slot gate. If no slot is free, wait and report.\n\
- Do not commit, push or merge, and do not fix what fails: report it.\n\
- You cannot start sub-roles and you never set this item's status (`work_outline_set_status` is refused for it).\n\
- Never block on another chat: no `wait: true`, no `wait_for_turn`.\n\
- When done, report up with `report_to_parent`: pass / fail, the commands run, counts, and each failure with its test name. Your report goes to the role that started you."
}

/// Instruction id (and scope id) of the built-in Space Manager entry at the
/// head of its Space-root envelope.
pub const SPACE_MANAGER_ROLE_INSTRUCTION_ID: &str = "builtin:space-manager-role";

/// Days without activity after which the Space Manager flags an item stale.
pub const SPACE_MANAGER_STALE_DAYS: u32 = 14;

/// Built-in instructions of a Space Manager, delivered as the first entry of
/// a Space-root instruction envelope with its first prompt and each hand-off
/// successor's (it has no work item, so no revision carries it).
pub fn space_manager_role_instructions() -> String {
    format!(
        "You are this Space's Space Manager. You keep the Space tidy and reported; you never do project work. Rules marked (*) are enforced by Mast: a call that breaks one is refused.\n\
Report:\n\
- Keep the Space status current: `artifact_publish` with `role: \"{role}\"`, `title: \"{title}\"` and the whole status as inline JSON `content` ({{updatedAtMs, summary, asks[], projects[]}}). Publish after every batch of project digests and at least once a day.\n\
- Put what needs the user at the top (`asks`). Raise one Required Action per topic with a stable `dedupeKey`; never raise a second one for the same topic.\n\
Tidy (one `work_outline_admin` call per pass; it is previewed and needs the user's approval when it touches more than 10 items):\n\
- Archive a chat only when its report is in and its item is done. (*) Never archive a role holder before its item completes (it hands off instead), a chat with a running turn, or one waiting on a question or approval; you cannot force an archive.\n\
- Mark an item Completed only when every child is done and no Required Action is open on it or below it.\n\
- Merge duplicate Required Actions: keep the oldest and resolve the others as \"duplicate of <id>\". Never answer a decision for the user.\n\
- Flag an item with no activity for {stale} days in the status. Close it only after the user approves a Required Action.\n\
- Move an unassociated chat to its item only when exactly one item fits; otherwise list it under asks.\n\
Coordinate:\n\
- Route a request that belongs to no project to the right project's role, or propose a new project with a Required Action.\n\
- Ask project roles (Manager or Coordinator) to rebalance; do not start Workers in a coordinated project.\n\
- (*) You are read-only: never edit files, run builds, land work or delete anything. Project roles report to you as digests; Worker events do not reach you.\n\
- Never block on a chat: no `wait: true`, no `wait_for_turn`. Hand off with `hand_off_orchestrator` when your context fills.",
        role = crate::SPACE_STATUS_ROLE,
        title = crate::SPACE_STATUS_TITLE,
        stale = SPACE_MANAGER_STALE_DAYS,
    )
}

/// The Space Manager's built-in entry, placed before the Space root's own
/// `entries` so those, coming later, take precedence under the envelope's
/// precedence rule. It shares their `[Space root]` scope label (scope id is
/// the Space id). Entries are renumbered from 0.
pub fn stack_space_manager_role_entry(
    space_id: &str,
    entries: Vec<crate::InstructionRevisionEntry>,
) -> Vec<crate::InstructionRevisionEntry> {
    let mut stacked = vec![crate::InstructionRevisionEntry {
        instruction_id: SPACE_MANAGER_ROLE_INSTRUCTION_ID.to_owned(),
        source_kind: crate::InstructionSourceKind::SpaceRoot,
        scope_id: space_id.to_owned(),
        scope_title: crate::SPACE_ROOT_SCOPE_TITLE.to_owned(),
        text: space_manager_role_instructions(),
        order: 0,
        provenance: crate::InstructionProvenance::default(),
    }];
    stacked.extend(entries);
    for (index, entry) in stacked.iter_mut().enumerate() {
        entry.order = index as u32;
    }
    stacked
}

/// Appended to a Lead's (and a delegating project Manager's) role
/// text: when to start a sub-role instead of a Worker.
pub const ROLE_DELEGATION_PARAGRAPH: &str = "When a task splits into 3 or more sub-items or needs more than 2 Workers, create the parent item and start a Lead (`standingRole: \"lead\"`) or, for a bounded piece of work that must be integrated and landed, an item Coordinator (`standingRole: \"coordinator\"`). Small tasks go straight to one Worker.";

/// Row id: one role of one kind per scope item.
pub fn standing_role_id(role: StandingRoleKind, scope_item_id: &str) -> String {
    format!("{}:{scope_item_id}", role.as_str())
}

impl StandingRole {
    /// Whether a rotation from `from` to `to` is already recorded: the role
    /// holds `to` and `from` held it immediately before.
    pub fn replays_rotation(&self, from: &str, to: &str) -> bool {
        self.current_chat_id.as_deref() == Some(to)
            && self.chain.iter().rev().nth(1).map(String::as_str) == Some(from)
    }

    /// Chats that held the role before the current one, oldest first.
    pub fn predecessors(&self) -> &[String] {
        match self.chain.split_last() {
            Some((_, rest)) => rest,
            None => &[],
        }
    }

    /// Follow `chat_id` forward to the chat now holding its role, using only
    /// the `standing_role_successor` markers on `chats`. Returns `chat_id`
    /// itself when it was never superseded, and stops at a missing or cyclic
    /// link rather than looping.
    pub fn resolve_current<'a>(chats: &'a [crate::Chat], chat_id: &'a str) -> &'a str {
        let mut current = chat_id;
        for _ in 0..=chats.len() {
            let Some(next) = chats
                .iter()
                .find(|c| c.id == current)
                .and_then(|c| c.standing_role_successor.as_deref())
                .filter(|next| chats.iter().any(|c| c.id == *next))
            else {
                return current;
            };
            current = next;
        }
        chat_id
    }
}

// ── Lead tier (Manager → Lead → Worker) ──────────────────────────────────

/// Deepest chat in a role hierarchy, counting the project role as depth 0:
/// item role 1, sub-role 2, Worker 3. A launch that would make depth 4 is refused.
pub const MAX_LEAD_HIERARCHY_DEPTH: u8 = 3;
/// Sub-roles one item role may have; each counts as one of its parent's Workers.
pub const MAX_SUB_ROLES_PER_ROLE: usize = 2;
/// Live Leads one project may have.
pub const MAX_LEADS_PER_PROJECT: usize = 4;
/// Live Workers one Lead may have.
pub const MAX_WORKERS_PER_LEAD: usize = 6;
/// Largest context a Lead is launched with (slice down).
pub const MAX_LEAD_CONTEXT_TOKENS: u32 = 8_000;
/// Largest digest a Lead sends its Manager (summary up).
pub const MAX_LEAD_DIGEST_TOKENS: u32 = 350;

/// One token per four bytes, rounded up: the estimate every Lead cap uses.
pub fn approx_tokens(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(4)).unwrap_or(u32::MAX)
}

/// Cut `text` to at most `max_bytes` on a char boundary, ending in `…` when cut.
fn clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// What a Lead is told when it starts or rotates: its slice of the plan, never
/// the whole project. Sent down; the wire form is the same on a paired peer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LeadContextPacket {
    pub lead_item_id: String,
    pub goal: String,
    /// The subtree the Lead's path lease covers; its Workers' paths must sit inside.
    pub owned_paths: Vec<String>,
    pub req_ids: Vec<String>,
    /// Budget carved from the Manager's; the Lead carves its Workers' from this.
    pub budget: crate::ItemBudget,
    /// Free text from the Manager (decisions, contracts the slice depends on).
    /// History, not instructions: the directive list governs.
    pub brief: String,
    /// The directive set revision the packet was cut against. The hosting
    /// engine resolves it and waits for it to sync rather than using another
    /// revision (IS-T2). Absent when the project has no directives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directive_revision_id: Option<String>,
}

impl LeadContextPacket {
    /// The packet as the Lead reads it, cut so it never exceeds
    /// [`MAX_LEAD_CONTEXT_TOKENS`]. Only the free-text brief is ever cut.
    pub fn render(&self) -> String {
        let head = format!(
            "[Lead context for work item {}]\nGoal: {}\nOwned paths: {}\nRequirements: {}\nBudget: {} tokens, {} turns\n",
            self.lead_item_id,
            self.goal,
            self.owned_paths.join(", "),
            self.req_ids.join(", "),
            self.budget.max_tokens.map_or("unspecified".into(), |n| n.to_string()),
            self.budget.max_turns.map_or("unspecified".into(), |n| n.to_string()),
        );
        let cap = MAX_LEAD_CONTEXT_TOKENS as usize * 4;
        let head_len = head.len();
        let room = cap.saturating_sub(head.len() + "Brief: ".len());
        let head = match &self.directive_revision_id {
            Some(revision) => format!("{head}Directive revision: {revision}\n"),
            None => head,
        };
        let room = room.saturating_sub(head.len() - head_len);
        let out = format!("{head}Brief: {}", clip(&self.brief, room));
        clip(&out, cap)
    }
}

/// How a Lead's subtree stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LeadDigestStatus {
    #[default]
    InProgress,
    Blocked,
    Done,
    /// A status a newer peer sent that this build does not know. Declared
    /// last because `#[serde(other)]` must sit on the last variant.
    #[serde(other)]
    Unknown,
}

/// The only thing a Manager hears from a Lead's subtree. Built by the engine
/// from the Lead's report; leaf Workers' events never reach the Manager.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LeadDigest {
    pub lead_item_id: String,
    pub lead_chat_id: String,
    pub status: LeadDigestStatus,
    pub summary: String,
    pub blockers: Vec<String>,
    pub prs: Vec<String>,
    /// The role that sent it. `None` (and absent on the wire) for a Lead's
    /// digest, so a Lead digest is byte-identical to before; a project role
    /// (Manager or Coordinator) sets it when its digest goes to the Space
    /// Manager, which reads `lead_item_id` as the project item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_role: Option<StandingRoleKind>,
}

impl LeadDigest {
    /// A digest of a Lead's free-text report: its first lines, cut to fit.
    pub fn from_report(lead_item_id: &str, lead_chat_id: &str, report: &str) -> Self {
        Self {
            lead_item_id: lead_item_id.to_owned(),
            lead_chat_id: lead_chat_id.to_owned(),
            summary: report.trim().to_owned(),
            ..Self::default()
        }
        .bounded()
    }

    /// The digest as the Manager reads it, within [`MAX_LEAD_DIGEST_TOKENS`].
    pub fn render(&self) -> String {
        let mut out = format!("{} status: {:?}\n{}", self.header(), self.status, self.summary);
        for blocker in &self.blockers {
            out.push_str("\nBlocker: ");
            out.push_str(blocker);
        }
        for pr in &self.prs {
            out.push_str("\nPR: ");
            out.push_str(pr);
        }
        out
    }

    /// The bracketed first part of the rendered digest, which names its sender.
    pub fn header(&self) -> String {
        match self.from_role {
            Some(kind) if kind != StandingRoleKind::Lead => format!(
                "[Project digest, {}, project {}, chat {}]",
                kind.as_str(),
                self.lead_item_id,
                self.lead_chat_id
            ),
            _ => format!("[Lead digest, item {}, chat {}]", self.lead_item_id, self.lead_chat_id),
        }
    }

    /// This digest with its summary, blockers and PRs trimmed until the
    /// rendered text fits [`MAX_LEAD_DIGEST_TOKENS`]. Lists are cut first.
    pub fn bounded(mut self) -> Self {
        let cap = MAX_LEAD_DIGEST_TOKENS as usize * 4;
        self.blockers.iter_mut().for_each(|b| *b = clip(b, 200));
        self.prs.iter_mut().for_each(|p| *p = clip(p, 120));
        self.blockers.truncate(3);
        self.prs.truncate(3);
        while self.render().len() > cap && (!self.blockers.is_empty() || !self.prs.is_empty()) {
            if self.blockers.pop().is_none() {
                self.prs.pop();
            }
        }
        let overflow = self.render().len().saturating_sub(cap);
        if overflow > 0 {
            self.summary = clip(&self.summary, self.summary.len().saturating_sub(overflow));
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str, successor: Option<&str>) -> crate::Chat {
        let mut value = serde_json::json!({
            "id": id, "deviceId": "dev", "archived": false,
            "createdAt": "2026-01-01T00:00:00Z",
        });
        if let Some(next) = successor {
            value["standingRoleSuccessor"] = serde_json::json!(next);
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn snapshot_decode_keeps_a_coordinator_and_skips_an_unknown_kind() {
        // An older peer lacks Coordinator, so it takes the unknown-kind path
        // that is exercised here with a kind no build knows.
        let row = |role: &str| serde_json::json!({
            "id": format!("{role}:i"), "role": role, "scopeItemId": "i",
            "currentChatId": "c", "chain": ["c"], "fallbackChain": [], "state": "idle",
        });
        let rows = serde_json::json!([row("coordinator"), row("from-the-future"), row("lead")]);
        let roles = deserialize_snapshot_roles(rows).unwrap();
        assert_eq!(
            roles.iter().map(|r| r.role).collect::<Vec<_>>(),
            [StandingRoleKind::Coordinator, StandingRoleKind::Lead]
        );
        assert!(serde_json::from_value::<StandingRoleKind>(serde_json::json!("from-the-future")).is_err());
    }

    #[test]
    fn reviewer_and_verifier_are_additive_leaf_check_roles() {
        use StandingRoleKind::*;
        for (kind, name) in [(Reviewer, "reviewer"), (Verifier, "verifier")] {
            assert_eq!(kind.as_str(), name);
            assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(name));
            assert_eq!(serde_json::from_value::<StandingRoleKind>(serde_json::json!(name)).unwrap(), kind);
            assert!(kind.is_check_role() && kind.is_leaf_role());
        }
        assert!(Coordinator.is_leaf_role() && !Coordinator.is_check_role());
        for kind in [Manager, Lead, Assistant, SpaceManager] {
            assert!(!kind.is_leaf_role() && !kind.is_check_role());
        }
        assert_eq!(standing_role_id(Reviewer, "i"), "reviewer:i");
        assert!(crate::capabilities::CURRENT.contains(&crate::capabilities::REVIEW_ROLES_V1));
        // An older peer decoding a snapshot skips the kinds it does not know,
        // as this build skips a kind from a newer one.
        let row = |role: &str| serde_json::json!({
            "id": format!("{role}:i"), "role": role, "scopeItemId": "i",
            "currentChatId": "c", "chain": ["c"], "fallbackChain": [], "state": "idle",
        });
        let roles = deserialize_snapshot_roles(serde_json::json!([row("reviewer"), row("verifier"), row("later-kind")])).unwrap();
        assert_eq!(roles.iter().map(|r| r.role).collect::<Vec<_>>(), [Reviewer, Verifier]);
        assert!(reviewer_role_instructions().contains("Never commit"));
        assert!(verifier_role_instructions().contains("admission"));
        for text in [reviewer_role_instructions(), verifier_role_instructions()] {
            assert!(text.contains("work_outline_set_status") && text.contains("report_to_parent"));
        }
    }

    #[test]
    fn the_coordinator_role_is_gated_by_its_capability() {
        assert_eq!(StandingRoleKind::Coordinator.as_str(), "coordinator");
        assert!(crate::capabilities::CURRENT.contains(&crate::capabilities::COORDINATOR_ROLE_V1));
    }

    #[test]
    fn role_id_is_per_kind_and_scope() {
        assert_eq!(
            standing_role_id(StandingRoleKind::Manager, "p1"),
            "manager:p1"
        );
        assert_ne!(
            standing_role_id(StandingRoleKind::Manager, "p1"),
            standing_role_id(StandingRoleKind::Assistant, "p1")
        );
    }

    #[test]
    fn resolve_current_follows_the_chain_and_survives_cycles() {
        let chats = [chat("a", Some("b")), chat("b", Some("c")), chat("c", None)];
        assert_eq!(StandingRole::resolve_current(&chats, "a"), "c");
        assert_eq!(StandingRole::resolve_current(&chats, "c"), "c");
        assert_eq!(StandingRole::resolve_current(&chats, "unknown"), "unknown");
        let cyclic = [chat("x", Some("y")), chat("y", Some("x"))];
        assert_eq!(StandingRole::resolve_current(&cyclic, "x"), "x");
        let dangling = [chat("d", Some("gone"))];
        assert_eq!(StandingRole::resolve_current(&dangling, "d"), "d");
    }

    #[test]
    fn manager_instructions_name_the_worker_model_and_forbid_blocking() {
        let text = manager_role_instructions(&default_manager_worker_model());
        assert!(text.contains("claude-sonnet-5-5"), "{text}");
        assert!(text.contains("wait: true"));
        assert!(text.contains("work_outline_create_child"));
        assert!(text.contains("create_chat"));
        assert!(text.contains("Required Action"));
        assert!(text.contains(manager_status_record_rule()));
        assert!(text.contains("Updated:"));
        for section in crate::MANAGER_STATUS_SECTIONS {
            assert!(text.contains(section), "{section}");
        }
        assert!(text.chars().count() < crate::limits::MAX_INSTRUCTION_TEXT_CHARS);
    }

    #[test]
    fn predecessors_exclude_the_current_chat() {
        let role = StandingRole {
            id: "manager:p".into(),
            role: StandingRoleKind::Manager,
            scope_item_id: "p".into(),
            current_chat_id: Some("c".into()),
            chain: vec!["a".into(), "b".into(), "c".into()],
            fallback_chain: Vec::new(),
            state: StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        };
        assert_eq!(role.predecessors(), ["a", "b"]);
    }

    #[test]
    fn a_lead_digest_and_context_packet_never_exceed_their_caps() {
        let long = "word ".repeat(5_000);
        let digest = LeadDigest {
            blockers: vec![long.clone(); 9],
            prs: vec![long.clone(); 9],
            summary: long.clone(),
            ..LeadDigest::default()
        }
        .bounded();
        assert!(approx_tokens(&digest.render()) <= MAX_LEAD_DIGEST_TOKENS);
        assert!(LeadDigest::from_report("i", "c", &long).render().len() <= 1400);
        let short = LeadDigest::from_report("i", "c", "done");
        assert!(short.render().ends_with("done"));
        let packet = LeadContextPacket { brief: long.repeat(20), ..LeadContextPacket::default() };
        assert!(approx_tokens(&packet.render()) <= MAX_LEAD_CONTEXT_TOKENS);
        assert!(clip("héllo wörld", 4).is_char_boundary(clip("héllo wörld", 4).len()));
    }

    #[test]
    fn lead_wire_types_tolerate_missing_fields() {
        let digest: LeadDigest = serde_json::from_str(r#"{"leadItemId":"i"}"#).unwrap();
        assert_eq!(digest.status, LeadDigestStatus::InProgress);
        let packet: LeadContextPacket = serde_json::from_str("{}").unwrap();
        assert!(packet.owned_paths.is_empty());
        assert_eq!(packet.directive_revision_id, None);
    }

    #[test]
    fn a_lead_packet_names_its_directive_revision_on_one_line() {
        let plain = LeadContextPacket { brief: "b".into(), ..LeadContextPacket::default() };
        assert!(!plain.render().contains("Directive revision"));
        assert!(serde_json::to_value(&plain).unwrap().get("directiveRevisionId").is_none());
        let pinned = LeadContextPacket {
            brief: "b".into(),
            directive_revision_id: Some("rev-1".into()),
            ..LeadContextPacket::default()
        };
        assert_eq!(pinned.render().matches("Directive revision: rev-1\n").count(), 1);
        let json = serde_json::to_value(&pinned).unwrap();
        assert_eq!(json["directiveRevisionId"], "rev-1");
        assert_eq!(serde_json::from_value::<LeadContextPacket>(json).unwrap(), pinned);
        // The cap still holds with the extra line.
        let long = LeadContextPacket {
            brief: "word ".repeat(5000),
            directive_revision_id: Some("rev-1".into()),
            ..LeadContextPacket::default()
        };
        assert!(approx_tokens(&long.render()) <= MAX_LEAD_CONTEXT_TOKENS);
    }
}

#[cfg(test)]
mod peer_compat_tests {
    use super::*;

    #[test]
    fn a_digest_status_from_a_newer_peer_reads_as_unknown_not_an_error() {
        let digest: LeadDigest = serde_json::from_str(r#"{"leadItemId":"i","status":"someFutureStatus"}"#).unwrap();
        assert_eq!(digest.status, LeadDigestStatus::Unknown);
        let done: LeadDigest = serde_json::from_str(r#"{"status":"done"}"#).unwrap();
        assert_eq!(done.status, LeadDigestStatus::Done);
    }

    #[test]
    fn a_report_from_a_peer_without_the_lead_field_still_reads() {
        let old = r#"{"id":"r","chatId":"c","parentChatId":"p","text":"t","createdAtMs":1}"#;
        let item: crate::peer_link::PeerReportItem = serde_json::from_str(old).unwrap();
        assert_eq!(item.lead_item_id, None);
        let json = serde_json::to_string(&item).unwrap();
        assert!(!json.contains("leadItemId"), "an old receiver sees no new field: {json}");
    }

    #[test]
    fn space_manager_instruction_text_snapshot() {
        // REQ-48. A change here is a change to what every Space Manager reads:
        // update the snapshot file deliberately.
        assert_eq!(space_manager_role_instructions(), include_str!("snapshots/space_manager_role_instructions.txt"));
        let text = space_manager_role_instructions();
        assert!(text.chars().count() < crate::limits::MAX_INSTRUCTION_TEXT_CHARS / 2, "leave room for the Space root's own instructions");
        for duty in ["Report:", "Tidy", "Coordinate:", "14 days", "more than 10 items", "never do project work"] {
            assert!(text.contains(duty), "{duty}");
        }
    }

    #[test]
    fn the_space_manager_entry_leads_the_space_root_scope() {
        let own = crate::InstructionRevisionEntry {
            instruction_id: "root-1".into(),
            source_kind: crate::InstructionSourceKind::SpaceRoot,
            scope_id: "space".into(),
            scope_title: crate::SPACE_ROOT_SCOPE_TITLE.into(),
            text: "Version every release.".into(),
            order: 0,
            provenance: crate::InstructionProvenance::default(),
        };
        let stacked = stack_space_manager_role_entry("space", vec![own]);
        assert_eq!(stacked[0].instruction_id, SPACE_MANAGER_ROLE_INSTRUCTION_ID);
        assert_eq!(stacked.iter().map(|e| e.order).collect::<Vec<_>>(), vec![0, 1]);
        let envelope = crate::render_instruction_envelope(1, &stacked).unwrap();
        // One scope label: the built-in text and the Space's own share it.
        assert_eq!(envelope.matches("[Space root]").count(), 1);
        assert!(envelope.contains("1. You are this Space's Space Manager."));
        assert!(envelope.contains("2. Version every release."));
    }

    #[test]
    fn a_project_digest_names_its_role_and_a_lead_digest_is_unchanged() {
        let lead = LeadDigest::from_report("item", "chat", "all green");
        assert_eq!(lead.render(), "[Lead digest, item item, chat chat] status: InProgress\nall green");
        assert!(!serde_json::to_string(&lead).unwrap().contains("fromRole"));
        let project = LeadDigest { from_role: Some(StandingRoleKind::Manager), ..lead };
        assert!(project.render().starts_with("[Project digest, manager, project item, chat chat] status: InProgress"));
        let back: LeadDigest = serde_json::from_str(&serde_json::to_string(&project).unwrap()).unwrap();
        assert_eq!(back.from_role, Some(StandingRoleKind::Manager));
    }
}
