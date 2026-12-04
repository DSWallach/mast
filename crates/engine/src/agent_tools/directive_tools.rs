//! `directive_propose` / `directive_list` / `directive_record_copy`: the
//! directive ledger's agent tools (IS-T1, `docs/internal/directives.md`).
//!
//! Agents propose; only the user approves. Kinds are focus, task, override
//! and decision (`rule` and `preference` are no longer proposed); an
//! override names what it `overrides`. A proposal citing the user's own
//! message in the caller's chat (`sourceMessageId`) is verified here against
//! the transcript: a user-role entry the human typed (not a relay or a Mast
//! system message) whose text contains the excerpt, and is approved at once.
//! Anything else is stored as the agent's own proposal: in force at the
//! lowest weight until the user approves it (an override has no effect until
//! then), and the reply says why (`sourceRejected`). A proposal that
//! conflicts with current directives or instructions is not recorded until
//! the caller names what it `supersedes` or says it `coexists`.
//!
//! Routing (T16): a Manager records a directive about one sub-project's work
//! in that sub-project's set with `target`, keeps one about managing
//! managers in its own set with `keepHere` + `routingReason`, and proposes
//! moving an existing one with `directive_route_propose`. An upper Manager's
//! proposal with neither may come back `needsRouting` with a hint.

use std::collections::BTreeSet;

use chrono::Utc;
use mast_proto::directives::{
    DirectiveScopeKind, DirectiveStatus, ProposeDirectiveRouteParams, in_project_set,
    DirectiveCopyKind, DirectiveExpiry, DirectiveKind, DirectiveLifetime, DirectiveLifetimeLevel, DirectiveOverrides,
    DirectiveScope, LapseBasis, SetDirectiveLifetimeParams, check_lifetime_ms, format_duration_ms,
    DirectiveSource, DirectiveView, DirectiveWeight, LEDGER_VERSION_2, ProposeDirectiveParams, RecordDirectiveCopyParams, contains_excerpt,
    find_directive, limits, roles as directive_roles, text_hash,
};
use mast_proto::work_outline::derive_id;
use mast_proto::WorkOutlineMutation;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AgentToolError, AgentToolsService, CallContext, non_empty, parse_args};
use crate::directives::conflicts::{find_conflicts, substantiates};
use crate::directives::ledger::{applies_to, conflict_candidates, matches_status};
use crate::directives::routing::{self as routing, ITEM_LINK_PREFIX, short};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProposeArgs {
    text: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    /// `project` (default), `item`, or `spaceRoot`.
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    source_message_id: Option<String>,
    #[serde(default)]
    source_excerpt: Option<String>,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(default)]
    coexists: bool,
    #[serde(default)]
    expires_when: Option<DirectiveExpiry>,
    #[serde(default)]
    rationale: Option<String>,
    /// `override` only: `{instructionId}` or `{quote, scope?}`.
    #[serde(default)]
    overrides: Option<OverridesArg>,
    /// T16: a work item below the caller's project (Managers only).
    #[serde(default)]
    target: Option<TargetArg>,
    /// T16: keep the directive in the caller's own set.
    #[serde(default)]
    keep_here: bool,
    #[serde(default)]
    routing_reason: Option<String>,
}

/// A work item: a link, an id or an 8-hex short id, or `{workItemId}`.
#[derive(Deserialize)]
#[serde(untagged)]
enum TargetArg {
    Text(String),
    Object {
        #[serde(rename = "workItemId")]
        work_item_id: String,
    },
}

