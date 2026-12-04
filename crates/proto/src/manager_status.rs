//! The Manager status record: one artifact on a project's item that holds
//! what a replacement manager needs to carry on. Every update is a new
//! revision of the same artifact, with the same fixed sections.

/// Role of the artifact. The briefing lookup finds it by this, never by title.
pub const MANAGER_STATUS_ROLE: &str = "manager-status";
pub const MANAGER_STATUS_TITLE: &str = "Manager status";
/// `briefing_read` kind that selects it.
pub const MANAGER_STATUS_KIND: &str = "manager-status";
/// Largest document the inline publish accepts.
pub const MANAGER_STATUS_MAX_BYTES: usize = 64 * 1024;
/// How many of the user's latest requests the record keeps, verbatim.
pub const MANAGER_STATUS_RECENT_REQUESTS: usize = 5;
/// The checkpoint step added to every status nudge (IS-T2, design §4.4): one
/// `directive_list` call per generation keeps the ledger current.
pub const DIRECTIVE_CHECKPOINT_SENTENCE: &str = "Before publishing, call `directive_list`. Propose any decision, rule or preference David stated this session that is missing (cite his message), and mark any he replaced with `supersedes`.";

/// The sections, in order. Each is a level-two heading.
pub const MANAGER_STATUS_SECTIONS: [&str; 6] = [
    "Goals and priorities",
    "Active work items and workers",
    "Decisions",
    "Open questions",
    "Standing preferences",
    "Recent user requests",
];

const STATUS_DATE_PLACEHOLDER: &str = "<date and time>";
const STATUS_SECTION_PLACEHOLDER: &str = "<Content from the current record>";

/// Whether `role` names the status record, in any case.
pub fn is_manager_status_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case(MANAGER_STATUS_ROLE)
}

/// One-line hint per section, in [`MANAGER_STATUS_SECTIONS`] order, shown
/// in the template a refused document gets back.
pub const MANAGER_STATUS_SECTION_HINTS: [&str; 6] = [
    "what the project is for and what comes first now",
    "each open work item, its worker chat and where it stands",
    "decisions the user made, each ending \"(user, <date>)\"",
    "what is waiting on an answer, and from whom",
    "how the user wants work done, each ending \"(user, <date>)\"",
    "the user's last 5 requests, quoted verbatim",
];

/// The full status template: the `Updated:` line, then every section heading
/// in order with its one-line hint and the body placeholder.
pub fn manager_status_template() -> String {
    let sections: Vec<String> = MANAGER_STATUS_SECTIONS
        .iter()
        .zip(MANAGER_STATUS_SECTION_HINTS)
        .map(|(heading, hint)| format!("## {heading}\n<!-- {hint} -->\n{STATUS_SECTION_PLACEHOLDER}"))
        .collect();
    format!("Updated: {STATUS_DATE_PLACEHOLDER}\n\n{}", sections.join("\n\n"))
}

