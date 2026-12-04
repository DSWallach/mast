//! The Manager status record: one artifact on a project's item that holds
//! the short brief a replacement manager starts from (D-94). Every update is
//! a new revision of the same artifact, with the same three sections. Goals
//! and decisions live in the directive ledger, never in the brief.

/// Role of the artifact. The briefing lookup finds it by this, never by title.
pub const MANAGER_STATUS_ROLE: &str = "manager-status";
pub const MANAGER_STATUS_TITLE: &str = "Manager status";
/// `briefing_read` kind that selects it.
pub const MANAGER_STATUS_KIND: &str = "manager-status";
/// Largest document the inline publish accepts.
pub const MANAGER_STATUS_MAX_BYTES: usize = 64 * 1024;
/// The checkpoint step added to every status nudge (IS-T2, design §4.4, D-94,
/// D-98): one `directive_list` call per generation keeps the ledger current,
/// and nothing that belongs in the ledger is written into the brief.
pub const DIRECTIVE_CHECKPOINT_SENTENCE: &str = "Before publishing, call `directive_list`. Propose what David stated this session that is missing, citing his message: each goal with `directive_propose` `kind: focus`, each decision with `kind: decision`, and mark any he replaced with `supersedes`. Never put goals, decisions or rules in the brief. With sub-projects, pass `target` for one about a sub-project's work, or `keepHere` with `routingReason` for one about managing their managers.";

/// T16 R11: where an upper Manager records a directive. In the status rule,
/// the checkpoint and the directive nudge.
pub const DIRECTIVE_ROUTING_SENTENCE: &str = "With sub-projects, pass `target` for one about a sub-project's work, or `keepHere` with `routingReason` for one about managing their managers.";

/// The sections of the brief, in order (D-94). Each is a level-two heading.
/// The Manager status and the Coordinator status use the same brief.
pub const MANAGER_STATUS_SECTIONS: [&str; 3] = ["What I was doing", "What is next", "What I am waiting on"];
/// The most characters one section of the brief may hold.
pub const STATUS_BRIEF_SECTION_MAX_CHARS: usize = 1_500;

/// The six sections of the status before the brief. A record in this layout
/// is still read, and migrated at its first hand-off; the publish accepts it
/// only until the role has published a brief.
pub const LEGACY_MANAGER_STATUS_SECTIONS: [&str; 6] = [
    "Goals and priorities",
    "Active work items and workers",
    "Decisions",
    "Open questions",
    "Standing preferences",
    "Recent user requests",
];

/// Old headings that belong in the directive ledger, never in the brief.
const LEDGER_HEADINGS: [&str; 5] = ["Goals and priorities", "Goal", "Goals", "Decisions", "Standing preferences"];

const STATUS_DATE_PLACEHOLDER: &str = "<date and time>";
const STATUS_SECTION_PLACEHOLDER: &str = "<Content from the current record>";

/// Which layout a status document is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusLayout {
    /// The three-field brief.
    Brief,
    /// Anything else: the six-section Manager status, or an old free-form
    /// Coordinator status.
    Legacy,
}

/// Whether `role` names the status record, in any case.
pub fn is_manager_status_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case(MANAGER_STATUS_ROLE)
}

fn headings(content: &str) -> Vec<&str> {
    content.lines().filter_map(|line| line.strip_prefix("## ")).map(str::trim).collect()
}

fn has_brief_heading(content: &str) -> bool {
    headings(content).iter().any(|heading| MANAGER_STATUS_SECTIONS.contains(heading))
}

/// The layout of a status document, from its level-two headings alone: a
/// brief has exactly the brief's headings in order.
pub fn status_layout(content: &str) -> StatusLayout {
    if headings(content) == MANAGER_STATUS_SECTIONS { StatusLayout::Brief } else { StatusLayout::Legacy }
}

/// Size and the `Updated:` first line, shared by both layouts.
fn validate_frame(content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("the status document is empty".into());
    }
    if content.len() > MANAGER_STATUS_MAX_BYTES {
        return Err(format!(
            "the status document is over {} KB; keep each section short",
            MANAGER_STATUS_MAX_BYTES / 1024
        ));
    }
    let updated = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .and_then(|line| line.strip_prefix("Updated:"))
        .map(str::trim)
        .filter(|rest| !rest.is_empty());
    let Some(updated) = updated else {
        return Err(
            "start the document with `Updated: <date and time>` using the current date and time, for example `Updated: 2026-11-29 09:30 UTC`. An unchanged document records no revision"
                .into(),
        );
    };
    if updated == STATUS_DATE_PLACEHOLDER {
        return Err(
            "replace the example's `Updated:` placeholder with the current date and time".into(),
        );
    }
    Ok(())
}

