//! Deterministic description of the small fixture world.
//!
//! This is a pure description: no host clock, random source, account or
//! filesystem. `materialize` turns it into repos and engine stores. One seed
//! drives every generated identifier and content choice; every timestamp is
//! relative to [`EPOCH_MS`].

use serde_json::{Value, json};

/// Fixed epoch for every timestamp in the world (same instant as the UI
/// snapshot fixture).
pub const EPOCH_MS: i64 = 1_788_900_000_000;

/// User messages the `handoff-directives` preset appends to the chats its agents cite, as
/// `(message id, text)`. Chat 0 (project A) holds the first two, chat 2 (project B) the third.
pub const HANDOFF_DIRECTIVES_SLOTS_MESSAGE: (&str, &str) = (
    "user-1",
    "From now on, build on the laptop only when the desktop slots are full.",
);
pub const HANDOFF_DIRECTIVES_STORE_MESSAGE: (&str, &str) = (
    "user-2",
    "Stop using the sqlite fixture store in tests; use the in-memory store instead.",
);
pub const HANDOFF_DIRECTIVES_CRASH_MESSAGE: (&str, &str) = (
    "user-1",
    "Always reproduce a crash on a clean worktree before you file it.",
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeState {
    Clean,
    /// Has an uncommitted change and an untracked file.
    Dirty,
    /// Created, then its directory removed (git still lists it as prunable).
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceFixture {
    pub id: String,
    pub name: String,
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFixture {
    pub space_id: String,
    pub repository: String,
    pub main: bool,
    pub path: String,
    pub branch: String,
    pub state: WorktreeState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFixture {
    pub id: String,
    pub title: String,
    pub space_id: String,
    pub worktree: String,
    pub archived: bool,
    /// Transcript entries in `SessionMessageEntry` wire shape.
    pub entries: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemFixture {
    pub id: String,
    /// Operation id the engine derives `id` from.
    pub operation_id: String,
    pub space_id: String,
    pub title: String,
    pub parent: Option<usize>,
    /// `pending`, `active` or `completed`.
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFixture {
    pub item: usize,
    pub chat: usize,
    pub text: String,
    pub detail: String,
    pub answered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledFixture {
    pub id: String,
    pub title: &'static str,
    pub pinned: bool,
}

/// The `review-dock` walkthrough: a `mast.review/v1` sidecar for PR #312.
const REVIEW_DOCK_SIDECAR: &str = r#"{
  "schema": "mast.review/v1",
  "pr": {"repo": "fixture/space-0", "number": 312, "headSha": "a683ce9f00000000000000000000000000000000", "baseSha": "9f1e2c0000000000000000000000000000000000"},
  "summary": "Role rows and the combine setting.",
  "steps": [
    {"id": "s1", "title": "Combine-with-item setting", "file": "src/settings.rs", "hunks": [{"newStart": 1, "newEnd": 4}], "what": "Adds the setting.", "why": "Rows fold pinned chats.", "risk": "low", "riskNote": "", "tags": []},
    {"id": "s2", "title": "Role rows render with rail and badge", "file": "src/rows.rs", "hunks": [{"newStart": 1, "newEnd": 8}], "what": "Draws the role rail.", "why": "Roles read at a glance.", "risk": "none", "riskNote": "", "tags": []},
    {"id": "s3", "title": "Combined row hoisting", "file": "src/rows.rs", "hunks": [{"newStart": 20, "newEnd": 30}], "what": "Keeps only the combined kids.", "why": "A collapsed ancestor hoists the row.", "risk": "high", "riskNote": "Check the early return.", "tags": []}
  ],
  "highlights": [],
  "questions": [],
  "suggestedComments": []
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactFixture {
    pub item: usize,
    pub title: &'static str,
    pub body: &'static str,
    /// Index in `chats` of the chat a Review artifact belongs to; `None`
    /// registers an ordinary artifact on `item`.
    pub review_chat: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmallWorld {
    pub preset: &'static str,
    pub shape: Option<crate::shape::WorldShape>,
    pub seed: u64,
    pub clock_ms: i64,
    pub spaces: Vec<SpaceFixture>,
    pub worktrees: Vec<WorktreeFixture>,
    pub chats: Vec<ChatFixture>,
    pub items: Vec<ItemFixture>,
    pub requests: Vec<RequestFixture>,
    pub scheduled: Vec<ScheduledFixture>,
    pub artifacts: Vec<ArtifactFixture>,
}

impl SmallWorld {
    pub const PRESET: &'static str = "small";
    pub const SCHEDULED_PINS: &'static str = "scheduled-pins";
    pub const WORK_ITEM_REVIEW: &'static str = "work-item-review";
    /// The small world with a review walkthrough on chat 0, "Review the
    /// workspace" (R17): three steps, one of them a risk.
    pub const REVIEW_DOCK: &'static str = "review-dock";
    /// The small world with a build queue (see `materialize::attach_build_queue`).
    pub const BUILDS: &'static str = "builds";
    /// A composer queue with a reply, an agent relay, and an automated row needing review.
    pub const COMPOSER_QUEUE: &'static str = "composer-queue";
    /// The small world with a project and a Space Worker model default (see
    /// `materialize::seed_model_defaults`): item 3 is marked a project.
    pub const ITEM_MODEL_DEFAULTS: &'static str = "item-model-defaults";
    /// `item-model-defaults` plus a model-fit ledger whose runs make the engine suggest a Worker model
    /// for the project (see `materialize::seed_model_fit_ledger`).
    pub const MODEL_SUGGESTIONS: &'static str = "model-suggestions";
    /// The small world with one open Ask (see `materialize::seed_needs_you_ask`): chat 0 asks a question
    /// on item 3, so Needs You has a card to answer in place.
    pub const NEEDS_YOU_ASK: &'static str = "needs-you-ask";
    /// The small world with chat 0 holding the Lead role on item 3, so its Details tab applies.
    pub const ROLES_DETAILS_TAB: &'static str = "roles-details-tab";
    pub const ROLES_DETAILS_TAB_ITEM: usize = 3;
    pub const ROLES_DETAILS_TAB_CHAT: usize = 0;
    /// The chat the `roles-details-tab` preset starts under the role chat ("Retry after failure"),
    /// launched as its Reviewer.
    pub const ROLES_DETAILS_TAB_REPORT: usize = 3;
    /// The rest of the `roles-details-tab` role tree, three levels deep: chat 1 is the Manager of
    /// "Features" (item 1, a project), chat 4 the Coordinator of "Keyboard navigation" (item 4,
    /// under item 3), and chat 2 a chat the Lead started with launch role Verifier.
    pub const ROLES_DETAILS_TAB_MANAGER: (usize, usize) = (1, 1);
    pub const ROLES_DETAILS_TAB_COORDINATOR: (usize, usize) = (4, 4);
    pub const ROLES_DETAILS_TAB_VERIFIER: usize = 2;
    /// The small world with "Features" (item 1) a project whose Manager is chat 0, chat 1 the
    /// Manager (Lead) of its child "Add search to the sidebar" (item 3) and chat 2 the Coordinator
    /// of its child "Dark theme polish" (item 7): one row per role kind. "Keyboard navigation"
    /// (item 4, under item 3) holds no role, so Set Lead can start one under the Lead.
    pub const ROLES_ROWS: &'static str = "roles-rows";
    pub const ROLES_ROWS_PROJECT: usize = 1;
    /// `(role, item index, chat index)` for every role the preset adopts.
    pub const ROLES_ROWS_ROLES: [(mast_proto::StandingRoleKind, usize, usize); 3] = [
        (mast_proto::StandingRoleKind::Manager, 1, 0),
        (mast_proto::StandingRoleKind::Lead, 3, 1),
        (mast_proto::StandingRoleKind::Coordinator, 7, 2),
    ];
    /// `roles-rows` plus a Space Manager: chat 3 holds the role (turned on, adopted) and has
    /// published the Space status [`SPACE_MANAGER_STATUS`] (two asks, two projects).
    pub const SPACE_MANAGER: &'static str = "space-manager";
    pub const SPACE_MANAGER_CHAT: usize = 3;
    /// `roles-rows` with "Bugs" (item 2) a second project and the Space Manager off and never
    /// started: the first-start flow (enable, placeholder, Start) begins here.
    pub const SPACE_MANAGER_START: &'static str = "space-manager-start";
    /// `roles-rows` plus Chats with launch roles in "Add search to the sidebar" (item 3), so the
    /// outline draws a Reviewer, a Verifier and a Worker row (Outline C). Chat 5 is the Worker,
    /// added by the preset.
    pub const ROLES_OUTLINE_C: &'static str = "roles-outline-c";
    /// `(chat index, item index, launch role)` for every Chat the preset seeds a role on.
    pub const ROLES_OUTLINE_C_CHATS: [(usize, usize, mast_proto::LaunchRole); 3] = [
        (3, 3, mast_proto::LaunchRole::Reviewer),
        (4, 3, mast_proto::LaunchRole::Verifier),
        (5, 3, mast_proto::LaunchRole::Worker),
    ];
    /// Index in `items` of the project the `item-model-defaults` preset marks.
    pub const ITEM_MODEL_DEFAULTS_PROJECT: usize = 3;
    /// The small world with two projects whose directive sets await review (see
    /// `materialize::seed_directives`). Project A (item 3) holds the Needs You card flow and its
    /// agent chat is chat 0; project B (item 8) holds the hand-off dialog flow and its chat is
    /// chat 2, "Verify the changes".
    pub const HANDOFF_DIRECTIVES: &'static str = "handoff-directives";
    pub const HANDOFF_DIRECTIVES_PROJECT_A: usize = 3;
    pub const HANDOFF_DIRECTIVES_PROJECT_B: usize = 8;
    pub const HANDOFF_DIRECTIVES_CHAT_A: usize = 0;
    pub const HANDOFF_DIRECTIVES_CHAT_B: usize = 2;
    /// The two projects' work item ids. They do not depend on the seed, so a scenario can name
    /// them: `#directive-card-<id>`.
    pub const HANDOFF_DIRECTIVES_PROJECT_A_ID: &'static str = "cb110fa21791f9627f49ae2ac2f60190";
    pub const HANDOFF_DIRECTIVES_PROJECT_B_ID: &'static str = "18e028c64e0d1712f617b405fde1acea";

    /// The small world with a Manager (chat 0, project item 3), a Lead (chat 1, item 4) and a worker
    /// (chat 3) parented to the Manager. Chat 4 is hosted on another device and parented to the Lead, so moving it is refused.
    pub const REPARENT: &'static str = "reparent";
    pub const REPARENT_PROJECT: usize = 3;
    pub const REPARENT_LEAD_ITEM: usize = 4;
    pub const REPARENT_MANAGER_CHAT: usize = 0;
    pub const REPARENT_LEAD_CHAT: usize = 1;
    pub const REPARENT_WORKER_CHAT: usize = 3;
    pub const REPARENT_REMOTE_CHAT: usize = 4;

    /// The small world with project item 3 ("Add search to the sidebar"), a Lead (chat 1) over item 4,
    /// and a pinned plan whose requirements matrix has a traced, a blocked, a gap and a docs-owed row
    /// (see `materialize::seed_swarm_matrix`).
    pub const SWARM_MATRIX: &'static str = "swarm-matrix";
    pub const SWARM_MATRIX_PROJECT: usize = 3;
    pub const SWARM_MATRIX_LEAD_ITEM: usize = 4;
    pub const SWARM_MATRIX_LEAD_CHAT: usize = 1;
    /// The small world with item 3 ("Add search to the sidebar") marked a project and a living-docs
    /// ledger for it (see `materialize::seed_living_docs`): `docs/notes.md` owes an update for D-35 and
    /// `README.md` is fresh.
    pub const LIVING_DOCS: &'static str = "living-docs";
    pub const LIVING_DOCS_PROJECT: usize = 3;

    pub fn preset_name(preset: &str) -> Result<&'static str, String> {
        match preset {
            Self::PRESET => Ok(Self::PRESET),
            Self::SCHEDULED_PINS => Ok(Self::SCHEDULED_PINS),
            Self::WORK_ITEM_REVIEW => Ok(Self::WORK_ITEM_REVIEW),
            Self::REVIEW_DOCK => Ok(Self::REVIEW_DOCK),
            Self::BUILDS => Ok(Self::BUILDS),
            Self::COMPOSER_QUEUE => Ok(Self::COMPOSER_QUEUE),
            Self::ITEM_MODEL_DEFAULTS => Ok(Self::ITEM_MODEL_DEFAULTS),
            Self::HANDOFF_DIRECTIVES => Ok(Self::HANDOFF_DIRECTIVES),
            Self::MODEL_SUGGESTIONS => Ok(Self::MODEL_SUGGESTIONS),
            Self::ROLES_DETAILS_TAB => Ok(Self::ROLES_DETAILS_TAB),
            Self::ROLES_ROWS => Ok(Self::ROLES_ROWS),
            Self::SPACE_MANAGER => Ok(Self::SPACE_MANAGER),
            Self::SPACE_MANAGER_START => Ok(Self::SPACE_MANAGER_START),
            Self::ROLES_OUTLINE_C => Ok(Self::ROLES_OUTLINE_C),
            Self::REPARENT => Ok(Self::REPARENT),
            Self::SWARM_MATRIX => Ok(Self::SWARM_MATRIX),
            Self::LIVING_DOCS => Ok(Self::LIVING_DOCS),
            Self::NEEDS_YOU_ASK => Ok(Self::NEEDS_YOU_ASK),
            _ => Err(format!("unknown preset {preset:?}")),
        }
    }

    pub fn from_preset(preset: &str, seed: u64) -> Result<Self, String> {
        let mut world = Self::small(seed);
        world.preset = Self::preset_name(preset)?;
        match world.preset {
            Self::ROLES_OUTLINE_C => {
                // The Worker: a sixth chat shaped like "Fresh chat".
                let worker = ChatFixture {
                    id: format!("chat-outline-c-{seed:016x}"),
                    title: "Index the search results".into(),
                    ..world.chats[4].clone()
                };
                world.chats.push(worker);
            }
            Self::SCHEDULED_PINS => {
                world.scheduled = [("Weekly report", false), ("Morning briefing", false)]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (title, pinned))| ScheduledFixture {
                        id: format!("fixture-task-{seed}-{index}"),
                        title,
                        pinned,
                    })
                    .collect();
            }
            Self::WORK_ITEM_REVIEW => {
                world.artifacts.push(ArtifactFixture {
                    item: 3,
                    title: "Search acceptance notes",
                    body: "# Search acceptance notes\n\nOpen search from the sidebar.",
                    review_chat: None,
                });
            }
            Self::REVIEW_DOCK => {
                world.artifacts.push(ArtifactFixture {
                    item: 3,
                    title: "Review fixture",
                    body: REVIEW_DOCK_SIDECAR,
                    review_chat: Some(0),
                });
            }
            Self::HANDOFF_DIRECTIVES => {
                // Fixed operation ids give both projects ids that do not depend on the seed.
                for (index, operation_id) in [
                    (Self::HANDOFF_DIRECTIVES_PROJECT_A, "handoff-directives-project-a"),
                    (Self::HANDOFF_DIRECTIVES_PROJECT_B, "handoff-directives-project-b"),
                ] {
                    let item = &mut world.items[index];
                    item.operation_id = operation_id.into();
                    item.id = mast_proto::derive_id(operation_id, mast_proto::roles::ITEM);
                }
                // Same spacing as `transcript`: chat `n` starts `n` ten-minute steps after the clock.
                let started = |chat: usize| world.clock_ms + chat as i64 * 600_000;
                let (at_a, at_b) = (
                    started(Self::HANDOFF_DIRECTIVES_CHAT_A),
                    started(Self::HANDOFF_DIRECTIVES_CHAT_B),
                );
                let reply = |id: &str, at: i64| assistant(id, vec![text("a0", "Understood.")], at);
                let (slots, store, crash) = (
                    HANDOFF_DIRECTIVES_SLOTS_MESSAGE,
                    HANDOFF_DIRECTIVES_STORE_MESSAGE,
                    HANDOFF_DIRECTIVES_CRASH_MESSAGE,
                );
                let chat_a = [
                    user(slots.0, slots.1, at_a + 2_000),
                    reply("assistant-1", at_a + 3_000),
                    user(store.0, store.1, at_a + 4_000),
                    reply("assistant-2", at_a + 5_000),
                ];
                let chat_b = [user(crash.0, crash.1, at_b + 2_000), reply("assistant-1", at_b + 3_000)];
                world.chats[Self::HANDOFF_DIRECTIVES_CHAT_A].entries.extend(chat_a);
                world.chats[Self::HANDOFF_DIRECTIVES_CHAT_B].entries.extend(chat_b);
                // Chat B is handed off, and a hand-off refuses a chat whose execution root is gone,
                // so keep the worktree the base world deletes.
                let worktree = world.chats[Self::HANDOFF_DIRECTIVES_CHAT_B].worktree.clone();
                for fixture in world.worktrees.iter_mut().filter(|fixture| fixture.path == worktree) {
                    fixture.state = WorktreeState::Clean;
                }
            }
            _ => {}
        }
        Ok(world)
    }

    /// Small preset at the fixed epoch.
    pub fn small(seed: u64) -> Self {
        Self::new(seed, EPOCH_MS)
    }

    /// Construct fixture identities and content from `seed` and `clock_ms`.
    pub fn new(seed: u64, clock_ms: i64) -> Self {
        let mut state = seed;
        let mut next = move || {
            // SplitMix64 makes the sequence independent of platform hashers.
            state = state.wrapping_add(0x9e3779b97f4a7c15);
            let mut value = state;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
            value ^ (value >> 31)
        };
        let mut id = |kind: &str| format!("{kind}-{:016x}", next());
        let space_id = id("space");
        let spaces = vec![SpaceFixture {
            id: space_id.clone(),
            name: "Fixture project".into(),
            repository: "space-0".into(),
        }];
        let states = [
            WorktreeState::Clean,
            WorktreeState::Dirty,
            WorktreeState::Deleted,
        ];
        let worktrees: Vec<_> = states
            .iter()
            .enumerate()
            .map(|(index, state)| WorktreeFixture {
                space_id: space_id.clone(),
                repository: "space-0".into(),
                main: false,
                path: format!("worktree-{index}"),
                branch: format!("feature/fixture-{index}"),
                state: *state,
            })
            .collect();
        let titles = [
            "Review the workspace",
            "Design review",
            "Verify the changes",
            "Retry after failure",
            "Fresh chat",
        ];
        let chats: Vec<_> = titles
            .iter()
            .enumerate()
            .map(|(index, title)| ChatFixture {
                id: id("chat"),
                title: (*title).into(),
                space_id: space_id.clone(),
                worktree: worktrees[index % worktrees.len()].path.clone(),
                archived: false,
                entries: transcript(index, clock_ms),
            })
            .collect();
        // Outline: a root, Features and Bugs containers, nested items.
        // (title, parent index, status)
        let outline: [(&str, Option<usize>, &'static str); 12] = [
            ("Fixture project", None, "active"),
            ("Features", Some(0), "active"),
            ("Bugs", Some(0), "active"),
            ("Add search to the sidebar", Some(1), "active"),
            ("Keyboard navigation", Some(3), "active"),
            ("Search results grouping", Some(3), "pending"),
            ("Export transcript", Some(1), "completed"),
            ("Dark theme polish", Some(1), "pending"),
            ("Crash when a worktree is deleted", Some(2), "active"),
            ("Stale chat after restart", Some(2), "completed"),
            ("Scroll jumps on long diffs", Some(2), "active"),
            ("Tooltip clipped at window edge", Some(2), "pending"),
        ];
        let items: Vec<_> = outline
            .iter()
            .enumerate()
            .map(|(index, (title, parent, status))| {
                let operation_id = format!("{}-item-{index}", id("op"));
                ItemFixture {
                    id: mast_proto::derive_id(&operation_id, mast_proto::roles::ITEM),
                    operation_id,
                    space_id: space_id.clone(),
                    title: (*title).into(),
                    parent: *parent,
                    status,
                }
            })
            .collect();
        let requests = vec![
            RequestFixture {
                item: 3,
                chat: 0,
                text: "Approve the search plan?".into(),
                detail: "Two options: a sidebar filter or a command palette.".into(),
                answered: false,
            },
            RequestFixture {
                item: 8,
                chat: 2,
                text: "Which worktree should the fix land in?".into(),
                detail: "The original worktree was deleted.".into(),
                answered: true,
            },
        ];
        Self {
            preset: Self::PRESET,
            shape: None,
            seed,
            clock_ms,
            spaces,
            worktrees,
            chats,
            items,
            requests,
            scheduled: Vec::new(),
            artifacts: Vec::new(),
        }
    }

    /// Generate synthetic records for a counts-only shape.
    pub fn shaped(
        seed: u64,
        preset: &'static str,
        shape: &crate::shape::WorldShape,
    ) -> Result<Self, String> {
        if shape.spaces == 0
            || shape.repositories == 0
            || shape.chats < shape.archived_chats
            || shape.worktrees_per_repository_median > shape.worktrees_per_repository_max
            || shape.chats_per_space_median > shape.chats_per_space_max
        {
            return Err("inconsistent world shape".into());
        }
        let spaces: Vec<_> = (0..shape.spaces)
            .map(|i| SpaceFixture {
                id: format!("space-{seed:016x}-{i}"),
                name: format!("Fixture Space {i}"),
                repository: format!("repository-{}", i % shape.repositories),
            })
            .collect();
        let mut worktrees = Vec::new();
        for repo in 0..shape.repositories {
            let count = if repo == 0 {
                shape.worktrees_per_repository_max
            } else {
                shape.worktrees_per_repository_median
            };
            for index in 0..count {
                worktrees.push(WorktreeFixture {
                    space_id: spaces[repo % spaces.len()].id.clone(),
                    repository: format!("repository-{repo}"),
                    main: index == 0,
                    path: if index == 0 {
                        format!("../repository-{repo}")
                    } else {
                        format!("repo-{repo}-worktree-{index}")
                    },
                    branch: format!("feature/fixture-{repo}-{index}"),
                    state: WorktreeState::Clean,
                });
            }
        }
        if worktrees.is_empty() && shape.chats > 0 {
            return Err("world shape needs worktrees for chats".into());
        }
        let counts = distribute(
            shape.spaces,
            shape.chats,
            shape.chats_per_space_median,
            shape.chats_per_space_max,
        )?;
        let mut chats = Vec::new();
        for (space, count) in spaces.iter().zip(counts) {
            let repo = &space.repository;
            let trees: Vec<_> = worktrees.iter().filter(|w| &w.repository == repo).collect();
            if count > 0 && trees.is_empty() {
                return Err("Space with chats has no repository worktree".into());
            }
            for index in 0..count {
                let i = chats.len();
                let messages = if i % 10 == 0 {
                    shape.messages_per_chat_p90
                } else {
                    shape.messages_per_chat_median
                };
                chats.push(ChatFixture {
                    id: format!("chat-{seed:016x}-{i}"),
                    title: format!("Fixture chat {i}"),
                    space_id: space.id.clone(),
                    worktree: trees[index % trees.len()].path.clone(),
                    archived: i >= shape.chats - shape.archived_chats,
                    entries: (0..messages)
                        .map(|n| {
                            user(
                                &format!("message-{n}"),
                                "Fixture message.",
                                EPOCH_MS + n as i64,
                            )
                        })
                        .collect(),
                });
            }
        }
        let statuses = [
            ("pending", shape.pending_items),
            ("active", shape.active_items),
            ("completed", shape.completed_items),
        ];
        let mut items = Vec::new();
        for (status, count) in statuses {
            for _ in 0..count {
                let index = items.len();
                let space_index = index % spaces.len();
                let operation_id = format!("fixture-{seed:016x}-item-{index}");
                items.push(ItemFixture {
                    id: mast_proto::derive_id(&operation_id, mast_proto::roles::ITEM),
                    operation_id,
                    space_id: spaces[space_index].id.clone(),
                    title: format!("Fixture item {index}"),
                    parent: if shape.outline_depth > 1 && index >= spaces.len() {
                        Some(if index / spaces.len() < shape.outline_depth {
                            index - spaces.len()
                        } else {
                            space_index
                        })
                    } else {
                        None
                    },
                    status,
                });
            }
        }
        let mut requests = Vec::new();
        let count = shape.open_requests + shape.resolved_requests;
        if count > 0 && (items.is_empty() || chats.is_empty()) {
            return Err("requests need items and chats".into());
        }
        let mut first_chat = std::collections::HashMap::new();
        for (index, chat) in chats.iter().enumerate() {
            first_chat.entry(chat.space_id.as_str()).or_insert(index);
        }
        let eligible: Vec<_> = items.iter().enumerate().filter_map(|(index, item)|
            first_chat.get(item.space_id.as_str()).map(|chat| (index, *chat))).collect();
        if count > 0 && eligible.is_empty() {
            return Err("requests need items in Spaces with chats".into());
        }
        for index in 0..count {
            let (item, chat) = eligible[index % eligible.len()];
            requests.push(RequestFixture {
                item,
                chat,
                text: format!("Fixture request {index}?"),
                detail: "Fixture detail.".into(),
                answered: index >= shape.open_requests,
            });
        }
        Ok(Self {
            preset,
            shape: Some(shape.clone()),
            seed,
            clock_ms: EPOCH_MS,
            spaces,
            worktrees,
            chats,
            items,
            requests,
            scheduled: Vec::new(),
            artifacts: Vec::new(),
        })
    }
}

/// Build a sorted distribution with the requested total, upper median and maximum.
fn distribute(count: usize, total: usize, median: usize, max: usize) -> Result<Vec<usize>, String> {
    if count == 0 || median > max {
        return Err("invalid distribution".into());
    }
    let middle = count / 2;
    let mut values = vec![0; count];
    for value in &mut values[middle..] {
        *value = median;
    }
    values[count - 1] = max;
    let mut remaining = total
        .checked_sub(values.iter().sum())
        .ok_or("distribution total too small")?;
    for i in (0..middle).rev().chain((middle..count - 1).rev()) {
        let limit = if i < middle { median } else { max };
        let increment = remaining.min(limit - values[i]);
        values[i] += increment;
        remaining -= increment;
    }
    if remaining != 0 {
        return Err("distribution total too large".into());
    }
    Ok(values)
}

fn user(id: &str, text: &str, at: i64) -> Value {
    json!({"id":id,"role":"user","parts":[{"id":"t0","kind":"text","text":text}],"createdAt":at,"deviceId":"local"})
}

fn assistant(id: &str, parts: Vec<Value>, at: i64) -> Value {
    json!({"id":id,"role":"assistant","parts":parts,"createdAt":at,"deviceId":"local","status":"complete"})
}

fn text(id: &str, text: &str) -> Value {
    json!({"id":id,"kind":"text","text":text})
}

fn tool(id: &str, call: Value, output: &str) -> Value {
    json!({"id":id,"kind":"tool","call":call,"resolved":true,"output":output})
}

/// Transcript for chat `index`, with timestamps relative to `clock_ms`.
fn transcript(index: usize, clock_ms: i64) -> Vec<Value> {
    let at = clock_ms + index as i64 * 600_000;
    let long = "The layout is built from three regions. The sidebar owns navigation and never \
                scrolls with the transcript. The transcript keeps a comfortable reading width \
                even when the window becomes narrow, and long lines wrap inside it.\n\n\
                - The first list item has enough text to wrap onto another line while its \
                continuation stays aligned with the start of the item.\n\
                - The second item shares the same indentation.\n\n\
                ```rust\nfn validate_layout() {\n    assert!(controls_align());\n}\n```";
    match index {
        0 => vec![
            user("user-0", "Review the workspace layout.", at),
            assistant(
                "assistant-0",
                vec![
                    text("a0", long),
                    tool(
                        "tool-0",
                        json!({"kind":"exec","command":"cargo test"}),
                        "test result: ok. 41 passed",
                    ),
                    tool(
                        "tool-1",
                        json!({"kind":"editFile","path":"src/layout.rs","old_string":"width: 400","new_string":"width: 480"}),
                        "Edited src/layout.rs",
                    ),
                    text(
                        "a1",
                        "I widened the transcript column and re-ran the tests.",
                    ),
                ],
                at + 1_000,
            ),
        ],
        1 => vec![
            user("user-0", "Walk me through the design.", at),
            assistant("assistant-0", vec![text("a0", long)], at + 1_000),
            user("user-1", "Can the sidebar collapse?", at + 2_000),
            assistant(
                "assistant-1",
                vec![text("a0", "Yes. It collapses to the icon rail.")],
                at + 3_000,
            ),
        ],
        2 => vec![
            user("user-0", "Verify the changes.", at),
            assistant(
                "assistant-0",
                vec![
                    tool(
                        "tool-0",
                        json!({"kind":"exec","command":"git diff --stat"}),
                        " src/layout.rs | 2 +-",
                    ),
                    tool(
                        "tool-1",
                        json!({"kind":"exec","command":"cargo check"}),
                        "error[E0425]: cannot find value `width`",
                    ),
                    text(
                        "a0",
                        "The check failed on an unresolved name; I fixed it and re-ran.",
                    ),
                ],
                at + 1_000,
            ),
        ],
        3 => vec![
            user("user-0", "Review the sidebar spacing.", at),
            assistant(
                "assistant-0",
                vec![
                    json!({"id":"error","kind":"error","message":"The service is overloaded. Please try again."}),
                ],
                at + 1_000,
            ),
        ],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_and_clock_determine_the_world_description() {
        let first = SmallWorld::new(42, 946_684_800_000);
        assert_eq!(first, SmallWorld::new(42, 946_684_800_000));
        assert_ne!(first, SmallWorld::new(43, 946_684_800_000));
        assert_eq!(
            (
                first.spaces.len(),
                first.worktrees.len(),
                first.chats.len(),
                first.items.len(),
                first.requests.len()
            ),
            (1, 3, 5, 12, 2)
        );
        for request in &first.requests {
            assert!(request.item < first.items.len() && request.chat < first.chats.len());
        }
        assert_eq!(first.requests.iter().filter(|r| r.answered).count(), 1);
        for (index, item) in first.items.iter().enumerate() {
            assert!(item.parent.is_none_or(|parent| parent < index));
        }
    }

    #[test]
    fn medium_world_matches_shape_and_seed() {
        let shape = crate::shape::WorldShape::medium();
        let world = SmallWorld::shaped(7, "medium", &shape).unwrap();
        assert_eq!(world, SmallWorld::shaped(7, "medium", &shape).unwrap());
        assert_ne!(world, SmallWorld::shaped(8, "medium", &shape).unwrap());
        assert_eq!(world.spaces.len(), shape.spaces);
        assert_eq!(world.chats.len(), shape.chats);
        assert_eq!(
            world.chats.iter().filter(|chat| chat.archived).count(),
            shape.archived_chats
        );
        assert_eq!(
            world.items.len(),
            shape.pending_items + shape.active_items + shape.completed_items
        );
        assert_eq!(
            world
                .requests
                .iter()
                .filter(|request| !request.answered)
                .count(),
            shape.open_requests
        );
        let mut counts: Vec<_> = world
            .spaces
            .iter()
            .map(|space| {
                world
                    .chats
                    .iter()
                    .filter(|chat| chat.space_id == space.id)
                    .count()
            })
            .collect();
        counts.sort_unstable();
        assert_eq!(counts[counts.len() / 2], shape.chats_per_space_median);
        assert_eq!(*counts.last().unwrap(), shape.chats_per_space_max);
    }

    #[test]
    fn swarm_matrix_preset_parses_and_keeps_the_small_world() {
        assert_eq!(SmallWorld::preset_name("swarm-matrix"), Ok(SmallWorld::SWARM_MATRIX));
        let world = SmallWorld::from_preset("swarm-matrix", 1).unwrap();
        let small = SmallWorld::small(1);
        assert_eq!((world.items.len(), world.chats.len()), (small.items.len(), small.chats.len()));
        let lead_item = &world.items[SmallWorld::SWARM_MATRIX_LEAD_ITEM];
        assert_eq!(lead_item.parent, Some(SmallWorld::SWARM_MATRIX_PROJECT), "the Lead's item is under the project");
    }

    #[test]
    fn roles_rows_preset_seeds_one_role_of_each_kind_inside_the_project() {
        use mast_proto::StandingRoleKind::{Coordinator, Lead, Manager};
        let world = SmallWorld::from_preset(SmallWorld::ROLES_ROWS, 1).unwrap();
        assert_eq!(world.preset, SmallWorld::ROLES_ROWS);
        let kinds: Vec<_> = SmallWorld::ROLES_ROWS_ROLES.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(kinds, [Manager, Lead, Coordinator]);
        // The Manager holds the project; the item roles sit on items inside it, one role per item
        // and one chat per role.
        let (_, project, _) = SmallWorld::ROLES_ROWS_ROLES[0];
        assert_eq!(project, SmallWorld::ROLES_ROWS_PROJECT);
        let inside = |mut index: usize| loop {
            match world.items[index].parent {
                Some(parent) if parent == project => break true,
                Some(parent) => index = parent,
                None => break false,
            }
        };
        for (_, item, _) in &SmallWorld::ROLES_ROWS_ROLES[1..] {
            assert!(inside(*item), "item {item} is inside the project");
        }
        let mut items: Vec<_> = SmallWorld::ROLES_ROWS_ROLES.iter().map(|(_, item, _)| *item).collect();
        let mut chats: Vec<_> = SmallWorld::ROLES_ROWS_ROLES.iter().map(|(_, _, chat)| *chat).collect();
        items.dedup();
        chats.dedup();
        assert_eq!((items.len(), chats.len()), (3, 3));
        // The scenario's Set Lead target holds no role and sits under the Lead.
        let free = world.items.iter().position(|item| item.title == "Keyboard navigation").unwrap();
        assert_eq!(world.items[free].parent, Some(SmallWorld::ROLES_ROWS_ROLES[1].1));
        assert!(!items.contains(&free));
    }

    #[test]
    fn roles_outline_c_preset_extends_roles_rows_with_launch_role_chats() {
        use mast_proto::LaunchRole::{Reviewer, Verifier, Worker};
        let world = SmallWorld::from_preset(SmallWorld::ROLES_OUTLINE_C, 1).unwrap();
        assert_eq!(world, SmallWorld::from_preset(SmallWorld::ROLES_OUTLINE_C, 1).unwrap());
        let small = SmallWorld::small(1);
        assert_eq!(world.chats[..small.chats.len()], small.chats[..]);
        assert_eq!(world.chats.len(), small.chats.len() + 1);
        let roles: Vec<_> = SmallWorld::ROLES_OUTLINE_C_CHATS.iter().map(|(_, _, role)| *role).collect();
        assert_eq!(roles, [Reviewer, Verifier, Worker]);
        // No launch-role chat is one of the roles-rows role chats, and each exists.
        for (chat, item, _) in SmallWorld::ROLES_OUTLINE_C_CHATS {
            assert!(chat < world.chats.len() && item < world.items.len());
            assert!(SmallWorld::ROLES_ROWS_ROLES.iter().all(|(_, _, role_chat)| *role_chat != chat));
        }
    }

    #[test]
    fn handoff_directives_preset_parses() {
        assert_eq!(
            SmallWorld::preset_name("handoff-directives"),
            Ok(SmallWorld::HANDOFF_DIRECTIVES)
        );
        let world = SmallWorld::from_preset("handoff-directives", 1).unwrap();
        assert_eq!(world, SmallWorld::from_preset("handoff-directives", 1).unwrap());
        assert_eq!(world.preset, SmallWorld::HANDOFF_DIRECTIVES);
        // Only the preset's own fields differ from the small world.
        let small = SmallWorld::small(1);
        assert_eq!((world.items.len(), world.chats.len()), (small.items.len(), small.chats.len()));
        let project_a = &world.items[SmallWorld::HANDOFF_DIRECTIVES_PROJECT_A];
        let project_b = &world.items[SmallWorld::HANDOFF_DIRECTIVES_PROJECT_B];
        // The scenario names these ids, so they must not drift.
        assert_eq!(project_a.id, SmallWorld::HANDOFF_DIRECTIVES_PROJECT_A_ID);
        assert_eq!(project_b.id, SmallWorld::HANDOFF_DIRECTIVES_PROJECT_B_ID);
        assert_ne!(project_a.id, project_b.id);
        assert_eq!(project_a.space_id, project_b.space_id);
        // The projects are not nested in each other, so each set stays its own.
        assert_ne!(project_a.parent, Some(SmallWorld::HANDOFF_DIRECTIVES_PROJECT_B));
        assert_ne!(project_b.parent, Some(SmallWorld::HANDOFF_DIRECTIVES_PROJECT_A));
        // Each project has its own chat, and the agents' user messages are in those chats.
        let chat_a = &world.chats[SmallWorld::HANDOFF_DIRECTIVES_CHAT_A];
        let chat_b = &world.chats[SmallWorld::HANDOFF_DIRECTIVES_CHAT_B];
        assert_eq!(chat_b.title, "Verify the changes");
        let has_message = |chat: &ChatFixture, (id, body): (&str, &str)| {
            chat.entries.iter().any(|entry| {
                entry["id"] == id && entry["role"] == "user" && entry["parts"][0]["text"] == body
            })
        };
        assert!(has_message(chat_a, HANDOFF_DIRECTIVES_SLOTS_MESSAGE));
        assert!(has_message(chat_a, HANDOFF_DIRECTIVES_STORE_MESSAGE));
        assert!(has_message(chat_b, HANDOFF_DIRECTIVES_CRASH_MESSAGE));
        // Chat B is handed off, so its worktree is kept, not deleted as in the small world.
        let kept: Vec<_> = world.worktrees.iter().filter(|fixture| fixture.path == chat_b.worktree).collect();
        assert!(!kept.is_empty(), "chat B has a worktree fixture");
        assert!(kept.iter().all(|fixture| fixture.state == WorktreeState::Clean), "chat B's worktree is kept");
        // Message ids stay unique within a chat.
        for chat in [chat_a, chat_b] {
            let mut ids: Vec<_> = chat.entries.iter().map(|entry| entry["id"].as_str().unwrap()).collect();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), chat.entries.len());
        }
        // Other presets are unchanged.
        assert_eq!(SmallWorld::from_preset("small", 1).unwrap(), small);
    }

    #[test]
    fn requests_use_spaces_with_chats() {
        let mut shape = crate::shape::WorldShape::medium();
        shape.spaces = 3;
        shape.repositories = 1;
        shape.chats = 2;
        shape.archived_chats = 0;
        shape.chats_per_space_median = 0;
        shape.chats_per_space_max = 2;
        shape.pending_items = 3;
        shape.active_items = 0;
        shape.completed_items = 0;
        let world = SmallWorld::shaped(1, "scale", &shape).unwrap();
        assert!(world.requests.iter().all(|request| world.items[request.item].space_id == world.chats[request.chat].space_id));
    }
}
