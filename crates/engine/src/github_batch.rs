//! Batched GitHub pull-request reads and a host-wide rate-limit gate.
//!
//! Every PR poller used to spawn one `gh` per branch or URL (`gh pr list
//! --head`, `gh pr view`), which on a busy device meant 50–80 `gh` processes a
//! minute and an exhausted API quota. This module answers many head-branch and
//! PR-number lookups in one `gh api graphql` call per host, and keeps one
//! back-off per host: once GitHub says "rate limited", nobody in the engine
//! calls it again until the reset time (or an exponential back-off when GitHub
//! gives none).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Map, Value};

/// Targets per GraphQL call; bounds the query's node count and blast radius.
pub(crate) const MAX_TARGETS_PER_CALL: usize = 30;
/// Below this many remaining points, stop until the window resets.
const LOW_WATER: u64 = 50;
const LIMIT_BACKOFF_BASE: Duration = Duration::from_secs(60);
const LIMIT_BACKOFF_CEILING: Duration = Duration::from_secs(30 * 60);
/// Never trust a reset more than this far out (clock skew, bad header).
const MAX_RESET_WAIT: Duration = Duration::from_secs(60 * 60);
const GH_TIMEOUT: Duration = Duration::from_secs(30);
const GH_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

pub(crate) const DEFAULT_HOST: &str = "github.com";

// ── rate-limit gate ─────────────────────────────────────────────────────────

#[derive(Default)]
struct HostState {
    blocked_until: Option<Instant>,
    strikes: u32,
}

/// GitHub rate limits are per account, so the gate is keyed by host and the
/// account `gh` would use there: two logins on one host back off separately,
/// and `gh auth switch` starts the new account with a clean slate.
static GATE: Mutex<Option<HashMap<String, HostState>>> = Mutex::new(None);

fn with_gate<R>(f: impl FnOnce(&mut HashMap<String, HostState>) -> R) -> R {
    let mut gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
    f(gate.get_or_insert_with(HashMap::new))
}

fn gate_key(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    #[cfg(test)]
    if let Some(scope) = TEST_GATE_SCOPE.with(std::cell::Cell::get) {
        return format!("{host}#test-{scope}");
    }
    match gh_account(&host) {
        Some(account) => format!("{host}#{account}"),
        None => host,
    }
}

/// The account `gh` authenticates as on `host`, without spawning it: a token
/// from the environment wins (as in `gh`), else the active `user:` in
/// `hosts.yml`. Read at most every [`ACCOUNT_REFRESH`].
fn gh_account(host: &str) -> Option<String> {
    let token_vars: &[&str] = if host == DEFAULT_HOST {
        &["GH_TOKEN", "GITHUB_TOKEN"]
    } else {
        &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    };
    if let Some(token) = token_vars.iter().find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty())) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        token.hash(&mut hasher);
        return Some(format!("token-{:016x}", hasher.finish()));
    }
    static ACCOUNTS: Mutex<Option<(Instant, HashMap<String, String>)>> = Mutex::new(None);
    let mut cached = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    if cached.as_ref().is_none_or(|(read_at, _)| read_at.elapsed() >= ACCOUNT_REFRESH) {
        let users = gh_config_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("hosts.yml")).ok())
            .map(|text| parse_hosts_users(&text))
            .unwrap_or_default();
        *cached = Some((Instant::now(), users));
    }
    cached.as_ref().and_then(|(_, users)| users.get(host).cloned())
}

const ACCOUNT_REFRESH: Duration = Duration::from_secs(30);

fn gh_config_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("GH_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(dir.into());
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        return Some(std::path::PathBuf::from(dir).join("gh"));
    }
    std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config").join("gh"))
}

/// Host → active login from `gh`'s `hosts.yml`: the `user:` key directly
/// under each top-level host (the per-account `users:` map is ignored).
fn parse_hosts_users(text: &str) -> HashMap<String, String> {
    let mut users = HashMap::new();
    let mut host: Option<String> = None;
    let mut child_indent: Option<usize> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if indent == 0 {
            host = trimmed.strip_suffix(':').map(|name| name.trim().trim_matches('"').to_ascii_lowercase());
            child_indent = None;
            continue;
        }
        let Some(host) = host.as_ref() else { continue };
        let child = *child_indent.get_or_insert(indent);
        if indent != child {
            continue;
        }
        if let Some(user) = trimmed.strip_prefix("user:") {
            let user = user.trim().trim_matches('"').trim_matches('\'');
            if !user.is_empty() {
                users.insert(host.clone(), user.to_ascii_lowercase());
            }
        }
    }
    users
}

/// How long calls to `host` must still wait, if it is backing off.
pub(crate) fn blocked_for(host: &str) -> Option<Duration> {
    let key = gate_key(host);
    with_gate(|gate| {
        gate.get(&key)
            .and_then(|state| state.blocked_until)
            .and_then(|until| until.checked_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
    })
}

/// Record a rate-limit response. `reset` is GitHub's own wait when it gave
/// one; otherwise the wait doubles with every consecutive limit.
pub(crate) fn note_rate_limited(host: &str, reset: Option<Duration>) -> Duration {
    let key = gate_key(host);
    with_gate(|gate| {
        let state = gate.entry(key).or_default();
        state.strikes = state.strikes.saturating_add(1);
        let exponent = state.strikes.saturating_sub(1).min(16);
        let backoff = LIMIT_BACKOFF_BASE
            .saturating_mul(1_u32 << exponent)
            .min(LIMIT_BACKOFF_CEILING);
        let wait = reset.map_or(backoff, |reset| reset.min(MAX_RESET_WAIT).max(Duration::from_secs(1)));
        let until = Instant::now() + wait;
        state.blocked_until = Some(state.blocked_until.map_or(until, |old| old.max(until)));
        wait
    })
}

/// Record a successful call: the back-off streak ends.
pub(crate) fn note_ok(host: &str) {
    let key = gate_key(host);
    with_gate(|gate| {
        if let Some(state) = gate.get_mut(&key) {
            state.strikes = 0;
        }
    });
}

/// Did `gh` say it was rate limited (primary or secondary)?
pub(crate) fn stderr_is_rate_limited(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("rate limit") || stderr.contains("secondary rate") || stderr.contains("abuse detection")
}

#[cfg(test)]
thread_local! {
    static TEST_GATE_SCOPE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Give this test thread its own rate-limit gate, empty, so tests never see
/// each other's back-offs whatever host they use. `#[tokio::test]` runs on
/// the test thread (current-thread runtime), so the scope covers its calls.
#[cfg(test)]
pub(crate) fn isolate_gate_for_test() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    TEST_GATE_SCOPE.with(|scope| scope.set(Some(NEXT.fetch_add(1, Ordering::Relaxed))));
}

// ── transport ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GhOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GhSpawnError {
    Missing,
    Timeout,
    Failed,
}