/// `relaxed` (the six-section layout): the expected headings come first, in
/// order, in any case, and sections after them are kept as written. Otherwise
/// (the brief) the headings are exactly `expected`.
fn validate_sections(content: &str, expected: &[&str], relaxed: bool) -> Result<(), String> {
    let found = headings(content);
    let matches = if relaxed {
        found.len() >= expected.len()
            && found.iter().zip(expected).all(|(found, wanted)| found.eq_ignore_ascii_case(wanted))
    } else {
        found == expected
    };
    if !matches {
        let sections: Vec<String> =
            expected.iter().map(|heading| format!("## {heading}\n{STATUS_SECTION_PLACEHOLDER}")).collect();
        let example = format!("Updated: {STATUS_DATE_PLACEHOLDER}\n\n{}", sections.join("\n\n"));
        let rule = if relaxed {
            "these level-two headings first, in this order (any case; extra sections may follow them)"
        } else {
            "exactly these level-two headings, in order"
        };
        return Err(format!(
            "the status document needs {rule}: {}. Found: {}. Fill each section from the current record and update what changed. Write `None` only where a section is genuinely empty. Replace all placeholders before publishing.\nExample status document:\n{example}",
            expected.join(" | "),
            if found.is_empty() { "none".to_owned() } else { found.join(" | ") }
        ));
    }
    if content.lines().any(|line| line.trim() == STATUS_SECTION_PLACEHOLDER) {
        return Err("replace the example's section placeholders with the current record. Write `None` only for a genuinely empty section".into());
    }
    Ok(())
}

/// The body of each level-two section, in order, as `(heading, body)`. Text
/// before the first heading is not a section.
pub fn status_sections(content: &str) -> Vec<(&str, String)> {
    let mut out: Vec<(&str, String)> = Vec::new();
    for line in content.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            out.push((heading.trim(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    for (_, body) in &mut out {
        *body = body.trim().to_owned();
    }
    out
}

/// Check a brief (D-94): size, the `Updated:` line, and exactly the three
/// brief sections in order, each at most [`STATUS_BRIEF_SECTION_MAX_CHARS`].
/// A goals, decisions or preferences section is refused with a pointer to the
/// directive ledger. An empty section says "None".
pub fn validate_manager_status(content: &str) -> Result<(), String> {
    validate_frame(content)?;
    let found = headings(content);
    if let Some(heading) =
        found.iter().find(|heading| LEDGER_HEADINGS.iter().any(|ledger| ledger.eq_ignore_ascii_case(heading)))
    {
        return Err(format!(
            "the brief has no `## {heading}` section: record each goal with `directive_propose` `kind: focus` and each decision with `kind: decision`, and never put rules in the brief. The brief has exactly these level-two headings, in order: {}",
            MANAGER_STATUS_SECTIONS.join(" | ")
        ));
    }
    validate_sections(content, &MANAGER_STATUS_SECTIONS, false)?;
    for (heading, body) in status_sections(content) {
        let chars = body.chars().count();
        if chars > STATUS_BRIEF_SECTION_MAX_CHARS {
            return Err(format!(
                "`## {heading}` has {chars} characters; keep each section of the brief to at most {STATUS_BRIEF_SECTION_MAX_CHARS}. Mast renders the items, workers, Required Actions, queue, reports and David's recent messages for the successor, so leave them out"
            ));
        }
    }
    Ok(())
}

/// Check a status in the six-section layout used before the brief: its
/// headings in any case, extra sections after them allowed.
pub fn validate_legacy_manager_status(content: &str) -> Result<(), String> {
    validate_frame(content)?;
    validate_sections(content, &LEGACY_MANAGER_STATUS_SECTIONS, true)
}

/// The publish check for the Manager status. The old six-section layout is
/// accepted while `legacy_allowed` (the role has not yet published a brief);
/// a brief is always accepted, and a mix of the two never is.
/// `legacy_allowed` is asked only when the document is not a valid brief, so
/// the common path never pays for it.
pub fn validate_manager_status_publish(
    content: &str, legacy_allowed: impl FnOnce() -> bool,
) -> Result<StatusLayout, String> {
    match validate_manager_status(content) {
        Ok(()) => Ok(StatusLayout::Brief),
        Err(_)
            if !has_brief_heading(content)
                && validate_legacy_manager_status(content).is_ok()
                && legacy_allowed() =>
        {
            Ok(StatusLayout::Legacy)
        }
        Err(error) => Err(error),
    }
}

/// The publish check for the Coordinator status. Before the brief it was free
/// text, so while `legacy_allowed` any document without a brief heading is
/// accepted as written; one with a brief heading must be a whole brief.
/// A valid brief always has a brief heading, so `legacy_allowed` is asked
/// only when the document is not one.
pub fn validate_coordinator_status_publish(
    content: &str, legacy_allowed: impl FnOnce() -> bool,
) -> Result<StatusLayout, String> {
    let brief = validate_manager_status(content);
    if brief.is_err() && !has_brief_heading(content) && legacy_allowed() {
        if content.trim().is_empty() || content.len() > MANAGER_STATUS_MAX_BYTES {
            return Err("the Coordinator status must be a non-empty document of at most 64 KB".into());
        }
        return Ok(StatusLayout::Legacy);
    }
    brief.map(|()| StatusLayout::Brief)
}

/// What a hand-off keeps of a status written before the brief (D-94
/// migration): the goals, the text for the brief's waiting-on and next
/// fields, and what was written outside the known sections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyStatus {
    /// The `Updated:` value, when there is one.
    pub updated: Option<String>,
    /// Each Goals bullet (or line, for a section without bullets).
    pub goals: Vec<String>,
    /// Open questions, for the waiting-on field.
    pub waiting_on: String,
    /// Next steps (the old Coordinator status), for the what-is-next field.
    pub next: String,
    /// Text outside the known sections, for the what-I-was-doing field.
    pub other: String,
}

/// Where an old section goes at its first hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacySection {
    Goals,
    /// Decisions and Standing preferences: imported as proposals, never text.
    Ledger,
    WaitingOn,
    Next,
    /// Rendered by the hand-off packet from records.
    Dropped,
    Other,
}

fn legacy_section(heading: &str) -> LegacySection {
    match heading.trim().to_ascii_lowercase().as_str() {
        "goals and priorities" | "goals" | "goal" => LegacySection::Goals,
        "decisions" | "standing preferences" => LegacySection::Ledger,
        "open questions" => LegacySection::WaitingOn,
        "next steps" => LegacySection::Next,
        "active work items and workers"
        | "recent user requests"
        | "workers and what each is doing"
        | "pending wakes and reports" => LegacySection::Dropped,
        _ => LegacySection::Other,
    }
}

/// Whether a section body is only a "None" placeholder.
fn is_none(body: &str) -> bool {
    let body = body.trim().trim_end_matches('.');
    body.is_empty() || body.eq_ignore_ascii_case("none")
}

/// The items of a section: its top-level bullets (`- `, `* ` or `1. `), or
/// each non-empty line when it has none. "None" is no item. A bullet indented
/// deeper than the first one, and a plain line under a bullet, belong to the
/// bullet above: they are folded into its item (`; ` before a sub-bullet, a
/// space before a continuation line), so one goal stays one item.
pub fn status_section_items(body: &str) -> Vec<String> {
    let bullet = |line: &str| -> Option<String> {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            return Some(rest.trim().to_owned());
        }
        let digits = line.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        line[digits..].strip_prefix(". ").map(|rest| rest.trim().to_owned())
    };
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut top: Option<usize> = None;
    let mut bullets: Vec<String> = Vec::new();
    for line in body.lines() {
        match bullet(line) {
            Some(item) if top.is_none_or(|top| indent(line) <= top) => {
                top = Some(top.map_or(indent(line), |top| top.min(indent(line))));
                bullets.push(item);
            }
            Some(sub) => {
                if let Some(parent) = bullets.last_mut() && !is_none(&sub) {
                    parent.push_str("; ");
                    parent.push_str(&sub);
                }
            }
            None => {
                if let Some(parent) = bullets.last_mut() && !line.trim().is_empty() {
                    parent.push(' ');
                    parent.push_str(line.trim());
                }
            }
        }
    }
    bullets.retain(|item| !is_none(item));
    if !bullets.is_empty() {
        return bullets;
    }
    body.lines().map(str::trim).filter(|line| !is_none(line)).map(str::to_owned).collect()
}

