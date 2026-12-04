//! The Guided layout's explainer text (R24): the explainer blocks beside
//! features and the What / How / Use strips, taken from the overhaul mockups
//! (`docs/design/overhaul/*/index.html`, the `.exp` and `.learn` blocks).
//!
//! The text is the mockups' word for word, except where the app differs from
//! the mockup (a key that isn't bound, a control the app doesn't have); those
//! lines are trimmed or reworded to match the app, and listed in
//! `docs/design/overhaul/IMPLEMENTATION.md` §Guided help. `**bold**` marks a
//! term. A key is written as its combo in braces (`{mod-k}`), so it reads
//! "⌘K" on macOS and "Ctrl+K" elsewhere; [`fill_keys`] spells it at render.
//! Render them with `components::explainer` and `components::learn_strip`;
//! both show in Guided only.

/// One explainer block. `id` names it in selectors (`explainer-<id>`); the
/// dismissal key is `explainer-<id>`.
pub struct Explainer {
    pub id: &'static str,
    pub dismiss_key: &'static str,
    pub text: &'static str,
}

/// One page's What / How / Use strip. Selectors use `learn-strip-<page>`; the
/// dismissal key is `learn-<page>`.
pub struct LearnStrip {
    pub page: &'static str,
    pub dismiss_key: &'static str,
    pub what: &'static str,
    pub how: &'static str,
    pub usage: &'static str,
}

macro_rules! explainer {
    ($name:ident, $id:literal, $text:expr) => {
        pub static $name: Explainer = Explainer {
            id: $id,
            dismiss_key: concat!("explainer-", $id),
            text: $text,
        };
    };
}

macro_rules! learn_strip {
    ($name:ident, $page:literal, $what:expr, $how:expr, $usage:expr) => {
        pub static $name: LearnStrip = LearnStrip {
            page: $page,
            dismiss_key: concat!("learn-", $page),
            what: $what,
            how: $how,
            usage: $usage,
        };
    };
}

// ---- 01 Workspace ----

explainer!(
    OVERVIEW_RAIL,
    "overview-rail",
    "**Overview** is the outline of your Spaces: projects, work items and the chats inside them. A dot shows each \
     chat's state; an amber count on an item means something inside needs you. **{mod-k}** searches, filters narrow the \
     tree, and dragging a chat onto an item moves it there."
);

explainer!(
    ITEM_PANE,
    "item-pane",
    "Every chat belongs to a **work item**, which carries the instructions, directives and launch settings the chat \
     was started with. Open page shows the item with all its chats."
);

explainer!(
    ITEM_PANE_ASK,
    "item-pane-ask",
    "An **ask** is a Required Action the chat raised because it is blocked on you. Replying here sends your answer \
     into the chat and resolves the request; the worker continues on its next turn. The same card appears in Needs \
     you."
);

learn_strip!(
    WORKSPACE,
    "workspace",
    "One chat and everything around it. The transcript in the middle, the outline on the left, and the Item tab on \
     the right so you never leave the chat to check where it runs or what it owes.",
    "Tool calls fold to one line each: name, target and a count. Click a row to expand it. The composer carries the \
     model and its settings; changing one applies from the next turn.",
    "**/** picks a skill, **@** attaches a file. **{mod-alt-;}** opens this chat's item in the right pane, and **{mod-alt-r}** lists \
     every running chat. Drag a tab out of the right pane to pop it into its own window."
);

// ---- 02 Overview ----

explainer!(
    OUTLINE,
    "outline",
    "The Overview rail is the one place everything is reachable from. Projects hold work items; items hold chats. A \
     **Manager** row (cyan rail) is the chat that runs a project and starts workers; a **Coordinator** row (green) \
     runs one item's subtree. Pinned rows stay at the top. Right-click any row for its menu."
);

explainer!(
    MOVE_UNDER,
    "move-under",
    "**Move under…** re-parents a chat or item. Moving a chat under another item changes which instructions and \
     directives it inherits from its next turn; moving an item carries its children with it. Nothing is deleted or \
     archived by a move."
);