/// Runs `gh <args>`; injectable so tests count calls without a real `gh`.
#[async_trait]
pub(crate) trait GhTransport: Send + Sync {
    async fn run(&self, args: Vec<String>) -> Result<GhOutput, GhSpawnError>;
}

/// The host's real `gh`, non-interactive, killed on timeout.
pub(crate) struct SystemGh;

#[async_trait]
impl GhTransport for SystemGh {
    async fn run(&self, args: Vec<String>) -> Result<GhOutput, GhSpawnError> {
        use tokio::io::AsyncReadExt;
        let mut command = mast_harness::gh_command_async().ok_or(GhSpawnError::Missing)?;
        command
            .args(&args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let work = async move {
            let mut child = command.spawn().map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound { GhSpawnError::Missing } else { GhSpawnError::Failed }
            })?;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let out = child.stdout.take();
            let err = child.stderr.take();
            let read_out = async {
                if let Some(out) = out {
                    let _ = out.take(GH_OUTPUT_LIMIT as u64).read_to_end(&mut stdout).await;
                }
            };
            let read_err = async {
                if let Some(err) = err {
                    let _ = err.take(64 * 1024).read_to_end(&mut stderr).await;
                }
            };
            tokio::join!(read_out, read_err);
            let status = child.wait().await.map_err(|_| GhSpawnError::Failed)?;
            Ok(GhOutput { success: status.success(), stdout, stderr })
        };
        tokio::time::timeout(GH_TIMEOUT, work).await.map_err(|_| GhSpawnError::Timeout)?
    }
}

// ── queries ─────────────────────────────────────────────────────────────────

/// Which fields each PR node carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fields {
    /// What the checkout change-request badge needs (`gh pr list` parity).
    Summary,
    /// What the chat link status needs (`gh pr view` parity).
    Detail,
}

const SUMMARY_FIELDS: &str = "number title url state baseRefName headRefName updatedAt isCrossRepository headRepositoryOwner { login }";
const DETAIL_FIELDS: &str = "number title url state baseRefName headRefName updatedAt isCrossRepository headRepositoryOwner { login } \
isDraft reviewDecision headRefOid mergeable mergedAt additions deletions author { login } \
reviews(first: 100) { nodes { author { login } state } } \
reviewRequests(first: 20) { nodes { __typename } } \
commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 100) { nodes { __typename \
... on CheckRun { name status conclusion } ... on StatusContext { context state } } } } } } }";

impl Fields {
    fn selection(self) -> &'static str {
        match self {
            Fields::Summary => SUMMARY_FIELDS,
            Fields::Detail => DETAIL_FIELDS,
        }
    }

    fn heads_per_branch(self) -> u32 {
        match self {
            Fields::Summary => 20,
            Fields::Detail => 5,
        }
    }
}