/// Read a status written before the brief. Decisions and Standing preferences
/// are left out on purpose: the hand-off imports them as directive proposals.
pub fn parse_legacy_status(content: &str) -> LegacyStatus {
    let mut status = LegacyStatus {
        updated: content
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .and_then(|line| line.strip_prefix("Updated:"))
            .map(|rest| rest.trim().to_owned())
            .filter(|rest| !rest.is_empty()),
        ..LegacyStatus::default()
    };
    // Text before the first heading, without the Updated line and a title.
    let preamble: Vec<&str> = content
        .lines()
        .take_while(|line| !line.starts_with("## "))
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("Updated:") && !line.starts_with("# "))
        .collect();
    let mut other = vec![preamble.join("\n")];
    let mut waiting = Vec::new();
    let mut next = Vec::new();
    for (heading, body) in status_sections(content) {
        match legacy_section(heading) {
            LegacySection::Goals => status.goals.extend(status_section_items(&body)),
            LegacySection::WaitingOn if !is_none(&body) => waiting.push(body),
            LegacySection::Next if !is_none(&body) => next.push(body),
            LegacySection::Other if !is_none(&body) => other.push(format!("{heading}: {body}")),
            _ => {}
        }
    }
    status.waiting_on = waiting.join("\n");
    status.next = next.join("\n");
    status.other = other.into_iter().filter(|text| !text.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
    status
}

/// `text` within the brief's per-section limit. A cut section ends with a
/// note naming where the full text is, when `full_text` names it.
fn clip_section(text: &str, full_text: Option<&str>) -> String {
    let text = text.trim();
    if is_none(text) {
        return "None".to_owned();
    }
    if text.chars().count() <= STATUS_BRIEF_SECTION_MAX_CHARS {
        return text.to_owned();
    }
    let note = full_text
        .map(|place| format!(" [cut at {STATUS_BRIEF_SECTION_MAX_CHARS} characters; the full text is in {place}]"))
        .unwrap_or_default();
    let keep = STATUS_BRIEF_SECTION_MAX_CHARS.saturating_sub(1 + note.chars().count());
    let mut clipped: String = text.chars().take(keep).collect();
    clipped.push('…');
    clipped.push_str(&note);
    clipped
}

/// What a migrated brief says it was doing, ahead of any text the old status
/// held outside its known sections.
pub const MIGRATED_BRIEF_DOING: &str = "Mast moved this status to the brief at hand-off. Its goals are now focus directives and its decisions and preferences are directive proposals; see the directive list. The packet above lists the work.";