explainer!(
    VIEW_OPTIONS,
    "view-options",
    "View options change what a row shows, not what exists. **Harness** tells Claude, Codex and Antigravity apart at \
     a glance; **Branch** and **Pull request** add the chat's branch or PR state to its row."
);

// ---- 03 Work item page ----

explainer!(
    ITEM_WORK,
    "item-work",
    "**Work** is what changes hourly: open requests, the chats running under this item, its child items, the queue \
     of work waiting for a slot, and anything waiting on a timer."
);

explainer!(
    ITEM_REQUIRED_ACTIONS,
    "item-required-actions",
    "**Required actions** are requests agents raised on this item or its children: asks, choices, approvals, \
     reviews and hand-offs. They are answered here or in Needs you; an open one keeps the item in the **User Action \
     Required** state and rolls the count up to its parents."
);

explainer!(
    ITEM_LAUNCH_ROLES,
    "item-launch-roles",
    "**Launch roles** set which model, effort and context window each kind of chat is started with under this item: \
     Worker, Reviewer, Verifier, Lead, Manager, Coordinator. **From** says where the value comes from (this item, \
     the project, the Space, or built in); a **suggestion** is Mast's model-fit advice from past runs, which you \
     accept or ignore."
);

explainer!(
    ITEM_CONTEXT,
    "item-context",
    "**Context** is what every chat under this item is told. **Instructions** are the standing text you write, \
     inherited down the tree. **Directives** are rules you stated in chat that Mast recorded (D-numbers), with \
     in-force, proposed and retired states. **Artifacts** are plans and docs agents published; **Documentation** is \
     the living-docs ledger."
);

explainer!(
    ITEM_PROJECT,
    "item-project",
    "**Project** settings apply to the whole subtree: whether it has a Manager, where new worker items go, whether \
     each chat gets its own worktree and runs on Auto approval, and where builds run. **Swarm** is the control room \
     for Leads, quota and the verification matrix."
);

learn_strip!(
    ITEM_PAGE,
    "item-page",
    "Everything about one work item on one scrolling page. For a project it is also the dashboard: who manages it, \
     which branch it lands on, and what needs you.",
    "Sections open and close; a closed header still shows its summary chips. Mast remembers your choice per kind of \
     item. A section that needs you (an open request, a draft you are editing) stays open on its own.",
    "**Start Chat** launches a worker here with the launch roles below. **New child** adds an item under this one. \
     Edit the instructions in Context; a running chat is told on its next turn."
);

// ---- 04 Needs you ----

explainer!(
    NEEDS_BLOCKING,
    "needs-blocking",
    "A worker that raised one of these is **paused until you answer**. A **choice** offers numbered options and an \
     Other field; an **ask** takes a free reply; an **approval** is a command the worker may not run on its own \
     (builds on a shared slot, host changes). Your answer goes straight into the chat and resolves the card."
);

explainer!(
    NEEDS_READY,
    "needs-ready",
    "Nothing here is waiting on you to continue; it is finished work or a review. **Ready to merge** is a hand-off \
     card: the worker tested a commit, a cross-family reviewer read it, and the facts (tests, clippy, PR state, diff \
     size) are on the card so you can approve the merge without opening the chat. A **directive review** lists rule \
     changes since your last approved set."
);

explainer!(
    NEEDS_NOTICES,
    "needs-notices",
    "Notices are FYI only: one line, Dismiss, nothing blocked."
);

explainer!(
    NEEDS_CARD_CAP,
    "needs-card-cap",
    "**Every card has a maximum height** (340 px; 232 px in Compact). The title and the action buttons never scroll \
     away: long content such as a command shows its first lines with **Show all**, and once opened it scrolls inside \
     the card, so the action buttons stay in view without scrolling the list."
);