/// One repository's lookups, keyed by `owner/name` on `host`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RepoId {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl RepoId {
    pub(crate) fn new(host: &str, owner: &str, name: &str) -> Self {
        Self { host: host.to_ascii_lowercase(), owner: owner.to_ascii_lowercase(), name: name.to_ascii_lowercase() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    /// Every PR whose head branch has this name (repo and its fork parent).
    Head(String),
    /// One PR by number.
    Number(u64),
}

/// What GitHub returned for one repository.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RepoAnswer {
    /// `false` when the repository does not resolve (gone, or no access).
    pub found: bool,
    pub default_branch: Option<String>,
    /// Candidates per head branch, `gh --json` shaped, newest first.
    pub heads: HashMap<String, Vec<Value>>,
    /// PR by number (`None` = no such PR).
    pub numbers: HashMap<u64, Option<Value>>,
    // A target missing from `heads` / `numbers` is unknown: GitHub answered
    // the call but failed that field (timeout, server error), so callers keep
    // what they knew instead of reading it as "no PR".
    /// The repository itself failed (not "not found"): read as an error.
    failed: bool,
    /// Head branches whose list came back full in the own or parent repo,
    /// so a PR from `owner` may be past the first page.
    full_heads: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BatchError {
    RateLimited { wait: Duration },
    Authentication,
    CliUnavailable,
    Timeout,
    Failed,
}

/// Runs batched lookups; counts calls for the test rig.
pub(crate) struct PrBatcher {
    transport: std::sync::Arc<dyn GhTransport>,
}

impl PrBatcher {
    pub(crate) fn new(transport: std::sync::Arc<dyn GhTransport>) -> Self {
        Self { transport }
    }

    pub(crate) fn system() -> Self {
        Self::new(std::sync::Arc::new(SystemGh))
    }

    /// Answer every target, one `gh api graphql` per host per
    /// [`MAX_TARGETS_PER_CALL`]. A failed call fails only its own repositories.
    pub(crate) async fn fetch(
        &self,
        wanted: &HashMap<RepoId, Vec<Target>>,
        fields: Fields,
    ) -> HashMap<RepoId, Result<RepoAnswer, BatchError>> {
        let mut answers = self.fetch_once(wanted, fields).await;
        self.find_heads_past_first_page(&mut answers, fields).await;
        answers
    }

    async fn fetch_once(
        &self,
        wanted: &HashMap<RepoId, Vec<Target>>,
        fields: Fields,
    ) -> HashMap<RepoId, Result<RepoAnswer, BatchError>> {
        let mut answers: HashMap<RepoId, Result<RepoAnswer, BatchError>> = HashMap::new();
        for (host, chunk) in plan_calls(wanted) {
            let result = self.call(host, &chunk, fields).await;
            // A repository with more targets than one call carries spans
            // several chunks: merge them, and any failed chunk fails it.
            for (repo, _) in &chunk {
                let piece = match &result {
                    Ok(parsed) => match parsed.get(*repo).cloned().unwrap_or_default() {
                        answer if answer.failed => Err(BatchError::Failed),
                        answer => Ok(answer),
                    },
                    Err(error) => Err(error.clone()),
                };
                let merged = match answers.remove(*repo) {
                    None => piece,
                    Some(Err(error)) => Err(error),
                    Some(Ok(earlier)) => piece.map(|later| merge_answers(earlier, later)),
                };
                answers.insert((*repo).clone(), merged);
            }
        }
        answers
    }

    /// A busy upstream can have more PRs from other forks on a branch name
    /// (`main`, `fix`) than the first page holds. When a page came back full
    /// with no PR from the checkout's owner, list up to [`OWNER_SCAN`] heads
    /// with only their numbers and owners, then fetch the owner's PRs by
    /// number. Best effort: a failure here leaves the first page's answer.
    async fn find_heads_past_first_page(
        &self,
        answers: &mut HashMap<RepoId, Result<RepoAnswer, BatchError>>,
        fields: Fields,
    ) {
        let mut missed: HashMap<RepoId, Vec<Target>> = HashMap::new();
        for (repo, answer) in answers.iter() {
            let Ok(answer) = answer else { continue };
            for branch in &answer.full_heads {
                let candidates = answer.heads.get(branch).map_or(&[][..], Vec::as_slice);
                if select_head_pr(candidates, &repo.owner).is_none() {
                    missed.entry(repo.clone()).or_default().push(Target::Head(branch.clone()));
                }
            }
        }
        if missed.is_empty() {
            return;
        }
        let mut by_number: HashMap<RepoId, Vec<Target>> = HashMap::new();
        let mut hits: Vec<(RepoId, String, RepoId, u64)> = Vec::new();
        for (host, chunk) in plan_calls(&missed) {
            let Ok(body) = self.query(host, build_owner_query(&chunk)).await else { continue };
            let Some(data) = body.get("data") else { continue };
            for (r, (repo, targets)) in chunk.iter().enumerate() {
                let Some(node) = data.get(format!("r{r}")).filter(|node| node.is_object()) else { continue };
                let parent = node.get("parent").filter(|parent| parent.is_object()).and_then(|parent| {
                    let (owner, name) = parent.get("nameWithOwner")?.as_str()?.split_once('/')?;
                    Some((parent, RepoId::new(host, owner, name)))
                });
                for (t, target) in targets.iter().enumerate() {
                    let Target::Head(branch) = target else { continue };
                    let alias = format!("o{t}");
                    let sources = std::iter::once((node, (*repo).clone())).chain(parent.clone());
                    let mut found = 0;
                    for (source, at) in sources {
                        let numbers = source
                            .get(&alias)
                            .and_then(|list| list.get("nodes"))
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|pr| {
                                pr.get("headRepositoryOwner")
                                    .and_then(|owner| owner.get("login"))
                                    .and_then(Value::as_str)
                                    .is_some_and(|login| login.eq_ignore_ascii_case(&repo.owner))
                            })
                            .filter_map(|pr| pr.get("number").and_then(Value::as_u64));
                        for number in numbers {
                            if found == OWNER_PICKS {
                                break;
                            }
                            found += 1;
                            by_number.entry(at.clone()).or_default().push(Target::Number(number));
                            hits.push(((*repo).clone(), branch.clone(), at.clone(), number));
                        }
                    }
                }
            }
        }
        if hits.is_empty() {
            return;
        }
        let fetched = self.fetch_once(&by_number, fields).await;
        for (repo, branch, at, number) in hits {
            let Some(Ok(found)) = fetched.get(&at) else { continue };
            let Some(Some(pr)) = found.numbers.get(&number) else { continue };
            let Some(Ok(answer)) = answers.get_mut(&repo) else { continue };
            let candidates = answer.heads.entry(branch).or_default();
            if !candidates.iter().any(|known| known.get("url") == pr.get("url")) {
                candidates.push(pr.clone());
            }
        }
    }

    async fn call(
        &self,
        host: &str,
        repos: &[(&RepoId, Vec<Target>)],
        fields: Fields,
    ) -> Result<HashMap<RepoId, RepoAnswer>, BatchError> {
        let body = self.query(host, build_query(repos, fields)).await?;
        let data = body.get("data").unwrap_or(&Value::Null);
        Ok(parse_answers(data, repos, &failed_paths(Some(&body)), fields.heads_per_branch()))
    }

    /// One `gh api graphql` call through the rate-limit gate. `Ok` carries
    /// the whole body, whose `data` is an object.
    async fn query(&self, host: &str, query: String) -> Result<Value, BatchError> {
        if let Some(wait) = blocked_for(host) {
            return Err(BatchError::RateLimited { wait });
        }
        let args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "--hostname".to_owned(),
            host.to_owned(),
            "--include".to_owned(),
            "-f".to_owned(),
            format!("query={query}"),
        ];
        let output = match self.transport.run(args).await {
            Ok(output) => output,
            Err(GhSpawnError::Missing) => return Err(BatchError::CliUnavailable),
            Err(GhSpawnError::Timeout) => return Err(BatchError::Timeout),
            Err(GhSpawnError::Failed) => return Err(BatchError::Failed),
        };
        let response = parse_included(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let body_limited = response.body.as_ref().is_some_and(body_rate_limited);
        let status_limited = matches!(response.status, Some(403 | 429))
            && (response.retry_after.is_some() || response.remaining == Some(0));
        if body_limited || status_limited || stderr_is_rate_limited(&stderr)
            || (!output.success && response.remaining == Some(0))
        {
            let wait = note_rate_limited(host, response.retry_after.or(response.reset));
            return Err(BatchError::RateLimited { wait });
        }
        if response.remaining.is_some_and(|left| left < LOW_WATER) {
            // Spend no more of this window; the current answer is still good.
            note_rate_limited(host, response.reset);
        } else if output.success {
            note_ok(host);
        }
        let has_data = response.body.as_ref().and_then(|body| body.get("data")).is_some_and(Value::is_object);
        if !has_data {
            let stderr = stderr.to_ascii_lowercase();
            if matches!(response.status, Some(401))
                || stderr.contains("gh auth login")
                || stderr.contains("not logged")
                || stderr.contains("bad credentials")
            {
                return Err(BatchError::Authentication);
            }
            return Err(BatchError::Failed);
        }
        Ok(response.body.unwrap_or_default())
    }
}

/// Heads past the first page: how many to list per branch, and how many of
/// the owner's PRs among them to fetch in full.
const OWNER_SCAN: u32 = 100;
const OWNER_PICKS: usize = 3;

/// One planned call: the host and the repos it asks about, with their targets.
type PlannedCall<'a> = (&'a str, Vec<(&'a RepoId, Vec<Target>)>);

/// Group targets by host and split them into calls of at most
/// [`MAX_TARGETS_PER_CALL`], in a stable order.
fn plan_calls(wanted: &HashMap<RepoId, Vec<Target>>) -> Vec<PlannedCall<'_>> {
    let mut by_host: HashMap<&str, Vec<(&RepoId, Vec<Target>)>> = HashMap::new();
    for (repo, targets) in wanted {
        let mut targets = targets.clone();
        dedupe(&mut targets);
        if !targets.is_empty() {
            by_host.entry(repo.host.as_str()).or_default().push((repo, targets));
        }
    }
    let mut hosts: Vec<_> = by_host.into_iter().collect();
    hosts.sort_by(|a, b| a.0.cmp(b.0));
    let mut calls = Vec::new();
    for (host, mut repos) in hosts {
        repos.sort_by(|a, b| a.0.cmp(b.0));
        calls.extend(chunk_targets(repos).into_iter().map(|chunk| (host, chunk)));
    }
    calls
}