/// A brief rendered from its three fields, each clipped to the section limit.
/// It passes [`validate_manager_status`] for any input.
pub fn render_status_brief(updated: &str, doing: &str, next: &str, waiting_on: &str) -> String {
    render_status_brief_from(updated, doing, next, waiting_on, None)
}

/// [`render_status_brief`], where a cut field names `full_text`, the stored
/// revision the fields came from, so the successor can read what was cut.
pub fn render_status_brief_from(
    updated: &str, doing: &str, next: &str, waiting_on: &str, full_text: Option<&str>,
) -> String {
    let updated = updated.lines().next().unwrap_or_default().trim();
    let updated = if updated.is_empty() { "unknown" } else { updated };
    // A heading line inside a field would add a section.
    let flat = |text: &str| {
        let text: Vec<String> = text
            .lines()
            .map(|line| line.trim_start_matches('#').trim_start().to_owned())
            .collect();
        clip_section(&text.join("\n"), full_text)
    };
    let fields = [flat(doing), flat(next), flat(waiting_on)];
    let body: Vec<String> = MANAGER_STATUS_SECTIONS
        .iter()
        .zip(fields)
        .map(|(heading, text)| format!("## {heading}\n{text}"))
        .collect();
    format!("Updated: {updated}\n\n{}\n", body.join("\n\n"))
}

/// The brief a status written before the brief becomes at its first hand-off:
/// Open questions go to waiting-on, Next steps to what-is-next, text outside
/// the known sections to what-I-was-doing. Goals, Decisions and Standing
/// preferences are left for the ledger; Active work items, Workers, Pending
/// wakes and Recent user requests are dropped (the packet renders them).
/// `full_text` names the stored revision the status was read from; a field
/// cut at the section limit points to it.
pub fn legacy_status_brief(legacy: &LegacyStatus, full_text: Option<&str>) -> String {
    let doing = if legacy.other.trim().is_empty() {
        MIGRATED_BRIEF_DOING.to_owned()
    } else {
        format!("{MIGRATED_BRIEF_DOING}\n{}", legacy.other)
    };
    render_status_brief_from(
        legacy.updated.as_deref().unwrap_or_default(), &doing, &legacy.next, &legacy.waiting_on, full_text,
    )
}

/// Recorded on a revision when the inline publish writes it: which role
/// published it and which chat held that role at the time. It lives with the
/// publication, so it holds after a hand-off deletes the chat. Absent for a
/// revision anyone else wrote and for revisions made before it existed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerStatusStamp {
    /// The role row id, `manager:<project item id>`.
    pub role_id: String,
    pub chat_id: String,
}

/// How to write the brief, shared by the rule and both nudges: the three
/// sections, their limit, and what the hand-off packet already carries.
pub const STATUS_BRIEF_SHAPE: &str = "Start with a line `Updated: <current date and time>`, then exactly these \
level-two sections in order: What I was doing; What is next; What I am waiting on. Keep each to at most 1,500 \
characters and write \"None\" under an empty one. Mast renders the work items, workers, Required Actions, queue, \
worker reports and David's recent messages for your successor from its records, so leave them out.";

/// Where goals and decisions go instead of the brief (D-94, D-98).
pub const STATUS_BRIEF_LEDGER: &str = "Record each goal David sets with `directive_propose` `kind: focus` and each \
decision with `kind: decision`; never put goals, decisions or rules in the brief.";

/// The manager's standing rule for keeping the record current. One bullet:
/// the built-in instructions prefix it with "- ".
pub const MANAGER_STATUS_RULE: &str = concat!(
    "Keep the Manager status current: a short brief a successor starts from. At the end of every turn that changed \
state (you created or dispatched a worker or item, changed a status, answered or raised a Required Action, or \
the user stated a goal or decision), call `artifact_publish` once with `role: \"manager-status\"`, \
`title: \"Manager status\"` and the whole brief as inline `content` (no `path`; you cannot write files). ",
    "Start with a line `Updated: <current date and time>`, then exactly these \
level-two sections in order: What I was doing; What is next; What I am waiting on. Keep each to at most 1,500 \
characters and write \"None\" under an empty one. Mast renders the work items, workers, Required Actions, queue, \
worker reports and David's recent messages for your successor from its records, so leave them out. ",
    "Record each goal David sets with `directive_propose` `kind: focus` and each \
decision with `kind: decision`; never put goals, decisions or rules in the brief. ",
    "With sub-projects, pass `target` for one about a sub-project's work, or `keepHere` with `routingReason` for one about managing their managers. ",
    "Rewrite the whole brief each time so it stands alone."
);

/// What Mast sends when a Manager should publish its status now. It stands
/// alone: a manager whose instructions predate the brief can still do exactly
/// what it asks.
pub fn manager_status_nudge_text(baseline_revision: u32) -> String {
    let basis = if baseline_revision == 0 {
        "no revision exists yet".to_owned()
    } else {
        format!("the latest revision is {baseline_revision}")
    };
    format!(
        "{} for the Manager status record]\nYour last turn changed state but did not publish a new Manager status ({basis}). \
Publish the brief now with `artifact_publish`: `role: \"manager-status\"`, `title: \"Manager status\"`, the whole brief as inline `content` (no `path`), a one-line `note` and an `idempotencyKey`. \
{STATUS_BRIEF_SHAPE} {STATUS_BRIEF_LEDGER} {checkpoint} Then stop; do not do other work in this turn.",
        crate::SYSTEM_MESSAGE_PREFIX,
        checkpoint = DIRECTIVE_CHECKPOINT_SENTENCE,
    )
}

