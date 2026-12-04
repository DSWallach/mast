//! Decision-model suggestions (T6; D-87, D-94, D-95, D-104): three TypeSafe
//! questions that only ever suggest. See `docs/internal/decision-suggestions.md`.
//!
//! - **Import classification**: a `choice` over where an agents-file clause
//!   belongs (Mast-global instruction, Space instruction, directive with its
//!   kind, skill, hook, drop). It feeds the T9 `classification_hint` hook and
//!   is recorded on the proposal; the deterministic mapping (D-104) stays the
//!   target and the fallback.
//! - **Supersession**: a `noul` on each "Which holds?" pair: does the left
//!   (proposed) row replace the right one? Shown as "may replace D-n". It
//!   never writes a `supersedes` link.
//! - **Unrecorded decision**: a `noul` on the user's last message in a
//!   Manager or coordinating chat: does it state a standing decision or
//!   focus? A hit is a "Record as directive" row on the Directive changes
//!   card. The marker-word nudge (IS-T2) stays the local fallback.
//!
//! Each feature is `disabled`, `shadow` or `suggest`; unset means `shadow`
//! with a key and `disabled` without one, and no key means off whatever is
//! set. Both `shadow` and `suggest` append a suggestion record, and later an
//! outcome record, to `log.jsonl`; only `suggest` shows anything. Every
//! TypeSafe call goes through [`crate::typesafe`]: bounded, behind the circuit
//! breaker, and any failure is no suggestion. Calls run off the request path,
//! so a click never waits on TypeSafe (only the import's `suggest` mode waits,
//! at most [`IMPORT_DEADLINE`], before it writes the worker's prompt).
//!
//! Instruction and directive text, and the user's message, are sent to
//! TypeSafe (D-95).

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mast_proto::decision_suggestions::{
    DecisionSuggestionFeature as Feature, DecisionSuggestionHealth, DecisionSuggestionMode as Mode,
    DecisionSuggestionSettings, DecisionSuggestionStatus, UnrecordedDecision,
};
use mast_proto::directives::{ConflictPair, DirectiveKind, DirectiveSource, DirectiveStatus, DirectiveView, text_hash};
use serde::{Deserialize, Serialize};

use crate::typesafe::{self, CircuitBreaker};

/// The longest an import in `suggest` mode waits for its placements.
pub const IMPORT_DEADLINE: Duration = Duration::from_secs(6);
/// Clauses classified per import (the worker's prompt lists at most this).
const MAX_IMPORT_CLAUSES: usize = crate::directives::import::agents_files::MAX_PROMPT_CLAUSES;
/// Calls in flight at once for one batch.
const CONCURRENCY: usize = 4;
/// A placement below this probability is no suggestion.
const CHOICE_FLOOR: f64 = 0.4;
/// "May replace" is shown at or above this percent.
pub const MAY_REPLACE_PERCENT: u8 = 50;
/// A message is flagged at or above this percent.
pub const UNRECORDED_PERCENT: u8 = 70;
/// Words a message needs before it is asked about.
const MIN_MESSAGE_WORDS: usize = 4;
/// Characters of text sent per field, and of a quote shown.
const MAX_SENT_CHARS: usize = 4_000;
const MAX_QUOTE_CHARS: usize = 600;
/// A flag nobody acted on lapses after seven days (as an unreviewed
/// directive does, D-99), with outcome `lapsed`.
const LAPSE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// `log.jsonl` is rotated to `log.1.jsonl` past this size.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Most flags kept.
const MAX_HITS: usize = 200;

const IMPORT_INSTRUCTIONS: &str = "The state is one clause of an agents file (CLAUDE.md, AGENTS.md, a rule or a memory \
note) that is being imported into Mast. Choose where it belongs. Instructions are broad, static policies written by a \
human that rarely change; directives are current, temporary or project-specific guidance: a focus (what to work on \
now), a task (an ongoing piece of work) or a decision (a choice that was made). Skills are reusable procedures; hooks \
are commands run on harness events. Drop text that gives an agent nothing to follow (history, examples, notes to self).";
const SUPERSESSION_INSTRUCTIONS: &str = "The state holds a newly proposed directive and an existing directive or \
instruction that look related. Answer whether the new one replaces the existing one: once the new one is approved, \
the existing one should no longer apply.";
const UNRECORDED_INSTRUCTIONS: &str = "The state is a message the user wrote to the agent coordinating a project. \
Answer whether it states a standing decision, rule or current focus that should keep applying after this \
conversation (for example \"from now on…\", \"we use X, not Y\", \"focus on Z this week\"), as opposed to a one-off \
request, a question, or chat.";