/// The light follow-up for [`PrBatcher::find_heads_past_first_page`]: per
/// head branch, [`OWNER_SCAN`] PR numbers and head owners in the repository
/// and its fork parent (whose name the answer carries).
pub(crate) fn build_owner_query(repos: &[(&RepoId, Vec<Target>)]) -> String {
    let mut query = String::from("query {\n");
    for (r, (repo, targets)) in repos.iter().enumerate() {
        let mut lookups = String::new();
        for (t, target) in targets.iter().enumerate() {
            if let Target::Head(branch) = target {
                lookups.push_str(&format!(
                    "o{t}: pullRequests(headRefName: {}, first: {OWNER_SCAN}, states: [OPEN, CLOSED, MERGED], orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ nodes {{ number headRepositoryOwner {{ login }} }} }}\n",
                    graphql_string(branch),
                ));
            }
        }
        query.push_str(&format!(
            "r{r}: repository(owner: {}, name: {}) {{ {lookups}parent {{ nameWithOwner {lookups}}} }}\n",
            graphql_string(&repo.owner),
            graphql_string(&repo.name),
        ));
    }
    query.push('}');
    query
}

/// One repository's answers from two calls, each covering different targets.
fn merge_answers(mut earlier: RepoAnswer, later: RepoAnswer) -> RepoAnswer {
    earlier.found = earlier.found && later.found;
    earlier.default_branch = earlier.default_branch.or(later.default_branch);
    earlier.heads.extend(later.heads);
    earlier.numbers.extend(later.numbers);
    earlier.failed |= later.failed;
    earlier.full_heads.extend(later.full_heads);
    earlier
}

fn dedupe(targets: &mut Vec<Target>) {
    let mut seen = std::collections::HashSet::new();
    targets.retain(|target| seen.insert(target.clone()));
}

