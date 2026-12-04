//! Per-account CLI homes. A chat pinned to a Mast-managed account runs its
//! CLI with `CLAUDE_CONFIG_DIR` / `CODEX_HOME` pointing at that account's
//! home, so each account has its own credentials, settings and session
//! history. Chats on the Default account get no override at all: the CLI
//! sees exactly the environment Mast itself has, and the live `~/.claude` /
//! `~/.codex` login is untouched.
//!
//! Claude Code keys its macOS Keychain item to the config dir
//! (`Claude Code-credentials-<first 8 hex of sha256(dir)>`, verified from the
//! 2.1.285 binary), so two homes never share credentials. [`CLAUDE_KEYCHAIN_ISOLATED`]
//! is the switch the engine reads when it prepares a managed Claude home: when
//! false it forces file credentials (`.credentials.json`, mode 0600) instead.
use mast_proto::HarnessId;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// Phase 0 finding, see the module docs. Flip to `false` to make the engine
/// force file credentials in managed Claude homes.
pub const CLAUDE_KEYCHAIN_ISOLATED: bool = true;

/// The env vars that relocate this harness's home, if it has any. Antigravity
/// gets both Gemini names. `GEMINI_HOME` is the one Mast's own Antigravity
/// launch and path resolution use (`acp::antigravity_paths`);
/// `GEMINI_CLI_HOME` is the name the v0.3.0 plan specifies. Tested on
/// 2026-11-27 against the installed `agy` CLI: it ignores BOTH and keeps its
/// state in `$HOME/.gemini`, so these variables alone do not isolate `agy`.
pub fn home_envs(id: HarnessId) -> &'static [&'static str] {
    match id {
        HarnessId::ClaudeCode => &["CLAUDE_CONFIG_DIR"],
        HarnessId::Codex => &["CODEX_HOME"],
        HarnessId::Antigravity => &["GEMINI_HOME", "GEMINI_CLI_HOME"],
        _ => &[],
    }
}

/// The env var that relocates this harness's home, if it has one (the first of
/// [`home_envs`]).
pub fn home_env(id: HarnessId) -> Option<&'static str> {
    home_envs(id).first().copied()
}

/// Point `cmd` at a managed account home. `None` (Default) leaves the env alone.
pub fn apply(cmd: &mut crate::process::Command, id: HarnessId, home: Option<&Path>) {
    if let Some(home) = home {
        for var in home_envs(id) {
            cmd.as_std_mut().env(var, home);
        }
    }
}

// ── Worker environment scrubbing (P12) ──────────────────────────────────────
//
// A sandboxed worker (a `WorkspaceWrite` run that carries a scoped
// `MAST_AGENT_TOKEN`) must see exactly one account: the one it was assigned.
// The child's environment is therefore rebuilt from an allowlist rather than
// inherited and pruned, so a credential variable nobody thought of is dropped
// by default. Anything the engine set on the command itself (the scoped agent
// token, scheduled-task markers, `PATH` composition, the assigned home) is
// Mast's own and is kept as is.
//
// This hides env-carried secrets only. A worker can still read files its OS
// user can read; filesystem confinement is the sandbox's job, not this one's.

/// Env var listing extra names (comma or whitespace separated) a worker may
/// inherit. A deliberate, user-owned escape hatch for tools that need a
/// variable the allowlist drops.
pub const WORKER_ENV_PASSTHROUGH: &str = "MAST_WORKER_ENV_PASSTHROUGH";

/// Variables every worker needs to behave like a process in a normal session.
const BASE_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TZ",
    "HOSTNAME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "JAVA_HOME",
    "VIRTUAL_ENV",
    "NVM_DIR",
    "VOLTA_HOME",
    "PNPM_HOME",
    "BUN_INSTALL",
    "GOPATH",
    "GOROOT",
    "GOFLAGS",
    "GOPROXY",
    "GOCACHE",
    "GOMODCACHE",
    "GOTOOLCHAIN",
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "PKG_CONFIG_PATH",
    "SCCACHE_DIR",
];

/// Prefix classes a worker's toolchain needs. A name that looks secret is
/// still dropped (see [`looks_secret`]).
const BASE_PREFIXES: &[&str] = &[
    "LC_",
    "XDG_",
    "CARGO_",
    "RUSTUP_",
    "RUST",
    "NODE_",
    "NPM_CONFIG_",
    "PYTHON",
    "MAST_",
];

/// The assigned harness's own configuration and credential namespaces.
fn own_prefixes(id: HarnessId) -> &'static [&'static str] {
    match id {
        HarnessId::ClaudeCode => &["ANTHROPIC_", "CLAUDE_"],
        HarnessId::Codex => &["OPENAI_", "CODEX_"],
        HarnessId::Antigravity => &["GEMINI_", "GOOGLE_GENAI_", "ANTIGRAVITY_", "AGY_"],
        HarnessId::Cursor => &["CURSOR_"],
        HarnessId::Devin => &["DEVIN_"],
        HarnessId::Grok => &["XAI_", "GROK_"],
        HarnessId::Hermes => &["HERMES_"],
        HarnessId::Pi => &["PI_"],
        HarnessId::Opencode => &["OPENCODE_"],
        HarnessId::Mock => &["MAST_MOCK_"],
    }
}

/// Exact-name credentials of the assigned harness (not covered by a prefix).
fn own_names(id: HarnessId) -> &'static [&'static str] {
    match id {
        HarnessId::Antigravity => &["GOOGLE_API_KEY", "GOOGLE_CLOUD_PROJECT"],
        _ => &[],
    }
}