/// Where the decision model would put a clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    MastGlobal,
    SpaceInstruction,
    Directive(DirectiveKind),
    Skill,
    Hook,
    Drop,
}

const PLACEMENTS: &[(&str, Placement)] = &[
    ("mast_global", Placement::MastGlobal),
    ("space_instruction", Placement::SpaceInstruction),
    ("directive_focus", Placement::Directive(DirectiveKind::Focus)),
    ("directive_task", Placement::Directive(DirectiveKind::Task)),
    ("directive_decision", Placement::Directive(DirectiveKind::Decision)),
    ("skill", Placement::Skill),
    ("hook", Placement::Hook),
    ("drop", Placement::Drop),
];

impl Placement {
    /// `mastGlobal`, `spaceInstruction`, `directive:<kind>`, `skill`, `hook`
    /// or `drop`: the proposal's `suggestedPlacement`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MastGlobal => "mastGlobal",
            Self::SpaceInstruction => "spaceInstruction",
            Self::Directive(DirectiveKind::Focus) => "directive:focus",
            Self::Directive(DirectiveKind::Task) => "directive:task",
            Self::Directive(_) => "directive:decision",
            Self::Skill => "skill",
            Self::Hook => "hook",
            Self::Drop => "drop",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        PLACEMENTS.iter().find(|(_, p)| p.as_str() == value).map(|(_, p)| *p)
    }
}

/// The suggested placements of one import, by [`clause_subject`]. Empty
/// unless import classification is in `suggest` mode.
pub type ClassificationHints = BTreeMap<String, Placement>;

/// The subject of a clause's placement: `path#contentHash`.
pub fn clause_subject(path: &str, content_hash: &str) -> String {
    format!("{path}#{content_hash}")
}

/// One clause to classify.
#[derive(Debug, Clone)]
pub struct ClauseInput {
    pub subject: String,
    pub text: String,
    /// `userInstructions`, `repoInstructions`, `rule`, `memoryNote`.
    pub file_kind: String,
    /// The deterministic target (D-104).
    pub target: String,
}

/// One line of `log.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LogRecord {
    /// What the model answered (`shadow` or `suggest`).
    #[serde(rename_all = "camelCase")]
    Suggestion {
        feature: Feature,
        mode: Mode,
        subject: String,
        /// A placement, `replaces` / `keeps`, or `decision` / `none`.
        answer: String,
        percent: u8,
        /// The supersession cache key (hash of both texts).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        at_ms: i64,
    },
    /// What happened to it.
    #[serde(rename_all = "camelCase")]
    Outcome { feature: Feature, subject: String, outcome: String, at_ms: i64 },
}

/// A flag kept for display (`suggest` mode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    space_id: String,
    #[serde(flatten)]
    row: UnrecordedDecision,
}

#[derive(Debug, Clone)]
struct Pending {
    feature: Feature,
    space_id: Option<String>,
    at_ms: i64,
}

#[derive(Default)]
struct State {
    loaded: bool,
    settings: DecisionSuggestionSettings,
    /// Suggestions with no outcome yet, by `(feature, subject)`.
    pending: BTreeMap<(Feature, String), Pending>,
    /// Every subject ever asked about, so nothing is asked twice.
    asked: HashSet<(Feature, String)>,
    /// Supersession answers by text key.
    scores: BTreeMap<String, u8>,
    placements: BTreeMap<String, Placement>,
    hits: Vec<Hit>,
    in_flight: HashSet<String>,
}

/// The service: one per engine store root ([`shared`]).
pub struct DecisionSuggestions {
    dir: PathBuf,
    /// `Some` overrides the environment (tests).
    key_override: Mutex<Option<Option<String>>>,
    url: Mutex<String>,
    http: reqwest::Client,
    breaker: CircuitBreaker,
    state: Mutex<State>,
}