// ── Space status (the Space Manager's record) ────────────────────────────

/// Role of the Space Manager's status artifact, found by this, never by title.
pub const SPACE_STATUS_ROLE: &str = "space-status";
pub const SPACE_STATUS_TITLE: &str = "Space status";

/// Whether `role` names the Space status, in any case.
pub fn is_space_status_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case(SPACE_STATUS_ROLE)
}

/// The Space Manager's status: a typed JSON body published inline. Every
/// field defaults and unknown fields are ignored, so a newer peer's record
/// still reads here and an older one's reads on a newer build. The Mast
/// Manager's cross-Space view reads this same struct.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SpaceStatus {
    pub updated_at_ms: i64,
    /// A few lines on the Space as a whole.
    pub summary: String,
    /// What needs the user, most urgent first. Shown at the top.
    pub asks: Vec<SpaceStatusAsk>,
    /// One entry per project.
    pub projects: Vec<SpaceProjectStatus>,
}

/// One thing that needs the user. `dedupe_key` is the Required Action's key, so
/// one topic is asked once.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SpaceStatusAsk {
    pub topic: String,
    pub title: String,
    pub detail: String,
    /// The project item it concerns, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The choices offered.
    pub actions: Vec<String>,
    pub dedupe_key: String,
}

/// One project as the Space Manager last saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SpaceProjectStatus {
    pub item_id: String,
    pub name: String,
    /// The project's coordination setting, as its wire name (`off`, `manager`, …).
    pub coordination: String,
    /// The chat holding the project's role, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_chat: Option<String>,
    /// Free text: `active`, `blocked`, `waiting on the user`, `done`, …
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_digest: Option<SpaceDigestRef>,
    pub blockers: Vec<String>,
    pub open_actions: u32,
    /// Set once the project has had no activity for the stale period.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_since_ms: Option<i64>,
    /// Items done and in total.
    pub done: u32,
    pub total: u32,
}

/// The newest digest a project's role sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SpaceDigestRef {
    pub at_ms: i64,
    pub text: String,
}