/// Credentials that would override a managed account's own login if they
/// leaked in from the user's shell. Dropped for a managed run even though they
/// belong to the assigned harness.
const OWN_LOGIN_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
];

/// Every account-home variable of every harness.
fn is_any_home_var(name: &str) -> bool {
    HarnessId::ALL
        .iter()
        .any(|id| home_envs(*id).contains(&name))
}

/// Names that read as credentials. Applied inside prefix classes so a
/// toolchain or harness namespace cannot smuggle one through.
fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "_AUTH",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

/// Raw OAuth refresh tokens are never inherited, not even by their own harness.
fn is_refresh_token(name: &str) -> bool {
    name.to_ascii_uppercase().contains("REFRESH_TOKEN")
}

/// Whether a worker running `id` may inherit `name`. `managed` is true when
/// the run is pinned to a Mast-managed account home.
pub fn worker_env_allows(name: &str, id: HarnessId, managed: bool) -> bool {
    // The scoped token is injected by Mast on the command; an inherited one
    // belongs to another scope.
    // Launch instructions are not the worker's business: the scoped token is
    // injected by Mast (an inherited one belongs to another scope), and the
    // flag and the passthrough list configure this very scrub.
    if name == mast_proto::agent_tools::TOKEN_ENV
        || name == WORKER_SCRUB_ENV
        || name == WORKER_ENV_PASSTHROUGH
        || is_refresh_token(name)
    {
        return false;
    }
    if is_any_home_var(name) {
        // Only the assigned harness's Default home survives, and only when no
        // managed home replaces it.
        return !managed && home_envs(id).contains(&name);
    }
    if managed && OWN_LOGIN_OVERRIDES.contains(&name) {
        return false;
    }
    if BASE_NAMES.contains(&name) {
        return true;
    }
    if own_names(id).contains(&name) {
        return true;
    }
    // The assigned harness's own namespace legitimately holds its API key and
    // access token; refresh tokens were rejected above.
    if own_prefixes(id).iter().any(|p| name.starts_with(p)) {
        return true;
    }
    BASE_PREFIXES.iter().any(|p| name.starts_with(p)) && !looks_secret(name)
}

/// The variables of `inherited` a worker may keep, in input order.
pub fn filter_worker_env(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    id: HarnessId,
    managed: bool,
    passthrough: &[String],
) -> Vec<(OsString, OsString)> {
    inherited
        .into_iter()
        .filter(|(name, _)| {
            let Some(name) = name.to_str() else {
                return false;
            };
            worker_env_allows(name, id, managed)
                || (passthrough.iter().any(|p| p == name)
                    && name != mast_proto::agent_tools::TOKEN_ENV
                    && name != WORKER_SCRUB_ENV
                    && name != WORKER_ENV_PASSTHROUGH
                    && !is_refresh_token(name))
        })
        .collect()
}