learn_strip!(
    NEEDS_YOU,
    "needs-you",
    "Every open request from every chat, in one list, grouped by what it blocks. The Needs you entry in the Overview \
     shows the same count; the menu bar item lists the same cards.",
    "Agents raise requests with a kind and a priority; Mast orders them oldest first within a group. A card is \
     resolved when you reply, pick, approve or decline; the originating chat gets your answer as a message. A Space \
     can auto-resolve a merge card when its PR merges.",
    "**1**–**9** pick an option on a choice card. The filters narrow the list to one kind. The right column shows \
     the origin chat's last message; **Open chat** jumps in when you need more."
);

// ---- 05 Dialogs ----

explainer!(
    START_CHAT_AGENT,
    "start-chat-agent",
    "**Agent** is the harness (Claude Code, Codex, Antigravity); **Model** and **Reasoning** set capability and \
     cost. **Context window** caps how much history is resent each call, which is what keeps a long worker cheap. \
     **Approvals**: Auto lets the chat run tools without asking; Ask prompts you for each."
);

explainer!(
    START_CHAT_WHERE,
    "start-chat-where",
    "**Where it runs**: a new worktree gives the chat its own checkout and branch so it cannot collide with other \
     workers; the existing checkout shares yours; the Space folder with no worktree runs on the default branch."
);

explainer!(
    NEW_ITEM,
    "new-item",
    "A **work item** is a node in the outline: it holds chats and carries instructions and launch settings. \
     Placement decides where it sits among its siblings."
);

explainer!(
    HAND_OFF,
    "hand-off",
    "**Hand off** replaces a long-running orchestrator with a fresh chat on the same item and worktree. The \
     successor gets the summary, the current directive list and the workers that move with it; the old chat is \
     archived. Mast does this on its own at 80–92% of the context window; this dialog is the manual version."
);

// ---- 06 Settings ----

explainer!(
    APPEARANCE_LAYOUT,
    "appearance-layout",
    "**Layout** is per device and applies at once. Compact also changes row height, type size and panel sizes. Help \
     cards in Guided can be dismissed one by one; **Show help cards again** brings them back."
);

explainer!(
    TOKEN_USAGE,
    "token-usage",
    "**Token usage** is read from each harness's own reports on this device, so it is what the provider counted, not \
     an estimate. **Cache read share** is the share of input the provider served from its prompt cache (cheap); \
     **Output** includes reasoning where reported. **Efficiency findings** flag repeated reads, empty searches and \
     re-sent instructions that cost tokens for nothing."
);

/// The Accounts help card body (title "Accounts and caps").
pub const ACCOUNTS_CARD: &str = "Each provider reports **usage windows** (a 5-hour window, a weekly one, a daily \
     one). The **hard cap** is where Mast stops starting agent-led work on that provider, so the rest stays free for \
     your own chats; the **freeze cap** is where it stops even reserving room. A **managed** account is one Mast \
     signed in on its own, for scheduled tasks, with credentials kept apart from yours. Set the caps under Quota caps \
     below.";

// ---- 07 Scheduled ----

/// The Scheduled help card body (title "Scheduled tasks").
pub const SCHEDULED_CARD: &str = "A **scheduled task** runs a prompt on a timer on one device, in a chosen \
     directory, with a chosen agent and model. **Background** runs stay out of Overview and attach to a work item; \
     **Interactive** runs show their latest run in the rail. The switch at the end of its row pauses or resumes it. \
     A run missed while the device slept starts if it is still within the task's grace period; otherwise use **Run \
     now**.";

explainer!(
    SCHEDULED_EACH_RUN,
    "scheduled-each-run",
    "**Each run**: Start a new chat starts clean every time; Continue the same chat resumes the previous run's chat \
     so the task can build on its own earlier output. The run publishes its result as an artifact you can read from \
     any chat."
);

learn_strip!(
    SCHEDULED,
    "scheduled",
    "Every task on the chosen device, with its next run, last result and agent, and the selected task's definition \
     and history beside it.",
    "The device at the top must be awake and running Mast's engine when a task is due. A run is an ordinary chat \
     under the task's work item; failures (provider cap, exit code) show in the row and in Runs, and a failed run can \
     be replied to like any chat.",
    "**New task** opens the definition on the right. **Archive runs** clears old background runs; **Import from \
     Claude** brings in schedules Claude Code already has."
);

