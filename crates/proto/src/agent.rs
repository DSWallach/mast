//! Agent-side wire types: harness identity, run requests, streaming events, tool calls.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessId {
    ClaudeCode,
    Codex,
    Cursor,
    /// Cognition's Devin agent, driven over ACP (`devin acp`).
    Devin,
    /// xAI's Grok Build agent, driven over ACP (`grok agent stdio`).
    Grok,
    /// Nous Research's Hermes Agent, driven over ACP (`hermes acp`).
    Hermes,
    /// The pi coding agent (pi.dev), driven over ACP via the `pi-acp` adapter.
    Pi,
    /// SST's opencode agent, driven natively over its own HTTP/SSE server
    /// protocol (`opencode serve` — the same wire the opencode desktop app
    /// speaks).
    Opencode,
    /// google's antigravity agent over acp (`agy_acp_server`, installed from
    /// its pinned release archive).
    Antigravity,
    /// Test harness; never shown in production pickers.
    Mock,
}

/// Tool catalog profile for an agent's orchestration role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentRoleProfile {
    #[default]
    Worker,
    Lead,
    Coordinator,
    Manager,
    Verifier,
    Admin,
    /// The Import Agents Files worker (T9): its catalog is `import_propose`
    /// alone.
    AgentsImport,
    /// A Space's Space Manager: Space-wide admin, read-only runs.
    SpaceManager,
}

/// Mast's built-in default Claude Code model: the composer default for a new
/// chat and the fallback wherever a start path carries no model. Saved
/// per-project / per-chat choices always win over it.
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-opus-5-5";

/// The Claude Code model a worker starts on when its Space has not chosen
/// one: workers run on the cheaper model, Managers on [`DEFAULT_CLAUDE_MODEL`].
pub const DEFAULT_WORKER_CLAUDE_MODEL: &str = "claude-sonnet-5-5";

/// The cheapest Claude Code model on the fallback ladder.
pub const CHEAPEST_CLAUDE_MODEL: &str = "claude-haiku-5-5";

/// The next cheaper Claude Code model after `model` (Opus or Fable to Sonnet,
/// Sonnet to Haiku). `None` at the bottom of the ladder or for a model that is
/// not on it, so a fallback never moves upward or guesses.
pub fn cheaper_claude_model(model: &str) -> Option<&'static str> {
    let model = model.to_ascii_lowercase();
    if model.contains("opus") || model.contains("fable") {
        Some(DEFAULT_WORKER_CLAUDE_MODEL)
    } else if model.contains("sonnet") {
        Some(CHEAPEST_CLAUDE_MODEL)
    } else {
        None
    }
}

impl HarnessId {
    pub const ALL: [HarnessId; 10] = [
        HarnessId::ClaudeCode,
        HarnessId::Codex,
        HarnessId::Cursor,
        HarnessId::Devin,
        HarnessId::Grok,
        HarnessId::Hermes,
        HarnessId::Pi,
        HarnessId::Opencode,
        HarnessId::Antigravity,
        HarnessId::Mock,
    ];

    /// The model Mast passes explicitly when nothing was picked, so a harness
    /// never silently inherits its own CLI default (Claude Code reads
    /// `~/.claude/settings.json`). `None` for harnesses without a built-in
    /// default (their catalogs are discovered live).
    pub fn default_model(self) -> Option<&'static str> {
        let configured = DEFAULT_MODEL_OVERRIDES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(harness, _)| *harness == self)
            .map(|(_, model)| *model);
        if configured.is_some() {
            return configured;
        }
        match self {
            HarnessId::ClaudeCode => Some(DEFAULT_CLAUDE_MODEL),
            _ => None,
        }
    }
}