/// The service of the engine whose device-local store is `store_root`.
pub fn shared(store_root: &Path) -> Arc<DecisionSuggestions> {
    static SERVICES: Mutex<BTreeMap<PathBuf, Arc<DecisionSuggestions>>> = Mutex::new(BTreeMap::new());
    let mut services = SERVICES.lock().unwrap_or_else(PoisonError::into_inner);
    services
        .entry(store_root.to_path_buf())
        .or_insert_with(|| Arc::new(DecisionSuggestions::new(store_root.join("decision-suggestions"))))
        .clone()
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max - 1).collect();
    clipped.push('…');
    clipped
}

fn percent(probability: f64) -> u8 {
    (probability.clamp(0.0, 1.0) * 100.0).round() as u8
}

fn noul_payload(key: &str, instructions: &str, state: serde_json::Value, yes: &str, no: &str) -> serde_json::Value {
    serde_json::json!({
        "state": state.to_string(),
        "model": typesafe::TYPESAFE_MODEL,
        "questions": { key: { "type": "noul", "instructions": instructions, "criteria": { "true": yes, "false": no } } },
    })
}

/// `answers.<key>.noul`, 0..1.
fn parse_noul(body: &serde_json::Value, key: &str) -> Option<f64> {
    let p = body.get("answers")?.get(key)?.get("noul")?.as_f64()?;
    p.is_finite().then(|| p.clamp(0.0, 1.0))
}

fn import_payload(clause: &ClauseInput) -> serde_json::Value {
    let state = serde_json::json!({
        "clause": clip(&clause.text, MAX_SENT_CHARS),
        "file_kind": clause.file_kind,
        "default_target": clause.target,
    });
    let criteria: serde_json::Map<String, serde_json::Value> = [
        ("mast_global", "A broad, lasting policy for every project of this user (a personal instruction)."),
        ("space_instruction", "A broad, lasting policy for this one repository or workspace."),
        ("directive_focus", "The current focus of work: what to work on now."),
        ("directive_task", "An ongoing task or piece of work."),
        ("directive_decision", "A specific decision, preference or temporary rule that was made."),
        ("skill", "A reusable multi-step procedure an agent runs on request."),
        ("hook", "A command to run automatically on a harness event."),
        ("drop", "Nothing an agent should follow: history, examples, notes or filler."),
    ]
    .into_iter()
    .map(|(k, what)| (k.to_owned(), serde_json::json!({ "what": what })))
    .collect();
    serde_json::json!({
        "state": state.to_string(),
        "model": typesafe::TYPESAFE_MODEL,
        "questions": { "placement": { "type": "choice", "instructions": IMPORT_INSTRUCTIONS, "criteria": criteria } },
    })
}