// ---- 08 Review ----

/// The review walkthrough help card body (title "Walkthrough").
pub const WALKTHROUGH_CARD: &str = "A **walkthrough** is the author's (or the reviewing agent's) ordered tour of a \
     change: steps with the hunks that belong to each and the risks it flagged. **All changes** shows every file in \
     order instead. A draft comment stays on your machine until you Submit; a **suggestion** is a comment the author \
     can apply with one click on GitHub.";

explainer!(
    REVIEW_AGENT,
    "review-agent",
    "When a worker reports a tested commit, Mast starts one **cross-family reviewer** on it (a different provider \
     from the author). Its verdict and findings land here and on the Ready-to-merge card; **CLEAR** means nothing \
     blocking."
);

learn_strip!(
    REVIEW,
    "review",
    "A pull request or branch in one window: the files, the diff with its conversations, and your review. It works \
     for a worker's branch before a PR exists, too.",
    "Viewed marks are per hunk and survive a rebase: a hunk keeps its mark if its lines are unchanged on the new \
     head. Files changed since you last looked are listed first; files the new head dropped are listed as removed. \
     Posting goes through your own gh login as one review against the head you read.",
    "Follow the steps in the tour, or switch to **All changes**. **Add to chat** sends a hunk to the worker as a code \
     reference. **Submit review…** posts your drafts."
);

// ---- 09 Artifacts ----

/// The pinned-plan help card body (title "Plan").
pub const PLAN_CARD: &str = "An **artifact** is a document an agent published for you to read in Mast instead of in \
     a chat: a plan, a diagram, a comparison. It is stored with the work item under .mast/artifacts, outside git, and \
     every re-publish with the same title adds a **revision**. One artifact can be pinned as the item's **plan**; \
     Leads and Workers read that plan to scope their work. **Promote to docs/plans/** copies the current revision \
     into the repository as a snapshot.";

explainer!(
    ARTIFACT_OPTIONS,
    "artifact-options",
    "An **options** artifact holds several candidates rendered at the same design width so the comparison is fair. \
     **Pick this** records your choice with an optional note, resolves the Required Action the agent raised for it, \
     and tells the agent; you can withdraw a pick until the agent acts on it."
);

learn_strip!(
    ARTIFACT,
    "artifact",
    "A pinned plan read as a document, with its open questions in place and a contents rail that doubles as the \
     question and comment index.",
    "A plan's **questions** (Q-n) are cards the agent wrote into the text. A blocking one becomes its own Required \
     Action; the rest roll up into one. Answering here sends the answer to the publishing chat, marks the card \
     answered and resolves the action; the agent then publishes a new revision. **Compare** shows what changed \
     between revisions.",
    "Answer in the card, or from Needs you. **Comments** attach to a passage and are marked addressed when a later \
     revision changes it. Ask for a plan with: \"Plan this, publish it as an artifact, and put the open decisions in \
     as questions.\""
);

// ---- 10 Status ----

explainer!(
    RUNNING,
    "running",
    "The **running chats** popover is the live view of the engine: every chat mid-turn, every build in the queue, \
     and anything that stopped unread. It opens from the lamp in the top bar or **{mod-alt-r}**."
);

explainer!(
    PALETTE,
    "palette",
    "The **command palette** (**{mod-k}**) is the fastest route to anything: an action on the selected row, a chat by \
     title, an item or an artifact. Type a few letters; matches are highlighted. **{enter}** opens, **{mod-enter}** opens an item \
     or artifact in the right pane instead."
);

learn_strip!(
    STATUS,
    "status",
    "The surfaces that answer \"what is Mast doing right now\" without opening a chat: this popover, the command \
     palette and the menu bar item.",
    "Builds come first because they gate chats. A build row shows its slot and queue position; **Approve** appears \
     when a worker asked to run something on a shared slot. An interrupted chat (credit limit, crash) offers \
     **Resume**.",
    "**Resume all** restarts every interrupted chat. **Restart when idle** installs a new Mast build the next time \
     nothing is running. The same status words and colours are used here as in the rail, so a glance at the lamp \
     tells you whether to open the window."
);