/// Split repositories so no call carries more than `MAX_TARGETS_PER_CALL`
/// targets; one repository's targets may span calls.
fn chunk_targets(repos: Vec<(&RepoId, Vec<Target>)>) -> Vec<Vec<(&RepoId, Vec<Target>)>> {
    let mut chunks = Vec::new();
    let mut current: Vec<(&RepoId, Vec<Target>)> = Vec::new();
    let mut count = 0;
    for (repo, targets) in repos {
        for piece in targets.chunks(MAX_TARGETS_PER_CALL) {
            if count + piece.len() > MAX_TARGETS_PER_CALL && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                count = 0;
            }
            count += piece.len();
            current.push((repo, piece.to_vec()));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn graphql_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

pub(crate) fn build_query(repos: &[(&RepoId, Vec<Target>)], fields: Fields) -> String {
    let selection = fields.selection();
    let heads_first = fields.heads_per_branch();
    let mut query = String::from("query {\n");
    for (r, (repo, targets)) in repos.iter().enumerate() {
        let mut own = String::new();
        let mut parent = String::new();
        for (t, target) in targets.iter().enumerate() {
            match target {
                Target::Head(branch) => {
                    let lookup = format!(
                        "h{t}: pullRequests(headRefName: {}, first: {heads_first}, states: [OPEN, CLOSED, MERGED], orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ nodes {{ {selection} }} }}\n",
                        graphql_string(branch),
                    );
                    own.push_str(&lookup);
                    parent.push_str(&lookup);
                }
                Target::Number(number) => {
                    own.push_str(&format!("n{t}: pullRequest(number: {number}) {{ {selection} }}\n"));
                }
            }
        }
        let parent = if parent.is_empty() { String::new() } else { format!("parent {{ {parent} }}\n") };
        query.push_str(&format!(
            "r{r}: repository(owner: {}, name: {}) {{ defaultBranchRef {{ name }}\n{own}{parent}}}\n",
            graphql_string(&repo.owner),
            graphql_string(&repo.name),
        ));
    }
    query.push('}');
    query
}

/// The aliases GraphQL reported errors for, other than "not found", as
/// their path from the root (`["r0"]`, `["r0", "n3"]`, `["r0", "parent",
/// "h1"]`). Those fields came back null, but not because nothing is there.
fn failed_paths(body: Option<&Value>) -> Vec<Vec<String>> {
    body.and_then(|body| body.get("errors"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|error| error.get("type").and_then(Value::as_str) != Some("NOT_FOUND"))
        .filter_map(|error| {
            let path: Vec<String> = error
                .get("path")?
                .as_array()?
                .iter()
                .map_while(|part| part.as_str().map(str::to_owned))
                .collect();
            (!path.is_empty()).then_some(path)
        })
        .collect()
}

fn path_failed(failed: &[Vec<String>], prefix: &[&str]) -> bool {
    failed.iter().any(|path| path.len() <= prefix.len() && path.iter().zip(prefix).all(|(a, b)| a == b))
}

fn parse_answers(
    data: &Value,
    repos: &[(&RepoId, Vec<Target>)],
    failed: &[Vec<String>],
    heads_first: u32,
) -> HashMap<RepoId, RepoAnswer> {
    let mut answers: HashMap<RepoId, RepoAnswer> = HashMap::new();
    for (r, (repo, targets)) in repos.iter().enumerate() {
        let root = format!("r{r}");
        let node = data.get(&root).filter(|node| node.is_object());
        let answer = answers.entry((*repo).clone()).or_default();
        let Some(node) = node else {
            answer.failed = path_failed(failed, &[&root]);
            continue;
        };
        answer.found = true;
        answer.default_branch = node
            .get("defaultBranchRef")
            .and_then(|reference| reference.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let parent = node.get("parent").filter(|parent| parent.is_object());
        for (t, target) in targets.iter().enumerate() {
            match target {
                Target::Head(branch) => {
                    let alias = format!("h{t}");
                    if path_failed(failed, &[&root, &alias]) || path_failed(failed, &[&root, "parent", &alias]) {
                        continue;
                    }
                    let mut candidates: Vec<Value> = Vec::new();
                    for source in [Some(node), parent].into_iter().flatten() {
                        let nodes = source
                            .get(&alias)
                            .and_then(|list| list.get("nodes"))
                            .and_then(Value::as_array);
                        if nodes.is_some_and(|nodes| nodes.len() >= heads_first as usize)
                            && !answer.full_heads.contains(branch)
                        {
                            answer.full_heads.push(branch.clone());
                        }
                        for pr in nodes.into_iter().flatten().filter(|pr| pr.is_object()) {
                            let pr = normalize_pr(pr);
                            let url = pr.get("url").cloned();
                            if !candidates.iter().any(|known| known.get("url") == url.as_ref()) {
                                candidates.push(pr);
                            }
                        }
                    }
                    answer.heads.insert(branch.clone(), candidates);
                }
                Target::Number(number) => {
                    let alias = format!("n{t}");
                    if path_failed(failed, &[&root, &alias]) {
                        continue;
                    }
                    let pr = node.get(&alias).filter(|pr| pr.is_object()).map(normalize_pr);
                    answer.numbers.insert(*number, pr);
                }
            }
        }
    }
    answers
}

/// Reshape a GraphQL PR node to the `gh pr view --json` shape the callers
/// already parse: connection `nodes` unwrapped and the head commit's check
/// contexts flattened into `statusCheckRollup`.
pub(crate) fn normalize_pr(node: &Value) -> Value {
    let Some(object) = node.as_object() else { return node.clone() };
    let mut out = Map::new();
    for (key, value) in object {
        match key.as_str() {
            "reviews" | "reviewRequests" => {
                let nodes = value.get("nodes").cloned().unwrap_or(Value::Array(Vec::new()));
                out.insert(key.clone(), nodes);
            }
            "commits" => {
                let contexts = value
                    .get("nodes")
                    .and_then(Value::as_array)
                    .and_then(|nodes| nodes.last())
                    .and_then(|node| node.get("commit"))
                    .and_then(|commit| commit.get("statusCheckRollup"))
                    .and_then(|rollup| rollup.get("contexts"))
                    .and_then(|contexts| contexts.get("nodes"))
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new()));
                out.insert("statusCheckRollup".into(), contexts);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

fn body_rate_limited(body: &Value) -> bool {
    body.get("errors").and_then(Value::as_array).is_some_and(|errors| {
        errors.iter().any(|error| {
            error.get("type").and_then(Value::as_str) == Some("RATE_LIMITED")
                || error
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))
        })
    })
}

#[derive(Debug, Default)]
struct Included {
    status: Option<u16>,
    remaining: Option<u64>,
    reset: Option<Duration>,
    retry_after: Option<Duration>,
    body: Option<Value>,
}

/// Parse `gh api --include` output: an HTTP status line and headers, a blank
/// line, then the JSON body. Output without headers is read as a bare body.
fn parse_included(stdout: &[u8]) -> Included {
    let text = String::from_utf8_lossy(stdout);
    let mut included = Included::default();
    let (head, body) = if text.starts_with("HTTP/") {
        match text.find("\r\n\r\n").map(|at| (at, 4)).or_else(|| text.find("\n\n").map(|at| (at, 2))) {
            Some((at, gap)) => (&text[..at], &text[at + gap..]),
            None => (&text[..], ""),
        }
    } else {
        ("", &text[..])
    };
    for (index, line) in head.lines().enumerate() {
        let line = line.trim();
        if index == 0 {
            included.status = line.split_whitespace().nth(1).and_then(|code| code.parse().ok());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "x-ratelimit-remaining" => included.remaining = value.parse().ok(),
            "x-ratelimit-reset" => {
                included.reset = value.parse::<u64>().ok().and_then(|epoch| {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
                    Some(Duration::from_secs(epoch.saturating_sub(now).max(1)))
                });
            }
            "retry-after" => included.retry_after = value.parse::<u64>().ok().map(Duration::from_secs),
            _ => {}
        }
    }
    included.body = serde_json::from_str(body.trim()).ok();
    included
}

// ── checkout → repository, without git ──────────────────────────────────────

/// The GitHub repository a checkout's branch talks to, read from the git
/// config files directly (no `git` spawn): the branch's remote, else
/// `origin`, else the only remote. `None` = "cannot tell cheaply" (unusual
/// layout, includes, URL rewrites, non-GitHub host): the caller falls back to
/// asking `gh` in the checkout.
pub(crate) fn repo_for_checkout(cwd: &Path, branch: &str) -> Option<RepoId> {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return None;
    }
    let start = std::fs::canonicalize(cwd).ok()?;
    let git_dir = start.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        let meta = std::fs::symlink_metadata(&dot_git).ok()?;
        if meta.is_dir() {
            Some(dot_git)
        } else if meta.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text.lines().next()?.strip_prefix("gitdir:")?.trim().to_owned();
            let target = Path::new(&target);
            Some(if target.is_absolute() { target.to_path_buf() } else { dir.join(target) })
        } else {
            None
        }
    })?;
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let common = Path::new(text.trim());
            if common.is_absolute() { common.to_path_buf() } else { git_dir.join(common) }
        }
        Err(_) => git_dir,
    };
    let config = std::fs::read_to_string(common.join("config")).ok()?;
    let config = parse_git_config(&config)?;
    let remote = config
        .get(&("branch".to_owned(), Some(branch.to_owned()), "remote".to_owned()))
        .filter(|remote| remote.as_str() != ".")
        .cloned()
        .or_else(|| {
            let remotes: Vec<&String> = config
                .keys()
                .filter(|(section, _, key)| section == "remote" && key == "url")
                .filter_map(|(_, name, _)| name.as_ref())
                .collect();
            remotes
                .iter()
                .find(|name| name.as_str() == "origin")
                .or_else(|| (remotes.len() == 1).then(|| &remotes[0]))
                .map(|name| (*name).clone())
        })?;
    let url = config.get(&("remote".to_owned(), Some(remote), "url".to_owned()))?;
    let parsed = crate::source_control::parse_git_remote(url)?;
    // Only hosts `gh api --hostname` resolves the same way `gh pr view` does;
    // SSH host aliases and enterprise hosts keep the per-checkout path.
    if !parsed.host.eq_ignore_ascii_case(DEFAULT_HOST) {
        return None;
    }
    Some(RepoId::new(&parsed.host, &parsed.owner, &parsed.repository))
}

type GitConfig = HashMap<(String, Option<String>, String), String>;

/// The subset of git's config syntax remotes and branches use. `None` when
/// the file uses includes or URL rewrites, which only git itself resolves.
fn parse_git_config(text: &str) -> Option<GitConfig> {
    let mut config = GitConfig::new();
    let mut section: Option<(String, Option<String>)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next()?.trim();
            let (name, sub) = match header.split_once(char::is_whitespace) {
                Some((name, sub)) => {
                    let sub = sub.trim();
                    let sub = sub.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(sub);
                    (name.to_ascii_lowercase(), Some(sub.replace("\\\"", "\"").replace("\\\\", "\\")))
                }
                None => (header.to_ascii_lowercase(), None),
            };
            if name == "include" || name == "includeif" {
                return None;
            }
            section = Some((name, sub));
            continue;
        }
        let Some((name, sub)) = section.as_ref() else { continue };
        let (key, value) = line.split_once('=').map_or((line, "true"), |(k, v)| (k, v));
        let key = key.trim().to_ascii_lowercase();
        if name == "url" && (key == "insteadof" || key == "pushinsteadof") {
            return None;
        }
        let value = value.trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        // The last value wins, as with `git config --get`.
        config.insert((name.clone(), sub.clone(), key), value.to_owned());
    }
    Some(config)
}