/// The argmax of `answers.placement.probabilities` at or above the floor.
fn parse_placement(body: &serde_json::Value) -> Option<(Placement, f64)> {
    let probabilities = body.get("answers")?.get("placement")?.get("probabilities")?.as_object()?;
    PLACEMENTS
        .iter()
        .filter_map(|(key, placement)| Some((*placement, probabilities.get(*key)?.as_f64()?)))
        .filter(|(_, p)| p.is_finite() && *p >= CHOICE_FLOOR)
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// The text key of a supersession question: both texts.
fn pair_key(left: &str, right: &str) -> String {
    text_hash(&format!("{left}\n\u{0}\n{right}"))[..32].to_owned()
}

fn pair_subject(pair: &ConflictPair) -> Option<String> {
    let left = pair.left.directive_id.as_deref()?;
    let right = pair.right.directive_id.as_deref().or(pair.right.locator.as_deref())?;
    Some(format!("{left}>{right}"))
}

fn message_subject(chat_id: &str, message_id: &str) -> String {
    format!("{chat_id}/{message_id}")
}

fn hit_id(subject: &str) -> String {
    format!("unrecorded:{}", &text_hash(subject)[..24])
}

/// Whether a directive of `views` cites the message.
fn cited(views: &[DirectiveView], chat_id: &str, message_id: &str) -> bool {
    views.iter().any(|view| {
        matches!(&view.source, DirectiveSource::UserMessage { chat_id: c, message_id: m, .. } if c == chat_id && m == message_id)
    })
}

impl DecisionSuggestions {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            key_override: Mutex::new(None),
            url: Mutex::new(typesafe::TYPESAFE_API_URL.to_owned()),
            http: reqwest::Client::new(),
            breaker: CircuitBreaker::new(),
            state: Mutex::new(State::default()),
        }
    }

    /// Point the service at `url` with `key` (tests; `None` = no key).
    pub fn configure(&self, key: Option<String>, url: &str) {
        *self.key_override.lock().unwrap_or_else(PoisonError::into_inner) = Some(key);
        *self.url.lock().unwrap_or_else(PoisonError::into_inner) = url.to_owned();
    }

    /// The TypeSafe key. A test process (the isolation marker set) never
    /// reads the environment's, so a developer's key is never used by tests.
    fn key(&self) -> Option<String> {
        if let Some(key) = self.key_override.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return key;
        }
        if std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_some() {
            return None;
        }
        typesafe::api_key()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.loaded {
            state.loaded = true;
            self.load(&mut state);
        }
        state
    }

    fn load(&self, state: &mut State) {
        if let Ok(bytes) = std::fs::read(self.dir.join("settings.json")) {
            state.settings = serde_json::from_slice(&bytes).unwrap_or_default();
        }
        if let Ok(bytes) = std::fs::read(self.dir.join("hits.json")) {
            state.hits = serde_json::from_slice(&bytes).unwrap_or_default();
        }
        for name in ["log.1.jsonl", "log.jsonl"] {
            let Ok(text) = std::fs::read_to_string(self.dir.join(name)) else { continue };
            for record in text.lines().filter_map(|line| serde_json::from_str::<LogRecord>(line).ok()) {
                apply(state, &record);
            }
        }
    }

    // ── settings ────────────────────────────────────────────────────────────

    /// What `feature` does now.
    pub fn mode(&self, feature: Feature) -> Mode {
        let set = self.state().settings.get(feature);
        effective(set, self.key().is_some())
    }

    pub fn status(&self) -> DecisionSuggestionStatus {
        let settings = self.state().settings.clone();
        let key = self.key().is_some();
        let effective = DecisionSuggestionSettings {
            import_classification: Some(effective(settings.import_classification, key)),
            supersession: Some(effective(settings.supersession, key)),
            unrecorded_decision: Some(effective(settings.unrecorded_decision, key)),
        };
        let line = if key {
            "TypeSafe key configured (TYPESAFE_API_KEY)".to_owned()
        } else {
            "TypeSafe key missing: set TYPESAFE_API_KEY to enable suggestions".to_owned()
        };
        DecisionSuggestionStatus { settings, effective, health: DecisionSuggestionHealth { key_configured: key, line } }
    }

    pub fn set_settings(&self, settings: DecisionSuggestionSettings) -> Result<DecisionSuggestionStatus, String> {
        if Feature::ALL.iter().any(|f| settings.get(*f) == Some(Mode::Unknown)) {
            return Err("A mode must be disabled, shadow or suggest".to_owned());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let json = mast_proto::stable_json::to_vec_pretty_sorted(&settings).map_err(|e| e.to_string())?;
        let path = self.dir.join("settings.json");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, &path)).map_err(|e| e.to_string())?;
        self.state().settings = settings;
        Ok(self.status())
    }

    // ── the log ─────────────────────────────────────────────────────────────

    fn log(&self, state: &mut State, record: LogRecord) {
        apply(state, &record);
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let path = self.dir.join("log.jsonl");
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                std::fs::rename(&path, self.dir.join("log.1.jsonl"))?;
            }
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            let mut line = serde_json::to_vec(&record)?;
            line.push(b'\n');
            file.write_all(&line)
        };
        if let Err(error) = write() {
            tracing::warn!(%error, "decision suggestions: log record not written");
        }
    }

    fn outcome(&self, state: &mut State, feature: Feature, subject: &str, outcome: &str, now_ms: i64) {
        if state.pending.contains_key(&(feature, subject.to_owned())) {
            let record = LogRecord::Outcome { feature, subject: subject.to_owned(), outcome: outcome.to_owned(), at_ms: now_ms };
            self.log(state, record);
        }
    }

    fn save_hits(&self, hits: &[Hit]) {
        let write = || -> Result<(), String> {
            std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            let path = self.dir.join("hits.json");
            let tmp = path.with_extension("json.tmp");
            let json = serde_json::to_vec_pretty(hits).map_err(|e| e.to_string())?;
            std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, &path)).map_err(|e| e.to_string())
        };
        if let Err(error) = write() {
            tracing::warn!(%error, "decision suggestions: flags not saved");
        }
    }

    /// Every record in the current log (tests and analysis).
    pub fn read_log(&self) -> Vec<LogRecord> {
        std::fs::read_to_string(self.dir.join("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    // ── calls ───────────────────────────────────────────────────────────────

    /// One bounded call; `None` on any failure, the breaker open or no key.
    async fn ask(&self, payload: serde_json::Value) -> Option<serde_json::Value> {
        let key = self.key()?;
        if self.breaker.is_open() {
            return None;
        }
        let url = self.url.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let body = typesafe::post_system_one(&self.http, &url, &key, typesafe::JEV_TIMEOUT, &payload).await;
        self.breaker.record(body.is_none());
        body
    }

    // ── import classification ───────────────────────────────────────────────

    /// Classify `clauses` (text clauses only; at most the prompt's cap). Logs
    /// each answer; returns the placements only in `suggest` mode. A clause
    /// asked before answers from the log.
    pub async fn classify_clauses(&self, clauses: &[ClauseInput], now_ms: i64) -> ClassificationHints {
        let mode = self.mode(Feature::ImportClassification);
        if !matches!(mode, Mode::Shadow | Mode::Suggest) {
            return ClassificationHints::new();
        }
        // Owned, so the stream's future is `Send + 'static`-friendly when spawned.
        let todo: Vec<ClauseInput> = {
            let state = self.state();
            clauses
                .iter()
                .take(MAX_IMPORT_CLAUSES)
                .filter(|c| !state.asked.contains(&(Feature::ImportClassification, c.subject.clone())))
                .cloned()
                .collect()
        };
        use futures::StreamExt as _;
        let answers: Vec<(String, Option<(Placement, f64)>)> = futures::stream::iter(todo)
            .map(|clause: ClauseInput| async move {
                let body = self.ask(import_payload(&clause)).await;
                (clause.subject, body.as_ref().and_then(parse_placement))
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;
        let mut state = self.state();
        for (subject, answer) in answers {
            let Some((placement, probability)) = answer else { continue };
            let record = LogRecord::Suggestion {
                feature: Feature::ImportClassification,
                mode,
                subject,
                answer: placement.as_str().to_owned(),
                percent: percent(probability),
                key: None,
                space_id: None,
                at_ms: now_ms,
            };
            self.log(&mut state, record);
        }
        if mode != Mode::Suggest {
            return ClassificationHints::new();
        }
        clauses
            .iter()
            .filter_map(|c| Some((c.subject.clone(), *state.placements.get(&c.subject)?)))
            .collect()
    }

    /// `import_propose` wrote `subject` as `proposed` (`<target>` or
    /// `directive:<kind>`): its outcome. Returns the placement to record on
    /// the proposal (`suggest` mode only).
    pub fn import_proposed(&self, subject: &str, proposed: &str, now_ms: i64) -> Option<Placement> {
        let mode = self.mode(Feature::ImportClassification);
        let mut state = self.state();
        self.outcome(&mut state, Feature::ImportClassification, subject, proposed, now_ms);
        (mode == Mode::Suggest).then(|| state.placements.get(subject).copied()).flatten()
    }

    // ── supersession ────────────────────────────────────────────────────────

    /// Annotate "Which holds?" pairs (`suggest` mode) and start scoring the
    /// pairs not scored yet (off this call). Also records the outcome of
    /// every earlier suggestion and flag the rows now settle.
    pub fn annotate_pairs(self: &Arc<Self>, space_id: &str, pairs: &mut [ConflictPair], views: &[DirectiveView], now_ms: i64) {
        self.observe(space_id, views, now_ms);
        let mode = self.mode(Feature::Supersession);
        if !matches!(mode, Mode::Shadow | Mode::Suggest) {
            return;
        }
        let proposed = |id: &str| views.iter().any(|v| v.id == id && v.status == DirectiveStatus::Proposed);
        let mut todo = Vec::new();
        {
            let mut state = self.state();
            for pair in pairs.iter_mut() {
                let Some(subject) = pair_subject(pair) else { continue };
                if !pair.left.directive_id.as_deref().is_some_and(proposed) {
                    continue;
                }
                let key = pair_key(&pair.left.text, &pair.right.text);
                match state.scores.get(&key).copied() {
                    Some(score) => {
                        if mode == Mode::Suggest && score >= MAY_REPLACE_PERCENT {
                            pair.may_replace_percent = Some(score);
                        }
                    }
                    None if state.in_flight.insert(key.clone()) => {
                        todo.push((subject, key, pair.left.text.clone(), pair.right.text.clone()));
                    }
                    None => {}
                }
            }
        }
        if todo.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let mut state = self.state();
            for (_, key, _, _) in &todo {
                state.in_flight.remove(key);
            }
            return;
        };
        let this = self.clone();
        let space_id = space_id.to_owned();
        runtime.spawn(async move { this.score_pairs(&space_id, mode, todo).await });
    }

    async fn score_pairs(&self, space_id: &str, mode: Mode, todo: Vec<(String, String, String, String)>) {
        use futures::StreamExt as _;
        let answers: Vec<(String, String, Option<f64>)> = futures::stream::iter(todo)
            .map(|(subject, key, left, right)| async move {
                let state = serde_json::json!({
                    "new_directive": clip(&left, MAX_SENT_CHARS),
                    "existing": clip(&right, MAX_SENT_CHARS),
                });
                let payload = noul_payload(
                    "replaces",
                    SUPERSESSION_INSTRUCTIONS,
                    state,
                    "The new directive replaces the existing one; the existing one should stop applying.",
                    "Both can apply together, or they are about different things.",
                );
                let body = self.ask(payload).await;
                (subject, key, body.as_ref().and_then(|b| parse_noul(b, "replaces")))
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut state = self.state();
        for (subject, key, answer) in answers {
            state.in_flight.remove(&key);
            let Some(probability) = answer else { continue };
            let score = percent(probability);
            let record = LogRecord::Suggestion {
                feature: Feature::Supersession,
                mode,
                subject,
                answer: if score >= MAY_REPLACE_PERCENT { "replaces" } else { "keeps" }.to_owned(),
                percent: score,
                key: Some(key),
                space_id: Some(space_id.to_owned()),
                at_ms: now_ms,
            };
            self.log(&mut state, record);
        }
    }

    // ── unrecorded decisions ────────────────────────────────────────────────

    /// Ask whether the user's message states a standing decision or focus
    /// (off this call). `proposed`: the chat already proposed a directive
    /// after it, so nothing is unrecorded. Asked once per message.
    #[allow(clippy::too_many_arguments)]
    pub fn check_message(
        self: &Arc<Self>,
        space_id: &str,
        chat_id: &str,
        message_id: &str,
        text: &str,
        scope_item_id: Option<&str>,
        proposed: bool,
    ) {
        let mode = self.mode(Feature::UnrecordedDecision);
        if !matches!(mode, Mode::Shadow | Mode::Suggest)
            || proposed
            || text.split_whitespace().count() < MIN_MESSAGE_WORDS
            || mast_proto::is_relayed_or_system_message(text)
        {
            return;
        }
        let subject = message_subject(chat_id, message_id);
        {
            let mut state = self.state();
            if state.asked.contains(&(Feature::UnrecordedDecision, subject.clone()))
                || !state.in_flight.insert(subject.clone())
            {
                return;
            }
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.state().in_flight.remove(&subject);
            return;
        };
        let this = self.clone();
        let (space_id, chat_id, message_id, text) =
            (space_id.to_owned(), chat_id.to_owned(), message_id.to_owned(), text.to_owned());
        let scope = scope_item_id.map(str::to_owned);
        runtime.spawn(async move {
            this.score_message(mode, &space_id, &chat_id, &message_id, &text, scope, chrono::Utc::now().timestamp_millis())
                .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn score_message(
        &self,
        mode: Mode,
        space_id: &str,
        chat_id: &str,
        message_id: &str,
        text: &str,
        scope_item_id: Option<String>,
        now_ms: i64,
    ) {
        let subject = message_subject(chat_id, message_id);
        let payload = noul_payload(
            "standing_decision",
            UNRECORDED_INSTRUCTIONS,
            serde_json::json!({ "message": clip(text, MAX_SENT_CHARS) }),
            "It states a standing decision, rule or current focus that should keep applying.",
            "It is a one-off request, a question, feedback on this turn only, or conversation.",
        );
        let answer = self.ask(payload).await.as_ref().and_then(|b| parse_noul(b, "standing_decision"));
        let mut state = self.state();
        state.in_flight.remove(&subject);
        let Some(probability) = answer else { return };
        let score = percent(probability);
        let hit = score >= UNRECORDED_PERCENT;
        let record = LogRecord::Suggestion {
            feature: Feature::UnrecordedDecision,
            mode,
            subject: subject.clone(),
            answer: if hit { "decision" } else { "none" }.to_owned(),
            percent: score,
            key: None,
            space_id: Some(space_id.to_owned()),
            at_ms: now_ms,
        };
        self.log(&mut state, record);
        if !hit {
            return;
        }
        if mode == Mode::Suggest {
            state.hits.push(Hit {
                space_id: space_id.to_owned(),
                row: UnrecordedDecision {
                    id: hit_id(&subject),
                    chat_id: chat_id.to_owned(),
                    message_id: message_id.to_owned(),
                    quote: clip(text, MAX_QUOTE_CHARS),
                    percent: score,
                    at_ms: now_ms,
                    scope_item_id,
                },
            });
            let overflow = state.hits.len().saturating_sub(MAX_HITS);
            state.hits.drain(..overflow);
            let hits = state.hits.clone();
            self.save_hits(&hits);
        }
    }

    /// The flags to show for `space_id` (`suggest` mode), those `in_scope`
    /// accepts (by the chat role's scope item), newest first.
    pub fn unrecorded(&self, space_id: &str, in_scope: impl Fn(Option<&str>) -> bool) -> Vec<UnrecordedDecision> {
        if self.mode(Feature::UnrecordedDecision) != Mode::Suggest {
            return Vec::new();
        }
        let state = self.state();
        let mut rows: Vec<UnrecordedDecision> = state
            .hits
            .iter()
            .filter(|hit| hit.space_id == space_id && in_scope(hit.row.scope_item_id.as_deref()))
            .map(|hit| hit.row.clone())
            .collect();
        rows.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then(a.id.cmp(&b.id)));
        rows
    }

    /// The user dismissed a flag.
    pub fn dismiss(&self, id: &str, now_ms: i64) -> bool {
        let mut state = self.state();
        let Some(index) = state.hits.iter().position(|hit| hit.row.id == id) else { return false };
        let hit = state.hits.remove(index);
        let subject = message_subject(&hit.row.chat_id, &hit.row.message_id);
        self.outcome(&mut state, Feature::UnrecordedDecision, &subject, "dismissed", now_ms);
        let hits = state.hits.clone();
        self.save_hits(&hits);
        true
    }

    /// Settle what `views` (one Space's rows) now decide: a pair whose left
    /// row left `proposed` (`replaced` when it supersedes the right one,
    /// `kept` otherwise); a flagged message a directive now cites
    /// (`recorded`); a flag or a pending suggestion older than seven days
    /// (`lapsed`).
    pub fn observe(&self, space_id: &str, views: &[DirectiveView], now_ms: i64) {
        let mut state = self.state();
        if state.pending.is_empty() && state.hits.is_empty() {
            return;
        }
        let mut settled: Vec<(Feature, String, &'static str)> = Vec::new();
        for ((feature, subject), pending) in &state.pending {
            if pending.space_id.as_deref().is_some_and(|s| s != space_id) && now_ms - pending.at_ms < LAPSE_MS {
                continue;
            }
            let outcome = match feature {
                Feature::Supersession => subject.split_once('>').and_then(|(left, right)| {
                    let view = views.iter().find(|v| v.id == left)?;
                    (view.status != DirectiveStatus::Proposed).then(|| {
                        let replaced = view.supersedes.iter().any(|id| id == right)
                            || views.iter().any(|v| {
                                v.id == right && matches!(&v.status, DirectiveStatus::Superseded { by, .. } if by.iter().any(|b| b == left))
                            });
                        if matches!(view.status, DirectiveStatus::Rejected { .. }) {
                            "rejected"
                        } else if replaced {
                            "replaced"
                        } else {
                            "kept"
                        }
                    })
                }),
                Feature::UnrecordedDecision => subject
                    .split_once('/')
                    .filter(|(chat, message)| cited(views, chat, message))
                    .map(|_| "recorded"),
                Feature::ImportClassification => None,
            };
            match outcome {
                Some(outcome) => settled.push((*feature, subject.clone(), outcome)),
                None if now_ms - pending.at_ms >= LAPSE_MS => settled.push((*feature, subject.clone(), "lapsed")),
                None => {}
            }
        }
        for (feature, subject, outcome) in &settled {
            self.outcome(&mut state, *feature, subject, outcome, now_ms);
        }
        let before = state.hits.len();
        state.hits.retain(|hit| {
            !(hit.space_id == space_id && cited(views, &hit.row.chat_id, &hit.row.message_id))
                && now_ms - hit.row.at_ms < LAPSE_MS
        });
        if state.hits.len() != before {
            let hits = state.hits.clone();
            self.save_hits(&hits);
        }
    }
}

/// Whether a flag from a chat whose role scope is `scope` belongs on the
/// card of `project`: the same item, or one is an ancestor of the other (a
/// Manager above the project, a Lead under it). No project, or no scope,
/// matches everything.
pub fn in_scope(project: Option<&str>, scope: Option<&str>, parents: &std::collections::HashMap<&str, Option<&str>>) -> bool {
    let (Some(project), Some(scope)) = (project, scope) else { return true };
    let descends = |from: &str, ancestor: &str| {
        let mut at = Some(from);
        for _ in 0..64 {
            match at {
                Some(id) if id == ancestor => return true,
                Some(id) => at = parents.get(id).copied().flatten(),
                None => return false,
            }
        }
        false
    };
    descends(project, scope) || descends(scope, project)
}

/// A feature's mode: off without a key; unset is `shadow`; an unknown value
/// (a later version's) is off.
fn effective(set: Option<Mode>, key: bool) -> Mode {
    match (key, set) {
        (false, _) | (true, Some(Mode::Disabled | Mode::Unknown)) => Mode::Disabled,
        (true, Some(mode)) => mode,
        (true, None) => Mode::Shadow,
    }
}

/// Fold one record into the in-memory state (at load and as it is written).
fn apply(state: &mut State, record: &LogRecord) {
    match record {
        LogRecord::Suggestion { feature, subject, answer, percent, key, space_id, at_ms, .. } => {
            state.asked.insert((*feature, subject.clone()));
            match feature {
                Feature::ImportClassification => {
                    if let Some(placement) = Placement::parse(answer) {
                        state.placements.insert(subject.clone(), placement);
                    }
                }
                Feature::Supersession => {
                    if let Some(key) = key {
                        state.scores.insert(key.clone(), *percent);
                    }
                }
                // A message that states nothing has no outcome to wait for.
                Feature::UnrecordedDecision if answer == "none" => return,
                Feature::UnrecordedDecision => {}
            }
            let pending = Pending { feature: *feature, space_id: space_id.clone(), at_ms: *at_ms };
            state.pending.insert((pending.feature, subject.clone()), pending);
        }
        LogRecord::Outcome { feature, subject, .. } => {
            state.pending.remove(&(*feature, subject.clone()));
        }
    }
}

/// Subjects of `pending` suggestions (tests).
#[cfg(test)]
fn pending_subjects(service: &DecisionSuggestions) -> std::collections::BTreeSet<String> {
    service.state().pending.keys().map(|(_, s)| s.clone()).collect()
}

#[cfg(test)]
mod tests;