/// Per-harness defaults from the runtime model config file. Strings are
/// leaked so `default_model` keeps its `'static` signature; a value is leaked
/// only when it changes.
static DEFAULT_MODEL_OVERRIDES: std::sync::Mutex<Vec<(HarnessId, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

/// Set, or clear with `None`, the default model the runtime config file names
/// for `harness`.
pub fn set_default_model_override(harness: HarnessId, model: Option<&str>) {
    let mut overrides = DEFAULT_MODEL_OVERRIDES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let current = overrides
        .iter()
        .find(|(h, _)| *h == harness)
        .map(|(_, m)| *m);
    if current == model {
        return;
    }
    overrides.retain(|(h, _)| *h != harness);
    if let Some(model) = model {
        overrides.push((harness, Box::leak(model.to_owned().into_boxed_str())));
    }
}

/// A non-empty model id for a start path: the given one (trimmed), else the
/// harness default. `None` only when the harness has no built-in default.
pub fn resolve_model(harness: HarnessId, model: Option<&str>) -> Option<String> {
    model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| harness.default_model())
        .map(str::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    /// xhigh + harness-specific setting.
    Ultracode,
    /// Prompt-prefix driven (Claude).
    Ultrathink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxLevel {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SteeringMode {
    /// Steer delivered at the next step boundary within the live turn.
    StepBoundary,
    /// Steer delivered only between turns.
    TurnBoundary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub label: String,
    /// Short tagline rendered under the name in the model picker (11px muted),
    /// mirroring the Electron app's `ModelInfo.description`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default)]
    pub options: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub choices: Vec<ModelOptionChoice>,
    pub default_choice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionChoice {
    pub id: String,
    pub label: String,
}

/// Who started a provider turn. Mast's quota caps only ever hold an
/// agent-led turn: a message the user typed in the composer is always sent on
/// the chat's own route. The default is `Agent`, so a turn that does not say
/// otherwise stays under the caps (fail closed); only the composer path and
/// rows a person typed set `User`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnOrigin {
    User,
    #[default]
    Agent,
}

impl TurnOrigin {
    pub fn is_agent(&self) -> bool {
        matches!(self, TurnOrigin::Agent)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    /// Who started this turn; see [`TurnOrigin`]. Absent on the wire means
    /// agent-led.
    #[serde(default, skip_serializing_if = "TurnOrigin::is_agent")]
    pub origin: TurnOrigin,
    pub prompt: String,
    /// The harness picked at send time. Rides the command plane so
    /// claim-on-first-command (chat row still in flight on the registry
    /// channel) dispatches — and records — the picked harness instead of the
    /// engine default. Additive + serde-defaulted for wire compat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    /// Harness-specific option selections (option id -> choice id), JSON round-tripped.
    #[serde(default)]
    pub model_options: serde_json::Map<String, serde_json::Value>,
    pub cwd: String,
    pub sandbox: SandboxLevel,
    #[serde(default)]
    pub auto_approve: bool,
    /// See [`crate::ChatConfig::approval_rules`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approval_rules: bool,
    /// The scheduled task this run belongs to. Engine-owned; harnesses export
    /// it to the agent process as `MAST_SCHEDULED_TASK` so the user's hooks
    /// can tell an unattended run apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task: Option<String>,
    /// The scheduled task's Write to Notion setting, exported as
    /// `MAST_SCHEDULED_WRITE_TO_NOTION` (`1`/`0`). `None` exports nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_notion_writes: Option<bool>,
    /// Harness-native session id to resume, if any.
    pub resume: Option<String>,
    /// Harness-native session to copy into a NEW session (a side chat's
    /// first run). Engine-owned; ignored when `resume` is set and by
    /// harnesses without session forking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    /// Absolute paths of image attachments already staged on the run device
    /// (composer uploads: UploadChunk/UploadCommit → durable path). The same
    /// paths also ride the prompt text as `Attached images (local files …)`
    /// refs (zeron's `withAttachments` transport — that's what persists in the
    /// doc); this field additionally lets a harness inline the bytes as image
    /// content blocks. Additive + serde-defaulted for wire compat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Host-side isolated-worktree creation (see [`WorktreeSpec`]): when set,
    /// the HOST materializes the worktree at command-drain time and runs there
    /// instead of `cwd`. Additive + serde-defaulted for wire compat — an old
    /// host ignores it and runs in `cwd` (the repo's main checkout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSpec>,
    /// Work Outline runtime instructions, resolved by the HOST just before
    /// dispatch from the pinned revision (`m0-instruction-delivery.md` 5).
    /// Never part of `prompt`. Additive for serde, but only ever sent inside
    /// instruction-bearing commands so old hosts skip the command instead of
    /// running without instructions. An adapter that cannot deliver it must
    /// fail with `HarnessError::Capability`, never ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<crate::work_outline_instructions::InstructionDelivery>,
}

impl RunRequest {
    /// Launch this run read-only whatever the chat's stored configuration
    /// says: Claude denies its file-writing and shell tools, Codex runs in
    /// its read-only sandbox, and auto-approve never widens it. A Manager's
    /// runs take this, while its stored config stays the cap for its workers.
    pub fn restrict_to_read_only(&mut self) {
        self.sandbox = SandboxLevel::ReadOnly;
    }
}

/// Isolated-worktree directive riding [`RunRequest`]. The worktree is created
/// by the HOST while draining the queued Run — not by the sender over a
/// blocking CreateWorktree RPC — so the send path stays durable: a lost relay
/// frame can't wedge the composer on "Sending…" while the session runs anyway
/// (2026-08-18 user report).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSpec {
    /// The repo whose worktree to create (the space's folder on the host).
    pub repo_path: String,
    /// Base ref the fresh `zeron/<name>` branch is created off.
    pub base: String,
    /// Owning project used to resolve host-local setup Actions. Optional for
    /// wire compatibility with clients that only request worktree creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
}

/// The session-scoped singleton id for the live plan/todo chip. ACP plan
/// updates carry no wire id; adapters emit every update under this one id so
/// the fold refreshes the same chip in place. Consumers that de-duplicate
/// tool ids across segment boundaries (the engine's stale-echo filter) must
/// EXEMPT this id — it legitimately reappears in every segment for the whole
/// life of a run.
pub const LIVE_PLAN_TOOL_ID: &str = "acp-plan";

/// A decoded tool invocation, reduced to the fields each kind renders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ToolCall {
    Exec {
        command: String,
    },
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        /// Full content; STRIPPED by the render-parts policy before entering the doc.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    EditFile {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_string: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_string: Option<String>,
    },
    ApplyPatch {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Search {
        pattern: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Glob {
        pattern: String,
    },
    WebFetch {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    WebSearch {
        query: String,
    },
    Todo {
        #[serde(default)]
        items: Vec<TodoItem>,
    },
    Mcp {
        server: String,
        tool: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
    Unknown {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
}

impl ToolCall {
    /// A subagent SPAWN call — the `Agent[: <description>]` naming convention
    /// every driver decodes its spawn tool into (claude/codex `Task`, cursor
    /// `task`, grok `spawn_subagent`, opencode `task`). This is the single
    /// genus gate for subagent binding: tagged subagent traffic may only ever
    /// stamp a ref/status onto a spawn call, so a driver keying bug can never
    /// turn an ordinary Run/Read chip into a spawn chip (2026-08-20: claude's
    /// background-shell `task_notification` did exactly that — the chip
    /// linked to a never-created doc and opened an empty panel).
    pub fn is_subagent_spawn(&self) -> bool {
        let name = match self {
            ToolCall::Unknown { name, .. } => name,
            ToolCall::Mcp { tool, .. } => tool,
            _ => return false,
        };
        name == "Agent" || name.starts_with("Agent: ")
    }

    /// The model a subagent SPAWN was given, when the spawn named one.
    ///
    /// Read off the spawn's own input rather than the session's picked model:
    /// a spawn may override it per child (claude's `Agent` takes `model`, grok
    /// `spawn_subagent` a `model_id`), and two chips spawned in one turn can
    /// legitimately name different models. `None` means the spawn didn't say —
    /// the child inherits the parent's model, which the chip already implies,
    /// so nothing is rendered rather than guessing a name.
    ///
    /// Only ever answers for [`is_subagent_spawn`](Self::is_subagent_spawn)
    /// calls: an ordinary tool with a stray `model` argument is not a spawn.
    pub fn subagent_model(&self) -> Option<&str> {
        if !self.is_subagent_spawn() {
            return None;
        }
        let input = match self {
            ToolCall::Unknown { input, .. } | ToolCall::Mcp { input, .. } => input.as_ref()?,
            _ => return None,
        };
        SUBAGENT_MODEL_KEYS
            .iter()
            .find_map(|key| input.get(key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
}

/// Spawn-input keys that carry a child model, in precedence order. Drivers
/// disagree on the spelling, so the lookup is by key set, not by harness —
/// a new adapter naming it any of these needs no code change here.
pub const SUBAGENT_MODEL_KEYS: [&str; 4] = ["model", "modelId", "model_id", "subagent_model"];

/// The spawn-input keys [`sanitize_tool_call`](crate::) must preserve so the
/// chip can name the child's model and type. Deliberately tiny: everything else on a
/// spawn's input (the whole prompt, most of all) stays host-local.
pub const SUBAGENT_INPUT_KEEP: [&str; 7] = [
    "model",
    "modelId",
    "model_id",
    "subagent_model",
    "subagent_type",
    "agent_type",
    "agentType",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

/// A slash command advertised by the agent (ACP `availableCommands`): typed as
/// `/name` at the start of the composer, sent to the agent as prompt text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Placeholder hint for the command's argument, when it takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
}

/// A file modification carried inline on a tool result (ACP
/// `ToolCallContent::Diff`). `old_text: None` means a new file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
    /// Provider-native unified patch when full before/after file bodies are
    /// unavailable (Codex fileChange items). May contain multiple `diff --git`
    /// sections; `path` is the single file path or `workspace` for an aggregate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_diff: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
    /// Whether answers may include text outside the listed options.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_custom: bool,
    /// How much of the operation this prompt exposes. Genuine questions
    /// leave this unset, regardless of their displayed wording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_scope: Option<ApprovalScope>,
    /// Provider-supplied command approval details, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_approval: Option<CommandApproval>,
    /// What a tool permission prompt asks for, in provider-neutral form, so
    /// the engine can answer it from the user's rules or offer Always allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalScope {
    /// The prompt has the operation details needed for a one-time answer.
    Visible,
    /// The user's original approval surface is needed to consent.
    Summary,
}

impl UserInputQuestion {
    pub fn is_approval(&self) -> bool {
        self.approval_scope.is_some() || self.command_approval.is_some() || self.permission.is_some()
    }
}

/// The permission rules file as Settings shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRulesView {
    pub path: String,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    /// Rules Mast can't check (`Edit(...)`, `WebFetch(...)`); Claude's CLI
    /// still applies its own copies.
    pub unsupported: Vec<String>,
    pub error: Option<String>,
}

/// Prefix of the answer option that saves a permission rule; the rest of the
/// label is the rule, e.g. `Always allow: Bash(git log:*)`.
pub const ALWAYS_ALLOW_PREFIX: &str = "Always allow: ";

pub fn is_always_allow_label(label: &str) -> bool {
    label.starts_with(ALWAYS_ALLOW_PREFIX)
}

/// A provider's tool permission request. Built only from structured protocol
/// fields, never from prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PermissionRequest {
    /// A shell command: a script string or an argv list.
    Command { command: serde_json::Value },
    /// An MCP tool, by the server name the provider configured.
    McpTool { server: String, tool: String },
    /// Any other named tool (Claude's `WebSearch`, `Edit`, …).
    Tool { name: String },
    /// An MCP tool named the OpenCode way: server and tool joined by `_`,
    /// which can't be split back apart reliably.
    McpToolJoined { name: String },
}

/// Preserve the provider's command representation without splitting shell text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandApproval {
    pub command: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_permissions: Option<serde_json::Value>,
}

impl CommandApproval {
    /// A display-only abbreviation of a single literal Git invocation. Leave
    /// shell features and ambiguous quoting in the original representation.
    pub fn compact_headline(&self) -> Option<&str> {
        let (shell, flag, script) = match &self.command {
            serde_json::Value::Array(argv) => {
                let [shell, flag, script] = argv.as_slice() else { return None; };
                (shell.as_str()?, flag.as_str()?, script.as_str()?)
            }
            serde_json::Value::String(command) => {
                let (shell, rest) = command.split_once([' ', '\t'])?;
                let (flag, script) = rest.trim_start_matches([' ', '\t']).split_once([' ', '\t'])?;
                let quoted = script.trim_matches([' ', '\t']);
                let script = quoted.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                    .or_else(|| quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')))?;
                (shell, flag, script)
            }
            _ => return None,
        };
        if !matches!(shell, "/bin/zsh" | "/bin/bash" | "/bin/sh" | "/usr/bin/zsh" | "/usr/bin/bash" | "/usr/bin/sh")
            || !matches!(flag, "-c" | "-lc")
            || !script.bytes().all(|byte| byte.is_ascii_alphanumeric() || b" \t_./-".contains(&byte))
        {
            return None;
        }
        let script = script.trim_matches([' ', '\t']);
        let mut words = script.split_ascii_whitespace();
        (words.next() == Some("git") && words.next().is_some()).then_some(script)
    }

    pub fn original_command(&self) -> std::borrow::Cow<'_, str> {
        self.command.as_str().map_or_else(|| self.command.to_string().into(), Into::into)
    }

    pub fn review_reason(&self) -> Option<&str> {
        self.reason.as_deref().filter(|reason| !reason.trim().is_empty()).or_else(|| {
            (self.sandbox_permissions.as_ref().and_then(serde_json::Value::as_str) == Some("require_escalated"))
                .then_some("The command requests execution outside the sandbox.")
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputAnswer {
    pub question_id: String,
    pub labels: Vec<String>,
}

/// Validate answers before resolving an input request, preserving the request on error.
pub fn validate_input_answers(
    questions: &[UserInputQuestion],
    answers: &mut [UserInputAnswer],
) -> Result<(), String> {
    let valid_questions = || questions.iter().map(|q| {
        format!("{} ({}, options: {})", q.id, q.header, if q.options.is_empty() { "free text".to_string() } else { q.options.join(", ") })
    }).collect::<Vec<_>>().join("; ");
    if answers.is_empty() {
        return Err(format!("answers is empty; valid questions: {}", valid_questions()));
    }
    if questions.len() == 1 && answers.len() == 1 && answers[0].question_id != questions[0].id {
        answers[0].question_id = questions[0].id.clone();
    }
    for answer in answers.iter_mut() {
        let question = questions.iter().find(|q| q.id == answer.question_id)
            .ok_or_else(|| format!("unknown question id {:?}; valid questions: {}", answer.question_id, valid_questions()))?;
        if !question.multi_select && answer.labels.len() > 1 {
            return Err(format!("question {} accepts only one label", question.id));
        }
        if !question.options.is_empty() {
            if answer.labels.is_empty() {
                return Err(format!("answer for {} requires an option: {}", question.id, question.options.join(", ")));
            }
            for label in &mut answer.labels {
                if let Some(option) = question.options.iter().find(|option| option.eq_ignore_ascii_case(label)) {
                    *label = option.clone();
                } else if !question.allow_custom || label.trim().is_empty() {
                    return Err(format!("invalid option {:?} for {}; options: {}", label, question.id, question.options.join(", ")));
                }
            }
        }
    }
    if answers.iter().enumerate().any(|(index, answer)| answers[..index].iter().any(|previous| previous.question_id == answer.question_id)) {
        return Err(format!("duplicate answer; valid questions: {}", valid_questions()));
    }
    if questions.iter().any(|q| !answers.iter().any(|a| a.question_id == q.id)) {
        return Err(format!("an answer is required for every question; valid questions: {}", valid_questions()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneStatus {
    Completed,
    Interrupted,
    Errored,
}

/// The normalized streaming event every harness emits.
///
/// Mirrors zeron's `AgentEvent` tagged enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    #[serde(rename_all = "camelCase")]
    SessionStarted {
        harness: HarnessId,
        model: String,
        #[serde(default)]
        tools: Vec<String>,
        cwd: String,
        /// Harness-native session id (used for resume).
        session_id: String,
        assistant_message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chat_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
    },
    TextDelta {
        text: String,
    },
    /// A generated raster asset. The engine materializes this path before publication.
    #[serde(rename_all = "camelCase")]
    GeneratedImage {
        id: String,
        path: String,
        name: String,
        mime_type: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// Backend-internal steering boundary marker.
    #[serde(rename_all = "camelCase")]
    AssistantMessageCompleted {
        assistant_message_id: String,
    },
    ToolCall {
        id: String,
        call: ToolCall,
    },
    #[serde(rename_all = "camelCase")]
    ToolResult {
        id: String,
        is_error: bool,
        /// Process exit status, when supplied by the harness.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Tool output text, capped by the emitting harness (ACP tool-call
        /// content; claude/codex adapters never populate it). The doc-side
        /// fold applies its own byte cap before anything persists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// Inline file diff for edit-shaped tools (ACP `Diff` content).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<ToolDiff>,
    },
    /// Latest context occupancy, independent of cumulative billing usage.
    /// Missing fields preserve the previous measurement; zero tokens is valid.
    #[serde(rename_all = "camelCase")]
    ContextUsage {
        tokens: Option<u64>,
        window: Option<u64>,
    },
    /// Kept as a harness passthrough (rate-limit probes); never persisted to docs.
    #[serde(rename_all = "camelCase")]
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    /// Additive device-local billing telemetry; not folded into transcripts.
    UsageMeasurement { measurement: crate::token_usage::UsageMeasurement },
    /// Content metadata only. Never contains prompt, command, or result bodies.
    UsageDiagnostic { diagnostic: crate::token_usage::UsageDiagnostic },
    /// The agent advertised (or changed) its slash-command set — ACP
    /// `available_commands_update`. The engine caches the latest list per
    /// harness for the composer's `/` popup; never persisted to docs.
    #[serde(rename_all = "camelCase")]
    AvailableCommands {
        commands: Vec<SlashCommand>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<i64>,
    },
    /// Harness rejected an unsupported server request. Engine-internal diagnostic.
    #[serde(rename_all = "camelCase")]
    ServerRequestRejected {
        method: String,
        server_name: String,
    },
    #[serde(rename_all = "camelCase")]
    InputRequested {
        request_id: String,
        questions: Vec<UserInputQuestion>,
    },
    #[serde(rename_all = "camelCase")]
    InputResolved {
        request_id: String,
    },
    /// A confirmed new assignment. When tagged as Subagent, this reopens the
    /// same child transcript even if the provider does not echo the user text.
    #[serde(rename_all = "camelCase")]
    Steered {
        assistant_message_id: Option<String>,
        next_assistant_message_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        status: DoneStatus,
        result: Option<String>,
        error: Option<String>,
        session_id: Option<String>,
    },
    /// A USER-role message injected into a running session — today only seen
    /// wrapped in [`AgentEvent::Subagent`]: the PARENT agent steering its
    /// subagent mid-run (claude: a tagged user frame's text blocks). The
    /// engine writes it to the subagent doc as its own user entry, closing
    /// the streaming assistant segment above it — the subagent transcript
    /// then reads like any steered chat. Never emitted untagged (the parent
    /// chat's user messages come from doc commands, not the wire).
    #[serde(rename_all = "camelCase")]
    UserMessage {
        text: String,
    },
    /// An event belonging to a SUBAGENT's nested transcript, attributed to
    /// the spawning tool call (`parent_tool_use_id` = the parent-feed
    /// `ToolCall::id` that launched it). Never folded into the parent chat
    /// doc — the engine routes these to the subagent's own doc; the parent
    /// keeps only the spawn chip. Additive: old consumers that don't match
    /// this variant drop the nested traffic, which is the pre-subagent-viz
    /// behavior.
    #[serde(rename_all = "camelCase")]
    Subagent {
        parent_tool_use_id: String,
        event: Box<AgentEvent>,
    },
}

/// `model_options` key naming an agent definition the run starts as (Claude
/// Code `--agent <name>`, a Codex or Antigravity definition Mast resolves,
/// an OpenCode agent). It is not a model option, so pickers keep it across
/// model changes.
pub const AGENT_OPTION: &str = "agent";

/// Longest agent name a launch accepts.
pub const AGENT_NAME_MAX_LEN: usize = 64;

/// The agent named in `options` (trimmed), when one is set. Not validated:
/// see [`is_valid_agent_name`].
pub fn agent_option(options: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    options
        .get(AGENT_OPTION)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Whether `name` is safe both as a single CLI argument and as a file stem:
/// ASCII letters, digits, `_ . : -`, not starting with `-` or `.`, no `..`,
/// at most [`AGENT_NAME_MAX_LEN`] bytes.
pub fn is_valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= AGENT_NAME_MAX_LEN
        && !name.starts_with(['-', '.'])
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

/// The agent named in `options` when it is a valid name; `Err` carries the
/// user-facing reason when a name is set but invalid.
pub fn valid_agent_option(
    options: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<&str>, String> {
    match agent_option(options) {
        Some(name) if !is_valid_agent_name(name) => Err(format!(
            "agent name {name:?} must be 1-{AGENT_NAME_MAX_LEN} letters, digits, '_', '.', ':' \
             or '-', and must not start with '-' or '.' or contain '..'"
        )),
        other => Ok(other),
    }
}

impl HarnessId {
    /// Harnesses that run a named agent definition from the `agent` option
    /// (Claude Code natively; Codex and Antigravity through definitions Mast
    /// resolves). Review launch defaults apply their agent only to these.
    pub fn runs_agent_definitions(self) -> bool {
        matches!(
            self,
            HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Antigravity
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn context_window_sizes_parse_by_tokens_not_spelling() {
        for (text, tokens) in [("200k", 200_000), ("200K", 200_000), ("200000", 200_000), ("1m", 1_000_000), ("1M", 1_000_000), ("1.5m", 1_500_000), (" 250k ", 250_000)] {
            assert_eq!(super::parse_context_window_tokens(text), Some(tokens), "{text}");
        }
        for text in ["", "default", "k", "m", "0", "0k", "-1k", "1x", "1.2.3k"] {
            assert_eq!(super::parse_context_window_tokens(text), None, "{text}");
        }
    }

    #[test]
    fn command_approval_abbreviates_only_literal_git_wrappers() {
        let merge = "git merge --no-edit 996743f167d8d428c747ad9614d0b44a82913994";
        let wrapped = format!("/bin/zsh -lc '{merge}'");
        let mut approval = CommandApproval {
            command: serde_json::json!(wrapped),
            cwd: Some("/repo/.worktrees/worker".into()),
            reason: None,
            sandbox_permissions: Some(serde_json::json!("require_escalated")),
        };
        assert_eq!(approval.compact_headline(), Some(merge));
        assert_eq!(approval.original_command(), wrapped);
        assert_eq!(approval.review_reason(), Some("The command requests execution outside the sandbox."));
        approval.reason = Some("The linked worktree index is protected.".into());
        assert_eq!(approval.review_reason(), Some("The linked worktree index is protected."));

        approval.command = serde_json::json!(["/bin/zsh", "-lc", merge]);
        assert_eq!(approval.compact_headline(), Some(merge));
        assert_eq!(approval.original_command(), approval.command.to_string());
        for script in [
            "git merge topic && git status", "git merge topic | cat", "git merge topic > /tmp/log",
            "git merge $(git branch)", "git merge ${BRANCH}", "git merge topic*", "git merge =git",
            "git merge topic\ngit status", "git merge 'quoted-branch'",
        ] {
            approval.command = serde_json::json!(["/bin/zsh", "-lc", script]);
            assert!(approval.compact_headline().is_none(), "{script}");
        }
        for raw in [
            "/bin/zsh -lc 'git merge topic' extra",
            "/bin/zsh -lic 'git merge topic'",
            "/tmp/zsh -lc 'git merge topic'",
            "/bin/zsh -lc \"git merge $BRANCH\"",
        ] {
            approval.command = serde_json::json!(raw);
            assert!(approval.compact_headline().is_none(), "{raw}");
            assert_eq!(approval.original_command(), raw);
        }
    }

    use super::*;

    #[test]
    fn agent_option_is_trimmed_and_validated() {
        let mut options = serde_json::Map::new();
        assert_eq!(agent_option(&options), None);
        options.insert(AGENT_OPTION.into(), serde_json::json!("  "));
        assert_eq!(agent_option(&options), None);
        options.insert(AGENT_OPTION.into(), serde_json::json!(7));
        assert_eq!(agent_option(&options), None);
        options.insert(AGENT_OPTION.into(), serde_json::json!(" pr-review "));
        assert_eq!(agent_option(&options), Some("pr-review"));
        for ok in ["pr-review", "team:review_v2.1", "a"] {
            assert!(is_valid_agent_name(ok), "{ok}");
        }
        let long = "a".repeat(AGENT_NAME_MAX_LEN + 1);
        for bad in [
            "", "-p", "two words", "a/b", "a\\b", "x;y", "naïve", ".", "..", ".hidden", "a..b",
            long.as_str(),
        ] {
            assert!(!is_valid_agent_name(bad), "{bad}");
        }
        options.insert(AGENT_OPTION.into(), serde_json::json!("../x"));
        assert!(valid_agent_option(&options).is_err());
        options.insert(AGENT_OPTION.into(), serde_json::json!("pr-review"));
        assert_eq!(valid_agent_option(&options), Ok(Some("pr-review")));
        options.remove(AGENT_OPTION);
        assert_eq!(valid_agent_option(&options), Ok(None));
    }

    #[test]
    fn only_three_harnesses_run_agent_definitions() {
        let runs: Vec<_> = HarnessId::ALL
            .into_iter()
            .filter(|h| h.runs_agent_definitions())
            .collect();
        assert_eq!(
            runs,
            [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity]
        );
    }

    #[test]
    fn builtin_claude_default_is_opus_5_5() {
        assert_eq!(DEFAULT_CLAUDE_MODEL, "claude-opus-5-5");
        assert_eq!(
            HarnessId::ClaudeCode.default_model(),
            Some("claude-opus-5-5")
        );
        assert_eq!(HarnessId::Codex.default_model(), None);
    }

    #[test]
    fn default_model_override_replaces_and_restores_the_default() {
        // A harness no other test reads, since the override is process-wide.
        let h = HarnessId::Pi;
        assert_eq!(h.default_model(), None);
        set_default_model_override(h, Some("pi-model"));
        assert_eq!(h.default_model(), Some("pi-model"));
        assert_eq!(resolve_model(h, None).as_deref(), Some("pi-model"));
        assert_eq!(resolve_model(h, Some("pick")).as_deref(), Some("pick"));
        set_default_model_override(h, Some("pi-model-2"));
        assert_eq!(h.default_model(), Some("pi-model-2"));
        set_default_model_override(h, None);
        assert_eq!(h.default_model(), None);
    }

    #[test]
    fn resolve_model_keeps_a_pick_and_fills_empty() {
        let c = HarnessId::ClaudeCode;
        assert_eq!(
            resolve_model(c, Some("claude-sonnet-5")).as_deref(),
            Some("claude-sonnet-5")
        );
        for empty in [None, Some(""), Some("  ")] {
            assert_eq!(resolve_model(c, empty).as_deref(), Some("claude-opus-5-5"));
        }
        assert_eq!(resolve_model(HarnessId::Codex, None), None);
        assert_eq!(
            resolve_model(HarnessId::Codex, Some("gpt-x")).as_deref(),
            Some("gpt-x")
        );
    }

    #[test]
    fn agent_event_round_trips() {
        let ev = AgentEvent::ToolCall {
            id: "t1".into(),
            call: ToolCall::Exec {
                command: "cargo test".into(),
            },
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<AgentEvent>(&json).unwrap(), ev);
    }

    /// Drivers spell the key differently; the chip must not care which one
    /// spawned the child. Non-spawns never answer, whatever they carry.
    #[test]
    fn subagent_model_reads_every_spelling_and_only_off_a_spawn() {
        let spawn = |input: serde_json::Value| ToolCall::Unknown {
            name: "Agent: scan".into(),
            input: Some(input),
        };
        for key in SUBAGENT_MODEL_KEYS {
            let call = spawn(serde_json::json!({ key: "haiku" }));
            assert_eq!(call.subagent_model(), Some("haiku"), "key {key}");
        }
        // An MCP-shaped spawn (cursor routes its `task` through MCP) too.
        assert_eq!(
            ToolCall::Mcp {
                server: "s".into(),
                tool: "Agent: scan".into(),
                input: Some(serde_json::json!({ "model": "sonnet" })),
            }
            .subagent_model(),
            Some("sonnet")
        );
        // Not a spawn: the name gate wins over the key.
        assert_eq!(
            ToolCall::Unknown {
                name: "Bash".into(),
                input: Some(serde_json::json!({ "model": "haiku" })),
            }
            .subagent_model(),
            None
        );
        // A spawn that named nothing usable inherits — nothing to render.
        assert_eq!(
            spawn(serde_json::json!({ "model": " " })).subagent_model(),
            None
        );
        assert_eq!(
            spawn(serde_json::json!({ "prompt": "x" })).subagent_model(),
            None
        );
        assert_eq!(
            ToolCall::Unknown {
                name: "Agent".into(),
                input: None
            }
            .subagent_model(),
            None
        );
        // Non-string values are not names.
        assert_eq!(
            spawn(serde_json::json!({ "model": 5 })).subagent_model(),
            None
        );
    }

    #[test]
    fn run_request_attachments_default_and_round_trip() {
        // Old-wire JSON without the field parses (additive compat)…
        let old = r#"{"prompt":"p","model":null,"reasoning":null,"cwd":".","sandbox":"workspace-write","resume":null}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.attachments.is_empty());
        // …and an empty list serializes away (old readers never see it).
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("attachments").is_none());
        // Populated lists round-trip.
        let req = RunRequest {
            attachments: vec!["/tmp/a.png".into()],
            ..req
        };
        let round: RunRequest =
            serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
        assert_eq!(round.attachments, vec!["/tmp/a.png".to_string()]);
    }

    #[test]
    fn run_request_worktree_default_and_round_trip() {
        // Old-wire JSON without the field parses (additive compat)…
        let old = r#"{"prompt":"p","model":null,"reasoning":null,"cwd":".","sandbox":"workspace-write","resume":null}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.worktree.is_none());
        // …and `None` serializes away (old readers never see it).
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("worktree").is_none());
        // A populated spec round-trips camelCased.
        let req = RunRequest {
            worktree: Some(WorktreeSpec {
                repo_path: "/repos/comet".into(),
                base: "main".into(),
                space_id: Some("space-1".into()),
            }),
            ..req
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["worktree"]["repoPath"], "/repos/comet");
        assert_eq!(json["worktree"]["spaceId"], "space-1");
        let round: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(round.worktree, req.worktree);
    }

    #[test]
    fn tool_diff_unified_patch_is_additive_wire_data() {
        let old = r#"{"path":"src/a.rs","oldText":"old","newText":"new"}"#;
        let decoded: ToolDiff = serde_json::from_str(old).unwrap();
        assert!(decoded.unified_diff.is_none());
        assert!(
            serde_json::to_value(&decoded)
                .unwrap()
                .get("unifiedDiff")
                .is_none()
        );

        let patch = ToolDiff {
            path: "src/a.rs".into(),
            old_text: None,
            new_text: String::new(),
            unified_diff: Some("@@ -1 +1 @@\n-old\n+new\n".into()),
        };
        let value = serde_json::to_value(&patch).unwrap();
        assert_eq!(value["unifiedDiff"], patch.unified_diff.unwrap());
    }

    #[test]
    fn harness_id_uses_kebab_case() {
        assert_eq!(
            serde_json::to_string(&HarnessId::ClaudeCode).unwrap(),
            "\"claude-code\""
        );
    }
}

/// Host-owned context snapshot, replicated with the chat document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub tokens: Option<u64>,
    pub window: Option<u64>,
}

impl ContextUsage {
    pub fn fraction(self) -> Option<f64> {
        Some(self.tokens? as f64 / self.window.filter(|n| *n > 0)? as f64)
    }

    /// The snapshot measured against the chat's chosen limit: a limit below
    /// the reported window replaces it, so the meter and the automatic
    /// handoff follow the choice. A limit above it never widens the window.
    pub fn within_limit(self, limit: Option<u64>) -> Self {
        match (limit, self.window.filter(|n| *n > 0)) {
            (Some(limit), Some(window)) if limit > 0 && limit < window => {
                Self { window: Some(limit), ..self }
            }
            (Some(limit), None) if limit > 0 => Self { window: Some(limit), ..self },
            _ => self,
        }
    }
}

/// Context-window limits offered on every model, in tokens. A model whose
/// native window is lower offers only the sizes below it plus its own window.
pub const CONTEXT_WINDOW_CHOICES: [u64; 4] = [250_000, 500_000, 750_000, 1_000_000];

/// A context-window size as people and catalogs spell it: `200000`, `200k`,
/// `250K`, `1m`, `1M`, `1.5m`. Harnesses list their choices in different
/// forms (Claude Code `200k`/`1m`, Codex and Antigravity token counts), so a
/// request is compared by tokens, never by spelling. `None` for anything else
/// (including `default`) and for zero.
pub fn parse_context_window_tokens(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase().replace(['_', ','], "");
    let (number, unit) = match text.chars().last()? {
        'k' => (&text[..text.len() - 1], 1_000.0),
        'm' => (&text[..text.len() - 1], 1_000_000.0),
        _ => (text.as_str(), 1.0),
    };
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let tokens = (number.parse::<f64>().ok()? * unit).round();
    (tokens >= 1.0 && tokens <= i64::MAX as f64).then_some(tokens as u64)
}

/// The token limit a chat's `contextWindow` option chose, if it chose one:
/// `250k`, `500k`, `750k`, `1m`, the retired `200k`, or a plain token count.
/// `default` and anything unrecognized choose nothing.
pub fn context_limit_tokens(
    options: &serde_json::Map<String, serde_json::Value>,
) -> Option<u64> {
    let value = options.get("contextWindow")?.as_str()?.trim().to_ascii_lowercase();
    let tokens = if let Some(k) = value.strip_suffix('k') {
        k.parse::<u64>().ok()?.checked_mul(1_000)?
    } else if let Some(m) = value.strip_suffix('m') {
        m.parse::<u64>().ok()?.checked_mul(1_000_000)?
    } else {
        value.parse::<u64>().ok()?
    };
    (tokens > 0 && tokens <= i64::MAX as u64).then_some(tokens)
}

#[cfg(test)]
mod context_limit_tests {
    use super::*;

    fn options(value: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({ "contextWindow": value }).as_object().unwrap().clone()
    }

    #[test]
    fn limits_parse_from_every_stored_spelling() {
        for (value, tokens) in [
            ("250k", Some(250_000)),
            ("500k", Some(500_000)),
            ("750k", Some(750_000)),
            ("1m", Some(1_000_000)),
            ("200k", Some(200_000)),
            ("272000", Some(272_000)),
            ("default", None),
            ("", None),
            ("0", None),
        ] {
            assert_eq!(context_limit_tokens(&options(value)), tokens, "{value}");
        }
        assert_eq!(context_limit_tokens(&Default::default()), None);
    }

    #[test]
    fn a_limit_only_narrows_the_reported_window() {
        let usage = ContextUsage { tokens: Some(100_000), window: Some(1_000_000) };
        assert_eq!(usage.within_limit(Some(250_000)).window, Some(250_000));
        assert_eq!(usage.within_limit(Some(250_000)).fraction(), Some(0.4));
        assert_eq!(usage.within_limit(Some(2_000_000)), usage);
        assert_eq!(usage.within_limit(None), usage);
        let unreported = ContextUsage { tokens: Some(50_000), window: None };
        assert_eq!(unreported.within_limit(Some(250_000)).fraction(), Some(0.2));
        let zero = ContextUsage { tokens: Some(50_000), window: Some(0) };
        assert_eq!(zero.within_limit(Some(250_000)).fraction(), Some(0.2));
    }
}

#[cfg(test)]
mod generated_image_tests {
    use super::*;

    #[test]
    fn generated_image_event_round_trip() {
        let event = AgentEvent::GeneratedImage {
            id: "item:image".into(),
            path: "/uploads/generated.png".into(),
            name: "generated.png".into(),
            mime_type: "image/png".into(),
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "generatedImage");
        assert_eq!(value["mimeType"], "image/png");
        assert_eq!(serde_json::from_value::<AgentEvent>(value).unwrap(), event);
    }
}

#[cfg(test)]
mod input_answer_tests {
    use super::*;

    #[test]
    fn custom_answers_require_explicit_permission() {
        let mut question = UserInputQuestion { permission: None,
            command_approval: None,
            id: "approval".into(), header: "Approval".into(), question: "Allow?".into(),
            options: vec!["Yes".into(), "No".into()], multi_select: false, approval_scope: None, allow_custom: false,
        };
        let mut answers = vec![UserInputAnswer { question_id: question.id.clone(), labels: vec!["custom".into()] }];
        assert!(validate_input_answers(&[question.clone()], &mut answers).is_err());
        question.allow_custom = true;
        assert!(validate_input_answers(&[question], &mut answers).is_ok());
        assert_eq!(answers[0].labels, ["custom"]);
    }

    #[test]
    fn custom_answer_permission_round_trips_and_defaults_to_false() {
        let mut question: UserInputQuestion = serde_json::from_value(serde_json::json!({
            "id":"q", "header":"Question", "question":"Choose", "options":["A"]
        })).unwrap();
        assert!(!question.allow_custom);
        question.allow_custom = true;
        let restored: UserInputQuestion = serde_json::from_value(serde_json::to_value(&question).unwrap()).unwrap();
        assert_eq!(restored, question);
    }
}

/// Engine-authenticated agent tools (Work Outline Milestone 4): the wire
/// contract shared by the engine's agent RPC surface and the `zeron mcp`
/// server it injects into Claude Code and Codex runs of Chats in a Space.
///
/// Authentication: the engine mints a random per-Run capability token bound
/// to `(chatId, runId, spaceId)` when it spawns the Run, hands it to the MCP
/// server in [`TOKEN_ENV`], and revokes it when the Run ends. Every agent
/// call carries the token; the engine derives the originating Chat from it
/// and never trusts a client-supplied Chat id. Both methods are local to the
/// engine that minted the token (never device-forwarded).
pub mod agent_tools {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    /// Name of the injected MCP server (Claude tools surface as
    /// `mcp__mast-agent__<tool>`). Distinct from a plain `mast`/legacy `zeron`, so a
    /// user-defined server (a terminal `mast mcp`) never collides.
    pub const SERVER_NAME: &str = "mast-agent";
    /// The server's name before the rename. Only a config key: the engine never
    /// matches on it, so chats whose history mentions `mcp__zeron-agent__<tool>`
    /// keep rendering, and a run already started under it keeps its tools.
    /// Anything that recognises the server by name must accept both.
    pub const LEGACY_SERVER_NAME: &str = "zeron-agent";
    /// True for either spelling of the injected server's name.
    pub fn is_server_name(name: &str) -> bool {
        name == SERVER_NAME || name == LEGACY_SERVER_NAME
    }
    /// Environment variable carrying the per-Run capability token.
    pub const TOKEN_ENV: &str = "MAST_AGENT_TOKEN";
    /// Environment variable naming the engine's loopback IPC port.
    pub const IPC_PORT_ENV: &str = "MAST_IPC_PORT";
    /// `{token}` → [`AgentOrigin`]. Fails with `agent-tools/unauthenticated`
    /// for an unknown, revoked, or expired token.
    pub const AUTHENTICATE_METHOD: &str = "AgentAuthenticate";
    /// [`AgentToolCallParams`] → the tool's JSON result. Failures are
    /// `agent-tools/<code>: …` ([`AgentToolErrorCode`]) or a Work Outline
    /// `work-outline/<code>: …` string from the underlying operation.
    pub const TOOL_CALL_METHOD: &str = "AgentToolCall";
    /// Longest accepted `idempotencyKey`.
    pub const MAX_IDEMPOTENCY_KEY_CHARS: usize = 200;

    /// Tool wire names. Every mutating tool takes an `idempotencyKey`; only the
    /// naturally idempotent ones derive it when omitted ([`derived_idempotency_key`]).
    pub mod tools {
        /// MCP tools implemented by the server rather than the agent RPC.
        pub const MCP_ONLY: &[&str] = &[
            "whoami", "list_devices", "list_projects", "list_harnesses", "list_models",
            "list_chats", "get_chat", "create_chat", "read_chat", "send_message",
            "report_to_parent", "wait_for_turn", "interrupt_chat", "respond_to_input",
            "archive_chat", "model_stats", "refetch_pricing",
        ];
        /// The Chat's work item, its effective instructions, and the Space.
        pub const READ_CURRENT: &str = "work_outline_read_current";
        pub const GET_USER_ACTION_REQUEST: &str = "get_user_action_request";
        /// The Chat's item (or a descendant) with its descendants, their
        /// attached Chats, and open user action requests; read-only.
        pub const READ_SUBTREE: &str = "work_outline_read_subtree";
        /// Read-only cleanup checks for the calling item's subtree.
        pub const HEALTH: &str = "work_outline_health";
        /// Read the project queue with live states (Manager or admin).
        pub const WORK_QUEUE_READ: &str = "work_queue_read";
        /// Place, move or remove a queue entry, or mark one offloaded/waiting
        /// (the project's Manager or an admin).
        pub const WORK_QUEUE_SET: &str = "work_queue_set";
        /// Pause or resume auto-start for the project's queue (the project's
        /// Manager, with a reason, or an admin).
        pub const WORK_QUEUE_PAUSE: &str = "work_queue_pause";
        /// Arm or disarm auto-landing of one lead's `mast/int/<project>/<lead>`
        /// branch (the project's Manager only; never origin, `main`, v0.3.0
        /// or david-rolling).
        pub const MERGE_QUEUE_ARM: &str = "merge_queue_arm";
        /// Register, update or unregister a project Living Doc and link plan REQ ids.
        pub const LIVING_DOC_REGISTER: &str = "living_doc_register";
        /// Start, resume, stop or read the project's spec loop (the project's
        /// Manager or an admin chat). The loop never starts by itself.
        pub const SPEC_LOOP: &str = "spec_loop";
        /// Create a child under the Chat's item or one of its descendants.
        pub const CREATE_CHILD: &str = "work_outline_create_child";
        /// Attach an external reference to a work item.
        pub const LINK: &str = "work_outline_link";
        /// Register or update a run outside a local harness on an item.
        pub const EXTERNAL_RUN_UPSERT: &str = "work_item_external_run_upsert";
        /// Read-only: the runs recorded on an item and its descendants.
        pub const EXTERNAL_RUN_LIST: &str = "work_item_external_run_list";
        /// Dispatch and manage a run with the configured host launcher.
        pub const CODESPACE_TASK: &str = "work_item_codespace_task";
        /// Associate the calling Chat (only) with an item of its Space.
        pub const ASSOCIATE_CURRENT_CHAT: &str = "work_outline_associate_current_chat";
        /// Mark the Chat's item or a descendant active or completed.
        pub const SET_STATUS: &str = "work_outline_set_status";
        /// Ask the user for an action on the Chat's item.
        pub const CREATE_USER_ACTION_REQUEST: &str = "work_outline_create_user_action_request";
        /// Resolve a request this Chat created.
        pub const RESOLVE_USER_ACTION_REQUEST: &str = "work_outline_resolve_user_action_request";
        /// Answer a request with the user's own chat message: the engine
        /// checks the message (a human-typed user message in the calling chat,
        /// newer than the request), delivers it to the request's origin chat
        /// as the user's reply, and resolves the request as the user's answer.
        pub const ANSWER_USER_ACTION_REQUEST: &str = "answer_user_action_request";
        /// Propose an instruction for the item, its parent, or the Space root.
        pub const PROPOSE_INSTRUCTION: &str = "work_outline_propose_instruction";
        pub const PROPOSE_APPROVAL_RULE: &str = "propose_approval_rule";
        /// The directive ledger (IS-T1): propose a rule, decision or
        /// preference the user stated, list the current set, record a copy.
        pub const DIRECTIVE_PROPOSE: &str = "directive_propose";
        pub const DIRECTIVE_LIST: &str = "directive_list";
        pub const DIRECTIVE_RECORD_COPY: &str = "directive_record_copy";
        /// The directive lifetime (T15): read it at every level; set it
        /// (Managers and Coordinators, on a cited message from the user).
        pub const DIRECTIVE_LIFETIME_GET: &str = "directive_lifetime_get";
        pub const DIRECTIVE_LIFETIME_SET: &str = "directive_lifetime_set";
        /// Directive routing (T16): a Manager proposes moving an existing
        /// directive into a sub-project's set; David answers on the card.
        pub const DIRECTIVE_ROUTE_PROPOSE: &str = "directive_route_propose";
        /// Import Agents Files (T9): the import worker proposes one cited
        /// clause of an agents file. Only that worker sees or may call it.
        pub const IMPORT_PROPOSE: &str = "import_propose";
        /// Approved-build recovery: the reviewer records its verdict against its own dispatch,
        /// and the item's Manager freezes the suite or retries a build.
        pub const APPROVED_BUILD_VERDICT: &str = "approved_build_verdict";
        pub const APPROVED_BUILD_CONTROL: &str = "approved_build_control";
        /// Make an item (or every direct child of a container) follow its
        /// container template: adopts existing items by title, creates the rest.
        pub const APPLY_CONTAINER_TEMPLATE: &str = "work_outline_apply_container_template";
        /// Admin chats only: a batch of outline changes anywhere in the
        /// Space (rename, move, group, status, archive, instructions,
        /// resolve), with a dry-run preview and a user-approved token for
        /// bulk changes. Refused unless the user granted this chat admin.
        pub const ADMIN: &str = "work_outline_admin";
        /// Admin chats only: export the Space's instructions and templates as
        /// a workflow pack, preview importing a pack file, apply a previewed
        /// pack, undo an apply from its receipt, and list receipts.
        pub const WORKFLOW_PACK_EXPORT: &str = "work_outline_workflow_pack_export";
        pub const WORKFLOW_PACK_PREVIEW_IMPORT: &str = "work_outline_workflow_pack_preview_import";
        pub const WORKFLOW_PACK_APPLY: &str = "work_outline_workflow_pack_apply";
        pub const WORKFLOW_PACK_UNDO: &str = "work_outline_workflow_pack_undo";
        pub const WORKFLOW_PACK_RECEIPTS: &str = "work_outline_workflow_pack_receipts";
        /// Engine-internal (not an MCP tool): queue the first Turn of a child
        /// Chat the MCP `create_chat` tool created, with ids derived from the
        /// calling Chat and its idempotency key so retries never duplicate it.
        pub const QUEUE_CHILD_CHAT_TURN: &str = "chat_queue_child_turn";
        /// Engine-internal (not an MCP tool): start the child Chat the MCP
        /// `create_chat` tool was asked to create for a work item
        /// (`workItemId`: the caller's item or a descendant), through the
        /// same launch workflow as the UI's Start Chat on an item. The Chat
        /// records the caller as its parent; ids derive from the calling
        /// Chat and its idempotency key.
        pub const LAUNCH_CHILD_CHAT: &str = "chat_launch_child_for_item";
        /// A Manager starts a Lead on a paired device (the engine admits it).
        pub const LAUNCH_PEER_LEAD: &str = "chat_launch_peer_lead";
        /// Engine-internal (not an MCP tool): bind an MCP `create_chat`
        /// idempotency key to the hash of its inputs (durably, in the
        /// processed-command ledger). The same key with other inputs is
        /// `work-outline/operationConflict`; returns `{replayed}`.
        pub const CLAIM_CHILD_CHAT: &str = "chat_claim_child";
        /// Engine-internal (not an MCP tool): the ids of the Chats attached to
        /// items inside the caller's project scope (empty when its item has no
        /// project above it). The MCP `read_chat` reads those, read-only.
        pub const PROJECT_SCOPE_CHATS: &str = "chat_project_scope_chats";
        /// Engine-internal (not an MCP tool): `{chatIds}` -> `{chats: {id:
        /// {archivable, reason, inScope}}}` for the chats the caller may
        /// archive (its children and the workers in its project scope), by
        /// the engine's "finished" rule.
        pub const CHAT_ARCHIVE_INFO: &str = "chat_archive_info";
        /// Engine-internal (not an MCP tool): `{chatId, archived, force?,
        /// reason?}`. Archives a child or project-scope worker of the caller
        /// (workers must be archivable unless `force` with a `reason`),
        /// records it in the agent archive log. Unarchiving is always allowed.
        pub const CHAT_ARCHIVE: &str = "chat_archive";

        /// Copy a file the agent wrote into the work item's artifact folder
        /// and record a revision (`docs/planning-artifact-conventions.md`).
        pub const ARTIFACT_PUBLISH: &str = "artifact_publish";
        /// Publish a validated PR review sidecar for the calling Chat.
        pub const REVIEW_PUBLISH: &str = "review_publish";
        /// Read the calling Chat's published review.
        pub const REVIEW_GET: &str = "review_get";
        /// The pinned plan of the Chat's work item (or of the Chat), else the nearest
        /// ancestor's within its project, plus the project's readable Living Doc rows.
        pub const ARTIFACT_GET_PLAN: &str = "artifact_get_plan";
        pub const ARTIFACT_GET_DECISIONS: &str = "artifact_get_decisions";
        /// Read part of the pinned plan the caller reads (its item's, else its project's), cut at headings.
        pub const CONTEXT_READ_SLICE: &str = "context_read_slice";
        /// Read-only: the latest results artifact of one scheduled task, or of
        /// every task in the caller's Space, with run times.
        pub const BRIEFING_READ: &str = "briefing_read";
        /// Render an artifact offscreen in the headed app and return at most
        /// 4 KiB of JSON: local PNG paths (`path`, `width`, `height`, `bytes`)
        /// plus up to 20 warnings, with `warningsOmitted` when some were cut.
        pub const ARTIFACT_RENDER_CHECK: &str = "artifact_render_check";

        /// Record the git worktree the calling Chat works in as its diff
        /// target (`chatDiffTargets`): the Changes pane then shows that
        /// checkout. Call right after `git worktree add`, or when resuming an
        /// existing worktree for the Chat's work.
        pub const BIND_CHAT_WORKTREE: &str = "bind_chat_worktree";
        pub const REPORT_FRICTION: &str = "report_friction";
        pub const LIST_FRICTION: &str = "list_friction";
        pub const DISMISS_FRICTION: &str = "dismiss_friction";
        /// Start (or attach to) a long command hosted by the engine; the
        /// calling Chat is woken once when it exits.
        pub const RUN_COMMAND: &str = "run_command";
        pub const QUOTA_STATUS: &str = "quota_status";
        /// State, exit code, log path and failure summary of a `run_command` run.
        pub const COMMAND_STATUS: &str = "command_status";
        /// Recover a command run from a paired worker owned by this chat.
        pub const PEER_COMMAND_STATUS: &str = "peer_command_status";
        /// Declare a wait on background work the engine cannot see, so
        /// auto-continue holds off until the next turn or expiry.
        pub const AWAIT_BACKGROUND: &str = "await_background";
        pub const FINAL_HANDBACK: &str = "final_handback";
        /// A mutation the MCP server runs for an agent, as `{ method, params }`:
        /// the engine admits it (a handed-off chat is refused), counts it until
        /// it ends, and runs the engine call it names.
        pub const AGENT_RPC: &str = "agent_rpc";
        /// One call to a paired device, as `{ peer, method, params, snapshot? }`:
        /// the engine admits it, records a write durably, runs it on its own
        /// link as a keyed call and holds the count until the peer has answered.
        pub const PEER_CALL: &str = "peer_call";
        /// Admit a call that runs outside the engine (a paired device's MCP
        /// server) and hold it on the chat's count until `call_release`.
        pub const CALL_ADMIT: &str = "call_admit";
        pub const CALL_RELEASE: &str = "call_release";
        pub const HAND_OFF_ORCHESTRATOR: &str = "hand_off_orchestrator";
        /// Move one of your workers to a new chat on another harness, model or
        /// account, continuing its work from a checkpoint (Manager and Lead).
        pub const SWAP_WORKER: &str = "swap_worker";

        /// The planning artifact tools, in catalog order.
        pub const ARTIFACTS: [&str; 8] = [
            ARTIFACT_PUBLISH,
            ARTIFACT_GET_PLAN,
            ARTIFACT_GET_DECISIONS,
            CONTEXT_READ_SLICE,
            BRIEFING_READ,
            ARTIFACT_RENDER_CHECK,
            REVIEW_PUBLISH,
            REVIEW_GET,
        ];

        /// The directive ledger tools, in catalog order. Not in the
        /// Verifier catalog.
        pub const DIRECTIVES: [&str; 3] = [DIRECTIVE_PROPOSE, DIRECTIVE_LIST, DIRECTIVE_RECORD_COPY];

        /// The directive lifetime tools (T15). Lead, Manager and Coordinator
        /// catalogs only (the plain, Admin, Worker and Verifier catalogs are
        /// at their token budget); the set tool is not a Lead's either (D3).
        pub const DIRECTIVE_LIFETIME: [&str; 2] = [DIRECTIVE_LIFETIME_GET, DIRECTIVE_LIFETIME_SET];

        /// The directive routing tools (T16). Manager catalogs only.
        pub const DIRECTIVE_ROUTING: [&str; 1] = [DIRECTIVE_ROUTE_PROPOSE];

        /// The Import Agents Files worker's whole catalog.
        pub const AGENTS_IMPORT: [&str; 1] = [IMPORT_PROPOSE];

        /// The approved-build tools. The verdict tool is in the Worker and Verifier catalogs (a
        /// reviewer has either profile) and the engine's dispatch binding refuses any other
        /// caller; the control tool is for Managers and is in no Worker or Verifier list.
        pub const APPROVED_BUILDS: [&str; 2] = [APPROVED_BUILD_VERDICT, APPROVED_BUILD_CONTROL];

        /// The Work Outline tools, in catalog order.
        pub const WORK_OUTLINE: [&str; 29] = [
            READ_CURRENT,
            READ_SUBTREE,
            HEALTH,
            WORK_QUEUE_READ,
            WORK_QUEUE_SET,
            WORK_QUEUE_PAUSE,
            MERGE_QUEUE_ARM,
            LIVING_DOC_REGISTER,
            SPEC_LOOP,
            CREATE_CHILD,
            LINK,
            EXTERNAL_RUN_UPSERT,
            EXTERNAL_RUN_LIST,
            CODESPACE_TASK,
            ASSOCIATE_CURRENT_CHAT,
            SET_STATUS,
            CREATE_USER_ACTION_REQUEST,
            GET_USER_ACTION_REQUEST,
            RESOLVE_USER_ACTION_REQUEST,
            ANSWER_USER_ACTION_REQUEST,
            APPLY_CONTAINER_TEMPLATE,
            PROPOSE_INSTRUCTION,
            PROPOSE_APPROVAL_RULE,
            ADMIN,
            WORKFLOW_PACK_EXPORT,
            WORKFLOW_PACK_PREVIEW_IMPORT,
            WORKFLOW_PACK_APPLY,
            WORKFLOW_PACK_UNDO,
            WORKFLOW_PACK_RECEIPTS,
        ];
    }

    /// Params of [`AUTHENTICATE_METHOD`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AgentAuthenticateParams {
        pub token: String,
    }

    /// Who a valid token speaks for (engine-derived, never client-declared).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AgentOrigin {
        pub chat_id: String,
        pub run_id: String,
        pub space_id: String,
        pub device_id: String,
        /// The Space this chat currently administers (a live user grant,
        /// checked at every authenticate), else absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub admin_space_id: Option<String>,
        /// This chat is the device's personal assistant: its chat tools reach
        /// every chat in every Space, and it may create chats in any Space.
        /// Checked at every authenticate.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub personal_assistant: bool,
        /// The device's Mast Manager is turned on (whether or not this chat
        /// is it). Absent on older engines.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub mast_manager_enabled: bool,
        /// This chat is the current holder of a project manager role: its
        /// chat tools and `work_outline_admin` reach the subtree of this
        /// item and nothing else. Derived from the role record at every
        /// authenticate, so it follows a hand-off and ends on a rotation. An
        /// engine or client that predates it never sets or reads it, so the
        /// grant is simply absent there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub manager_scope_item_id: Option<String>,
        /// This chat is the current holder of its Space's Space Manager role,
        /// which is turned on: Space-wide admin rights, derived from the role
        /// row at every authenticate, so turning the role off or handing it on
        /// ends them at the next call. Absent on older engines.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub space_manager_space_id: Option<String>,
        /// Catalog role derived from current engine state. Older engines omit it.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_catalog_role")]
        pub catalog_role: Option<super::AgentRoleProfile>,
    }

    fn deserialize_catalog_role<'de, D>(deserializer: D) -> Result<Option<super::AgentRoleProfile>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // A catalog hint from a newer engine should not break authentication.
        let value = Option::<serde_json::Value>::deserialize(deserializer)?;
        Ok(value.and_then(|role| serde_json::from_value(role).ok()))
    }

    /// Params of [`TOOL_CALL_METHOD`].
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AgentToolCallParams {
        pub token: String,
        pub tool: String,
        #[serde(default)]
        pub arguments: serde_json::Value,
    }

    /// Why an agent call was refused before reaching a Work Outline operation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum AgentToolErrorCode {
        /// Absent, unknown, revoked, or expired token.
        Unauthenticated,
        /// The token is valid but the policy does not allow this target.
        Forbidden,
        /// Malformed arguments (including a missing `idempotencyKey`).
        Invalid,
        /// The host failed (its stored state could not be read or written);
        /// the arguments were fine and a retry may succeed.
        Internal,
        /// Unknown tool, or an operation this host cannot perform yet.
        #[serde(other)]
        Unsupported,
    }

    impl AgentToolErrorCode {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Unauthenticated => "unauthenticated",
                Self::Forbidden => "forbidden",
                Self::Invalid => "invalid",
                Self::Internal => "internal",
                Self::Unsupported => "unsupported",
            }
        }
    }

    /// Prefix of a wire-encoded [`AgentToolErrorCode`] failure.
    pub const ERROR_PREFIX: &str = "agent-tools/";

    /// `agent-tools/<code>: <message>`.
    pub fn error_wire_message(code: AgentToolErrorCode, message: &str) -> String {
        format!("{ERROR_PREFIX}{}: {message}", code.as_str())
    }

    /// The Work Outline `operationId` of an agent mutation: derived from the
    /// token's Chat and the agent-supplied key only, so a retry with the same
    /// key dedupes across Runs (and processes) of that Chat, and two Chats
    /// can never collide. 32 lowercase hex characters. The namespace bytes
    /// are part of persisted operation IDs and must survive product renames.
    pub fn operation_id(chat_id: &str, idempotency_key: &str) -> String {
        crate::work_outline::derive_id(
            &format!("zeron-agent-tool\u{0}{chat_id}\u{0}{idempotency_key}"),
            "agent-operation",
        )
    }

    /// Trimmed key, or why it is unusable.
    pub fn validate_idempotency_key(key: Option<&str>) -> Result<&str, String> {
        let key = key.map(str::trim).unwrap_or_default();
        if key.is_empty() {
            return Err(
                "idempotencyKey is required: pass a stable key (for example a short \
                 description of this step) and reuse it when you retry the same call"
                    .into(),
            );
        }
        if key.chars().count() > MAX_IDEMPOTENCY_KEY_CHARS {
            return Err(format!(
                "idempotencyKey is longer than {MAX_IDEMPOTENCY_KEY_CHARS} characters"
            ));
        }
        Ok(key)
    }

    /// Idempotency key for a naturally idempotent call whose caller omitted
    /// one: `auto:` plus a [`derive_id`](crate::work_outline::derive_id) hash
    /// (37 characters, so the registry operation id stays within its limit)
    /// of the tool and the parts that identify the change. Include whatever
    /// state the call depends on (for example the item's `updatedAt`) so a
    /// later, different call never replays an older result.
    pub fn derived_idempotency_key(tool: &str, parts: &[&str]) -> String {
        format!(
            "auto:{}",
            crate::work_outline::derive_id(
                &parts.join("\u{0}"),
                &format!("derived-key\u{0}{tool}")
            )
        )
    }

    /// Tools whose `idempotencyKey` is never derived: the key names something
    /// the caller quotes back later (`command_status` and
    /// `peer_command_status` look a run up by it), a hand-off replay is
    /// matched on the caller's own key before dispatch, and an admin bulk
    /// change is confirmed by repeating the same key with its `confirmToken`
    /// in a later turn. `directive_lifetime_set` also requires the caller's
    /// key (its schema lists it as required).
    pub const KEY_NEVER_DERIVED: &[&str] = &[
        tools::COMMAND_STATUS,
        tools::PEER_COMMAND_STATUS,
        tools::HAND_OFF_ORCHESTRATOR,
        tools::ADMIN,
        // A lifetime change re-dates rows; a retry must name the same change.
        tools::DIRECTIVE_LIFETIME_SET,
    ];

    /// Mutations that, when the caller omits `idempotencyKey`, get one
    /// derived from the tool, the call's canonical arguments, the chat and
    /// the turn (Run): see [`fill_turn_idempotency_key`]. A retry of the same
    /// call in the same turn replays the first result; the same call in a
    /// later turn is a new change. An explicit key always wins.
    /// `artifact_publish` derives its own (the file's bytes are part of it),
    /// `run_command` gets a fresh key per call (running the same command
    /// twice in one turn must run it twice), and tools whose key is "derived when omitted" in [`USAGE`] derive
    /// from the state they change.
    pub const TURN_KEY_TOOLS: &[&str] = &[
        tools::CREATE_CHILD,
        tools::LINK,
        tools::CREATE_USER_ACTION_REQUEST,
        tools::ANSWER_USER_ACTION_REQUEST,
        tools::PROPOSE_INSTRUCTION,
        tools::DIRECTIVE_PROPOSE,
        tools::DIRECTIVE_RECORD_COPY,
        tools::LIVING_DOC_REGISTER,
        tools::SWAP_WORKER,
        tools::IMPORT_PROPOSE,
        "create_chat",
        "send_message",
    ];

    /// Tools whose omitted key the engine derives in the handler, because a
    /// same-turn repeat of the same arguments can mean a new change: the
    /// [`turn_idempotency_key`] also takes the target's current state (the
    /// queue item or project row, the approved build rows) or, for
    /// `build_enqueue`, the commit checked out in `cwd`. So place, remove,
    /// place in one turn places again, and a re-enqueue after a new commit
    /// is a new job, while a retry against unchanged state replays.
    pub const STATE_KEY_TOOLS: &[&str] = &[
        tools::WORK_QUEUE_SET,
        tools::WORK_QUEUE_PAUSE,
        tools::APPROVED_BUILD_CONTROL,
        "build_enqueue",
    ];

    /// `value` as compact JSON with every object's keys sorted, so two calls
    /// that differ only in argument order hash the same (whether or not
    /// serde_json's `preserve_order` is on).
    pub fn canonical_json(value: &Value) -> String {
        fn write(value: &Value, out: &mut String) {
            match value {
                Value::Object(object) => {
                    out.push('{');
                    let mut keys: Vec<&String> = object.keys().collect();
                    keys.sort();
                    for (i, key) in keys.into_iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str(&Value::String(key.clone()).to_string());
                        out.push(':');
                        write(&object[key.as_str()], out);
                    }
                    out.push('}');
                }
                Value::Array(items) => {
                    out.push('[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        write(item, out);
                    }
                    out.push(']');
                }
                other => out.push_str(&other.to_string()),
            }
        }
        let mut out = String::new();
        write(value, &mut out);
        out
    }

    /// Whether the caller passed a non-empty key, under either spelling.
    pub fn has_explicit_key(arguments: &Value) -> bool {
        ["idempotencyKey", "idempotency_key"].into_iter().any(|name| {
            arguments
                .get(name)
                .and_then(Value::as_str)
                .is_some_and(|key| !key.trim().is_empty())
        })
    }

    /// The key a call gets when its caller omits one: a
    /// [`derived_idempotency_key`] of the chat, the turn (`run_id`), the
    /// arguments without any key field (canonical JSON) and `extra` (state
    /// the call depends on that its arguments do not show, such as a file's
    /// digest).
    pub fn turn_idempotency_key(
        tool: &str,
        chat_id: &str,
        run_id: &str,
        arguments: &Value,
        extra: &[&str],
    ) -> String {
        let mut stripped = arguments.clone();
        if let Some(object) = stripped.as_object_mut() {
            object.remove("idempotencyKey");
            object.remove("idempotency_key");
        }
        let canonical = canonical_json(&stripped);
        let mut parts = vec![chat_id, run_id, canonical.as_str()];
        parts.extend_from_slice(extra);
        derived_idempotency_key(tool, &parts)
    }

    /// Give a [`TURN_KEY_TOOLS`] call that omits `idempotencyKey` (or leaves
    /// it blank) the [`turn_idempotency_key`], and return it. An explicit key
    /// is left as it is (returns `None`), as are other tools and a
    /// `work_outline_create_user_action_request` with a `dedupeKey` (which
    /// derives its own key from the request). The key is written as
    /// `idempotency_key` for the snake_case chat tools (`create_chat`,
    /// `send_message`) and `idempotencyKey` otherwise.
    pub fn fill_turn_idempotency_key(
        tool: &str,
        chat_id: &str,
        run_id: &str,
        arguments: &mut Value,
    ) -> Option<String> {
        if !TURN_KEY_TOOLS.contains(&tool) || has_explicit_key(arguments) {
            return None;
        }
        if tool == tools::CREATE_USER_ACTION_REQUEST
            && ["dedupeKey", "dedupe_key"].into_iter().any(|name| {
                arguments
                    .get(name)
                    .and_then(Value::as_str)
                    .is_some_and(|key| !key.trim().is_empty())
            })
        {
            return None;
        }
        if arguments.is_null() {
            *arguments = Value::Object(Default::default());
        }
        let key = turn_idempotency_key(tool, chat_id, run_id, arguments, &[]);
        let object = arguments.as_object_mut()?;
        object.remove("idempotencyKey");
        object.remove("idempotency_key");
        let field = if matches!(tool, "create_chat" | "send_message") {
            "idempotency_key"
        } else {
            "idempotencyKey"
        };
        object.insert(field.to_owned(), Value::String(key.clone()));
        Some(key)
    }

    /// One parameter of a tool as shown in argument errors.
    #[derive(Debug, Clone, Copy)]
    pub struct ParamUsage {
        pub name: &'static str,
        pub hint: &'static str,
    }

    /// What a tool accepts, for self-correcting argument errors.
    #[derive(Debug, Clone, Copy)]
    pub struct ToolUsage {
        pub tool: &'static str,
        pub required: &'static [ParamUsage],
        pub optional: &'static [ParamUsage],
        pub example: &'static str,
    }

    const fn p(name: &'static str, hint: &'static str) -> ParamUsage {
        ParamUsage { name, hint }
    }

    const KEY_DERIVED: ParamUsage = p("idempotencyKey", "derived when omitted");
    /// The key of a tool in [`KEY_NEVER_DERIVED`] that requires it.
    const KEY_CREATE: ParamUsage = p(
        "idempotencyKey",
        "a stable string; reuse it only to retry the same call",
    );
    /// The key of a [`TURN_KEY_TOOLS`] tool.
    const KEY_TURN: ParamUsage = p(
        "idempotencyKey",
        "derived from the call and turn when omitted; pass your own to retry in a later turn",
    );

    /// A complete `review_publish` call: a branch target and a review with
    /// every step, highlight and suggested-comment field. It is the example in
    /// the tool's description and in every argument error (C29).
    pub const REVIEW_PUBLISH_EXAMPLE: &str = r#"{"target": {"kind": "branch", "checkoutPath": "/abs/path/to/worktree", "baseSha": "<full base sha>", "headSha": "<full head sha>"}, "review": {"schema": "mast.review/v1", "summary": "Adds range checks to the parser\nTests cover reversed and empty ranges\nOne risk: empty input", "steps": [{"id": "s1", "title": "Validate ranges", "file": "src/lib.rs", "hunks": [{"newStart": 10, "newEnd": 24}], "what": "Rejects reversed ranges", "why": "Reversed ranges panicked", "risk": "low", "riskNote": "Covered by new tests", "tags": ["validation"]}], "highlights": [{"kind": "risk", "severity": "med", "text": "Empty input still overflows", "anchor": {"file": "src/lib.rs", "side": "right", "startLine": 12, "endLine": 14}}], "questions": ["Is the 4096 limit intended?"], "suggestedComments": [{"anchor": {"file": "src/lib.rs", "side": "right", "startLine": 13, "endLine": 13}, "body": "Use checked_add here", "severity": "low"}]}}"#;

    /// Usage of every engine-side agent tool and `create_chat`.
    pub const USAGE: &[ToolUsage] = &[
        ToolUsage {
            tool: tools::READ_CURRENT,
            required: &[],
            optional: &[],
            example: "{}",
        },
        ToolUsage {
            tool: tools::GET_USER_ACTION_REQUEST,
            required: &[p("requestId", "request id")],
            optional: &[],
            example: r#"{"requestId": "<request id>"}"#,
        },
        ToolUsage {
            tool: tools::READ_SUBTREE,
            required: &[],
            optional: &[
                p("workItemId", "defaults to your chat's item"),
                p("maxDepth", "0-8, default 4"),
                p("includeArchived", "boolean"),
            ],
            example: r#"{"maxDepth": 2}"#,
        },
        ToolUsage {
            tool: tools::HEALTH,
            required: &[],
            optional: &[p("workItemId", "your item or a descendant; defaults to your item")],
            example: "{}",
        },
        ToolUsage {
            tool: tools::WORK_QUEUE_READ,
            required: &[],
            optional: &[p("projectId", "defaults to your managed project")],
            example: "{}",
        },
        ToolUsage {
            tool: tools::WORK_QUEUE_SET,
            required: &[
                p("workItemId", "an item inside your project"),
                p("action", "place | remove | offload | resume"),
            ],
            optional: &[
                p("position", "first | last | {before: id} | {after: id}; default last"),
                p("reason", "required for offload"),
                p("waitingUntil", "offload: unix ms or ISO time"),
                KEY_TURN,
            ],
            example: r#"{"workItemId": "<item id>", "action": "place", "position": {"before": "<queued item id>"}}"#,
        },
        ToolUsage {
            tool: tools::WORK_QUEUE_PAUSE,
            required: &[p("paused", "true to pause, false to resume")],
            optional: &[
                p("reason", "why, at most 500 characters; required for a Manager (pause and resume), optional for an admin"),
                p("projectId", "defaults to your managed project"),
                KEY_TURN,
            ],
            example: r#"{"paused": true, "reason": "waiting on the release freeze"}"#,
        },
        ToolUsage {
            tool: tools::MERGE_QUEUE_ARM,
            required: &[p("lead", "the lead whose integration branch this is"), p("armed", "true to arm, false to disarm")],
            optional: &[
                p("expectedGeneration", "required to arm: 0 for a lane never armed, else the lane's armGeneration"),
                p("buildArgv", "required to arm: the build argv the queue runs on every candidate, as a string array"),
                p("buildTimeoutSecs", "build timeout in seconds"),
                p("acceptSameFamilyReviewer", "accept a reviewer of the implementer's own model family"),
                p("reason", "why, when disarming"),
                p("projectId", "defaults to your managed project"),
            ],
            example: r#"{"lead": "alice", "armed": true, "expectedGeneration": 0, "buildArgv": ["cargo", "test", "--workspace"]}"#,
        },
        ToolUsage {
            tool: tools::CREATE_CHILD,
            required: &[p("title", "string")],
            optional: &[
                p("description", "string"),
                p("linearIssue", "Linear issue identifier or URL"),
                p("parentWorkItemId", "defaults to your chat's item"),
                p("status", "pending or active"),
                KEY_TURN,
            ],
            example: r#"{"title": "Fix the importer"}"#,
        },
        ToolUsage {
            tool: tools::LINK,
            required: &[p("workItemId", "work item id")],
            optional: &[
                p("pullRequest", "GitHub PR URL or owner/repo#number"),
                p("linearIssue", "Linear issue identifier or URL"),
                p("linearProject", "Linear project URL or id"),
                KEY_TURN,
            ],
            example: r#"{"workItemId":"<item id>","linearIssue":"ENG-123"}"#,
        },
        ToolUsage {
            tool: tools::EXTERNAL_RUN_UPSERT,
            required: &[p("runTag", "string, unique within the item")],
            optional: &[
                p("workItemId", "your item or a descendant; defaults to your item"),
                p("kind", "defaults to codespace"),
                p("codespaceName", "string"),
                p("displayName", "string"),
                p("provider", "claude or codex"),
                p("sessionId", "string"),
                p("branch", "string"),
                p("ownerChatId", "string"),
                p("expectedAlive", "boolean; false ends the run"),
                p("outcome", "done, failed or abandoned; ends the run"),
                p("reopen", "true to expect an ended run alive again"),
                KEY_DERIVED,
            ],
            example: r#"{"runTag":"run-1","codespaceName":"<box>","provider":"claude","branch":"<branch>"}"#,
        },
        ToolUsage {
            tool: tools::EXTERNAL_RUN_LIST,
            required: &[],
            optional: &[
                p("workItemId", "your item, a descendant, or your project; defaults to your item"),
                p("includeEnded", "boolean, default false"),
                p("observed", "false omits obs and capacity; \"full\" adds exit code and idle seconds"),
            ],
            example: "{}",
        },
        ToolUsage {
            tool: tools::CODESPACE_TASK,
            required: &[
                p("action", "launch, resume, inspect, stop or cleanup"),
                p("mode", "requestApproval, execute or status"),
            ],
            optional: &[
                p("workItemId", "your item or a descendant"),
                p("scope", "resolved scope and decisions for launch or resume"),
                p("idempotencyKey", "stable across retries, required for resume"),
            ],
            example: r#"{"action":"launch","mode":"requestApproval","scope":"<verified scope>"}"#,
        },
        ToolUsage {
            tool: tools::ASSOCIATE_CURRENT_CHAT,
            required: &[p("workItemId", "id of the item to attach this chat to")],
            optional: &[KEY_DERIVED],
            example: r#"{"workItemId": "<item id>"}"#,
        },
        ToolUsage {
            tool: tools::SET_STATUS,
            required: &[],
            optional: &[p("status", "exactly active or completed"), p("waitingUntil", "Unix milliseconds or null"), p("waitingReason", "short reason, at most 200 characters, or null"), p("workItemId", "defaults to your chat's item"), p("idempotencyKey", "derived when omitted (per turn for a waiting change)")],
            example: r#"{"status": "completed"}"#,
        },
        ToolUsage {
            tool: tools::CREATE_USER_ACTION_REQUEST,
            required: &[
                p("request", "the one-line question or action"),
            ],
            optional: &[
                p(
                    "kind",
                    "ask, review, approve, choose, handoff, or notice; defaults to ask",
                ),
                p("priority", "blocking, normal, or fyi"),
                p("links", "up to eight {label (at most 40 characters), target}; target is {type: artifact, id}, {type: file, path, line?}, {type: diff, branch?}, {type: pr, url}, {type: chat, id} or {type: url, url}"),
                p("facts", "up to eight labeled values"),
                p("options", "choices with id, label, optional detail (the consequence), and optional recommended (mark one)"),
                p("detail", "context for the user"),
                p(
                    "dedupeKey",
                    "one per topic; open requests with the same key are not repeated",
                ),
                p("toolCallId", "string"),
                KEY_TURN,
            ],
            example: r#"{"request": "Which branch should this target?", "detail": "main or release?", "dedupeKey": "target-branch"}"#,
        },
        ToolUsage {
            tool: tools::RESOLVE_USER_ACTION_REQUEST,
            required: &[p(
                "userActionRequestId",
                "id from work_outline_read_current",
            )],
            optional: &[
                p("resolution", "note recorded with the resolution"),
                p("outcome", "done, superseded, or declined"),
                KEY_DERIVED,
            ],
            example: r#"{"userActionRequestId": "<request id>", "resolution": "Answered in chat"}"#,
        },
        ToolUsage {
            tool: tools::ANSWER_USER_ACTION_REQUEST,
            required: &[
                p(
                    "requestId",
                    "the open request, from work_outline_read_subtree",
                ),
                p(
                    "userMessageId",
                    "id of the user's own message in YOUR chat (read_chat on yourself)",
                ),
            ],
            optional: &[KEY_TURN],
            example: r#"{"requestId": "<request id>", "userMessageId": "<message id>"}"#,
        },
        ToolUsage {
            tool: tools::APPLY_CONTAINER_TEMPLATE,
            required: &[p(
                "workItemId",
                "a container with a template (every direct child) or one item under it",
            )],
            optional: &[KEY_DERIVED],
            example: r#"{"workItemId": "<container or child id>"}"#,
        },
        ToolUsage {
            tool: tools::ADMIN,
            required: &[KEY_CREATE],
            optional: &[
                p("steps", "[{op, ...}], see the tool description for ops"),
                p("dryRun", "boolean; preview only"),
                p(
                    "confirmToken",
                    "from an approved bulk preview; repeat the same steps",
                ),
                p(
                    "read",
                    "boolean; list the Space tree, requests and proposals",
                ),
                p("maxDepth", "with read"),
            ],
            example: r#"{"steps": [{"op": "rename", "itemId": "<item id>", "title": "New title"}], "idempotencyKey": "admin-rename-1"}"#,
        },
        ToolUsage {
            tool: tools::WORKFLOW_PACK_EXPORT,
            required: &[],
            optional: &[p("mode", "share (default; also redacts emails and home paths) or full")],
            example: r#"{"mode": "share"}"#,
        },
        ToolUsage {
            tool: tools::WORKFLOW_PACK_PREVIEW_IMPORT,
            required: &[p("path", "absolute path of a workflow pack file on this device")],
            optional: &[],
            example: r#"{"path": "/path/to/pack.json"}"#,
        },
        ToolUsage {
            tool: tools::WORKFLOW_PACK_APPLY,
            required: &[p("previewId", "from work_outline_workflow_pack_preview_import")],
            optional: &[p(
                "resolutions",
                "{scopes:[{itemPath,resolution}], templates:[{name,resolution}]} with resolution skip, append (instructions) or replace; required for every conflict",
            )],
            example: r#"{"previewId": "<preview id>", "resolutions": {"scopes": [{"itemPath": [], "resolution": "append"}], "templates": []}}"#,
        },
        ToolUsage {
            tool: tools::WORKFLOW_PACK_UNDO,
            required: &[p("receiptId", "from apply or work_outline_workflow_pack_receipts")],
            optional: &[],
            example: r#"{"receiptId": "<receipt id>"}"#,
        },
        ToolUsage {
            tool: tools::WORKFLOW_PACK_RECEIPTS,
            required: &[],
            optional: &[],
            example: r#"{}"#,
        },
        ToolUsage {
            tool: tools::PROPOSE_INSTRUCTION,
            required: &[],
            optional: &[
                p("text", "the instruction (add, edit)"),
                p("action", "add (default), edit, or remove"),
                p("instructionId", "existing instruction (edit, remove)"),
                p("rationale", "short reason"),
                p("target", "item (default), parent, spaceRoot, or childTemplate (add)"),
                p("containerWorkItemId", "child template container; defaults to followed container"),
                p("ruleNodeId", "child template rule; defaults to followed node"),
                p("ruleNodePath", "child rule title path from template root; alternative to ruleNodeId"),
                p("toolCallId", "string"),
                p("supersedesProposalId", "pending proposal this one replaces; approving this one rejects it"),
                KEY_TURN,
            ],
            example: r#"{"text": "Run cargo fmt before committing."}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_PROPOSE,
            required: &[p("text", "the directive, imperative, at most 400 characters")],
            optional: &[
                p("kind", "decision (default), focus, task, or override"),
                p("topic", "lowercase slug (a-z, 0-9, dot, dash, underscore), at most 64 characters, such as cargo.slots"),
                p("scope", "project (default), item, or spaceRoot; with target, relative to the target"),
                p("target", "Managers: a work item below your project (link, id or 8-hex short id) whose set gets the directive"),
                p("keepHere", "Managers: true keeps a directive about managing managers in your own set (needs routingReason)"),
                p("routingReason", "keepHere: one line on why it is about managing managers"),
                p("overrides", "override only, required: {instructionId} or {quote, scope?} naming the instruction it overrides"),
                p("sourceMessageId", "the user's own message in this chat that states it"),
                p("sourceExcerpt", "words quoted from that message; defaults to its start"),
                p("supersedes", "directive ids or labels (D-7) it replaces"),
                p("coexists", "true when listed conflicts stay in force alongside it"),
                p("expiresWhen", "{kind: itemCompleted, workItemId} | {kind: at, at} | {kind: commitLanded, sha}"),
                p("rationale", "short reason"),
                KEY_TURN,
            ],
            example: r#"{"text": "Desktop slots a-f; heavy cap 2 in a-d, 1 in e/f.", "topic": "cargo.slots", "sourceMessageId": "<id from read_chat>", "supersedes": ["D-7"]}"#,
        },
        ToolUsage {
            tool: tools::IMPORT_PROPOSE,
            required: &[
                p("path", "the clause's file, as listed"),
                p("startLine", "first line, as listed"),
                p("endLine", "last line, as listed"),
                p("contentHash", "the clause's contentHash, as listed"),
                p("target", "mastGlobal, spaceInstruction, directive, userSkill or userHook, as listed"),
                p("text", "the clause condensed to a short standing policy"),
            ],
            optional: &[p("directiveKind", "directive only: focus, task or decision (default)"), KEY_TURN],
            example: r#"{"path": "/home/u/.claude/CLAUDE.md", "startLine": 3, "endLine": 4, "contentHash": "<hex>", "target": "mastGlobal", "text": "Never push to the fedora remote."}"#,
        },
        ToolUsage {
            tool: tools::LIVING_DOC_REGISTER,
            required: &[p("doc", "repo path or artifact:<id>")],
            optional: &[
                p("op", "register (default), unregister or exempt"),
                p("commit", "exempt: the SHA that lands"),
                p("reason", "exempt: why no doc update is needed"),
                p("owner", "owner item in the project"),
                p("linkedReqIds", "plan REQ ids, at most 64; [] clears"),
                p("projectId", "defaults to your project"),
                KEY_TURN,
            ],
            example: r#"{"doc": "docs/mcp.md", "linkedReqIds": ["REQ-2"]}"#,
        },
        ToolUsage {
            tool: tools::SPEC_LOOP,
            required: &[p("op", "start (also resumes), stop or status")],
            optional: &[
                p("specArtifactId", "start: the spec artifact (first start only)"),
                p("projectId", "defaults to your project"),
            ],
            example: r#"{"op": "start", "specArtifactId": "<artifact id>"}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_LIST,
            required: &[],
            optional: &[
                p("status", "current (default: in force and proposed), retired, or all"),
                p("topic", "topic slug"),
                p("workItemId", "the set of this item's project (what its block shows); defaults to your chat's item"),
                p("includeRouted", "Managers: true adds the directives your subtree's sub-projects hold, grouped by project"),
            ],
            example: r#"{}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_ROUTE_PROPOSE,
            required: &[
                p("directive", "id or label (D-7) of a directive in your project's subtree"),
                p("target", "a work item below your project (link, id or 8-hex short id)"),
                p("reason", "one line: why it is about that sub-project's work"),
            ],
            optional: &[KEY_TURN],
            example: r#"{"directive": "D-140", "target": "mast://work-item/<id>", "reason": "about one project's release"}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_LIFETIME_GET,
            required: &[],
            optional: &[p("workItemId", "the item to resolve for; defaults to your chat's item")],
            example: r#"{}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_LIFETIME_SET,
            required: &[
                p("level", "global, space or item"),
                p("sourceMessageId", "the message where David asked for this lifetime"),
                KEY_CREATE,
            ],
            optional: &[
                p("days", "1 to 90"),
                p("hours", "1 to 2160 (instead of days)"),
                p("clear", "true: inherit from the next level up"),
                p("workItemId", "level item: the item; defaults to your chat's item"),
                p("sourceExcerpt", "David's words in that message"),
            ],
            example: r#"{"level": "space", "days": 14, "sourceMessageId": "<message id>", "idempotencyKey": "lifetime-14d"}"#,
        },
        ToolUsage {
            tool: tools::DIRECTIVE_RECORD_COPY,
            required: &[
                p("directiveId", "directive id or label"),
                p("kind", "instruction, claudeMemory, artifact, repoDoc, or chatPacket"),
                p("locator", "path, artifact id or URL of the copy"),
            ],
            optional: &[p("hash", "sha256 of the copied text"), KEY_TURN],
            example: r#"{"directiveId": "D-3", "kind": "claudeMemory", "locator": "memory/desktop-build-capacity.md"}"#,
        },
        ToolUsage {
            tool: tools::APPROVED_BUILD_VERDICT,
            required: &[p("sha", "the full 40-hex commit you reviewed"), p("approved", "true to approve, false to reject")],
            optional: &[],
            example: r#"{"sha": "0123456789abcdef0123456789abcdef01234567", "approved": true}"#,
        },
        ToolUsage {
            tool: tools::APPROVED_BUILD_CONTROL,
            required: &[p("action", "freeze, retry or withdraw"), p("item", "the work item")],
            optional: &[
                p("suiteId", "freeze and retry: your name for the suite"),
                p("argv", "freeze: the command, as an array"),
                p("host", "freeze: build host id"),
                p("timeoutSecs", "freeze: job timeout"),
                p("sha", "retry and withdraw: the full 40-hex commit"),
                KEY_TURN,
            ],
            example: r#"{"action": "freeze", "item": "<item id>", "suiteId": "full", "argv": ["cargo", "test", "--workspace"]}"#,
        },
        ToolUsage {
            tool: tools::PROPOSE_APPROVAL_RULE,
            required: &[p("label", "rule label")],
            optional: &[p("argvPrefix", "command argument prefix"), p("commandRegex", "command regex"), p("cwdScope", "absolute working directory scope"), p("repositoryExecutable", "repository-relative executable, with anchored regex and checkout scope"), p("harness", "codex, claude-code, or any"), p("rationale", "reason for the proposal"), p("idempotencyKey", "optional; the card is deduplicated by its rule")],
            example: r#"{"label":"Rust tests","argvPrefix":["cargo","test"]}"#,
        },
        ToolUsage {
            tool: tools::REPORT_FRICTION,
            required: &[p("kind", "friction category"), p("summary", "at most 140 characters"), p("whatHappened", "what happened")],
            optional: &[p("workaround", "workaround used"), p("suggestion", "suggested improvement"), p("approval", "command and why"), p("severity", "low, medium, high"), p("links", "request links")],
            example: r#"{"kind":"bug","summary":"Tool failed","whatHappened":"The tool returned an error."}"#,
        },
        ToolUsage {
            tool: tools::LIST_FRICTION,
            required: &[],
            optional: &[p("scope", "space (default) or allSpaces (requires a Space settings grant)"), p("kind", "category"), p("status", "open, dismissed, promoted"), p("since", "last seen timestamp in milliseconds"), p("limit", "maximum rows")],
            example: r#"{"status":"open","limit":20}"#,
        },
        ToolUsage {
            tool: tools::DISMISS_FRICTION,
            required: &[p("id", "friction report id"), p("reason", "reason for dismissal")],
            optional: &[],
            example: r#"{"id":"report-id","reason":"Fixed in branch example"}"#,
        },
        ToolUsage {
            tool: tools::RUN_COMMAND,
            required: &[p("command", "shell command line")],
            optional: &[p("cwd", "absolute working directory, default the Chat's"), p("idempotencyKey", "names the run; a fresh one is made and returned when omitted; repeat it to attach")],
            example: r#"{"command":"git status --short"}"#,
        },
        ToolUsage {
            tool: tools::COMMAND_STATUS,
            required: &[p("idempotencyKey", "key the run was started with")],
            optional: &[],
            example: r#"{"idempotencyKey":"suite-1"}"#,
        },
        ToolUsage {
            tool: tools::PEER_COMMAND_STATUS,
            required: &[p("peer", "saved pairing name"), p("chatId", "remote runner chat id"), p("idempotencyKey", "the key the runner used")],
            optional: &[],
            example: r#"{"peer":"fedora","chatId":"runner-id","idempotencyKey":"suite-1"}"#,
        },
        ToolUsage {
            tool: tools::AWAIT_BACKGROUND,
            required: &[p("reason", "what you are waiting on"), p("maxMinutes", "1-60, how long to hold off auto-continue")],
            optional: &[p("job", "{host,name,slot?} of a remote-cargo job: you get a turn when it finishes or is lost")],
            example: r#"{"reason":"Waiting for the build","maxMinutes":5}"#,
        },
        ToolUsage {
            tool: tools::BIND_CHAT_WORKTREE,
            required: &[p("path", "absolute top-level path of the worktree")],
            optional: &[KEY_DERIVED],
            example: r#"{"path": "/abs/path/to/worktree"}"#,
        },
        ToolUsage {
            tool: tools::ARTIFACT_PUBLISH,
            required: &[
                p("path", "file you wrote; a project Manager sends `content` instead"),
                p("title", "human title"),
                p("note", "one line: what changed"),
            ],
            optional: &[
                p(
                    "kind",
                    "markdown, html-fragment, html-page, mermaid, image, or options",
                ),
                p("role", "plan, diagram, state-machine, comparison, or doc"),
                p("pinAsPlan", "boolean"),
                p("content", "the whole document as text, for the Manager status only"),
                p(
                    "addressedComments",
                    "comment ids (C-n from artifact_get_plan) this revision addresses; marked resolved",
                ),
                KEY_TURN,
            ],
            example: r#"{"path": "plan.md", "title": "Importer plan", "note": "first draft"}"#,
        },
        ToolUsage {
            tool: tools::REVIEW_PUBLISH,
            required: &[
                p(
                    "review",
                    "{schema: \"mast.review/v1\", summary: ONE string (3-8 lines joined by \\n, not an array), steps: [{id, title, file, hunks: [{newStart, newEnd}], what, why, risk: none|low|med|high, riskNote, tags: []}], highlights: [{kind, severity, text, anchor: {file, side: left|right, startLine, endLine}}], questions: [], suggestedComments: [{anchor, body, severity}]}",
                ),
                p(
                    "target or prUrl",
                    "target {kind: \"branch\", checkoutPath or repo, baseSha or baseRef, headSha} or {kind: \"pr\", repo, number, baseSha, headSha}; or prUrl with headSha and review.pr {repo, number, baseSha, headSha}",
                ),
            ],
            optional: &[p(
                "headSha",
                "full reviewed head SHA; required with prUrl",
            )],
            example: REVIEW_PUBLISH_EXAMPLE,
        },
        ToolUsage {
            tool: tools::REVIEW_GET,
            required: &[],
            optional: &[p("prUrl", "select a pull request; defaults to latest")],
            example: "{}",
        },
        ToolUsage {
            tool: tools::ARTIFACT_GET_PLAN,
            required: &[],
            optional: &[],
            example: "{}",
        },
        ToolUsage {
            tool: tools::ARTIFACT_GET_DECISIONS,
            required: &[p("artifactId", "decision sheet artifact id")],
            optional: &[],
            example: r#"{"artifactId": "<artifact id>"}"#,
        },
        ToolUsage {
            tool: tools::CONTEXT_READ_SLICE,
            required: &[p("target", "plan or plan#<heading-anchor>"), p("reason", "why you need it")],
            optional: &[p("maxTokens", "100-6000, default 1500")],
            example: r#"{"target": "plan#<anchor>", "reason": "need the doc rules"}"#,
        },
        ToolUsage {
            tool: tools::BRIEFING_READ,
            required: &[],
            optional: &[
                p("task", "task name, task id or results artifact id; omit for every task in the Space"),
                p("index", "true for run times only, no content"),
                p("kind", "scheduled-results (default), manager-status or edition"),
                p("briefing", "kind=edition: global or space:<id> (default your Space)"),
                p("date", "kind=edition: YYYY-MM-DD (default today)"),
            ],
            example: r#"{"task": "Slack"}"#,
        },
        ToolUsage {
            tool: tools::ARTIFACT_RENDER_CHECK,
            required: &[p("artifactId", "or path, for an unpublished file")],
            optional: &[
                p("themes", r#"["light", "dark"]"#),
                p("viewports", "list of {width, height, label}"),
            ],
            example: r#"{"artifactId": "<artifact id>", "themes": ["light", "dark"]}"#,
        },
        ToolUsage {
            tool: tools::HAND_OFF_ORCHESTRATOR,
            required: &[p("summary", "context for the successor"), p("idempotencyKey", "stable key for this hand-off")],
            optional: &[],
            example: r#"{"summary": "Current work and next steps", "idempotencyKey": "orchestrator-handoff"}"#,
        },
        ToolUsage {
            tool: tools::SWAP_WORKER,
            required: &[p("chat", "a worker you created or one in your item's subtree")],
            optional: &[
                KEY_TURN,
                p("harness", "target harness id; omit to keep the worker's"),
                p("model", "target model id; omit to keep the worker's"),
                p("accountId", "managed account of the target harness"),
                p("when", "after_turn (default) or now, which interrupts the running turn"),
                p("reason", "short reason recorded with the request, at most 200 characters"),
            ],
            example: r#"{"chat": "<worker chat id>", "harness": "codex"}"#,
        },
        ToolUsage {
            tool: "respond_to_input",
            required: &[p("chat", "target chat"), p("answers", "labels and question_id; id may be omitted for one question")],
            optional: &[p("request_id", "defaults to the pending request")],
            example: r#"{"chat":"<chat id>","answers":[{"labels":["Yes"]}]}"#,
        },
        ToolUsage {
            tool: "create_chat",
            required: &[],
            optional: &[
                p("project", "project path or id"),
                p("prompt", "first message (required with workItemId)"),
                p("workItemId", "your item or a descendant"),
                p("title", "string"),
                p("harness", "see list_harnesses"),
                p("model", "see list_models"),
                p("autoApprove", "true only if your chat is on Auto"),
                KEY_TURN,
            ],
            example: r#"{"workItemId": "<item id>", "prompt": "Implement the requested change and report the result.", "wait": false}"#,
        },
    ];

    /// The usage entry of `tool`, if it has one.
    pub fn usage_of(tool: &str) -> Option<&'static ToolUsage> {
        USAGE.iter().find(|usage| usage.tool == tool)
    }

    /// Multi-line text appended to an argument error: the tool's required and
    /// optional parameters plus a minimal example call.
    pub fn usage_text(tool: &str) -> Option<String> {
        use std::fmt::Write as _;
        let usage = usage_of(tool)?;
        let list = |params: &[ParamUsage]| {
            if params.is_empty() {
                "none".to_owned()
            } else {
                params
                    .iter()
                    .map(|p| format!("{} ({})", p.name, p.hint))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        let mut out = format!("Usage of {}:", usage.tool);
        let _ = write!(out, "\n  required: {}", list(usage.required));
        let _ = write!(out, "\n  optional: {}", list(usage.optional));
        let _ = write!(out, "\n  example: {}", usage.example);
        Some(out)
    }

    /// Whether `tool`'s arguments are camelCase engine arguments (as opposed
    /// to the snake_case chat tools served by the MCP process).
    fn is_engine_tool(tool: &str) -> bool {
        tools::WORK_OUTLINE.contains(&tool)
            || tools::ARTIFACTS.contains(&tool)
            || tool == tools::BIND_CHAT_WORKTREE
            || tool == tools::REPORT_FRICTION
            || tool == tools::LIST_FRICTION
            || tool == tools::DISMISS_FRICTION
            || tool == tools::RUN_COMMAND
            || tool == tools::COMMAND_STATUS
            || tool == tools::PEER_COMMAND_STATUS
            || tool == tools::AWAIT_BACKGROUND
            || tool == tools::HAND_OFF_ORCHESTRATOR
            || tool == tools::SWAP_WORKER
    }

    /// `snake_case` -> `camelCase`; other names unchanged.
    fn camel_case(name: &str) -> String {
        if !name.contains('_') {
            return name.to_owned();
        }
        let mut out = String::with_capacity(name.len());
        let mut upper = false;
        for ch in name.chars() {
            if ch == '_' {
                upper = !out.is_empty();
            } else if upper {
                out.extend(ch.to_uppercase());
                upper = false;
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// The parameter a guessed `name` stands for on `tool` (camelCase in,
    /// canonical camelCase out), or `name` itself.
    fn canonical_param(tool: &str, name: &str) -> &'static str {
        match (tool, name) {
            (tools::CREATE_USER_ACTION_REQUEST, "text" | "title" | "question") => "request",
            (tools::RESOLVE_USER_ACTION_REQUEST, "id" | "requestId") => "userActionRequestId",
            (tools::ANSWER_USER_ACTION_REQUEST, "id" | "userActionRequestId") => "requestId",
            (tools::ANSWER_USER_ACTION_REQUEST, "messageId") => "userMessageId",
            (
                tools::CREATE_CHILD,
                "workItemId" | "workItem" | "itemId" | "parentId" | "parentItemId" | "parent",
            ) => "parentWorkItemId",
            (_, "workItem" | "itemId") => "workItemId",
            _ => "",
        }
    }

    /// Normalise the arguments of an agent tool before they are parsed:
    /// `snake_case` keys become `camelCase` (engine tools), and common
    /// guessed names map to the real parameter (`text`/`title`/`question` ->
    /// `request`, `id`/`requestId` -> `userActionRequestId`, `workItem`/
    /// `itemId` -> `workItemId`). A parameter that is already present wins
    /// over an alias. Other tools' arguments are returned unchanged.
    pub fn normalize_arguments(tool: &str, arguments: &Value) -> Value {
        let engine = is_engine_tool(tool);
        if !engine && tool != "create_chat" {
            return arguments.clone();
        }
        let object = match arguments {
            Value::Null => return Value::Object(Default::default()),
            Value::Object(object) => object,
            other => return other.clone(),
        };
        let renamed = |key: &str| -> String {
            let camel = if engine {
                camel_case(key)
            } else {
                key.to_owned()
            };
            match canonical_param(tool, &camel) {
                "" => camel,
                canonical => canonical.to_owned(),
            }
        };
        let mut out = serde_json::Map::new();
        // Exact (already canonical) names first, so an alias never shadows one.
        for (key, value) in object {
            if renamed(key) == *key {
                out.insert(key.clone(), value.clone());
            }
        }
        for (key, value) in object {
            let target = renamed(key);
            if target != *key && !out.contains_key(&target) {
                out.insert(target, value.clone());
            }
        }
        Value::Object(out)
    }

    /// `argument error + usage` for an `invalid` agent tool failure.
    pub fn with_usage(tool: &str, message: &str) -> String {
        match usage_text(tool) {
            Some(usage) if !message.contains("\nUsage of ") => format!("{message}\n{usage}"),
            _ => message.to_owned(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn catalog_role_is_optional_and_tolerates_new_roles() {
            let mut wire = serde_json::json!({
                "chatId": "c", "runId": "r", "spaceId": "s", "deviceId": "d"
            });
            let role = |wire| serde_json::from_value::<AgentOrigin>(wire).unwrap().catalog_role;
            assert_eq!(role(wire.clone()), None);
            wire["catalogRole"] = serde_json::json!("worker");
            assert_eq!(role(wire.clone()), Some(crate::AgentRoleProfile::Worker));
            wire["catalogRole"] = serde_json::json!("futureRole");
            assert_eq!(role(wire), None);
        }

        #[test]
        fn the_manager_scope_is_optional_on_the_wire_both_ways() {
            // An engine that predates the grant sends no field: no manager reach.
            let old: AgentOrigin = serde_json::from_value(serde_json::json!({
                "chatId": "c", "runId": "r", "spaceId": "s", "deviceId": "d"
            }))
            .unwrap();
            assert_eq!(old.manager_scope_item_id, None);
            // A newer engine's origin reads in a client that ignores the field,
            // and an origin without a grant leaves the field off the wire.
            assert!(!serde_json::to_string(&old).unwrap().contains("managerScopeItemId"));
            let managed = AgentOrigin { manager_scope_item_id: Some("item".into()), ..old };
            let wire = serde_json::to_value(&managed).unwrap();
            assert_eq!(wire["managerScopeItemId"], "item");
            assert_eq!(serde_json::from_value::<AgentOrigin>(wire).unwrap(), managed);
        }

        #[test]
        fn operation_ids_are_per_chat_and_stable() {
            let a = operation_id("chat-a", "step-1");
            assert_eq!(a, operation_id("chat-a", "step-1"));
            assert_eq!(a.len(), 32);
            assert_ne!(a, operation_id("chat-b", "step-1"));
            assert_ne!(a, operation_id("chat-a", "step-2"));
            // The separator keeps `(ab, c)` and `(a, bc)` apart.
            assert_ne!(operation_id("ab", "c"), operation_id("a", "bc"));
        }

        #[test]
        fn idempotency_hashes_match_pre_mast_bytes() {
            // SHA-256 of b"zeron-agent-tool\0chat-42\0retry-7\0agent-operation",
            // truncated to 32 lowercase hex characters.
            assert_eq!(
                operation_id("chat-42", "retry-7"),
                "2f95b578c1090bf9dcc75e86383e6cf9"
            );
            // SHA-256 of b"item\0completed\x007\0derived-key\0set", with the same truncation.
            assert_eq!(
                derived_idempotency_key("set", &["item", "completed", "7"]),
                "auto:6b6ddde7d337685e55be0f45a6c0446e"
            );
        }

        #[test]
        fn idempotency_keys_are_required_and_bounded() {
            assert!(validate_idempotency_key(None).is_err());
            assert!(validate_idempotency_key(Some("  ")).is_err());
            assert_eq!(validate_idempotency_key(Some(" k ")).unwrap(), "k");
            let long = "x".repeat(MAX_IDEMPOTENCY_KEY_CHARS + 1);
            assert!(validate_idempotency_key(Some(&long)).is_err());
        }

        #[test]
        fn derived_keys_are_stable_short_and_scoped_to_their_parts() {
            let key = derived_idempotency_key("set", &["item", "completed", "7"]);
            assert_eq!(
                key,
                derived_idempotency_key("set", &["item", "completed", "7"])
            );
            assert!(key.starts_with("auto:"));
            // Long inputs still give a short key and a registry-sized operation id.
            let long = "x".repeat(5000);
            let long_key = derived_idempotency_key("set", &[&long, &long]);
            assert_eq!(long_key.len(), key.len());
            assert!(validate_idempotency_key(Some(&long_key)).is_ok());
            assert!(operation_id("chat", &long_key).len() <= 64);
            assert_ne!(
                key,
                derived_idempotency_key("set", &["item", "completed", "8"])
            );
            assert_ne!(
                key,
                derived_idempotency_key("other", &["item", "completed", "7"])
            );
            assert_ne!(
                derived_idempotency_key("t", &["ab", "c"]),
                derived_idempotency_key("t", &["a", "bc"])
            );
        }

        #[test]
        fn guessed_names_normalise_to_the_real_parameters() {
            use serde_json::json;
            let n = |tool: &str, args: Value| normalize_arguments(tool, &args);
            assert_eq!(
                n(
                    tools::CREATE_USER_ACTION_REQUEST,
                    json!({ "text": "Q?", "idempotency_key": "k" })
                ),
                json!({ "request": "Q?", "idempotencyKey": "k" })
            );
            for alias in ["title", "question", "text"] {
                assert_eq!(
                    n(tools::CREATE_USER_ACTION_REQUEST, json!({ alias: "Q?" })),
                    json!({ "request": "Q?" }),
                    "{alias}"
                );
            }
            for alias in ["id", "requestId", "request_id", "user_action_request_id"] {
                assert_eq!(
                    n(tools::RESOLVE_USER_ACTION_REQUEST, json!({ alias: "r1" })),
                    json!({ "userActionRequestId": "r1" }),
                    "{alias}"
                );
            }
            for alias in ["workItem", "itemId", "work_item_id"] {
                assert_eq!(
                    n(tools::SET_STATUS, json!({ alias: "w", "status": "active" })),
                    json!({ "workItemId": "w", "status": "active" }),
                    "{alias}"
                );
                assert_eq!(
                    n(tools::ASSOCIATE_CURRENT_CHAT, json!({ alias: "w" })),
                    json!({ "workItemId": "w" }),
                    "{alias}"
                );
            }
            assert_eq!(
                n(
                    tools::CREATE_CHILD,
                    json!({ "title": "t", "workItemId": "p" })
                ),
                json!({ "title": "t", "parentWorkItemId": "p" })
            );
            // A canonical name wins over an alias, whatever the order.
            assert_eq!(
                n(
                    tools::CREATE_USER_ACTION_REQUEST,
                    json!({ "text": "alias", "request": "real" })
                ),
                json!({ "request": "real" })
            );
            // `text` is the real parameter of propose_instruction.
            assert_eq!(
                n(tools::PROPOSE_INSTRUCTION, json!({ "text": "t" })),
                json!({ "text": "t" })
            );
            // create_chat keeps its snake_case names but takes the item aliases.
            assert_eq!(
                n(
                    "create_chat",
                    json!({ "workItem": "w", "idempotency_key": "k", "timeout_secs": 5 })
                ),
                json!({ "workItemId": "w", "idempotency_key": "k", "timeout_secs": 5 })
            );
            // Null arguments become an empty object; other tools are untouched.
            assert_eq!(n(tools::READ_CURRENT, Value::Null), json!({}));
            assert_eq!(
                n("read_chat", json!({ "chat": "c", "text": "x" })),
                json!({ "chat": "c", "text": "x" })
            );
        }

        #[test]
        fn every_engine_tool_has_usage_with_its_required_and_optional_parameters() {
            let mut names: Vec<&str> = tools::WORK_OUTLINE.to_vec();
            names.extend(tools::ARTIFACTS);
            names.extend(tools::DIRECTIVES);
            names.extend(tools::DIRECTIVE_LIFETIME);
            names.extend(tools::DIRECTIVE_ROUTING);
            names.extend(tools::AGENTS_IMPORT);
            names.extend(tools::APPROVED_BUILDS);
            names.extend([tools::BIND_CHAT_WORKTREE, tools::REPORT_FRICTION, tools::LIST_FRICTION, tools::DISMISS_FRICTION, tools::RUN_COMMAND, tools::COMMAND_STATUS, tools::PEER_COMMAND_STATUS, tools::AWAIT_BACKGROUND, tools::HAND_OFF_ORCHESTRATOR, tools::SWAP_WORKER, "create_chat", "respond_to_input"]);
            for name in names {
                let usage = usage_text(name).unwrap_or_else(|| panic!("no usage for {name}"));
                assert!(usage.contains(&format!("Usage of {name}:")), "{usage}");
                assert!(
                    usage.contains("required:") && usage.contains("optional:"),
                    "{usage}"
                );
                let example = usage_of(name).unwrap().example;
                serde_json::from_str::<Value>(example)
                    .unwrap_or_else(|e| panic!("{name} example is not JSON: {e}"));
            }
            let input_usage = usage_text("respond_to_input").unwrap();
            assert!(input_usage.contains("id may be omitted for one question"), "{input_usage}");
            let request_usage = usage_text(tools::CREATE_USER_ACTION_REQUEST).unwrap();
            assert!(request_usage.contains("links ("), "{request_usage}");
            assert!(request_usage.contains("facts ("), "{request_usage}");
            assert!(request_usage.contains("options ("), "{request_usage}");
            let text = with_usage(
                tools::SET_STATUS,
                "invalid arguments: missing field `status`",
            );
            assert!(text.starts_with("invalid arguments: missing field `status`\nUsage of"));
            assert!(text.contains("waitingUntil (Unix milliseconds or null)"));
            assert!(text.contains("workItemId (defaults to your chat's item)"));
            assert!(text.contains(r#"example: {"status": "completed"}"#));
            // Not appended twice, and unknown tools pass through.
            assert_eq!(with_usage(tools::SET_STATUS, &text), text);
            assert_eq!(with_usage("nope", "x"), "x");
            // Every argument error names the required list and an example.
            let text = with_usage(tools::CREATE_CHILD, "invalid arguments: missing field `title`");
            assert!(text.contains("required: title"), "{text}");
            assert!(text.contains(r#"example: {"title": "Fix the importer"}"#), "{text}");
        }

        #[test]
        fn turn_keys_are_stable_per_call_and_turn() {
            use serde_json::json;
            let args = json!({ "title": "Fix", "parentWorkItemId": "p", "nested": { "b": 1, "a": [2, { "y": 0, "x": 1 }] } });
            let reordered = json!({ "nested": { "a": [2, { "x": 1, "y": 0 }], "b": 1 }, "parentWorkItemId": "p", "title": "Fix" });
            let key = |chat: &str, run: &str, args: &Value| {
                turn_idempotency_key(tools::CREATE_CHILD, chat, run, args, &[])
            };
            // Same inputs, same key; argument order does not matter.
            assert_eq!(key("c", "r1", &args), key("c", "r1", &args));
            assert_eq!(key("c", "r1", &args), key("c", "r1", &reordered));
            assert!(key("c", "r1", &args).starts_with("auto:"));
            validate_idempotency_key(Some(&key("c", "r1", &args))).unwrap();
            // A later turn, another chat, other arguments or another tool: a new key.
            assert_ne!(key("c", "r1", &args), key("c", "r2", &args));
            assert_ne!(key("c", "r1", &args), key("d", "r1", &args));
            assert_ne!(key("c", "r1", &args), key("c", "r1", &json!({ "title": "Other" })));
            assert_ne!(
                key("c", "r1", &args),
                turn_idempotency_key(tools::LINK, "c", "r1", &args, &[])
            );
            // Extra state (a file digest) is part of the key.
            assert_ne!(
                turn_idempotency_key(tools::ARTIFACT_PUBLISH, "c", "r1", &args, &["a"]),
                turn_idempotency_key(tools::ARTIFACT_PUBLISH, "c", "r1", &args, &["b"])
            );
            assert_eq!(canonical_json(&args), canonical_json(&reordered));
        }

        #[test]
        fn omitted_keys_are_filled_and_explicit_keys_win() {
            use serde_json::json;
            let mut args = json!({ "title": "Fix" });
            let filled = fill_turn_idempotency_key(tools::CREATE_CHILD, "c", "r", &mut args).unwrap();
            assert_eq!(args["idempotencyKey"], json!(filled));
            assert_eq!(filled, turn_idempotency_key(tools::CREATE_CHILD, "c", "r", &json!({ "title": "Fix" }), &[]));
            // Filling again (a retry with the filled key) keeps it.
            let before = args.clone();
            assert_eq!(fill_turn_idempotency_key(tools::CREATE_CHILD, "c", "r", &mut args), None);
            assert_eq!(args, before);
            // An explicit key wins, under either spelling.
            for field in ["idempotencyKey", "idempotency_key"] {
                let mut args = json!({ "title": "Fix", field: "mine" });
                assert_eq!(fill_turn_idempotency_key(tools::CREATE_CHILD, "c", "r", &mut args), None);
                assert_eq!(args[field], json!("mine"));
            }
            // A blank key counts as omitted.
            let mut args = json!({ "title": "Fix", "idempotencyKey": " " });
            assert_eq!(
                fill_turn_idempotency_key(tools::CREATE_CHILD, "c", "r", &mut args),
                Some(filled.clone())
            );
            // Snake-case chat tools get the snake-case field; null becomes {}.
            let mut args = Value::Null;
            fill_turn_idempotency_key("send_message", "c", "r", &mut args).unwrap();
            assert!(args.get("idempotency_key").is_some(), "{args}");
            // A dedupeKey request derives its own; other tools are left alone.
            let mut args = json!({ "request": "Q?", "dedupeKey": "topic" });
            assert_eq!(fill_turn_idempotency_key(tools::CREATE_USER_ACTION_REQUEST, "c", "r", &mut args), None);
            let mut args = json!({ "request": "Q?" });
            assert!(fill_turn_idempotency_key(tools::CREATE_USER_ACTION_REQUEST, "c", "r", &mut args).is_some());
            for tool in [tools::ADMIN, tools::HAND_OFF_ORCHESTRATOR, tools::COMMAND_STATUS, tools::SET_STATUS, tools::ARTIFACT_PUBLISH, tools::WORK_QUEUE_SET, tools::WORK_QUEUE_PAUSE, tools::APPROVED_BUILD_CONTROL, "build_enqueue"] {
                let mut args = json!({});
                assert_eq!(fill_turn_idempotency_key(tool, "c", "r", &mut args), None, "{tool}");
                assert_eq!(args, json!({}));
            }
        }

        #[test]
        fn import_propose_derives_its_key_per_turn() {
            let call = || serde_json::json!({ "path": "/home/u/.claude/CLAUDE.md", "startLine": 3, "endLine": 4, "contentHash": "h", "target": "mastGlobal", "text": "x" });
            let key = |run: &str| {
                let mut args = call();
                fill_turn_idempotency_key(tools::IMPORT_PROPOSE, "c", run, &mut args).expect("derived");
                args["idempotencyKey"].clone()
            };
            // A retry in the same turn replays; a later turn is a new call.
            assert_eq!(key("r1"), key("r1"));
            assert_ne!(key("r1"), key("r2"));
            // An explicit key wins.
            let mut args = call();
            args["idempotencyKey"] = serde_json::json!("mine");
            fill_turn_idempotency_key(tools::IMPORT_PROPOSE, "c", "r1", &mut args);
            assert_eq!(args["idempotencyKey"], serde_json::json!("mine"));
        }

        #[test]
        fn only_never_derived_tools_require_a_key() {
            for usage in USAGE {
                let required = usage.required.iter().any(|p| p.name == "idempotencyKey");
                assert_eq!(
                    required,
                    KEY_NEVER_DERIVED.contains(&usage.tool),
                    "{} requires idempotencyKey: {required}",
                    usage.tool
                );
                if TURN_KEY_TOOLS.contains(&usage.tool) || STATE_KEY_TOOLS.contains(&usage.tool) {
                    assert!(
                        usage.optional.iter().any(|p| p.name == "idempotencyKey"),
                        "{} should list idempotencyKey as optional",
                        usage.tool
                    );
                    assert!(!usage.example.contains("idempotencyKey"), "{}", usage.tool);
                }
            }
        }

        #[test]
        fn error_codes_are_lenient() {
            let code: AgentToolErrorCode = serde_json::from_str("\"newer\"").unwrap();
            assert_eq!(code, AgentToolErrorCode::Unsupported);
            assert_eq!(
                error_wire_message(AgentToolErrorCode::Forbidden, "no"),
                "agent-tools/forbidden: no"
            );
        }
    }
}

#[cfg(test)]
mod fallback_ladder_tests {
    use super::*;

    #[test]
    fn the_ladder_only_goes_down() {
        assert_eq!(cheaper_claude_model("claude-opus-5-5"), Some(DEFAULT_WORKER_CLAUDE_MODEL));
        assert_eq!(cheaper_claude_model("claude-fable-5-1"), Some(DEFAULT_WORKER_CLAUDE_MODEL));
        assert_eq!(cheaper_claude_model("claude-sonnet-5-5"), Some(CHEAPEST_CLAUDE_MODEL));
        assert_eq!(cheaper_claude_model(CHEAPEST_CLAUDE_MODEL), None);
        assert_eq!(cheaper_claude_model("gpt-5"), None);
    }
}