/// Parse [`WORKER_ENV_PASSTHROUGH`].
pub fn parse_passthrough(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Rebuild `cmd`'s environment from `inherited` through the allowlist. Values
/// already set on `cmd` (the scoped token, scheduled-task markers, `PATH`) are
/// kept; `home` becomes the only account home the child can see.
pub fn scrub_worker_env_from(
    cmd: &mut std::process::Command,
    id: HarnessId,
    home: Option<&Path>,
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    passthrough: &[String],
) {
    let explicit: Vec<(OsString, Option<OsString>)> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
        .collect();
    let kept = filter_worker_env(inherited, id, home.is_some(), passthrough);
    cmd.env_clear();
    for (name, value) in kept {
        cmd.env(name, value);
    }
    for (name, value) in explicit {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    if let Some(home) = home {
        for var in home_envs(id) {
            cmd.env(var, home);
        }
    }
    // The worker flag is a launch instruction, not environment: whatever set it
    // (the engine's injection never reaches the child env, but a user's shell
    // could export the name) it does not reach the agent.
    cmd.env_remove(WORKER_SCRUB_ENV);
    cmd.env_remove(WORKER_ENV_PASSTHROUGH);
    for (name, _) in cmd
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
        .collect::<Vec<_>>()
    {
        if name.to_str().is_some_and(is_refresh_token) {
            cmd.env_remove(name);
        }
    }
}

/// Key in `AgentToolsInjection::env` the engine sets to `1` for a task worker
/// (a child chat with an Implementer, TestAuthor or DocWriter task and no
/// standing role, admin grant or assistant designation). It is the only signal
/// the harness has for "this run is a worker": a run without it, whatever its
/// token, keeps its full environment.
pub const WORKER_SCRUB_ENV: &str = "MAST_AGENT_SCRUB";

/// True for a run whose child must be scrubbed: a `WorkspaceWrite` run whose
/// agent tools carry the engine's worker flag ([`WORKER_SCRUB_ENV`]). Managers,
/// Leads, Verifiers, admin and assistant chats, interactive chats, read-only
/// and full-access runs are never flagged.
pub fn is_sandboxed_worker(
    sandbox: mast_proto::SandboxLevel,
    tools: Option<&crate::AgentToolsInjection>,
) -> bool {
    sandbox == mast_proto::SandboxLevel::WorkspaceWrite
        && tools.is_some_and(|t| t.env.get(WORKER_SCRUB_ENV).is_some_and(|v| v == "1"))
}

/// Scrub `cmd` from the live process environment when this run is a sandboxed
/// worker. Call after the command's own env is set; a no-op otherwise.
pub fn scrub_worker_env(
    cmd: &mut crate::process::Command,
    id: HarnessId,
    home: Option<&Path>,
    sandbox: mast_proto::SandboxLevel,
    tools: Option<&crate::AgentToolsInjection>,
) {
    if is_sandboxed_worker(sandbox, tools) {
        scrub_worker_env_now(cmd, id, home);
    }
}

/// [`scrub_worker_env`] without the run-shape gate, for a caller that already
/// decided (see [`is_sandboxed_worker`]).
pub fn scrub_worker_env_now(cmd: &mut crate::process::Command, id: HarnessId, home: Option<&Path>) {
    let passthrough = mast_proto::env::var(WORKER_ENV_PASSTHROUGH)
        .map(|raw| parse_passthrough(&raw))
        .unwrap_or_default();
    scrub_worker_env_from(
        cmd.as_std_mut(),
        id,
        home,
        std::env::vars_os(),
        &passthrough,
    );
}

// ── User-config skills (T8, D-102) ──────────────────────────────────────────
//
// The user-config store's skills reach Claude Code as one Mast-owned plugin
// passed with `--plugin-dir`: it is the one skill location the CLI still
// loads under `--setting-sources ""` (checked on 2.1.336: `--add-dir`
// skills and `~/.claude/skills` do not load, a `--plugin-dir` plugin's
// `skills/` do, named `<plugin>:<skill>`). The directory is per account home
// and content-addressed by the whole skill set, so every launch with the same
// set shares one directory and it is written only when the set changes.

/// The plugin name, so skills show as `mast:<skill>`.
pub const USER_SKILLS_PLUGIN: &str = "mast";

/// Sets unused for this long are removed when another set is written.
const USER_SKILLS_KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Marker touched on every use; its mtime drives pruning.
const LAST_USED: &str = ".last-used";

/// How long a set that was written without its failing skills stands in for
/// the full set before the failing ones are tried again.
const PARTIAL_SET_RETRY: std::time::Duration = std::time::Duration::from_secs(3600);

/// Suffix of the marker that maps a full set's hash to the partial set
/// written for it.
const PARTIAL_MARKER: &str = ".partial";

use mast_proto::user_config::valid_skill_name;

/// A relative `/`-separated path with no empty, `.` or `..` segment.
fn valid_skill_path(path: &str) -> bool {
    (1..=256).contains(&path.len())
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Why a skill's file list cannot be written as one directory tree, if it
/// cannot. Paths are compared case-insensitively, because a case-insensitive
/// file system (macOS, Windows) folds them onto one file: two paths that
/// differ only in case, and a path used both as a file and as a folder
/// (`x` alongside `x/y`), are rejected.
fn skill_path_clash(files: &[crate::agent_tools::LaunchSkillFile]) -> Option<String> {
    let mut files_seen = std::collections::HashSet::new();
    let mut dirs_seen = std::collections::HashSet::new();
    for file in files {
        let folded = file.path.to_lowercase();
        if !files_seen.insert(folded.clone()) {
            return Some(format!("{} is listed twice (paths are compared without case)", file.path));
        }
        let segments: Vec<&str> = folded.split('/').collect();
        for depth in 1..segments.len() {
            dirs_seen.insert(segments[..depth].join("/"));
        }
    }
    files
        .iter()
        .find(|file| dirs_seen.contains(&file.path.to_lowercase()))
        .map(|file| format!("{} is both a file and a folder", file.path))
}

/// The skills that can be written, in name order, first of each name only
/// (the engine lists them oldest first, so the oldest of two names that
/// differ only by case wins). Names are compared case-insensitively, like
/// paths in [`skill_path_clash`].
pub(crate) fn deliverable_skills(skills: &[crate::agent_tools::LaunchSkill]) -> Vec<&crate::agent_tools::LaunchSkill> {
    let mut out: Vec<&crate::agent_tools::LaunchSkill> = Vec::new();
    for skill in skills {
        if !valid_skill_name(&skill.name) {
            tracing::warn!(skill = %skill.name, "user skill skipped: its name cannot be a directory name");
        } else if let Some(file) = skill.files.iter().find(|f| !valid_skill_path(&f.path)) {
            tracing::warn!(skill = %skill.name, path = %file.path, "user skill skipped: unsafe file path");
        } else if let Some(clash) = skill_path_clash(&skill.files) {
            tracing::warn!(skill = %skill.name, %clash, "user skill skipped: its files clash");
        } else if out.iter().any(|s| s.name.eq_ignore_ascii_case(&skill.name)) {
            tracing::warn!(skill = %skill.name, "user skill skipped: another skill has the same name");
        } else {
            out.push(skill);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Create `dir` and any missing parents, each owner-only (0700).
fn create_private_dirs(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Write one skill's directory: folders 0700, files 0600 (0700 when
/// executable). On error the caller removes what it left.
pub(crate) fn write_skill(skill_dir: &Path, skill: &crate::agent_tools::LaunchSkill) -> std::io::Result<()> {
    create_private_dirs(skill_dir)?;
    for file in &skill.files {
        let path = skill_dir.join(&file.path);
        if let Some(parent) = path.parent() {
            create_private_dirs(parent)?;
        }
        let mode = if file.executable { 0o700 } else { 0o600 };
        write_new_file(&path, file.content.as_bytes(), mode)?;
    }
    Ok(())
}

fn hash_field(hash: &mut sha2::Sha256, bytes: &[u8]) {
    use sha2::Digest;
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// Hex SHA-256 of the skill set: names, sorted paths, modes and contents.
pub(crate) fn skill_set_hash(skills: &[&crate::agent_tools::LaunchSkill]) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash_field(&mut hash, USER_SKILLS_PLUGIN.as_bytes());
    for skill in skills {
        hash_field(&mut hash, skill.name.as_bytes());
        let mut files: Vec<_> = skill.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        hash.update((files.len() as u64).to_le_bytes());
        for file in files {
            hash_field(&mut hash, file.path.as_bytes());
            hash.update([u8::from(file.executable)]);
            hash_field(&mut hash, file.content.as_bytes());
        }
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The per-home key: the first 16 hex of SHA-256 over the account home path,
/// or `default` for the Default account.
fn home_key(home: Option<&Path>) -> String {
    use sha2::Digest;
    match home {
        None => "default".into(),
        Some(home) => {
            let digest = sha2::Sha256::digest(home.as_os_str().as_encoded_bytes());
            digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
        }
    }
}

fn write_new_file(path: &Path, content: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

fn touch_last_used(dir: &Path) {
    let marker = dir.join(LAST_USED);
    let result = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&marker)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    if let Err(error) = result {
        tracing::debug!(%error, path = %marker.display(), "could not mark the user skills as used");
    }
}

/// The modification time's age, if it can be read.
fn age(meta: &std::fs::Metadata) -> Option<std::time::Duration> {
    meta.modified().ok().and_then(|at| std::time::SystemTime::now().duration_since(at).ok())
}

/// The partial set recorded for the full set `full_hash`, if the record is
/// younger than [`PARTIAL_SET_RETRY`] and the set is still on disk.
fn recorded_partial_set(base: &Path, full_hash: &str) -> Option<std::path::PathBuf> {
    let marker = base.join(format!("{full_hash}{PARTIAL_MARKER}"));
    let meta = std::fs::metadata(&marker).ok()?;
    if age(&meta).is_none_or(|age| age > PARTIAL_SET_RETRY) {
        return None;
    }
    let name = std::fs::read_to_string(&marker).ok()?;
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return None;
    }
    let target = base.join(name);
    target.join(".claude-plugin").join("plugin.json").is_file().then_some(target)
}

/// Record that the full set `full_hash` was written as `partial`, so launches
/// in the next [`PARTIAL_SET_RETRY`] reuse it instead of staging the whole
/// set again only to fail on the same skill.
fn record_partial_set(base: &Path, full_hash: &str, partial: &Path) {
    let Some(name) = partial.file_name() else { return };
    let marker = base.join(format!("{full_hash}{PARTIAL_MARKER}"));
    if let Err(error) = std::fs::write(&marker, name.as_encoded_bytes()) {
        tracing::debug!(%error, path = %marker.display(), "could not record the partial user skill set");
    }
}

/// Remove sibling sets (and stale temp dirs) unused for [`USER_SKILLS_KEEP`],
/// and partial-set records older than [`PARTIAL_SET_RETRY`].
fn prune_skill_sets(base: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_file())
            && entry.file_name().to_string_lossy().ends_with(PARTIAL_MARKER)
            && entry.metadata().ok().as_ref().and_then(age).is_none_or(|age| age > PARTIAL_SET_RETRY)
        {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if path == keep || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let used = std::fs::metadata(path.join(LAST_USED))
            .or_else(|_| entry.metadata())
            .and_then(|meta| meta.modified());
        let stale = used.is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > USER_SKILLS_KEEP));
        if stale && let Err(error) = std::fs::remove_dir_all(&path) {
            tracing::debug!(%error, path = %path.display(), "could not prune old user skills");
        }
    }
}

/// Write `skills` as the Mast plugin under `root/<home key>/<set hash>/` and
/// return that directory for `--plugin-dir`; `None` when no skill is left to
/// deliver. An existing directory for the same set is reused untouched (only
/// its use marker is refreshed); a new set is written to a temp directory and
/// renamed into place, so a launch never sees a half-written set. Skills with
/// a name or path that is not safe on disk, or that clash, are skipped with a
/// warning. Each skill is written on its own: one that fails to write is
/// removed and skipped with a warning, and the set is addressed by the skills
/// actually written.
pub fn materialize_user_skills(
    root: &Path,
    home: Option<&Path>,
    skills: &[crate::agent_tools::LaunchSkill],
) -> std::io::Result<Option<std::path::PathBuf>> {
    let skills = deliverable_skills(skills);
    if skills.is_empty() {
        return Ok(None);
    }
    let base = root.join(home_key(home));
    crate::agent_tools::ensure_private_dir(&base)?;
    let full_hash = skill_set_hash(&skills);
    let target = base.join(&full_hash);
    if target.join(".claude-plugin").join("plugin.json").is_file() {
        touch_last_used(&target);
        return Ok(Some(target));
    }
    if let Some(partial) = recorded_partial_set(&base, &full_hash) {
        touch_last_used(&partial);
        return Ok(Some(partial));
    }
    let staging = tempfile::Builder::new().prefix(".staging-").tempdir_in(&base)?;
    let dir = staging.path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    std::fs::create_dir(dir.join(".claude-plugin"))?;
    let manifest = serde_json::json!({
        "name": USER_SKILLS_PLUGIN,
        "description": "Skills from your Mast config",
    });
    write_new_file(
        &dir.join(".claude-plugin").join("plugin.json"),
        manifest.to_string().as_bytes(),
        0o600,
    )?;
    std::fs::create_dir(dir.join("skills"))?;
    let mut written = Vec::with_capacity(skills.len());
    for &skill in &skills {
        let skill_dir = dir.join("skills").join(&skill.name);
        match write_skill(&skill_dir, skill) {
            Ok(()) => written.push(skill),
            Err(error) => {
                tracing::warn!(skill = %skill.name, %error, "user skill skipped: it could not be written");
                let _ = std::fs::remove_dir_all(&skill_dir);
            }
        }
    }
    if written.is_empty() {
        return Ok(None);
    }
    let target = if written.len() == skills.len() {
        target
    } else {
        let target = base.join(skill_set_hash(&written));
        record_partial_set(&base, &full_hash, &target);
        if target.join(".claude-plugin").join("plugin.json").is_file() {
            touch_last_used(&target);
            return Ok(Some(target));
        }
        target
    };
    touch_last_used(dir);
    let staged = staging.keep();
    if let Err(error) = std::fs::rename(&staged, &target) {
        let _ = std::fs::remove_dir_all(&staged);
        // Another launch wrote the same set first: use it.
        if !target.join(".claude-plugin").join("plugin.json").is_file() {
            return Err(error);
        }
    }
    prune_skill_sets(&base, &target);
    Ok(Some(target))
}

#[cfg(test)]
mod user_skills_tests {
    use super::*;
    use crate::agent_tools::{LaunchSkill, LaunchSkillFile};

    fn skill(name: &str, path: &str, body: &str) -> LaunchSkill {
        LaunchSkill {
            name: name.into(),
            files: vec![LaunchSkillFile { path: path.into(), content: body.into(), executable: false }],
        }
    }

    #[test]
    fn user_config_passthrough_unsafe_names_and_paths_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        let skills = [
            skill("ok", "SKILL.md", "a"),
            skill("../escape", "SKILL.md", "b"),
            skill(".hidden", "SKILL.md", "c"),
            skill("bad-path", "../SKILL.md", "d"),
            skill("abs-path", "/etc/x", "e"),
            skill("ok", "SKILL.md", "duplicate"),
        ];
        let dir = materialize_user_skills(root.path(), None, &skills).unwrap().unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.join("skills"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["ok"]);
        assert_eq!(std::fs::read_to_string(dir.join("skills/ok/SKILL.md")).unwrap(), "a");
        assert!(dir.starts_with(root.path().join("default")));
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(".claude-plugin/plugin.json")).unwrap()).unwrap();
        assert_eq!(manifest["name"], USER_SKILLS_PLUGIN);
        assert_eq!(materialize_user_skills(root.path(), None, &[skill("..", "x", "")]).unwrap(), None);
        assert_eq!(materialize_user_skills(root.path(), None, &[]).unwrap(), None);
    }

    fn skill_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir.join("skills"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn files(name: &str, paths: &[&str]) -> LaunchSkill {
        LaunchSkill {
            name: name.into(),
            files: paths
                .iter()
                .map(|path| LaunchSkillFile { path: (*path).into(), content: "x".into(), executable: false })
                .collect(),
        }
    }

    #[test]
    fn user_config_passthrough_names_and_paths_clash_without_case() {
        let root = tempfile::tempdir().unwrap();
        let skills = [
            skill("Review", "SKILL.md", "first"),
            skill("review", "SKILL.md", "same name, other case"),
            files("dup-path", &["SKILL.md", "notes.md", "NOTES.md"]),
            files("file-and-dir", &["SKILL.md", "x", "x/y.md"]),
            files("file-and-dir-case", &["SKILL.md", "Lib", "lib/a.sh"]),
            files("nested-ok", &["SKILL.md", "x/y.md", "x/z/w.md", "xy"]),
        ];
        let dir = materialize_user_skills(root.path(), None, &skills).unwrap().unwrap();
        assert_eq!(skill_names(&dir), ["Review", "nested-ok"]);
        assert_eq!(std::fs::read_to_string(dir.join("skills/Review/SKILL.md")).unwrap(), "first");
        assert!(dir.join("skills/nested-ok/x/z/w.md").is_file());
        #[cfg(unix)]
        for folder in ["skills/nested-ok", "skills/nested-ok/x", "skills/nested-ok/x/z"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(folder)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{folder} is owner-only");
        }
        assert_eq!(skill_path_clash(&files("a", &["a/b", "A"]).files).as_deref(), Some("A is both a file and a folder"));
    }

    #[test]
    fn user_config_passthrough_one_failing_skill_does_not_stop_the_rest() {
        let root = tempfile::tempdir().unwrap();
        // A 256-byte segment passes the path check but exceeds the file
        // system's name limit, so writing this skill fails.
        let too_long = "n".repeat(256);
        let skills = [
            skill("alpha", "SKILL.md", "a"),
            files("broken", &["SKILL.md", too_long.as_str()]),
            skill("zulu", "SKILL.md", "z"),
        ];
        let dir = materialize_user_skills(root.path(), None, &skills).unwrap().unwrap();
        assert_eq!(skill_names(&dir), ["alpha", "zulu"]);
        // The set is addressed by what was written, so the same two skills
        // alone reuse it.
        let alone = [skill("alpha", "SKILL.md", "a"), skill("zulu", "SKILL.md", "z")];
        assert_eq!(materialize_user_skills(root.path(), None, &alone).unwrap().unwrap(), dir);
        // A second launch with the failing skill reuses it too, through the
        // partial-set record, without staging the whole set again.
        let base = dir.parent().unwrap().to_path_buf();
        let full_hash = skill_set_hash(&deliverable_skills(&skills));
        let marker = base.join(format!("{full_hash}{PARTIAL_MARKER}"));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), dir.file_name().unwrap().to_str().unwrap());
        // With the partial set gone, the record alone would not be trusted.
        assert_eq!(recorded_partial_set(&base, &full_hash), Some(dir.clone()));
        assert_eq!(materialize_user_skills(root.path(), None, &skills).unwrap().unwrap(), dir);
        // A record older than the retry window is ignored and pruned.
        let long_ago = std::time::SystemTime::now() - PARTIAL_SET_RETRY - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&marker).unwrap().set_modified(long_ago).unwrap();
        assert_eq!(recorded_partial_set(&base, &full_hash), None);
        prune_skill_sets(&base, &dir);
        assert!(!marker.exists());
        // Only failing skills: nothing to deliver.
        assert_eq!(materialize_user_skills(root.path(), None, &skills[1..2]).unwrap(), None);
        let leftovers: Vec<_> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
            .collect();
        assert!(leftovers.is_empty(), "staging dirs are cleaned up");
    }

    #[test]
    fn user_config_passthrough_sets_are_content_addressed_per_home() {
        let root = tempfile::tempdir().unwrap();
        let a = [skill("one", "SKILL.md", "a"), skill("two", "SKILL.md", "b")];
        let b = [skill("two", "SKILL.md", "b"), skill("one", "SKILL.md", "a")];
        let first = materialize_user_skills(root.path(), None, &a).unwrap().unwrap();
        // Order does not matter; the same set is the same directory.
        assert_eq!(materialize_user_skills(root.path(), None, &b).unwrap().unwrap(), first);
        let other_home = materialize_user_skills(root.path(), Some(Path::new("/x/.claude")), &a)
            .unwrap()
            .unwrap();
        assert_ne!(other_home.parent(), first.parent());
        assert_eq!(other_home.file_name(), first.file_name());
        let changed = materialize_user_skills(root.path(), None, &[skill("one", "SKILL.md", "c")])
            .unwrap()
            .unwrap();
        assert_ne!(changed, first);
        assert!(first.exists(), "a set still in use is kept");
    }

    #[test]
    fn user_config_passthrough_stale_sets_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        let old = materialize_user_skills(root.path(), None, &[skill("one", "SKILL.md", "a")])
            .unwrap()
            .unwrap();
        let long_ago = std::time::SystemTime::now() - USER_SKILLS_KEEP - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(old.join(LAST_USED))
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let new = materialize_user_skills(root.path(), None, &[skill("one", "SKILL.md", "b")])
            .unwrap()
            .unwrap();
        assert!(new.exists());
        assert!(!old.exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::SandboxLevel;
    use std::path::PathBuf;

    /// Synthetic values only: nothing here is a real credential.
    fn env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    fn names(vars: &[(OsString, OsString)]) -> Vec<String> {
        vars.iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn antigravity_homes_use_both_gemini_names() {
        assert_eq!(
            home_envs(HarnessId::Antigravity),
            ["GEMINI_HOME", "GEMINI_CLI_HOME"]
        );
        let mut cmd = crate::process::Command::new("agy");
        apply(
            &mut cmd,
            HarnessId::Antigravity,
            Some(Path::new("/m/gemini/a1")),
        );
        let set: Vec<_> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(set.contains(&("GEMINI_HOME".into(), Some("/m/gemini/a1".into()))));
        assert!(set.contains(&("GEMINI_CLI_HOME".into(), Some("/m/gemini/a1".into()))));
        // The Default account sets nothing, and Claude/Codex are unchanged.
        let mut none = crate::process::Command::new("agy");
        apply(&mut none, HarnessId::Antigravity, None);
        assert_eq!(none.as_std().get_envs().count(), 0);
        assert_eq!(home_env(HarnessId::ClaudeCode), Some("CLAUDE_CONFIG_DIR"));
        assert_eq!(home_env(HarnessId::Codex), Some("CODEX_HOME"));
        assert_eq!(home_env(HarnessId::Opencode), None);
    }

    #[test]
    fn a_managed_claude_worker_sees_only_its_own_home() {
        let inherited = env(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
            // Other accounts' homes, in every spelling.
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude-other"),
            ("CODEX_HOME", "/m/codex/b2"),
            ("GEMINI_HOME", "/m/gemini/c3"),
            ("GEMINI_CLI_HOME", "/m/gemini/c3"),
        ]);
        let mut cmd = std::process::Command::new("claude");
        scrub_worker_env_from(
            &mut cmd,
            HarnessId::ClaudeCode,
            Some(Path::new("/m/claude/a1")),
            inherited,
            &[],
        );
        let got: std::collections::BTreeMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(got["CLAUDE_CONFIG_DIR"].as_deref(), Some("/m/claude/a1"));
        for gone in ["CODEX_HOME", "GEMINI_HOME", "GEMINI_CLI_HOME"] {
            assert!(!got.contains_key(gone), "{gone} leaked");
        }
        assert_eq!(got["PATH"].as_deref(), Some("/usr/bin"));
    }

    #[test]
    fn each_removed_variable_class_is_dropped() {
        let cases: &[(&str, &str, HarnessId, bool)] = &[
            // class: another provider's API key / credentials
            (
                "other-provider key",
                "OPENAI_API_KEY",
                HarnessId::ClaudeCode,
                false,
            ),
            (
                "other-provider key",
                "ANTHROPIC_API_KEY",
                HarnessId::Codex,
                false,
            ),
            (
                "other-provider key",
                "GEMINI_API_KEY",
                HarnessId::Codex,
                false,
            ),
            (
                "other-provider key",
                "XAI_API_KEY",
                HarnessId::ClaudeCode,
                false,
            ),
            // class: raw OAuth refresh tokens, even for the assigned harness
            (
                "refresh token",
                "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
                HarnessId::ClaudeCode,
                false,
            ),
            (
                "refresh token",
                "CODEX_REFRESH_TOKEN",
                HarnessId::Codex,
                false,
            ),
            (
                "refresh token",
                "GOOGLE_OAUTH_REFRESH_TOKEN",
                HarnessId::Antigravity,
                false,
            ),
            // class: other accounts' homes
            ("other home", "CODEX_HOME", HarnessId::ClaudeCode, false),
            ("other home", "CLAUDE_CONFIG_DIR", HarnessId::Codex, true),
            (
                "other home",
                "GEMINI_CLI_HOME",
                HarnessId::ClaudeCode,
                false,
            ),
            ("other home", "GEMINI_HOME", HarnessId::Codex, true),
            // class: an inherited agent token belongs to another scope
            (
                "worker flag",
                "MAST_AGENT_SCRUB",
                HarnessId::ClaudeCode,
                false,
            ),
            (
                "scrub control",
                "MAST_WORKER_ENV_PASSTHROUGH",
                HarnessId::Codex,
                true,
            ),
            (
                "agent token",
                "MAST_AGENT_TOKEN",
                HarnessId::ClaudeCode,
                false,
            ),
            // class: generic ambient secrets
            ("ambient secret", "GH_TOKEN", HarnessId::ClaudeCode, false),
            ("ambient secret", "GITHUB_TOKEN", HarnessId::Codex, false),
            (
                "ambient secret",
                "AWS_SECRET_ACCESS_KEY",
                HarnessId::ClaudeCode,
                false,
            ),
            (
                "ambient secret",
                "AWS_ACCESS_KEY_ID",
                HarnessId::ClaudeCode,
                false,
            ),
            ("ambient secret", "NPM_TOKEN", HarnessId::ClaudeCode, false),
            (
                "ambient secret",
                "CARGO_REGISTRY_TOKEN",
                HarnessId::ClaudeCode,
                false,
            ),
            (
                "ambient secret",
                "CARGO_REGISTRIES_PRIVATE_TOKEN",
                HarnessId::Codex,
                false,
            ),
            (
                "ambient secret",
                "NPM_CONFIG__AUTH",
                HarnessId::Codex,
                false,
            ),
            (
                "ambient secret",
                "MAST_SIGNING_SECRET",
                HarnessId::Codex,
                false,
            ),
            (
                "ambient secret",
                "DBUS_SESSION_BUS_ADDRESS",
                HarnessId::Codex,
                false,
            ),
            (
                "unknown variable",
                "SOME_VENDOR_KEY",
                HarnessId::Codex,
                false,
            ),
            // class: a managed account's own login must not be overridden from the shell
            (
                "login override",
                "ANTHROPIC_API_KEY",
                HarnessId::ClaudeCode,
                true,
            ),
            (
                "login override",
                "ANTHROPIC_AUTH_TOKEN",
                HarnessId::ClaudeCode,
                true,
            ),
            (
                "login override",
                "CLAUDE_CODE_OAUTH_TOKEN",
                HarnessId::ClaudeCode,
                true,
            ),
            ("login override", "OPENAI_API_KEY", HarnessId::Codex, true),
            ("login override", "CODEX_API_KEY", HarnessId::Codex, true),
            (
                "login override",
                "GEMINI_API_KEY",
                HarnessId::Antigravity,
                true,
            ),
            (
                "login override",
                "GOOGLE_API_KEY",
                HarnessId::Antigravity,
                true,
            ),
        ];
        for (class, name, harness, managed) in cases {
            assert!(
                !worker_env_allows(name, *harness, *managed),
                "{class}: {name} must be dropped for {harness:?} (managed={managed})"
            );
        }
    }

    #[test]
    fn what_a_worker_needs_is_kept() {
        for (name, harness, managed) in [
            ("PATH", HarnessId::ClaudeCode, true),
            ("HOME", HarnessId::Codex, true),
            ("LC_ALL", HarnessId::Codex, false),
            ("XDG_CONFIG_HOME", HarnessId::ClaudeCode, true),
            ("CARGO_TARGET_DIR", HarnessId::Codex, false),
            ("RUSTFLAGS", HarnessId::Codex, false),
            ("HTTPS_PROXY", HarnessId::ClaudeCode, true),
            ("MAST_IPC_PORT", HarnessId::ClaudeCode, true),
            ("SSH_AUTH_SOCK", HarnessId::Codex, false),
            // The Default account keeps its own env-configured login.
            ("ANTHROPIC_API_KEY", HarnessId::ClaudeCode, false),
            ("OPENAI_API_KEY", HarnessId::Codex, false),
            ("CLAUDE_CODE_USE_BEDROCK", HarnessId::ClaudeCode, true),
            // …and its own relocated home.
            ("CLAUDE_CONFIG_DIR", HarnessId::ClaudeCode, false),
            ("CODEX_HOME", HarnessId::Codex, false),
            ("GEMINI_CLI_HOME", HarnessId::Antigravity, false),
        ] {
            assert!(
                worker_env_allows(name, harness, managed),
                "{name} for {harness:?} managed={managed}"
            );
        }
    }

    #[test]
    fn the_escape_hatch_admits_a_named_variable_but_never_a_token_or_refresh_token() {
        let pass = parse_passthrough("GH_TOKEN, AWS_PROFILE\nMAST_AGENT_TOKEN CODEX_REFRESH_TOKEN MAST_WORKER_ENV_PASSTHROUGH MAST_AGENT_SCRUB");
        assert_eq!(pass.len(), 6);
        let kept = filter_worker_env(
            env(&[
                ("GH_TOKEN", "synthetic-gh"),
                ("AWS_PROFILE", "dev"),
                ("MAST_AGENT_TOKEN", "synthetic-other-scope"),
                ("CODEX_REFRESH_TOKEN", "synthetic-refresh"),
                ("NPM_TOKEN", "synthetic-npm"),
                (WORKER_ENV_PASSTHROUGH, "MAST_WORKER_ENV_PASSTHROUGH"),
                (WORKER_SCRUB_ENV, "1"),
            ]),
            HarnessId::ClaudeCode,
            false,
            &pass,
        );
        assert_eq!(names(&kept), ["GH_TOKEN", "AWS_PROFILE"]);
    }

    #[test]
    fn the_scrub_applies_only_to_workspace_write_runs_with_an_agent_token() {
        let tools = |flag: Option<&str>| crate::AgentToolsInjection {
            claude_isolated_worker: false,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(),
            command: PathBuf::from("/bin/true"),
            args: Vec::new(),
            env: [("MAST_AGENT_TOKEN".to_owned(), "zat_synthetic".to_owned())]
                .into_iter()
                .chain(flag.map(|v| (WORKER_SCRUB_ENV.to_owned(), v.to_owned())))
                .collect(),
        };
        let flagged = tools(Some("1"));
        assert!(is_sandboxed_worker(
            SandboxLevel::WorkspaceWrite,
            Some(&flagged)
        ));
        // A token alone is not enough: Manager, Lead, Verifier, admin and
        // interactive runs carry one but are never flagged.
        let unflagged = tools(None);
        assert!(!is_sandboxed_worker(
            SandboxLevel::WorkspaceWrite,
            Some(&unflagged)
        ));
        assert!(!is_sandboxed_worker(
            SandboxLevel::WorkspaceWrite,
            Some(&tools(Some("0")))
        ));
        assert!(!is_sandboxed_worker(SandboxLevel::WorkspaceWrite, None));
        assert!(!is_sandboxed_worker(SandboxLevel::ReadOnly, Some(&flagged)));
        assert!(!is_sandboxed_worker(
            SandboxLevel::DangerFullAccess,
            Some(&flagged)
        ));
        // A run that is not a sandboxed worker keeps the command untouched.
        let mut cmd = crate::process::Command::new("claude");
        cmd.env("KEEP", "1");
        scrub_worker_env(
            &mut cmd,
            HarnessId::ClaudeCode,
            None,
            SandboxLevel::DangerFullAccess,
            Some(&flagged),
        );
        assert_eq!(cmd.as_std().get_envs().count(), 1);
        // …and so does an unflagged WorkspaceWrite run, token or not.
        scrub_worker_env(
            &mut cmd,
            HarnessId::ClaudeCode,
            None,
            SandboxLevel::WorkspaceWrite,
            Some(&unflagged),
        );
        assert_eq!(cmd.as_std().get_envs().count(), 1);
    }

    /// The real child, not just the filter: spawn `env` with a scrubbed command
    /// and read what the process actually received.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_spawned_worker_child_env_excludes_unassigned_homes_and_refresh_tokens() {
        let assigned = PathBuf::from("/m/codex/assigned");
        let inherited = env(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/u"),
            ("CODEX_HOME", "/m/codex/other-account"),
            ("CLAUDE_CONFIG_DIR", "/m/claude/other-account"),
            ("GEMINI_HOME", "/m/gemini/other-account"),
            ("GEMINI_CLI_HOME", "/m/gemini/other-account"),
            ("CODEX_REFRESH_TOKEN", "rt-synthetic-1"),
            ("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "rt-synthetic-2"),
            ("ANTHROPIC_API_KEY", "key-synthetic-1"),
            ("OPENAI_API_KEY", "key-synthetic-2"),
            ("GH_TOKEN", "gh-synthetic"),
            ("MAST_AGENT_TOKEN", "zat_inherited_other_scope"),
            // A spoofed flag in the inherited environment, even if named in the passthrough.
            ("MAST_AGENT_SCRUB", "1"),
        ]);
        let mut cmd = crate::process::Command::new("/usr/bin/env");
        cmd.env("MAST_AGENT_TOKEN", "zat_scoped_to_this_run");
        cmd.env(WORKER_SCRUB_ENV, "1");
        cmd.env(WORKER_ENV_PASSTHROUGH, WORKER_ENV_PASSTHROUGH);
        cmd.env("CODEX_REFRESH_TOKEN", "explicit-refresh");
        scrub_worker_env_from(
            cmd.as_std_mut(),
            HarnessId::Codex,
            Some(&assigned),
            inherited,
            &["MAST_AGENT_SCRUB".to_owned()],
        );
        let out = cmd.output().await.unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        let lines: std::collections::BTreeSet<&str> = text.lines().collect();
        assert!(lines.contains("CODEX_HOME=/m/codex/assigned"));
        assert!(lines.contains("MAST_AGENT_TOKEN=zat_scoped_to_this_run"));
        assert!(lines.contains("HOME=/home/u"));
        for forbidden in [
            "other-account",
            "rt-synthetic",
            "key-synthetic",
            "gh-synthetic",
            "zat_inherited_other_scope",
            "CLAUDE_CONFIG_DIR",
            "GEMINI_",
            "MAST_AGENT_SCRUB",
            "MAST_WORKER_ENV_PASSTHROUGH",
            "explicit-refresh",
        ] {
            assert!(
                !text.contains(forbidden),
                "{forbidden} reached the worker child:\n{text}"
            );
        }
    }
}