// ---- 11 Directives, Swarm and living docs ----

/// The directive review card's help card body (title "Directive review").
pub const DIRECTIVE_CARD: &str = "A **directive** is one rule, decision or preference you stated in chat, recorded \
     by the Manager with an id. It steers every later chat under its scope and replaces the old wording wherever Mast \
     can reach it (memory notes, status records, instructions). **Confirm / Undo** rows cite your own words and are \
     already in force. **Accept / Reject** rows are an agent's proposal and are not. **Edit** approves with new \
     wording.";

explainer!(
    DIRECTIVE_DIFF,
    "directive-diff",
    "**Open diff** compares the last set you approved with the set now, row by row, and lists every **copy** of a \
     directive and what Mast did with it: a memory note gets a SUPERSEDED banner, a status record is rewritten, a \
     document that still quotes the old wording is marked **owes an update** in the living-docs ledger. The closing \
     note is exactly what the next hand-off tells the successor chat."
);

/// The Swarm section's help card body (title "Swarm").
pub const SWARM_CARD: &str = "**Swarm** is the three-tier run of a project: the **Manager** owns the spec and the \
     plan, starts up to four **Leads**, each of which runs one subsystem's items with up to six **Workers**. Leads \
     report digests upward; the Manager never sees worker tool loops. Quota is shared through the broker, which \
     pauses launches at the hard cap.";

explainer!(
    SWARM_MATRIX,
    "swarm-matrix",
    "The **verification matrix** comes from the pinned plan's **requirements**: every REQ must map to at least one \
     ticket, one acceptance command and one doc. A row is **Traced** when all three are in place and its docs are \
     fresh; a **Gap** is a missing link or a drifted doc. Click a row to see the proof behind each cell."
);

/// The living-docs ledger's help card body (title "Living docs").
pub const LIVING_DOCS_CARD: &str = "A **living doc** is a repository file or artifact the project promises to keep \
     current. It gets **watch paths**: when a commit lands through the merge queue that touches a watched path \
     without also changing the doc, the doc becomes **owed**. A retired directive the doc still quotes also makes it \
     owed. A link, tool name or command in the doc that no longer exists makes it **drifted**; that check reads \
     backticks and costs no tokens. Owed and drifted docs travel to the next Manager across a hand-off so nothing is \
     forgotten.";

explainer!(
    LIVING_DOCS_ACTIONS,
    "living-docs-actions",
    "**Update…** starts a chat under the owner item with this delta as its task; the row clears on its own once the \
     old wording is gone from the file. **Dismiss** clears the delta without touching the file. **Exempt** records \
     that a specific commit needed no doc change, with a reason, so that land stops owing."
);

/// Every explainer, for the catalogue tests.
pub static EXPLAINERS: &[&Explainer] = &[
    &OVERVIEW_RAIL,
    &ITEM_PANE,
    &ITEM_PANE_ASK,
    &OUTLINE,
    &MOVE_UNDER,
    &VIEW_OPTIONS,
    &ITEM_WORK,
    &ITEM_REQUIRED_ACTIONS,
    &ITEM_LAUNCH_ROLES,
    &ITEM_CONTEXT,
    &ITEM_PROJECT,
    &NEEDS_BLOCKING,
    &NEEDS_READY,
    &NEEDS_NOTICES,
    &NEEDS_CARD_CAP,
    &START_CHAT_AGENT,
    &START_CHAT_WHERE,
    &NEW_ITEM,
    &HAND_OFF,
    &APPEARANCE_LAYOUT,
    &TOKEN_USAGE,
    &SCHEDULED_EACH_RUN,
    &REVIEW_AGENT,
    &ARTIFACT_OPTIONS,
    &RUNNING,
    &PALETTE,
    &DIRECTIVE_DIFF,
    &SWARM_MATRIX,
    &LIVING_DOCS_ACTIONS,
];