/// Check a status document: size, and the required section headings first,
/// in order, in any case. Sections after them are allowed. Section bodies are
/// free text; an empty section says "None".
pub fn validate_manager_status(content: &str) -> Result<(), String> {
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
    let headings: Vec<&str> = content
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .map(str::trim)
        .collect();
    let expected = MANAGER_STATUS_SECTIONS;
    // The required sections come first, in order, in any case; sections the
    // manager adds after them are kept as written.
    let required_first = headings.len() >= expected.len()
        && headings
            .iter()
            .zip(expected)
            .all(|(found, wanted)| found.eq_ignore_ascii_case(wanted));
    if !required_first {
        return Err(format!(
            "the status document needs these level-two headings first, in this order (any case; extra sections may follow them): {}. Found: {}. Fill each section from the current record and update what changed. Write `None` only where a section is genuinely empty. Replace all placeholders before publishing.\nExample status document:\n{}",
            expected.join(" | "),
            if headings.is_empty() {
                "none".to_owned()
            } else {
                headings.join(" | ")
            },
            manager_status_template(),
        ));
    }
    if content
        .lines()
        .any(|line| line.trim() == STATUS_SECTION_PLACEHOLDER)
    {
        return Err("replace the example's section placeholders with the current record. Write `None` only for a genuinely empty section".into());
    }
    Ok(())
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

/// The manager's standing rule for keeping the record current. One bullet:
/// the built-in instructions prefix it with "- ".
pub const MANAGER_STATUS_RULE: &str = "Keep the Manager status current. At the end of every turn that changed \
state (you created or dispatched a worker or item, changed a status, answered or raised a Required Action, or \
the user stated a goal, decision or preference), call `artifact_publish` once with `role: \"manager-status\"`, \
`title: \"Manager status\"` and the whole document as inline `content` (no `path`; you cannot write files). \
Start with a line `Updated: <current date and time>`, then use exactly these level-two sections in order: Goals and priorities; Active work items and workers; Decisions; \
Open questions; Standing preferences; Recent user requests (the last 5, quoted verbatim). Write \"None\" for an \
empty section. End every Decisions and Standing preferences bullet with \"(user, <date>)\". Delete a bullet \
the user reversed; do not keep it or append a correction. Mark a request under Recent user requests that is done \
or superseded with \"(done <date>)\" or \"(superseded <date>)\". Rewrite the whole document each time so it \
stands alone for a successor.";

/// What Mast sends when a state-changing turn ended without a new revision.
/// It stands alone: a manager whose instructions predate the status rule can
/// still do exactly what it asks.
pub fn manager_status_nudge_text(baseline_revision: u32) -> String {
    let basis = if baseline_revision == 0 {
        "no revision exists yet".to_owned()
    } else {
        format!("the latest revision is {baseline_revision}")
    };
    format!(
        "{} for the Manager status record]\nYour last turn changed state but did not publish a new Manager status ({basis}). \
Publish it now with `artifact_publish`: `role: \"manager-status\"`, `title: \"Manager status\"`, the whole document as inline `content` (no `path`), a one-line `note` and an `idempotencyKey`. \
Start the document with a line `Updated: <current date and time>`, then exactly these level-two sections in order: {sections}. \
Put the last {recent} user requests word for word under the last one, and write \"None\" under an empty section. \
End every Decisions and Standing preferences bullet with \"(user, <date>)\", delete a bullet the user reversed, and mark a done or superseded request \"(done <date>)\" or \"(superseded <date>)\". {checkpoint} Then stop; do not do other work in this turn.",
        crate::SYSTEM_MESSAGE_PREFIX,
        checkpoint = DIRECTIVE_CHECKPOINT_SENTENCE,
        sections = MANAGER_STATUS_SECTIONS.join("; "),
        recent = MANAGER_STATUS_RECENT_REQUESTS,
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

    #[test]
    fn a_complete_document_validates() {
        assert_eq!(validate_manager_status(&document()), Ok(()));
    }

    #[test]
    fn missing_reordered_or_extra_sections_are_refused() {
        let missing = document().replace("## Decisions\nNone\n", "");
        assert!(validate_manager_status(&missing).unwrap_err().contains("Found:"));
        let inserted = document().replace("## Decisions\n", "## Notes\nx\n## Decisions\n");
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
    fn headings_in_any_case_and_extra_sections_after_them_are_accepted() {
        let lower = document().replace("## Goals and priorities", "## goals and PRIORITIES");
        assert_eq!(validate_manager_status(&lower), Ok(()));
        let extra = format!("{}\n## Notes\nx\n## Risks\ny\n", document());
        assert_eq!(validate_manager_status(&extra), Ok(()));
    }

    #[test]
    fn a_refusal_carries_the_whole_template_with_hints() {
        let error = validate_manager_status("Updated: now\n## Decisions\nx\n").unwrap_err();
        let (_, example) = error.split_once("Example status document:\n").expect(&error);
        assert_eq!(example, manager_status_template());
        let headings: Vec<&str> = example.lines().filter_map(|l| l.strip_prefix("## ")).collect();
        assert_eq!(headings, MANAGER_STATUS_SECTIONS);
        for hint in MANAGER_STATUS_SECTION_HINTS {
            assert!(example.contains(hint), "{hint}");
        }
        assert!(error.contains("Found: Decisions"), "{error}");
    }

    #[test]
    fn the_document_must_carry_an_updated_line_first() {
        let plain = document().replacen("Updated: 2026-11-18 09:00\n\n", "", 1);
        let error = validate_manager_status(&plain).unwrap_err();
        assert!(error.contains("for example `Updated: 2026-11-29 09:30 UTC`"));
        let blank = document().replacen("Updated: 2026-11-18 09:00", "Updated:", 1);
        assert!(validate_manager_status(&blank).is_err());
    }

    #[test]
    fn literal_manager_status_example_placeholders_are_refused() {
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
    fn an_oversized_document_is_refused() {
        let big = format!("{}{}", document(), "x".repeat(MANAGER_STATUS_MAX_BYTES));
        assert!(validate_manager_status(&big).unwrap_err().contains("KB"));
    }

    #[test]
    fn the_role_matches_in_any_case_and_the_rule_names_every_section() {
        assert!(is_manager_status_role(" Manager-Status "));
        assert!(!is_manager_status_role("plan"));
        for section in MANAGER_STATUS_SECTIONS {
            assert!(MANAGER_STATUS_RULE.contains(section), "{section}");
        }
        assert!(!MANAGER_STATUS_RULE.starts_with('-'));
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
    fn the_nudge_is_a_system_message_naming_the_revision() {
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
        assert!(text.contains("(user, <date>)") && text.contains("(superseded <date>)"));
    }

    #[test]
    fn the_rule_dates_decisions_deletes_reversals_and_marks_requests() {
        assert!(MANAGER_STATUS_RULE.contains("\"(user, <date>)\""));
        assert!(MANAGER_STATUS_RULE.contains("Delete a bullet the user reversed"));
        assert!(MANAGER_STATUS_RULE.contains("\"(done <date>)\""));
        assert!(MANAGER_STATUS_RULE.contains("\"(superseded <date>)\""));
    }

    #[test]
    fn markers_and_dates_do_not_change_what_the_validator_accepts() {
        let marked = document()
            .replace(
                "## Decisions\nNone\n",
                "## Decisions\n- Use option A (user, 2026-11-29)\n",
            )
            .replace(
                "## Recent user requests\nNone\n",
                "## Recent user requests\n- \"start a worker\" (done 2026-11-29)\n",
            );
        assert_ne!(marked, document());
        assert_eq!(validate_manager_status(&marked), Ok(()));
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