/// Parse and check a Space status body: JSON of [`SpaceStatus`] within the
/// size cap, with an update time, unique non-empty ask keys, unique project
/// ids and done counts within their totals.
pub fn validate_space_status(content: &str) -> Result<SpaceStatus, String> {
    if content.len() > MANAGER_STATUS_MAX_BYTES {
        return Err(format!(
            "the Space status is over {} KB; keep summaries and digests short",
            MANAGER_STATUS_MAX_BYTES / 1024
        ));
    }
    let status: SpaceStatus = serde_json::from_str(content).map_err(|e| {
        format!("the Space status is JSON: {{\"updatedAtMs\", \"summary\", \"asks\": [...], \"projects\": [...]}} ({e})")
    })?;
    if status.updated_at_ms <= 0 {
        return Err("set `updatedAtMs` to the current time in milliseconds since the epoch".into());
    }
    let mut keys = std::collections::HashSet::new();
    for ask in &status.asks {
        if ask.dedupe_key.trim().is_empty() {
            return Err(format!("the ask \"{}\" needs a `dedupeKey`", ask.title));
        }
        if !keys.insert(ask.dedupe_key.as_str()) {
            return Err(format!("two asks share the dedupeKey \"{}\"; merge them", ask.dedupe_key));
        }
    }
    let mut items = std::collections::HashSet::new();
    for project in &status.projects {
        if project.item_id.trim().is_empty() {
            return Err(format!("the project \"{}\" needs an `itemId`", project.name));
        }
        if !items.insert(project.item_id.as_str()) {
            return Err(format!("the project {} is listed twice", project.item_id));
        }
        if project.done > project.total {
            return Err(format!("the project {} has done > total", project.item_id));
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> String {
        let sections = MANAGER_STATUS_SECTIONS
            .iter()
            .map(|s| format!("## {s}\nNone\n"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("Updated: 2026-11-18 09:00\n\n{sections}")
    }

    fn legacy_document() -> String {
        let sections = LEGACY_MANAGER_STATUS_SECTIONS
            .iter()
            .map(|s| format!("## {s}\nNone\n"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("Updated: 2026-11-18 09:00\n\n{sections}")
    }

    #[test]
    fn manager_status_brief_validates() {
        assert_eq!(validate_manager_status(&document()), Ok(()));
        assert_eq!(status_layout(&document()), StatusLayout::Brief);
        assert_eq!(validate_manager_status_publish(&document(), || false), Ok(StatusLayout::Brief));
    }

    #[test]
    fn manager_status_missing_reordered_or_extra_sections_are_refused() {
        let missing = document().replace("## What is next\nNone\n", "");
        assert!(validate_manager_status(&missing).unwrap_err().contains("Found:"));
        let inserted = document().replace("## What is next\n", "## Notes\nx\n## What is next\n");
        assert!(validate_manager_status(&inserted).is_err());
        let mut swapped = MANAGER_STATUS_SECTIONS;
        swapped.swap(0, 1);
        let text: String = std::iter::once("Updated: now\n".to_owned())
            .chain(swapped.iter().map(|s| format!("## {s}\nx\n")))
            .collect();
        assert!(validate_manager_status(&text).is_err());
        assert!(validate_manager_status("  \n").is_err());
    }

    #[test]
    fn manager_status_brief_with_a_decisions_section_is_refused() {
        for heading in ["Decisions", "Goals and priorities", "Standing preferences", "goal"] {
            let mixed = format!("{}\n## {heading}\n- Use option A (user, 2026-11-29)\n", document());
            let error = validate_manager_status(&mixed).unwrap_err();
            assert!(error.contains("`kind: focus`") && error.contains("`kind: decision`"), "{error}");
            // The legacy window never admits a brief with a ledger section.
            assert!(validate_manager_status_publish(&mixed, || true).is_err(), "{heading}");
        }
    }

    #[test]
    fn manager_status_sections_are_capped_at_1500_characters() {
        let full = document().replacen("None", &"x".repeat(STATUS_BRIEF_SECTION_MAX_CHARS), 1);
        assert_eq!(validate_manager_status(&full), Ok(()));
        let over = document().replacen("None", &"é".repeat(STATUS_BRIEF_SECTION_MAX_CHARS + 1), 1);
        let error = validate_manager_status(&over).unwrap_err();
        assert!(error.contains("What I was doing") && error.contains("1500"), "{error}");
    }

    #[test]
    fn legacy_headings_in_any_case_and_extra_sections_after_them_are_accepted() {
        let lower = legacy_document().replace("## Goals and priorities", "## goals and PRIORITIES");
        assert_eq!(validate_legacy_manager_status(&lower), Ok(()));
        let extra = format!("{}\n## Notes\nx\n## Risks\ny\n", legacy_document());
        assert_eq!(validate_legacy_manager_status(&extra), Ok(()));
        // The brief stays exact.
        let brief_lower = document().replace("## What is next", "## what is NEXT");
        assert!(validate_manager_status(&brief_lower).is_err());
        let brief_extra = format!("{}\n## Notes\nx\n", document());
        assert!(validate_manager_status(&brief_extra).is_err());
    }

    #[test]
    fn manager_status_must_carry_an_updated_line_first() {
        let plain = document().replacen("Updated: 2026-11-18 09:00\n\n", "", 1);
        let error = validate_manager_status(&plain).unwrap_err();
        assert!(error.contains("for example `Updated: 2026-11-29 09:30 UTC`"));
        let blank = document().replacen("Updated: 2026-11-18 09:00", "Updated:", 1);
        assert!(validate_manager_status(&blank).is_err());
    }

    #[test]
    fn manager_status_literal_example_placeholders_are_refused() {
        let good = document();
        let placeholder_date =
            good.replacen("Updated: 2026-11-18 09:00", "Updated: <date and time>", 1);
        assert!(
            validate_manager_status(&placeholder_date)
                .unwrap_err()
                .contains("`Updated:` placeholder")
        );
        let placeholder_body = good.replacen("None", "  <Content from the current record>  ", 1);
        assert!(
            validate_manager_status(&placeholder_body)
                .unwrap_err()
                .contains("section placeholders")
        );
        let mentions_placeholder = good.replacen(
            "None",
            "Discussed the label `<Content from the current record>`.",
            1,
        );
        assert_eq!(validate_manager_status(&mentions_placeholder), Ok(()));
    }

    #[test]
    fn manager_status_oversized_document_is_refused() {
        let big = format!("{}{}", document(), "x".repeat(MANAGER_STATUS_MAX_BYTES));
        assert!(validate_manager_status(&big).unwrap_err().contains("KB"));
    }

    #[test]
    fn manager_status_publish_accepts_the_old_layout_only_until_a_brief() {
        let legacy = legacy_document();
        assert_eq!(validate_legacy_manager_status(&legacy), Ok(()));
        assert_eq!(status_layout(&legacy), StatusLayout::Legacy);
        assert_eq!(validate_manager_status_publish(&legacy, || true), Ok(StatusLayout::Legacy));
        assert!(validate_manager_status_publish(&legacy, || false).unwrap_err().contains("`kind: focus`"));
        // A broken old layout is refused even inside the window.
        let broken = legacy.replace("## Open questions\nNone\n", "");
        assert!(validate_manager_status_publish(&broken, || true).is_err());
    }

    #[test]
    fn coordinator_status_publish_accepts_free_text_only_until_a_brief() {
        let free = "## Goal\nShip it\n\n## Decisions\n- cap 3 (user, 11-20)\n";
        assert_eq!(validate_coordinator_status_publish(free, || true), Ok(StatusLayout::Legacy));
        assert!(validate_coordinator_status_publish(free, || false).is_err());
        assert!(validate_coordinator_status_publish(" ", || true).is_err());
        assert_eq!(validate_coordinator_status_publish(&document(), || false), Ok(StatusLayout::Brief));
        assert_eq!(validate_coordinator_status_publish(&document(), || true), Ok(StatusLayout::Brief));
        // Once it uses a brief heading, it must be a whole brief.
        let half = "Updated: now\n\n## What I was doing\nx\n\n## Decisions\n- y\n";
        assert!(validate_coordinator_status_publish(half, || true).is_err());
    }

    #[test]
    fn manager_status_publish_skips_the_legacy_check_for_a_brief() {
        let never = || -> bool { panic!("legacy_allowed asked for a valid brief") };
        assert_eq!(validate_manager_status_publish(&document(), never), Ok(StatusLayout::Brief));
        assert_eq!(validate_coordinator_status_publish(&document(), never), Ok(StatusLayout::Brief));
        // A broken brief with a brief heading never needs it either.
        let half = "Updated: now\n\n## What I was doing\nx\n";
        assert!(validate_manager_status_publish(half, never).is_err());
        assert!(validate_coordinator_status_publish(half, never).is_err());
    }

    #[test]
    fn manager_status_role_matches_in_any_case_and_the_rule_names_every_section() {
        assert!(is_manager_status_role(" Manager-Status "));
        assert!(!is_manager_status_role("plan"));
        for section in MANAGER_STATUS_SECTIONS {
            assert!(MANAGER_STATUS_RULE.contains(section), "{section}");
        }
        assert!(!MANAGER_STATUS_RULE.starts_with('-'));
    }

    #[test]
    fn manager_status_rule_sends_goals_and_decisions_to_the_ledger() {
        assert!(MANAGER_STATUS_RULE.contains(STATUS_BRIEF_SHAPE));
        assert!(MANAGER_STATUS_RULE.contains(STATUS_BRIEF_LEDGER));
        assert!(MANAGER_STATUS_RULE.contains("1,500"));
        for text in [MANAGER_STATUS_RULE, DIRECTIVE_CHECKPOINT_SENTENCE] {
            assert!(text.contains("`kind: focus`") && text.contains("`kind: decision`"), "{text}");
            assert!(text.contains("never put goals, decisions or rules in the brief")
                || text.contains("Never put goals, decisions or rules in the brief"));
            assert!(!text.contains("(user, <date>)") && !text.contains("Recent user requests"));
            assert!(text.contains(DIRECTIVE_ROUTING_SENTENCE), "{text}");
        }
    }

    #[test]
    fn manager_status_parses_an_old_layout_for_migration() {
        let old = "Updated: 2026-11-29 10:00\n\n\
## Goals and priorities\n- Ship v0.3.0\n- Keep the laptop cool\n\n\
## Active work items and workers\n- W5-T11 with worker abc\n\n\
## Decisions\n- Use option A (user, 11-20)\n\n\
## Open questions\n- Which slot for the soak?\n\n\
## Standing preferences\n- Haiku 5.5 for small tasks\n\n\
## Recent user requests\n1. \"24 follow up\"\n";
        let legacy = parse_legacy_status(old);
        assert_eq!(legacy.updated.as_deref(), Some("2026-11-29 10:00"));
        assert_eq!(legacy.goals, vec!["Ship v0.3.0", "Keep the laptop cool"]);
        assert_eq!(legacy.waiting_on, "- Which slot for the soak?");
        assert!(legacy.other.is_empty() && legacy.next.is_empty());
        let brief = legacy_status_brief(&legacy, None);
        assert_eq!(validate_manager_status(&brief), Ok(()), "{brief}");
        for absent in ["option A", "Haiku", "W5-T11", "24 follow up", "Ship v0.3.0"] {
            assert!(!brief.contains(absent), "{absent} in {brief}");
        }
        let waiting = status_sections(&brief).into_iter().find(|(h, _)| *h == "What I am waiting on").unwrap();
        assert_eq!(waiting.1, "- Which slot for the soak?");
    }

    #[test]
    fn manager_status_parse_folds_nested_goal_bullets_into_their_goal() {
        let old = "## Goals\n- Ship v0.3.0\n  - before the UI overhaul\n  - with the soak green\n- Keep the laptop cool\n  on every slot\n* Third\n";
        let legacy = parse_legacy_status(old);
        assert_eq!(
            legacy.goals,
            vec![
                "Ship v0.3.0; before the UI overhaul; with the soak green",
                "Keep the laptop cool on every slot",
                "Third",
            ]
        );
        // A section whose first bullet is indented still reads top-level bullets.
        assert_eq!(status_section_items("  - a\n    - a1\n  - b\n"), vec!["a; a1", "b"]);
        assert_eq!(status_section_items("plain\nlines\n"), vec!["plain", "lines"]);
    }

    #[test]
    fn manager_status_migrated_field_cut_points_to_the_stored_revision() {
        let legacy = LegacyStatus { waiting_on: "w".repeat(4_000), ..LegacyStatus::default() };
        let brief = legacy_status_brief(&legacy, Some("revision 7 of the Manager status"));
        assert_eq!(validate_manager_status(&brief), Ok(()), "{brief}");
        let waiting = status_sections(&brief).into_iter().find(|(h, _)| *h == "What I am waiting on").unwrap().1;
        assert!(waiting.ends_with("w… [cut at 1500 characters; the full text is in revision 7 of the Manager status]"), "{waiting}");
        assert_eq!(waiting.chars().count(), STATUS_BRIEF_SECTION_MAX_CHARS);
        // A field within the limit carries no note.
        let short = legacy_status_brief(&LegacyStatus { waiting_on: "w".into(), ..LegacyStatus::default() }, Some("r"));
        assert!(!short.contains("cut at"), "{short}");
    }

    #[test]
    fn manager_status_render_keeps_any_input_valid() {
        let long = "## Decisions\n".to_owned() + &"y".repeat(5_000);
        let brief = render_status_brief("", &long, "", "None");
        assert_eq!(validate_manager_status(&brief), Ok(()), "{brief}");
        assert!(brief.starts_with("Updated: unknown"));
    }

    #[test]
    fn the_stamp_round_trips_and_is_optional_on_a_revision() {
        let stamp = ManagerStatusStamp { role_id: "manager:p".into(), chat_id: "c".into() };
        let value = serde_json::to_value(&stamp).unwrap();
        assert_eq!(value, serde_json::json!({"roleId": "manager:p", "chatId": "c"}));
        let revision: crate::artifacts::ArtifactRevision =
            serde_json::from_value(serde_json::json!({"id": 1})).unwrap();
        assert!(revision.manager_status.is_none());
        let mut with = revision.clone();
        with.manager_status = Some(stamp);
        let back: crate::artifacts::ArtifactRevision =
            serde_json::from_value(serde_json::to_value(&with).unwrap()).unwrap();
        assert_eq!(back.manager_status, with.manager_status);
        assert!(serde_json::to_value(&revision).unwrap().get("managerStatus").is_none());
    }

    #[test]
    fn manager_status_nudge_is_a_system_message_asking_for_the_brief() {
        assert!(manager_status_nudge_text(3).starts_with(crate::SYSTEM_MESSAGE_PREFIX));
        assert!(manager_status_nudge_text(3).contains("revision is 3"));
        assert!(manager_status_nudge_text(3).contains(DIRECTIVE_CHECKPOINT_SENTENCE));
        assert!(manager_status_nudge_text(0).contains("no revision exists"));
        // It stands alone: the sections, the first line and the inline content.
        let text = manager_status_nudge_text(1);
        for section in MANAGER_STATUS_SECTIONS {
            assert!(text.contains(section), "{section}");
        }
        assert!(text.contains("Updated:") && text.contains("inline `content`"));
        assert!(text.contains(STATUS_BRIEF_LEDGER) && text.contains("1,500"));
        assert!(!text.contains("(user, <date>)") && !text.contains("Decisions"));
    }

    #[test]
    fn a_space_status_validates_and_tolerates_unknown_fields() {
        let body = serde_json::json!({
            "updatedAtMs": 1_765_000_000_000_i64,
            "summary": "Two projects active.",
            "asks": [{"topic": "release", "title": "Approve 0.3.2", "detail": "d", "project": "p1",
                      "actions": ["Approve", "Hold"], "dedupeKey": "release-0.3.2", "futureField": 1}],
            "projects": [{"itemId": "p1", "name": "One", "coordination": "manager", "roleChat": "c1",
                          "state": "active", "lastDigest": {"atMs": 5, "text": "green"}, "blockers": [],
                          "openActions": 1, "done": 2, "total": 5, "newThing": {"x": 1}}],
            "fromTheFuture": true
        });
        let status = validate_space_status(&body.to_string()).unwrap();
        assert_eq!(status.asks[0].project.as_deref(), Some("p1"));
        assert_eq!(status.projects[0].last_digest.as_ref().map(|d| d.at_ms), Some(5));
        assert_eq!(status.projects[0].stale_since_ms, None);
        // A minimal body from an older writer still reads.
        let minimal: SpaceStatus = serde_json::from_str(r#"{"updatedAtMs": 1}"#).unwrap();
        assert!(minimal.projects.is_empty());
        let wire = serde_json::to_value(&status).unwrap();
        assert!(wire.get("projects").unwrap()[0].get("staleSinceMs").is_none());
        assert!(is_space_status_role(" Space-Status "));
        assert!(!is_space_status_role(MANAGER_STATUS_ROLE));
    }

    #[test]
    fn a_bad_space_status_is_refused_with_a_reason() {
        assert!(validate_space_status("not json").unwrap_err().contains("JSON"));
        assert!(validate_space_status(r#"{"summary":"x"}"#).unwrap_err().contains("updatedAtMs"));
        let dup = r#"{"updatedAtMs":1,"asks":[{"title":"a","dedupeKey":"k"},{"title":"b","dedupeKey":"k"}]}"#;
        assert!(validate_space_status(dup).unwrap_err().contains("share"));
        let blank = r#"{"updatedAtMs":1,"asks":[{"title":"a","dedupeKey":" "}]}"#;
        assert!(validate_space_status(blank).unwrap_err().contains("dedupeKey"));
        let twice = r#"{"updatedAtMs":1,"projects":[{"itemId":"p"},{"itemId":"p"}]}"#;
        assert!(validate_space_status(twice).unwrap_err().contains("twice"));
        let over = r#"{"updatedAtMs":1,"projects":[{"itemId":"p","done":3,"total":2}]}"#;
        assert!(validate_space_status(over).unwrap_err().contains("done > total"));
        let big = format!(r#"{{"updatedAtMs":1,"summary":"{}"}}"#, "x".repeat(MANAGER_STATUS_MAX_BYTES));
        assert!(validate_space_status(&big).unwrap_err().contains("KB"));
    }
}