/// The PR a branch lookup should show, `gh pr view <branch>` style: only PRs
/// whose head lives in `owner`'s repository, open first, then the most
/// recently updated.
pub(crate) fn select_head_pr<'a>(candidates: &'a [Value], owner: &str) -> Option<&'a Value> {
    let mut matching: Vec<&Value> = candidates
        .iter()
        .filter(|pr| {
            pr.get("headRepositoryOwner")
                .and_then(|owner| owner.get("login"))
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(owner))
        })
        .collect();
    matching.sort_by(|left, right| {
        let open = |pr: &Value| pr.get("state").and_then(Value::as_str) == Some("OPEN");
        let updated = |pr: &&Value| pr.get("updatedAt").and_then(Value::as_str).unwrap_or("").to_owned();
        let number = |pr: &&Value| pr.get("number").and_then(Value::as_u64).unwrap_or(0);
        open(right)
            .cmp(&open(left))
            .then_with(|| updated(right).cmp(&updated(left)))
            .then_with(|| number(right).cmp(&number(left)))
    });
    matching.into_iter().next()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake `gh`: answers every `api graphql` call from a closure over the
    /// query text and counts the calls.
    pub(crate) struct FakeGh {
        pub calls: AtomicUsize,
        pub queries: Mutex<Vec<String>>,
        respond: Box<dyn Fn(&str) -> GhOutput + Send + Sync>,
    }

    impl FakeGh {
        pub(crate) fn new(respond: impl Fn(&str) -> GhOutput + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self { calls: AtomicUsize::new(0), queries: Mutex::new(Vec::new()), respond: Box::new(respond) })
        }

        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl GhTransport for FakeGh {
        async fn run(&self, args: Vec<String>) -> Result<GhOutput, GhSpawnError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let query = args.iter().find_map(|arg| arg.strip_prefix("query=")).unwrap_or_default().to_owned();
            self.queries.lock().unwrap().push(query.clone());
            Ok((self.respond)(&query))
        }
    }

    pub(crate) fn ok(body: Value) -> GhOutput {
        GhOutput {
            success: true,
            stdout: format!("HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 4000\r\n\r\n{body}").into_bytes(),
            stderr: Vec::new(),
        }
    }

    pub(crate) fn rate_limited(reset_in: u64) -> GhOutput {
        let reset = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + reset_in;
        GhOutput {
            success: false,
            stdout: format!(
                "HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: {reset}\r\n\r\n{}",
                serde_json::json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]})
            )
            .into_bytes(),
            stderr: b"gh: API rate limit exceeded for user ID 1.".to_vec(),
        }
    }

    fn repo(host: &str) -> RepoId {
        RepoId::new(host, "Acme", "Widgets")
    }

    #[test]
    fn query_batches_heads_and_numbers_with_parent_lookup() {
        let repo = repo("github.com");
        let query = build_query(&[(&repo, vec![Target::Head("feat/a\"b".into()), Target::Number(7)])], Fields::Summary);
        assert!(query.contains("r0: repository(owner: \"acme\", name: \"widgets\")"));
        assert!(query.contains("h0: pullRequests(headRefName: \"feat/a\\\"b\""));
        assert!(query.contains("n1: pullRequest(number: 7)"));
        assert!(query.contains("parent { h0: pullRequests("));
        assert!(!query.contains("parent { n1"));
    }

    #[test]
    fn normalize_flattens_connections_and_check_contexts() {
        let node = serde_json::json!({
            "number": 3,
            "reviews": {"nodes": [{"author": {"login": "a"}, "state": "APPROVED"}]},
            "reviewRequests": {"nodes": []},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "FAILURE"}
            ]}}}}]},
        });
        let pr = normalize_pr(&node);
        assert_eq!(pr["reviews"][0]["author"]["login"], "a");
        assert_eq!(pr["reviewRequests"], serde_json::json!([]));
        assert_eq!(pr["statusCheckRollup"][0]["conclusion"], "FAILURE");
        assert!(pr.get("commits").is_none());
        let no_rollup = normalize_pr(&serde_json::json!({"commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}}));
        assert_eq!(no_rollup["statusCheckRollup"], serde_json::json!([]));
    }

    #[test]
    fn included_output_yields_status_headers_and_body() {
        let parsed = parse_included(b"HTTP/2.0 403 Forbidden\r\nRetry-After: 42\r\nX-Ratelimit-Remaining: 12\r\n\r\n{\"data\":{}}");
        assert_eq!(parsed.status, Some(403));
        assert_eq!(parsed.retry_after, Some(Duration::from_secs(42)));
        assert_eq!(parsed.remaining, Some(12));
        assert_eq!(parsed.body, Some(serde_json::json!({"data": {}})));
        assert_eq!(parse_included(b"{\"data\":null}").body, Some(serde_json::json!({"data": null})));
    }

    #[tokio::test]
    async fn many_targets_in_one_repository_cost_one_call() {
        let host = "batch-one.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|query| {
            let mut repo = serde_json::Map::new();
            repo.insert("defaultBranchRef".into(), serde_json::json!({"name": "main"}));
            for t in 0..20 {
                if query.contains(&format!("h{t}:")) {
                    repo.insert(format!("h{t}"), serde_json::json!({"nodes": [{"number": t + 1, "url": format!("https://x/{t}"), "headRefName": format!("b{t}")}]}));
                }
            }
            ok(serde_json::json!({"data": {"r0": repo}}))
        });
        let batcher = PrBatcher::new(gh.clone());
        let targets: Vec<Target> = (0..20).map(|t| Target::Head(format!("b{t}"))).collect();
        let wanted = HashMap::from([(repo(host), targets)]);
        let answers = batcher.fetch(&wanted, Fields::Summary).await;
        assert_eq!(gh.calls(), 1);
        let answer = answers[&repo(host)].as_ref().unwrap();
        assert!(answer.found);
        assert_eq!(answer.default_branch.as_deref(), Some("main"));
        assert_eq!(answer.heads["b7"][0]["number"], 8);
    }

    #[tokio::test]
    async fn targets_beyond_the_cap_split_into_bounded_calls() {
        let cap = MAX_TARGETS_PER_CALL as u64;
        for total in [cap, cap + 1, cap * 2, cap * 2 + 1] {
            every_target_resolves_across_chunks(total).await;
        }
    }

    async fn every_target_resolves_across_chunks(total: u64) {
        let host = format!("batch-split-{total}.test");
        let host = host.as_str();
        isolate_gate_for_test();
        // Answers every `nI: pullRequest(number: N)` alias with PR N.
        let gh = FakeGh::new(|query| {
            let mut repo = serde_json::Map::new();
            repo.insert("defaultBranchRef".into(), serde_json::json!({"name": "main"}));
            for i in 0..MAX_TARGETS_PER_CALL {
                let alias = format!("n{i}: pullRequest(number: ");
                if let Some(at) = query.find(&alias) {
                    let digits: String = query[at + alias.len()..].chars().take_while(char::is_ascii_digit).collect();
                    repo.insert(format!("n{i}"), serde_json::json!({"number": digits.parse::<u64>().unwrap()}));
                }
            }
            ok(serde_json::json!({"data": {"r0": repo}}))
        });
        let batcher = PrBatcher::new(gh.clone());
        let targets: Vec<Target> = (1..=total).map(Target::Number).collect();
        let answers = batcher.fetch(&HashMap::from([(repo(host), targets)]), Fields::Detail).await;
        assert_eq!(gh.calls() as u64, total.div_ceil(MAX_TARGETS_PER_CALL as u64), "{total} targets");
        // Every chunk's answers survive, not only the last call's.
        let answer = answers[&repo(host)].as_ref().unwrap();
        assert!(answer.found);
        assert_eq!(answer.numbers.len(), total as usize);
        for n in 1..=total {
            assert_eq!(answer.numbers[&n].as_ref().unwrap()["number"], n, "PR {n}");
        }
    }

    #[tokio::test]
    async fn a_failed_chunk_fails_the_whole_repository() {
        let host = "batch-split-fail.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|query| {
            if query.contains("pullRequest(number: 1)") {
                ok(serde_json::json!({"data": {"r0": {"n0": {"number": 1}}}}))
            } else {
                GhOutput { success: false, stdout: b"HTTP/2.0 502 Bad Gateway\r\n\r\n".to_vec(), stderr: b"gh: HTTP 502".to_vec() }
            }
        });
        let batcher = PrBatcher::new(gh.clone());
        let targets: Vec<Target> = (1..=MAX_TARGETS_PER_CALL as u64 + 1).map(Target::Number).collect();
        let answers = batcher.fetch(&HashMap::from([(repo(host), targets)]), Fields::Detail).await;
        assert_eq!(gh.calls(), 2);
        assert_eq!(answers[&repo(host)], Err(BatchError::Failed));
    }

    #[tokio::test]
    async fn a_rate_limit_blocks_the_host_until_the_reset_without_retrying() {
        let host = "batch-limit.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|_| rate_limited(600));
        let batcher = PrBatcher::new(gh.clone());
        let wanted = HashMap::from([(repo(host), vec![Target::Number(1)])]);
        let first = batcher.fetch(&wanted, Fields::Summary).await;
        let Err(BatchError::RateLimited { wait }) = &first[&repo(host)] else { panic!("expected a rate limit") };
        assert!(*wait > Duration::from_secs(500) && *wait <= Duration::from_secs(601), "honours the reset: {wait:?}");
        for _ in 0..5 {
            let again = batcher.fetch(&wanted, Fields::Summary).await;
            assert!(matches!(again[&repo(host)], Err(BatchError::RateLimited { .. })));
        }
        assert_eq!(gh.calls(), 1, "no retries while the host is blocked");
        assert!(blocked_for(host).is_some());
        assert!(blocked_for("other-host.test").is_none());
    }

    #[test]
    fn limits_without_a_reset_back_off_exponentially() {
        let host = "batch-exp.test";
        isolate_gate_for_test();
        let first = note_rate_limited(host, None);
        let second = note_rate_limited(host, None);
        let third = note_rate_limited(host, None);
        assert_eq!(first, LIMIT_BACKOFF_BASE);
        assert_eq!(second, LIMIT_BACKOFF_BASE * 2);
        assert_eq!(third, LIMIT_BACKOFF_BASE * 4);
        note_ok(host);
        assert_eq!(note_rate_limited(host, None), LIMIT_BACKOFF_BASE);
    }

    #[tokio::test]
    async fn a_low_remaining_quota_pauses_after_using_the_answer() {
        let host = "batch-low.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|_| GhOutput {
            success: true,
            stdout: b"HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 3\r\n\r\n{\"data\":{\"r0\":{\"n0\":{\"number\":1}}}}".to_vec(),
            stderr: Vec::new(),
        });
        let batcher = PrBatcher::new(gh.clone());
        let wanted = HashMap::from([(repo(host), vec![Target::Number(1)])]);
        let answers = batcher.fetch(&wanted, Fields::Summary).await;
        assert_eq!(answers[&repo(host)].as_ref().unwrap().numbers[&1].as_ref().unwrap()["number"], 1);
        assert!(blocked_for(host).is_some());
    }

    #[tokio::test]
    async fn a_missing_repository_is_reported_as_not_found() {
        let host = "batch-missing.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|_| GhOutput {
            success: false,
            stdout: b"HTTP/2.0 200 OK\r\n\r\n{\"data\":{\"r0\":null},\"errors\":[{\"type\":\"NOT_FOUND\"}]}".to_vec(),
            stderr: b"gh: Could not resolve to a Repository".to_vec(),
        });
        let batcher = PrBatcher::new(gh);
        let answers = batcher.fetch(&HashMap::from([(repo(host), vec![Target::Number(1)])]), Fields::Summary).await;
        assert!(!answers[&repo(host)].as_ref().unwrap().found);
    }

    #[test]
    fn checkout_repository_comes_from_the_branch_remote_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let git = main.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git.join("config"),
            "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:Acme/Widgets.git\n\
             [remote \"fork\"]\n\turl = https://github.com/me/widgets\n[branch \"feat/x\"]\n\tremote = fork\n\
             [branch \"local\"]\n\tremote = .\n",
        )
        .unwrap();
        // A linked worktree: `.git` file → worktree git dir → commondir.
        let linked = dir.path().join("linked");
        let wt_git = git.join("worktrees/linked");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();

        assert_eq!(repo_for_checkout(&main, "main"), Some(RepoId::new("github.com", "acme", "widgets")));
        assert_eq!(repo_for_checkout(&main, "feat/x"), Some(RepoId::new("github.com", "me", "widgets")));
        assert_eq!(repo_for_checkout(&main, "local"), Some(RepoId::new("github.com", "acme", "widgets")));
        assert_eq!(repo_for_checkout(&linked, "feat/x"), Some(RepoId::new("github.com", "me", "widgets")));

        // Includes and URL rewrites only git resolves; other hosts keep the gh path.
        std::fs::write(git.join("config"), "[includeIf \"gitdir:~/w/\"]\n\tpath = x\n[remote \"origin\"]\n\turl = https://github.com/a/b\n").unwrap();
        assert_eq!(repo_for_checkout(&main, "main"), None);
        std::fs::write(git.join("config"), "[url \"git@github.com:\"]\n\tinsteadOf = gh:\n[remote \"origin\"]\n\turl = gh:a/b\n").unwrap();
        assert_eq!(repo_for_checkout(&main, "main"), None);
        std::fs::write(git.join("config"), "[remote \"origin\"]\n\turl = https://ghe.example.com/a/b\n").unwrap();
        assert_eq!(repo_for_checkout(&main, "main"), None);
        // No origin and two remotes: ambiguous.
        std::fs::write(git.join("config"), "[remote \"a\"]\n\turl = https://github.com/a/b\n[remote \"c\"]\n\turl = https://github.com/c/d\n").unwrap();
        assert_eq!(repo_for_checkout(&main, "main"), None);
        assert_eq!(repo_for_checkout(dir.path(), "main"), None);
    }

    #[tokio::test]
    async fn a_failed_field_is_unknown_not_missing() {
        let host = "batch-partial.test";
        isolate_gate_for_test();
        let gh = FakeGh::new(|_| {
            ok(serde_json::json!({
                "data": {"r0": {"n0": {"number": 1}, "n1": null, "n2": null, "h3": null}},
                "errors": [
                    {"type": "NOT_FOUND", "path": ["r0", "n1"], "message": "Could not resolve to a PullRequest"},
                    {"path": ["r0", "n2"], "message": "Something went wrong"},
                    {"type": "SERVICE_UNAVAILABLE", "path": ["r0", "parent"], "message": "timeout"}
                ]
            }))
        });
        let batcher = PrBatcher::new(gh);
        let targets = vec![Target::Number(1), Target::Number(2), Target::Number(3), Target::Head("b".into())];
        let answers = batcher.fetch(&HashMap::from([(repo(host), targets)]), Fields::Detail).await;
        let answer = answers[&repo(host)].as_ref().unwrap();
        assert_eq!(answer.numbers[&1].as_ref().unwrap()["number"], 1);
        assert_eq!(answer.numbers.get(&2), Some(&None), "not found is an answer");
        assert!(!answer.numbers.contains_key(&3), "a failed field is unknown");
        assert!(!answer.heads.contains_key("b"), "a failed parent lookup leaves the head unknown");

        let gh = FakeGh::new(|_| {
            ok(serde_json::json!({"data": {"r0": null}, "errors": [{"type": "INTERNAL", "path": ["r0"]}]}))
        });
        let answers = PrBatcher::new(gh).fetch(&HashMap::from([(repo(host), vec![Target::Number(1)])]), Fields::Detail).await;
        assert_eq!(answers[&repo(host)], Err(BatchError::Failed), "a failed repository is not 'not found'");
    }

    #[tokio::test]
    async fn a_fork_pr_past_the_first_page_of_heads_is_found() {
        let host = "batch-fork-page.test";
        isolate_gate_for_test();
        let other = |number: u64| serde_json::json!({"number": number, "url": format!("https://x/{number}"),
            "state": "OPEN", "headRepositoryOwner": {"login": format!("fork{number}")}});
        let gh = FakeGh::new(move |query| {
            if query.contains("o0: pullRequests(") {
                let mut nodes: Vec<Value> = (1..=40).map(|n| serde_json::json!({"number": n, "headRepositoryOwner": {"login": format!("fork{n}")}})).collect();
                nodes.push(serde_json::json!({"number": 77, "headRepositoryOwner": {"login": "Acme"}}));
                ok(serde_json::json!({"data": {"r0": {"o0": {"nodes": []}, "parent": {"nameWithOwner": "Up/Widgets", "o0": {"nodes": nodes}}}}}))
            } else if query.contains("pullRequest(number: 77)") {
                assert!(query.contains("repository(owner: \"up\", name: \"widgets\")"), "fetched from the parent: {query}");
                ok(serde_json::json!({"data": {"r0": {"n0": {"number": 77, "url": "https://x/77", "state": "OPEN",
                    "headRepositoryOwner": {"login": "acme"}}}}}))
            } else {
                let page: Vec<Value> = (1..=20).map(other).collect();
                ok(serde_json::json!({"data": {"r0": {"h0": {"nodes": []}, "parent": {"h0": {"nodes": page}}}}}))
            }
        });
        let batcher = PrBatcher::new(gh.clone());
        let answers = batcher.fetch(&HashMap::from([(repo(host), vec![Target::Head("main".into())])]), Fields::Summary).await;
        let answer = answers[&repo(host)].as_ref().unwrap();
        assert_eq!(select_head_pr(&answer.heads["main"], "acme").unwrap()["number"], 77);
        assert_eq!(gh.calls(), 3, "page, owner scan, PR by number");

        // A page that already holds the owner's PR costs no follow-up.
        let gh = FakeGh::new(move |_| {
            let mut page: Vec<Value> = (1..=19).map(other).collect();
            page.push(serde_json::json!({"number": 5, "url": "https://x/own", "headRepositoryOwner": {"login": "acme"}}));
            ok(serde_json::json!({"data": {"r0": {"parent": {"h0": {"nodes": page}}}}}))
        });
        let answers = PrBatcher::new(gh.clone()).fetch(&HashMap::from([(repo(host), vec![Target::Head("main".into())])]), Fields::Summary).await;
        assert!(answers[&repo(host)].is_ok());
        assert_eq!(gh.calls(), 1);
    }

    #[test]
    fn hosts_yml_gives_the_active_account_per_host() {
        let users = parse_hosts_users(
            "github.com:\n    users:\n        alice:\n            oauth_token: x\n        bob:\n    git_protocol: https\n    user: Bob\n\
             ghe.example.com:\n  oauth_token: y\n  user: \"carol\"\nempty.example.com:\n    git_protocol: ssh\n",
        );
        assert_eq!(users.get("github.com").map(String::as_str), Some("bob"));
        assert_eq!(users.get("ghe.example.com").map(String::as_str), Some("carol"));
        assert!(!users.contains_key("empty.example.com"));
    }

    #[test]
    fn each_test_scope_has_its_own_gate() {
        let host = "batch-scope.test";
        isolate_gate_for_test();
        note_rate_limited(host, Some(Duration::from_secs(600)));
        assert!(blocked_for(host).is_some());
        isolate_gate_for_test();
        assert!(blocked_for(host).is_none(), "a new scope starts unblocked");
    }

    #[test]
    fn head_selection_matches_gh_pr_view() {
        let pr = |number: u64, owner: &str, state: &str, updated: &str| {
            serde_json::json!({"number": number, "state": state, "updatedAt": updated,
                "headRepositoryOwner": {"login": owner}})
        };
        let candidates = vec![
            pr(1, "acme", "MERGED", "2026-12-03T00:00:00Z"),
            pr(2, "someone", "OPEN", "2026-12-04T00:00:00Z"),
            pr(3, "Acme", "OPEN", "2026-12-01T00:00:00Z"),
            pr(4, "acme", "OPEN", "2026-12-02T00:00:00Z"),
        ];
        assert_eq!(select_head_pr(&candidates, "acme").unwrap()["number"], 4, "open first, newest, fork heads ignored");
        assert_eq!(select_head_pr(&candidates[..1], "acme").unwrap()["number"], 1, "a closed PR still shows");
        assert!(select_head_pr(&candidates[1..2], "acme").is_none());
    }
}