/// Every strip: pages 1, 3, 4, 7, 8, 9 and 10.
pub static STRIPS: &[&LearnStrip] = &[
    &WORKSPACE, &ITEM_PAGE, &NEEDS_YOU, &SCHEDULED, &REVIEW, &ARTIFACT, &STATUS,
];

/// The help card bodies that carry `**bold**`, for the catalogue tests.
pub static CARD_BODIES: &[&str] = &[
    ACCOUNTS_CARD,
    SCHEDULED_CARD,
    WALKTHROUGH_CARD,
    PLAN_CARD,
    DIRECTIVE_CARD,
    SWARM_CARD,
    LIVING_DOCS_CARD,
];

/// `text` with each `{combo}` placeholder spelt for this platform
/// ([`crate::settings::badge_combo`]): "⌘K" on macOS, "Ctrl+K" elsewhere.
pub fn fill_keys(text: &str) -> String {
    fill_keys_on(cfg!(target_os = "macos"), text)
}

/// [`fill_keys`] for an explicit platform.
pub fn fill_keys_on(mac: bool, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        out.push_str(&rest[..start]);
        out.push_str(&crate::settings::badge_combo_on(
            mac,
            &rest[start + 1..start + len],
        ));
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_texts() -> Vec<&'static str> {
        let mut texts: Vec<&str> = EXPLAINERS.iter().map(|e| e.text).collect();
        for strip in STRIPS {
            texts.extend([strip.what, strip.how, strip.usage]);
        }
        texts.extend(CARD_BODIES.iter().copied());
        texts
    }

    #[test]
    fn keys_are_spelt_for_the_platform() {
        for text in all_texts() {
            let linux = fill_keys_on(false, text);
            assert!(
                !linux.contains(['⌘', '⌥', '⇧', '⌃', '↩', '{', '}']),
                "{linux}"
            );
        }
        assert!(fill_keys_on(false, PALETTE.text).contains("**Ctrl+K**"));
        assert!(fill_keys_on(false, PALETTE.text).contains("**Ctrl+Enter**"));
        assert!(fill_keys_on(true, PALETTE.text).contains("**⌘K**"));
    }

    #[test]
    fn key_placeholders_match_the_bindings() {
        let open_item = format!("{{{}}}", crate::shell::OPEN_ITEM_TAB_COMBO);
        let running = format!("{{{}}}", crate::shell::TOGGLE_RUNNING_CHATS_COMBO);
        assert!(WORKSPACE.usage.contains(&open_item));
        assert!(WORKSPACE.usage.contains(&running));
        assert!(RUNNING.text.contains(&running));
    }

    fn balanced(text: &str) -> bool {
        text.matches("**").count().is_multiple_of(2)
    }

    #[test]
    fn every_text_has_balanced_bold_markers() {
        for explainer in EXPLAINERS {
            assert!(balanced(explainer.text), "{}", explainer.id);
        }
        for strip in STRIPS {
            for text in [strip.what, strip.how, strip.usage] {
                assert!(balanced(text), "{}", strip.page);
            }
        }
        for body in CARD_BODIES {
            assert!(balanced(body), "{body}");
        }
    }

    #[test]
    fn ids_and_dismiss_keys_are_unique_and_prefixed() {
        let mut keys: Vec<&str> = EXPLAINERS.iter().map(|e| e.dismiss_key).collect();
        keys.extend(STRIPS.iter().map(|s| s.dismiss_key));
        let count = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), count, "duplicate dismissal key");
        for explainer in EXPLAINERS {
            assert_eq!(explainer.dismiss_key, format!("explainer-{}", explainer.id));
        }
        for strip in STRIPS {
            assert_eq!(strip.dismiss_key, format!("learn-{}", strip.page));
        }
    }

    #[test]
    fn strips_cover_the_mockup_pages() {
        let pages: Vec<&str> = STRIPS.iter().map(|s| s.page).collect();
        assert_eq!(
            pages,
            [
                "workspace",
                "item-page",
                "needs-you",
                "scheduled",
                "review",
                "artifact",
                "status"
            ]
        );
    }
}