impl TargetArg {
    fn reference(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Object { work_item_id } => work_item_id,
        }
        .trim()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteArgs {
    directive: String,
    target: TargetArg,
    reason: String,
}

/// What an override overrides: one instruction by id, or quoted instruction
/// text in a scope (`project`, `item` or `spaceRoot`; default: the
/// directive's own scope).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverridesArg {
    #[serde(default)]
    instruction_id: Option<String>,
    #[serde(default)]
    quote: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListArgs {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    work_item_id: Option<String>,
    /// T16 (Managers): add the sub-projects' sets, grouped by project.
    #[serde(default)]
    include_routed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordCopyArgs {
    directive_id: String,
    kind: DirectiveCopyKind,
    locator: String,
    #[serde(default)]
    hash: Option<String>,
}

/// Parse a scope name (`project`, `item`, `spaceRoot`) for the caller.
fn scope_named(context: &CallContext, name: Option<&str>, field: &str) -> Result<DirectiveScope, AgentToolError> {
    let space_id = &context.grant.space_id;
    let item = context.current_item_id();
    match name.map(str::trim).unwrap_or("project") {
        "spaceRoot" => Ok(DirectiveScope::space_root()),
        "item" => Ok(DirectiveScope::work_item(item.ok_or_else(|| {
            AgentToolError::invalid(format!("{field} item needs your chat to have a work item"))
        })?)),
        "project" | "" => Ok(match &item {
            Some(item) => {
                let (_, project) = context.workspace.item_ancestry(space_id, item);
                DirectiveScope::work_item(project.unwrap_or_else(|| item.clone()))
            }
            None => DirectiveScope::space_root(),
        }),
        other => Err(AgentToolError::invalid(format!(
            "{field} must be project, item or spaceRoot, not {other:?}"
        ))),
    }
}

/// The first `max` characters of `text` with whitespace collapsed.
fn excerpt_of(text: &str, max: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

fn resolve_reference<'a>(views: &'a [DirectiveView], reference: &str) -> Result<&'a DirectiveView, AgentToolError> {
    find_directive(views, reference).map_err(|ids| {
        if ids.is_empty() {
            AgentToolError::invalid(format!(
                "{reference} is not a directive in this Space (directive_list shows ids and labels)"
            ))
        } else {
            AgentToolError::invalid(format!("{reference} is ambiguous; use one of {}", ids.join(", ")))
        }
    })
}

fn labels(views: &[DirectiveView], ids: &[String]) -> Vec<String> {
    ids.iter()
        .map(|id| views.iter().find(|v| v.id == *id).map_or_else(|| id.clone(), |v| v.label.clone()))
        .collect()
}

/// `Err` when a cited directive would widen what the user said: a Space-root
/// directive from a chat that has a work item, or one that replaces a rule
/// whose scope is not at or above its own.
fn widening(
    context: &CallContext,
    views: &[DirectiveView],
    scope: &DirectiveScope,
    supersedes: &[String],
) -> Result<(), String> {
    let space = &context.grant.space_id;
    let own_ancestry = match (&scope.scope, &scope.work_item_id) {
        (mast_proto::directives::DirectiveScopeKind::SpaceRoot, _) => {
            if context.current_item_id().is_some() {
                return Err("a Space-root scope widens the cited words beyond this chat's work".into());
            }
            None
        }
        (_, Some(item)) => Some(context.workspace.item_ancestry(space, item).0),
        _ => None,
    };
    for target in views.iter().filter(|v| supersedes.contains(&v.id)) {
        let covered = match (&target.scope.scope, &target.scope.work_item_id, &own_ancestry) {
            (mast_proto::directives::DirectiveScopeKind::SpaceRoot, _, _) => true,
            (_, Some(item), Some(ancestry)) => ancestry.contains(item),
            _ => false,
        };
        if !covered {
            return Err(format!("replacing {} would widen it beyond its scope", target.label));
        }
    }
    Ok(())
}

/// The compact form agents read.
/// The item a directive resolves its lifetime against (T15 R2): its scope
/// item, else its project item, else none (the Space).
fn lifetime_item(view: &DirectiveView) -> Option<&str> {
    match (&view.scope.scope, &view.scope.work_item_id) {
        (mast_proto::directives::DirectiveScopeKind::WorkItem, Some(item)) => Some(item.as_str()),
        _ => view.project_item_id.as_deref(),
    }
}

/// The lapse fields of a list entry in force (T15): `lapse` (at,
/// itemCompleted or commitLanded), `lapsesAt`, `lapseBasis` and, for a row
/// on the lifetime, `lapseSource` (builtin, global, space or item:<id>).
fn add_lapse(entry: &mut Value, view: &DirectiveView, lifetime: &dyn Fn(&DirectiveView) -> DirectiveLifetime) {
    if !view.in_force() {
        return;
    }
    let Some(kind) = view.lapse_kind() else { return };
    entry["lapse"] = json!(kind);
    if let Some(at) = view.lapses_at() {
        entry["lapsesAt"] = json!(at);
    }
    match &view.lapse_basis {
        Some(basis @ LapseBasis::Default { .. }) if view.kind != DirectiveKind::Override => {
            entry["lapseBasis"] = json!(basis.as_str());
            let lifetime = lifetime(view);
            entry["lapseSource"] = json!(lifetime.source.label());
            entry["lifetime"] = json!(format_duration_ms(lifetime.ms));
        }
        Some(basis) => entry["lapseBasis"] = json!(basis.as_str()),
        None => {}
    }
}

fn entry(view: &DirectiveView, views: &[DirectiveView]) -> Value {
    let mut entry = json!({
        "id": view.id,
        "label": view.label,
        "kind": view.kind.as_str(),
        "text": view.text,
        "source": view.source.kind_str(),
    });
    if !view.topic.is_empty() {
        entry["topic"] = json!(view.topic);
    }
    if view.provisional {
        entry["provisional"] = json!(true);
    }
    if view.ledger_version >= LEDGER_VERSION_2 && view.in_force() {
        entry["approved"] = json!(view.approved);
        entry["weight"] = json!(view.weight.as_str());
    }
    if let Some(overrides) = &view.overrides {
        entry["overrides"] = json!(overrides);
    }
    if !view.supersedes.is_empty() {
        entry["supersedes"] = json!(labels(views, &view.supersedes));
    }
    match &view.status {
        mast_proto::directives::DirectiveStatus::Superseded { by, .. } => {
            entry["supersededBy"] = json!(labels(views, by));
        }
        mast_proto::directives::DirectiveStatus::Expired { reason } => {
            entry["expired"] = json!(reason);
        }
        _ => {}
    }
    if let Some(expiry) = &view.expires_when {
        entry["expiresWhen"] = json!(expiry);
    }
    if let Some(step) = view.routed_by.last() {
        entry["routedFrom"] = json!(step.from_project_item_id.as_deref().map_or_else(
            || "Space root".to_owned(),
            |p| format!("{ITEM_LINK_PREFIX}{p}")
        ));
    }
    if let Some(reason) = &view.routing_reason {
        entry["routingReason"] = json!(reason);
    }
    if let Some(proposal) = view.open_route_proposal() {
        entry["routeProposal"] = json!({
            "target": format!("{ITEM_LINK_PREFIX}{}", proposal.target_work_item_id),
            "reason": proposal.reason,
        });
    }
    entry
}

/// The upper Manager's project: the project `context`'s chat holds the
/// Manager role of, when it has sub-projects below it.
struct UpperManager {
    project: String,
    subtree: Vec<mast_doc::SubtreeItem>,
}

fn upper_manager(context: &CallContext) -> Option<UpperManager> {
    let role = context
        .workspace
        .standing_role_of_chat(&context.grant.chat_id)
        .filter(|role| role.role == mast_proto::StandingRoleKind::Manager)?;
    let subtree = context.workspace.subtree_items(&context.grant.space_id, &role.scope_item_id);
    subtree.iter().any(|item| item.is_project).then_some(UpperManager { project: role.scope_item_id, subtree })
}

/// Resolve a `target` for the caller: a link, a full id, or an 8-hex short
/// id of an item below the project it manages. `Err` when it names nothing,
/// or the caller is not the Manager of a project strictly above it.
fn resolve_target(context: &CallContext, target: &TargetArg) -> Result<String, AgentToolError> {
    let space = &context.grant.space_id;
    let chat = &context.grant.chat_id;
    let reference = target.reference().strip_prefix(ITEM_LINK_PREFIX).unwrap_or(target.reference()).trim();
    if reference.is_empty() {
        return Err(AgentToolError::invalid("target is empty"));
    }
    let forbidden = || {
        AgentToolError::refused(
            super::AgentToolErrorCode::Forbidden,
            "Only the Manager of a project above the target routes directives there (down the tree only); a sub-project's Manager asks the upper Manager",
        )
    };
    let id = if context.workspace.item_ancestry(space, reference).0.is_empty() {
        let role = context
            .workspace
            .standing_role_of_chat(chat)
            .filter(|role| role.role == mast_proto::StandingRoleKind::Manager)
            .ok_or_else(forbidden)?;
        let subtree = context.workspace.subtree_items(space, &role.scope_item_id);
        routing::resolve_in(&subtree, reference)
            .map(|item| item.id.clone())
            .ok_or_else(|| {
                AgentToolError::invalid(format!(
                    "target {reference:?} is not one item below your project (use its link or full id)"
                ))
            })?
    } else {
        reference.to_owned()
    };
    context.workspace.routing_manager_scope(chat, space, &id).ok_or_else(forbidden)?;
    Ok(id)
}

impl AgentToolsService {
    /// Verify that `message_id` is a message the user typed in `caller`'s
    /// own chat, containing `excerpt` when one is given. `Ok` carries the
    /// source and the user's words that must state the directive (the quote,
    /// else the whole message). `Err` says why not.
    fn verify_cited_message(
        &self,
        caller: &str,
        message_id: &str,
        excerpt: Option<&str>,
    ) -> Result<(DirectiveSource, String), String> {
        let doc_host = self.doc_host.as_ref().ok_or("this device cannot read the chat to verify the message")?;
        let entries = doc_host
            .open(caller)
            .map_err(|e| e.to_string())?
            .doc()
            .read_entries()
            .map_err(|e| e.to_string())?;
        let entry = entries
            .iter()
            .find(|e| e.id == message_id)
            .ok_or("sourceMessageId is not a message in this chat (read_chat on yourself lists ids)")?;
        if !matches!(entry.role, mast_doc::MessageRole::User) {
            return Err("sourceMessageId is not a user message; only a message the user typed counts".into());
        }
        let text = entry
            .parts
            .iter()
            .filter_map(|part| match part {
                mast_doc::MessagePart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = text.trim();
        if text.is_empty() {
            return Err("the cited message has no text".into());
        }
        if mast_proto::is_relayed_or_system_message(text)
            || mast_proto::message_source::classify(text).0 != mast_proto::message_source::MessageSource::Human
        {
            return Err("the cited message was relayed by an agent or Mast, not typed by the user".into());
        }
        let quoted = excerpt.map(str::trim).filter(|e| !e.is_empty());
        let excerpt = match quoted {
            Some(quoted) if !contains_excerpt(text, quoted) => {
                return Err("sourceExcerpt is not in the cited message".into());
            }
            Some(quoted) => excerpt_of(quoted, limits::MAX_EXCERPT_CHARS),
            None => excerpt_of(text, limits::MAX_EXCERPT_CHARS),
        };
        let evidence = quoted.unwrap_or(text).to_owned();
        Ok((
            DirectiveSource::UserMessage {
                chat_id: caller.to_owned(),
                message_id: message_id.to_owned(),
                excerpt,
                content_hash: text_hash(text),
            },
            evidence,
        ))
    }

    pub(super) fn directive_propose(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: ProposeArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        let space_id = context.grant.space_id.clone();
        if args.text.trim().is_empty() {
            return Err(AgentToolError::invalid("text is empty"));
        }
        let kind = match args.kind.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            None => DirectiveKind::Decision,
            Some(name) => DirectiveKind::parse_proposable(name).ok_or_else(|| {
                let legacy = matches!(name, "rule" | "preference");
                AgentToolError::invalid(if legacy {
                    format!(
                        "kind {name:?} is no longer proposed: use focus (the immediate focus), task (an ongoing task), override (temporarily overrides one instruction) or decision"
                    )
                } else {
                    format!("kind must be focus, task, override or decision, not {name:?}")
                })
            })?,
        };
        let target = match &args.target {
            Some(target) => Some(resolve_target(context, target)?),
            None => None,
        };
        let routing_reason = non_empty(args.routing_reason.clone()).map(|r| r.trim().to_owned());
        if args.keep_here && target.is_some() {
            return Err(AgentToolError::invalid("pass target or keepHere, not both"));
        }
        if args.keep_here && routing_reason.is_none() {
            return Err(AgentToolError::invalid(
                "keepHere needs routingReason: one line on how the directive is about managing managers",
            ));
        }
        let scope = match &target {
            None => scope_named(context, args.scope.as_deref(), "scope")?,
            // R3: the scope reads relative to the target.
            Some(target) => match args.scope.as_deref().map(str::trim).unwrap_or("project") {
                "item" => DirectiveScope::work_item(target),
                "project" | "" => {
                    let (_, project) = context.workspace.item_ancestry(&context.grant.space_id, target);
                    let own = context.workspace.manager_scope_item_of_chat(&context.grant.chat_id);
                    // A plain item right below the Manager's project has no
                    // project set of its own below it: the item is the target.
                    match project.filter(|p| Some(p) != own.as_ref()) {
                        Some(project) => DirectiveScope::work_item(project),
                        None => DirectiveScope::work_item(target),
                    }
                }
                "spaceRoot" => {
                    return Err(AgentToolError::invalid("a target cannot take scope spaceRoot; drop target for a Space-root directive"));
                }
                other => {
                    return Err(AgentToolError::invalid(format!("scope must be project, item or spaceRoot, not {other:?}")));
                }
            },
        };
        let overrides = match (kind, args.overrides) {
            (DirectiveKind::Override, None) => {
                return Err(AgentToolError::invalid(
                    "an override needs overrides: {instructionId} or {quote, scope?} naming the instruction it overrides",
                ));
            }
            (DirectiveKind::Override, Some(target)) => {
                Some(match (non_empty(target.instruction_id), non_empty(target.quote)) {
                    (Some(id), None) => DirectiveOverrides::Instruction { instruction_id: id.trim().to_owned() },
                    (None, Some(quote)) => DirectiveOverrides::Text {
                        scope: match target.scope.as_deref() {
                            Some(name) => scope_named(context, Some(name), "overrides.scope")?,
                            None => scope.clone(),
                        },
                        quote: quote.trim().to_owned(),
                    },
                    _ => {
                        return Err(AgentToolError::invalid(
                            "overrides takes exactly one of instructionId or quote",
                        ));
                    }
                })
            }
            (_, Some(_)) => return Err(AgentToolError::invalid("only kind override takes overrides")),
            (_, None) => None,
        };
        let topic = args.topic.unwrap_or_default().trim().to_lowercase();
        let views = context.workspace.directive_views(&space_id, Utc::now().timestamp_millis());
        let mut supersedes: Vec<String> = Vec::new();
        for reference in &args.supersedes {
            let id = resolve_reference(&views, reference)?.id.clone();
            if !supersedes.contains(&id) {
                supersedes.push(id);
            }
        }
        let mut cited_text: Option<String> = None;
        let (source, source_rejected) = match non_empty(args.source_message_id) {
            None => (None, None),
            Some(message_id) => match self.verify_cited_message(
                &context.grant.chat_id,
                message_id.trim(),
                args.source_excerpt.as_deref(),
            ) {
                Ok((source, evidence)) => {
                    cited_text = Some(evidence.clone());
                    match substantiates(&evidence, &args.text)
                        .map_err(str::to_owned)
                        .and_then(|()| widening(context, &views, &scope, &supersedes))
                    {
                        Ok(()) => (Some(source), None),
                        Err(reason) => (None, Some(format!("{reason}; the user approves it in the batched review"))),
                    }
                }
                Err(reason) => (None, Some(reason)),
            },
        };

        let id = derive_id(&operation_id, directive_roles::DIRECTIVE);
        let replay = views.iter().any(|v| v.id == id);
        let upper = upper_manager(context);
        // R4: an upper Manager's proposal with neither target nor keepHere
        // gets a routing hint when there is one; nothing is recorded.
        if let Some(upper) = &upper
            && !replay
            && target.is_none()
            && !args.keep_here
            && scope.scope == DirectiveScopeKind::WorkItem
            && scope.work_item_id.as_deref() == Some(upper.project.as_str())
        {
            let mut texts = vec![args.text.as_str()];
            if let Some(cited) = &cited_text {
                texts.push(cited);
            }
            if let Some(hint) = routing::hint(&upper.subtree, &views, &texts, &topic) {
                return Ok(json!({
                    "status": "needsRouting",
                    "candidate": {
                        "target": hint.link(),
                        "title": hint.title,
                        "reason": hint.reason,
                        "hintSource": hint.source.as_str(),
                    },
                    "note": "Nothing was recorded. This looks like one sub-project's work: call again with target (this candidate or another item below your project), or keepHere: true with a one-line routingReason if it is about managing managers.",
                }));
            }
        }
        // R9: keepHere only while the Manager's own set is small.
        if args.keep_here {
            let own = upper
                .as_ref()
                .map(|u| u.project.clone())
                .or_else(|| context.workspace.manager_scope_item_of_chat(&context.grant.chat_id));
            if let Some(own) = own.filter(|_| !replay) {
                let mut in_force: Vec<&DirectiveView> =
                    views.iter().filter(|v| v.in_force() && v.project_item_id.as_deref() == Some(own.as_str())).collect();
                if in_force.len() >= limits::KEEP_HERE_MAX_IN_FORCE {
                    in_force.sort_by_key(|v| v.created_at);
                    let oldest: Vec<&str> = in_force
                        .iter()
                        .filter(|v| v.kind == DirectiveKind::Decision)
                        .take(3)
                        .map(|v| v.label.as_str())
                        .collect();
                    return Err(AgentToolError::invalid(format!(
                        "Not recorded: your project's set already holds {} directives in force (keepHere stops at {}). Route this one with target, or propose routes or retirement for older ones first{}",
                        in_force.len(),
                        limits::KEEP_HERE_MAX_IN_FORCE,
                        if oldest.is_empty() { String::new() } else { format!(" (oldest decisions: {})", oldest.join(", ")) },
                    )));
                }
            }
        }
        // R8: a directive may not retire an upper project's directive that
        // is not about its project, unless the call routes it there.
        let new_project = scope
            .work_item_id
            .as_deref()
            .and_then(|item| context.workspace.item_ancestry(&space_id, item).1);
        if target.is_none()
            && !replay
            && let Some(project) = &new_project
        {
            let ancestry = context.workspace.item_ancestry(&space_id, project).0;
            let upper_rows: Vec<&str> = views
                .iter()
                .filter(|v| supersedes.contains(&v.id))
                .filter(|v| {
                    let Some(home) = v.project_item_id.as_deref() else { return false };
                    let above = home != project && ancestry.iter().skip(1).any(|id| id == home);
                    let about = v
                        .open_route_proposal()
                        .is_some_and(|p| p.target_project_item_id.as_deref() == Some(project.as_str()));
                    above && !about
                })
                .map(|v| v.label.as_str())
                .collect();
            if !upper_rows.is_empty() {
                return Ok(json!({
                    "status": "needsDecision",
                    "upperDirectives": upper_rows,
                    "options": [
                        "coexists (the more specific applies in your project): call again without those in supersedes, with coexists: true",
                        "ask the upper manager to route or retire them",
                    ],
                    "note": "Nothing was recorded. Those directives belong to an upper project's set; retiring them would remove them from every other sub-project too.",
                }));
            }
        }
        let mut exclude: BTreeSet<String> = supersedes.iter().cloned().collect();
        exclude.insert(id.clone());
        let instructions = self.work_outline.snapshot(&space_id).instructions;
        // R8: a routed proposal is compared with the target's project set
        // and the Space root, plus rows proposed for routing to it.
        let compared: Vec<DirectiveView> = match &target {
            None => views.clone(),
            Some(_) => views
                .iter()
                .filter(|v| {
                    in_project_set(v, new_project.as_deref())
                        || v.open_route_proposal().is_some_and(|p| {
                            p.target_project_item_id.is_some() && p.target_project_item_id == new_project
                        })
                })
                .cloned()
                .collect(),
        };
        let conflicts = find_conflicts(&args.text, &topic, &conflict_candidates(&compared, &instructions, &exclude));
        if !replay && !conflicts.is_empty() && supersedes.is_empty() && !args.coexists {
            return Ok(json!({
                "status": "needsDecision",
                "conflicts": conflicts,
                "note": "Nothing was recorded. Call again with supersedes (the ids or labels this replaces) or coexists: true. Ask the user when unsure.",
            }));
        }

        let mutation = WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
            space_id: Some(space_id.clone()),
            scope,
            kind,
            topic,
            text: args.text.trim().to_owned(),
            source,
            supersedes,
            expires_when: args.expires_when,
            rationale: non_empty(args.rationale),
            overrides,
            routing_reason: routing_reason.filter(|_| args.keep_here),
            operation_id,
        }));
        let reply = self.apply(context, &mutation)?;
        let id = reply
            .directive_id
            .ok_or_else(|| AgentToolError::invalid("The directive could not be read back"))?;
        let views = context.workspace.directive_views(&space_id, Utc::now().timestamp_millis());
        let view = views
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| AgentToolError::invalid("The directive could not be read back"))?;
        let note = match (view.in_force(), view.weight) {
            (true, DirectiveWeight::Override) => "In force now: overrides the instruction it names until it lapses.",
            (true, DirectiveWeight::Inert) => "Recorded unapproved: an override has NO effect until the user approves it.",
            (true, DirectiveWeight::Unapproved) => {
                "In force unapproved, at the lowest weight: it never displaces an instruction. The user approves it in the batched review."
            }
            (true, _) if view.provisional => "In force now (the user's own words); the user confirms the wording later.",
            (true, _) => "In force now and approved (the user's own words); the user can undo it until they look at it.",
            (false, _) => "Proposed, NOT in force until the user approves it.",
        };
        let mut result = json!({
            "directiveId": id,
            "label": view.label,
            "status": view.status.as_str(),
            "approved": view.approved,
            "weight": view.weight.as_str(),
            "provisional": view.provisional,
            "supersedes": labels(&views, &view.supersedes),
            "note": note,
        });
        if let Some(reason) = source_rejected {
            result["sourceRejected"] = json!(reason);
        }
        if !conflicts.is_empty() {
            result["conflicts"] = json!(conflicts);
        }
        if let Some(target) = &target {
            result["routedTo"] = json!(format!("{ITEM_LINK_PREFIX}{target}"));
        }
        Ok(result)
    }

    /// `directive_route_propose` (T16, R5): a Manager proposes moving an
    /// existing directive of its project's subtree into a sub-project's
    /// set. The directive stays in force where it is until the user answers.
    pub(super) fn directive_route_propose(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: RouteArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        if args.reason.trim().is_empty() {
            return Err(AgentToolError::invalid("reason is empty: one line on why it is about that sub-project"));
        }
        let target = resolve_target(context, &args.target)?;
        let space_id = &context.grant.space_id;
        let views = context.workspace.directive_views(space_id, Utc::now().timestamp_millis());
        let directive = resolve_reference(&views, &args.directive)?;
        let mutation = WorkOutlineMutation::ProposeDirectiveRoute(Box::new(ProposeDirectiveRouteParams {
            directive_id: directive.id.clone(),
            target_work_item_id: target.clone(),
            reason: args.reason.trim().to_owned(),
            operation_id,
        }));
        self.apply(context, &mutation)?;
        Ok(json!({
            "status": "routeProposed",
            "directiveId": directive.id,
            "label": directive.label,
            "target": format!("{ITEM_LINK_PREFIX}{target}"),
            "note": "Recorded as a route proposal. The directive stays in force where it is until David answers Move or Keep here on the Directive changes card.",
        }))
    }

    pub(super) fn directive_list(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: ListArgs = parse_args(arguments)?;
        let status = args.status.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("current");
        if !matches!(status, "current" | "retired" | "all") {
            return Err(AgentToolError::invalid(format!("status must be current, retired or all, not {status:?}")));
        }
        let space_id = &context.grant.space_id;
        // R10: the same set as the block: the item's project set (Space-root
        // rows and its project's rows), or for an item outside every
        // project, the rows on its ancestry.
        let item = non_empty(args.work_item_id).or_else(|| context.current_item_id());
        let set = match &item {
            Some(item) => {
                let (ancestry, project) = context.workspace.item_ancestry(space_id, item);
                if ancestry.is_empty() {
                    return Err(AgentToolError::invalid("workItemId is not an item in your Space"));
                }
                Some((ancestry, project))
            }
            None => None,
        };
        let upper = if args.include_routed {
            Some(upper_manager(context).ok_or_else(|| {
                AgentToolError::refused(
                    super::AgentToolErrorCode::Forbidden,
                    "includeRouted is for the Manager of a project with sub-projects",
                )
            })?)
        } else {
            None
        };
        let views = context.workspace.directive_views(space_id, Utc::now().timestamp_millis());
        let topic = args.topic.map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty());
        let relevant: Vec<&DirectiveView> = views
            .iter()
            .filter(|v| match &set {
                None => true,
                Some((_, Some(project))) => in_project_set(v, Some(project)),
                Some((ancestry, None)) => applies_to(v, ancestry),
            })
            .filter(|v| topic.as_deref().is_none_or(|t| v.topic == t))
            .collect();
        let lifetimes = std::cell::RefCell::new(std::collections::BTreeMap::<Option<String>, DirectiveLifetime>::new());
        let lifetime = |view: &DirectiveView| -> DirectiveLifetime {
            let item = lifetime_item(view).map(str::to_owned);
            lifetimes
                .borrow_mut()
                .entry(item.clone())
                .or_insert_with(|| context.workspace.directive_lifetime_levels(space_id, item.as_deref()).resolved)
                .clone()
        };
        let pick = |filter: &dyn Fn(&DirectiveView) -> bool| -> Vec<Value> {
            relevant
                .iter()
                .filter(|v| filter(v))
                .map(|v| {
                    let mut entry = entry(v, &views);
                    add_lapse(&mut entry, v, &lifetime);
                    entry
                })
                .collect()
        };
        let mut result = json!({
            "inForce": pick(&|v: &DirectiveView| v.in_force()),
            "proposedNotInForce": pick(&|v: &DirectiveView| v.status == mast_proto::directives::DirectiveStatus::Proposed),
        });
        if status == "current" {
            result["retiredCount"] = json!(relevant.iter().filter(|v| matches_status(v, Some("retired"))).count());
        } else {
            result["retired"] = json!(pick(&|v: &DirectiveView| matches_status(v, Some("retired"))));
        }
        if status == "all" {
            result["rejected"] = json!(pick(&|v: &DirectiveView| matches_status(v, Some("rejected"))));
        }
        if let Some(upper) = &upper {
            let groups: Vec<Value> = upper
                .subtree
                .iter()
                .filter(|item| item.is_project)
                .filter_map(|project| {
                    let rows: Vec<Value> = views
                        .iter()
                        .filter(|v| v.project_item_id.as_deref() == Some(project.id.as_str()))
                        .filter(|v| v.in_force() || v.status == DirectiveStatus::Proposed)
                        .filter(|v| topic.as_deref().is_none_or(|t| v.topic == t))
                        .map(|v| {
                            let mut entry = entry(v, &views);
                            add_lapse(&mut entry, v, &lifetime);
                            entry
                        })
                        .collect();
                    (!rows.is_empty()).then(|| {
                        json!({
                            "project": format!("{ITEM_LINK_PREFIX}{}", project.id),
                            "title": project.title,
                            "shortId": short(&project.id),
                            "directives": rows,
                        })
                    })
                })
                .collect();
            result["routed"] = json!(groups);
        }
        // R11: every role reads the lifetime here, including the catalogs
        // without `directive_lifetime_get`.
        result["lifetime"] = lifetime_reply(&context.workspace.directive_lifetime_levels(space_id, item.as_deref()));
        Ok(result)
    }

    /// `directive_lifetime_get`: the directive lifetime at each level for an
    /// item (default: the caller's) and what a new directive there gets.
    pub(super) fn directive_lifetime_get(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: LifetimeGetArgs = parse_args(arguments)?;
        let space_id = &context.grant.space_id;
        let item = non_empty(args.work_item_id).or_else(|| context.current_item_id());
        if let Some(item) = &item
            && context.workspace.item_ancestry(space_id, item).0.is_empty()
        {
            return Err(AgentToolError::invalid("workItemId is not an item in your Space"));
        }
        Ok(lifetime_reply(&context.workspace.directive_lifetime_levels(space_id, item.as_deref())))
    }

    /// `directive_lifetime_set` (D3): a Manager or Coordinator sets or
    /// clears the lifetime at one level, only on a message David typed in
    /// its own chat asking for exactly that level and value (verified
    /// against the transcript). Leads, workers and reviewers read it; they
    /// cannot set it.
    pub(super) fn directive_lifetime_set(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: LifetimeSetArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        let role = self.catalog_role(context);
        let coordinator = matches!(
            role,
            Some(mast_proto::AgentRoleProfile::Manager | mast_proto::AgentRoleProfile::Coordinator)
        )
            || (role.is_none() && crate::coordinator_handoff::has_live_workers(context.workspace, &context.grant.chat_id));
        if !coordinator {
            return Err(AgentToolError::refused(
                super::AgentToolErrorCode::Forbidden,
                "Only David, a Manager or a Coordinator sets the directive lifetime; ask your coordinator to relay the request",
            ));
        }
        let level = match args.level.trim() {
            "global" => DirectiveLifetimeLevel::Global,
            "space" => DirectiveLifetimeLevel::Space,
            "item" => DirectiveLifetimeLevel::Item,
            other => return Err(AgentToolError::invalid(format!("level must be global, space or item, not {other:?}"))),
        };
        let work_item_id = match level {
            DirectiveLifetimeLevel::Item => Some(
                non_empty(args.work_item_id)
                    .or_else(|| context.current_item_id())
                    .ok_or_else(|| AgentToolError::invalid("level item needs workItemId"))?,
            ),
            _ if non_empty(args.work_item_id).is_some() => {
                return Err(AgentToolError::invalid("only level item takes workItemId"));
            }
            _ => None,
        };
        let lifetime_ms = match (args.days, args.hours, args.clear) {
            (_, _, true) if args.days.is_some() || args.hours.is_some() => {
                return Err(AgentToolError::invalid("pass days or hours, or clear: true, not both"));
            }
            (_, _, true) => None,
            (Some(days), None, false) => Some(days.saturating_mul(24 * 60 * 60 * 1000)),
            (None, Some(hours), false) => Some(hours.saturating_mul(60 * 60 * 1000)),
            _ => return Err(AgentToolError::invalid("pass exactly one of days or hours (or clear: true)")),
        };
        if let Some(ms) = lifetime_ms {
            check_lifetime_ms(ms).map_err(AgentToolError::invalid)?;
        }
        let message_id = non_empty(args.source_message_id).ok_or_else(|| {
            AgentToolError::invalid("sourceMessageId is required: cite the message where David asked for this lifetime")
        })?;
        let (citation, evidence) = self
            .verify_cited_message(&context.grant.chat_id, message_id.trim(), args.source_excerpt.as_deref())
            .map_err(|reason| AgentToolError::invalid(format!("Not set: {reason}")))?;
        // The citation authorizes only what David asked for: this level and
        // this value (or a clear), unambiguously.
        super::lifetime_citation::check_lifetime_citation(
            &evidence,
            &super::lifetime_citation::LifetimeRequest { level, lifetime_ms },
        )
        .map_err(|reason| AgentToolError::invalid(format!("Not set: {reason}")))?;
        let mutation = WorkOutlineMutation::SetDirectiveLifetime(Box::new(SetDirectiveLifetimeParams {
            space_id: context.grant.space_id.clone(),
            level,
            work_item_id: work_item_id.clone(),
            lifetime_ms,
            citation: Some(citation),
            operation_id,
        }));
        self.apply(context, &mutation)?;
        let levels = context.workspace.directive_lifetime_levels(&context.grant.space_id, work_item_id.as_deref());
        let mut reply = lifetime_reply(&levels);
        reply["note"] = json!("Set. Directives on the lifetime were re-dated; dates David chose and overrides were not.");
        Ok(reply)
    }

    pub(super) fn directive_record_copy(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: RecordCopyArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        if args.kind == DirectiveCopyKind::Unknown {
            return Err(AgentToolError::invalid(
                "kind must be instruction, claudeMemory, artifact, repoDoc or chatPacket",
            ));
        }
        let views = context.workspace.directive_views(&context.grant.space_id, Utc::now().timestamp_millis());
        let directive = resolve_reference(&views, &args.directive_id)?;
        let mutation = WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
            directive_id: directive.id.clone(),
            kind: args.kind,
            locator: args.locator.trim().to_owned(),
            device_id: None,
            hash: non_empty(args.hash),
            operation_id,
        }));
        let reply = self.apply(context, &mutation)?;
        Ok(json!({
            "copyId": reply.directive_copy_id,
            "directiveId": directive.id,
            "label": directive.label,
        }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LifetimeGetArgs {
    #[serde(default)]
    work_item_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LifetimeSetArgs {
    level: String,
    #[serde(default)]
    work_item_id: Option<String>,
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    hours: Option<i64>,
    #[serde(default)]
    clear: bool,
    #[serde(default)]
    source_message_id: Option<String>,
    #[serde(default)]
    source_excerpt: Option<String>,
}

fn lifetime_reply(levels: &mast_doc::DirectiveLifetimeLevels) -> Value {
    let ms = |v: Option<i64>| v.map(format_duration_ms);
    json!({
        "lifetime": format_duration_ms(levels.resolved.ms),
        "lifetimeMs": levels.resolved.ms,
        "source": levels.resolved.source.label(),
        "global": ms(levels.global),
        "space": ms(levels.space),
        "items": levels.items.iter().map(|(id, v)| json!({ "workItemId": id, "lifetime": format_duration_ms(*v) })).collect::<Vec<_>>(),
        "overrideLapse": "24 h after approval",
    })
}
