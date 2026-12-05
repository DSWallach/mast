//! A Mast-owned shadow `CODEX_HOME` that hides the account home's agents file
//! (D-90). Codex 0.169 reads `$CODEX_HOME/AGENTS.override.md`, else
//! `$CODEX_HOME/AGENTS.md`, and no config key or flag turns that off
//! (`project_doc_max_bytes` covers project files only; F-13). So a run whose
//! home has one gets `CODEX_HOME` pointed at a Mast-owned directory that
//! symlinks every entry of the real home except those two files.
//!
//! The home's own `skills/` and `prompts/` are hidden the same way, matching
//! Claude Code, where `~/.claude/skills` does not load under Mast. The skills
//! in the user's Mast config (T8) are written into the shadow's own
//! `skills/` instead, beside the `.system` skills Codex installs there itself.
//! Codex also reads `~/.agents/skills`, which is outside `CODEX_HOME` and
//! cannot be hidden this way.
//!
//! Codex writes through the links: `auth.json` is opened in place, `sessions/`
//! and the other directories are links, and SQLite resolves a linked database
//! to its real path, so its WAL and SHM files stay beside the real database
//! (checked live on 0.169). Auth, config, sessions, thread resume and rollout
//! history therefore stay in the real home. Mast never writes into the real
//! home itself.
//!
//! An entry Codex creates that the real home did not have when the run
//! started lands in the shadow and stays there; it is kept, never deleted, and
//! a later real entry of the same name does not replace it. A file Codex
//! replaced by writing a new copy and renaming it over the link is turned
//! back into a link once the real file has the same bytes; until then it is
//! kept and logged as a warning. A home keeps its shadow once it has one, so a
//! thread started through the shadow always resumes through it.
//!
//! A home that keeps its sign-in in the OS keyring is never shadowed: Codex
//! keys keyring entries by the `CODEX_HOME` path, so a shadow would sign the
//! run out (`cli_auth_credentials_store = "keyring"`, or `"auto"` with no
//! `auth.json`). Mast reads only that one config key and whether `auth.json`
//! exists, never the credentials.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use crate::agent_tools::LaunchSkill;

/// The agents files Codex reads from its home, in its order.
pub(super) const HOME_AGENTS_FILES: [&str; 2] = ["AGENTS.override.md", "AGENTS.md"];

/// Home folders whose content Codex gives the model and Mast hides.
const HIDDEN_HOME_DIRS: [&str; 2] = ["skills", "prompts"];

/// Codex's own bundled skills inside `skills/`; not the user's.
const CODEX_SYSTEM_SKILLS: &str = ".system";

/// Held while a launch syncs the shadow, so two launches never race.
const SYNC_LOCK: &str = ".mast-sync.lock";

/// The Mast skills written into the shadow's `skills/`: name to content hash.
const SKILLS_MANIFEST: &str = ".mast-skills.json";

fn is_agents_file(name: &OsStr) -> bool {
    HOME_AGENTS_FILES.iter().any(|file| name == OsStr::new(file))
}

fn is_hidden_dir(name: &OsStr) -> bool {
    HIDDEN_HOME_DIRS.iter().any(|dir| name == OsStr::new(dir))
}

/// Shadow-only bookkeeping files.
fn is_own_file(name: &OsStr) -> bool {
    name == OsStr::new(SYNC_LOCK) || name == OsStr::new(SKILLS_MANIFEST)
}

/// The account home's agents file Codex would deliver, if any: the first
/// non-empty one of [`HOME_AGENTS_FILES`] (Codex skips an empty one).
pub(super) fn home_agents_file(codex_home: &Path) -> Option<PathBuf> {
    HOME_AGENTS_FILES
        .into_iter()
        .map(|name| codex_home.join(name))
        .find(|path| std::fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty()))
}

/// Whether the home has skills or prompts of the user's own that a run
/// without a shadow would load.
fn home_has_hidden_content(codex_home: &Path) -> bool {
    HIDDEN_HOME_DIRS.iter().any(|dir| {
        std::fs::read_dir(codex_home.join(dir)).is_ok_and(|mut entries| {
            entries.any(|entry| entry.is_ok_and(|entry| entry.file_name() != CODEX_SYSTEM_SKILLS))
        })
    })
}

/// Whether Codex keeps this home's sign-in in the OS keyring, where a shadow
/// home would not find it: `cli_auth_credentials_store` is `"keyring"`, or
/// `"auto"` and there is no `auth.json` to fall back on.
pub(super) fn signs_in_from_keyring(codex_home: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(codex_home.join("config.toml")) else { return false };
    let Ok(config) = text.parse::<toml::Table>() else { return false };
    match config.get("cli_auth_credentials_store").and_then(toml::Value::as_str) {
        Some("keyring") => true,
        Some("auto") => !codex_home.join("auth.json").exists(),
        _ => false,
    }
}

/// Where shadows live: `$MAST_DATA_DIR/codex-homes`, else `~/.mast/codex-homes`.
pub(super) fn default_root() -> Option<PathBuf> {
    root_with(&|key| mast_proto::env::var_os(key))
}

fn root_with(env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let value = |key| env(key).filter(|value| !value.is_empty()).map(PathBuf::from);
    value("MAST_DATA_DIR")
        .map(|dir| dir.join("codex-homes"))
        .or_else(|| value("HOME").map(|home| home.join(".mast").join("codex-homes")))
}

/// The real home as links should name it: canonical when it resolves.
fn canonical(real: &Path) -> PathBuf {
    std::fs::canonicalize(real).unwrap_or_else(|_| real.to_path_buf())
}

/// The shadow directory for `real` under `root`: one per real home.
pub(super) fn shadow_dir(root: &Path, real: &Path) -> PathBuf {
    use sha2::Digest as _;
    let real = canonical(real);
    let digest = sha2::Sha256::digest(real.as_os_str().as_encoded_bytes());
    let hex: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    root.join(hex)
}

/// The `CODEX_HOME` a non-title run should use instead of `real`, if any,
/// with `skills` (the user's Mast skills) written into it. `None` means run
/// against `real` unchanged: it has nothing to hide, no skills to deliver and
/// no shadow yet; it signs in from the keyring; or the shadow could not be
/// prepared (logged; Codex then still reads the home's files, as before).
pub(super) fn prepare(real: &Path, root: &Path, skills: &[LaunchSkill]) -> Option<PathBuf> {
    let real = canonical(real);
    let shadow = shadow_dir(root, &real);
    let wanted = home_agents_file(&real).is_some()
        || home_has_hidden_content(&real)
        || !skills.is_empty()
        || shadow.is_dir();
    if !wanted {
        return None;
    }
    if signs_in_from_keyring(&real) {
        tracing::warn!(
            real = %real.display(),
            "Codex keeps this home's sign-in in the OS keyring, keyed by its path, so Mast runs it unshadowed: \
             Codex will read the home's agents file, skills and prompts, and Mast skills are not delivered (D-90)"
        );
        return None;
    }
    match sync(&real, &shadow, skills) {
        Ok(()) => Some(shadow),
        Err(error) => {
            tracing::warn!(
                real = %real.display(),
                shadow = %shadow.display(),
                %error,
                "could not prepare the shadow Codex home; Codex will still read the home agents file (D-90)"
            );
            None
        }
    }
}

/// What a shadow entry's metadata says, or `None` when another process
/// removed it in the meantime.
fn metadata_if_present(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync(real: &Path, shadow: &Path, skills: &[LaunchSkill]) -> io::Result<()> {
    std::fs::create_dir_all(shadow)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(shadow.join(SYNC_LOCK))?;
    lock.lock()?;
    let real_entries: Vec<OsString> = match std::fs::read_dir(real) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let linked = |name: &OsStr| !is_agents_file(name) && !is_hidden_dir(name) && !is_own_file(name);
    // Drop links that no longer match the real home or name a hidden entry,
    // and any agents file.
    for entry in std::fs::read_dir(shadow)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let Some(meta) = metadata_if_present(&path)? else { continue };
        let kind = meta.file_type();
        let stale_link = kind.is_symlink()
            && (!linked(&name)
                || !real_entries.contains(&name)
                || std::fs::read_link(&path).ok().as_deref() != Some(real.join(&name).as_path()));
        if (is_agents_file(&name) && !kind.is_dir()) || stale_link {
            remove_if_present(&path)?;
        }
    }
    for name in real_entries.iter().filter(|name| linked(name)) {
        let link = shadow.join(name);
        match metadata_if_present(&link)? {
            None => link_to(&real.join(name), &link)?,
            Some(meta) if meta.file_type().is_file() => relink_if_same(&real.join(name), &link)?,
            Some(_) => {}
        }
    }
    deliver_skills(shadow, skills)
}

#[cfg(unix)]
fn link_to(target: &Path, link: &Path) -> io::Result<()> {
    match std::os::unix::fs::symlink(target, link) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// A regular file in the shadow where the real home has an entry of the same
/// name: Codex wrote a copy and renamed it over the link. Once the real file
/// has the same bytes it is a link again; until then the copy is kept, and
/// warned about, since the run sees it instead of the real file. The warning
/// is given once per copy in this process; later launches log it at debug.
#[cfg(unix)]
fn relink_if_same(real: &Path, copy: &Path) -> io::Result<()> {
    let same = std::fs::metadata(real).is_ok_and(|meta| meta.is_file())
        && std::fs::metadata(copy).ok().map(|meta| meta.len()) == std::fs::metadata(real).ok().map(|meta| meta.len())
        && std::fs::read(real).ok() == std::fs::read(copy).ok();
    if same {
        divergent_copies().remove(copy);
        remove_if_present(copy)?;
        return link_to(real, copy);
    }
    let message = "the shadow Codex home has its own copy of this file, which differs from the real home's; \
                   Codex runs see the copy (D-90)";
    if divergent_copies().insert(copy.to_path_buf()) {
        tracing::warn!(entry = %copy.display(), real = %real.display(), "{message}");
    } else {
        tracing::debug!(entry = %copy.display(), real = %real.display(), "{message}");
    }
    Ok(())
}

/// The shadow copies already warned about by [`relink_if_same`]; a copy that
/// is relinked is forgotten, so a later divergence warns again.
#[cfg(unix)]
fn divergent_copies() -> std::sync::MutexGuard<'static, std::collections::HashSet<PathBuf>> {
    static WARNED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::LazyLock::new(Default::default);
    WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(unix))]
fn sync(_real: &Path, _shadow: &Path, _skills: &[LaunchSkill]) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "shadow Codex homes need symlinks"))
}

#[cfg(unix)]
fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Write the user's Mast skills into `shadow/skills/<name>/`, tracked in
/// [`SKILLS_MANIFEST`]: a skill whose content changed is rewritten, one no
/// longer in the set is removed, and a name already taken by a folder Mast
/// did not write (Codex's own) is skipped with a warning. A skill that cannot
/// be written is skipped with a warning; the run still starts.
#[cfg(unix)]
fn deliver_skills(shadow: &Path, skills: &[LaunchSkill]) -> io::Result<()> {
    use std::collections::BTreeMap;
    let manifest_path = shadow.join(SKILLS_MANIFEST);
    let bytes = std::fs::read(&manifest_path).ok();
    let parsed: Option<BTreeMap<String, String>> = bytes.as_ref().and_then(|bytes| serde_json::from_slice(bytes).ok());
    // A manifest that is there but does not parse is bad: it is dropped below.
    let unparseable = bytes.is_some() && parsed.is_none();
    let mut bad = unparseable;
    if bad {
        tracing::warn!(manifest = %manifest_path.display(), "dropping a Mast skills manifest that does not parse");
    }
    let mut old = parsed.unwrap_or_default();
    // The manifest is a file on disk, so its names are checked before any of
    // them is joined to a path or removed: a name like `../x` would reach
    // outside `skills/`. Such an entry is dropped and nothing is removed for it.
    old.retain(|name, _| {
        let valid = mast_proto::user_config::valid_skill_name(name);
        if !valid {
            tracing::warn!(skill = %name, "ignoring a Mast skills manifest entry whose name is not a skill name");
            bad = true;
        }
        valid
    });
    if skills.is_empty() && old.is_empty() {
        // Nothing to deliver and nothing Mast wrote: a bad manifest is
        // dropped here rather than left to warn on every later launch.
        if bad {
            remove_if_present(&manifest_path)?;
        }
        return Ok(());
    }
    let dir = shadow.join("skills");
    // The shadow's own folder, never a link into the real home.
    if metadata_if_present(&dir)?.is_some_and(|meta| meta.file_type().is_symlink()) {
        remove_if_present(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    let wanted = crate::account_home::deliverable_skills(skills);
    let mut new: BTreeMap<String, String> = BTreeMap::new();
    for name in old.keys() {
        if !wanted.iter().any(|skill| &skill.name == name) {
            remove_dir_if_present(&dir.join(name))?;
        }
    }
    let others: Vec<String> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !old.contains_key(name))
        .collect();
    for skill in wanted {
        // With no readable manifest, a folder Mast wrote earlier looks like
        // Codex's own. One that holds exactly this skill's files is Mast's:
        // it is adopted, not skipped. Any other same-name folder is kept.
        let adopted = unparseable
            && others.iter().any(|other| other == &skill.name)
            && folder_holds_skill(&dir.join(&skill.name), skill);
        if !adopted && others.iter().any(|other| other.eq_ignore_ascii_case(&skill.name)) {
            tracing::warn!(skill = %skill.name, "user skill skipped: the shadow Codex home already has a skill folder of that name");
            continue;
        }
        let hash = crate::account_home::skill_set_hash(&[skill]);
        let target = dir.join(&skill.name);
        // An adopted folder already holds exactly this skill: it is recorded
        // as it stands, never restaged, so a failed write cannot remove it.
        if adopted || (old.get(&skill.name) == Some(&hash) && target.is_dir()) {
            new.insert(skill.name.clone(), hash);
            continue;
        }
        let staging = tempfile::Builder::new().prefix(".mast-staging-").tempdir_in(&dir)?;
        let staged = staging.path().join("skill");
        if let Err(error) = crate::account_home::write_skill(&staged, skill) {
            tracing::warn!(skill = %skill.name, %error, "user skill skipped: it could not be written");
            remove_dir_if_present(&target)?;
            continue;
        }
        remove_dir_if_present(&target)?;
        std::fs::rename(&staged, &target)?;
        new.insert(skill.name.clone(), hash);
    }
    let bytes = serde_json::to_vec(&new).map_err(io::Error::other)?;
    let temp = tempfile::NamedTempFile::new_in(shadow)?;
    std::fs::write(temp.path(), bytes)?;
    temp.persist(&manifest_path).map_err(|error| error.error)?;
    Ok(())
}

/// Whether `folder` is a real directory holding exactly `skill`'s files (the
/// same relative paths, contents and executable bits, nothing more): what
/// Mast wrote for it.
///
/// The folder may be Codex's own, so it is read defensively: the whole tree
/// is listed first and any path the skill does not have (or any entry that
/// is not a plain file or folder) fails the match before a byte is read;
/// each expected file is then read at most its expected size plus one byte.
#[cfg(unix)]
fn folder_holds_skill(folder: &Path, skill: &LaunchSkill) -> bool {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let expected: BTreeMap<&str, &crate::agent_tools::LaunchSkillFile> =
        skill.files.iter().map(|f| (f.path.as_str(), f)).collect();
    // Every folder an expected file sits in, so the walk descends only there.
    let parents: BTreeSet<String> = skill
        .files
        .iter()
        .flat_map(|f| {
            let parts: Vec<&str> = f.path.split('/').collect();
            (1..parts.len()).map(move |n| parts[..n].join("/"))
        })
        .collect();

    fn walk(
        root: &Path,
        dir: &Path,
        expected: &BTreeMap<&str, &crate::agent_tools::LaunchSkillFile>,
        parents: &BTreeSet<String>,
        out: &mut Vec<(String, PathBuf)>,
    ) -> Option<()> {
        for entry in std::fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            let rel = path.strip_prefix(root).ok()?.to_str()?.to_owned();
            if kind.is_dir() && parents.contains(&rel) {
                walk(root, &path, expected, parents, out)?;
            } else if kind.is_file() && expected.contains_key(rel.as_str()) {
                out.push((rel, path));
            } else {
                // A path the skill does not have: not Mast's folder.
                return None;
            }
        }
        Some(())
    }

    if !std::fs::symlink_metadata(folder).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let mut found = Vec::new();
    if walk(folder, folder, &expected, &parents, &mut found).is_none() || found.len() != expected.len() {
        return false;
    }
    found.into_iter().all(|(rel, path)| {
        let file = expected[rel.as_str()];
        let Ok(handle) = std::fs::File::open(&path) else { return false };
        let executable = handle.metadata().is_ok_and(|meta| meta.permissions().mode() & 0o100 != 0);
        let want = file.content.as_bytes();
        let mut got = Vec::with_capacity(want.len());
        let read = handle.take(want.len() as u64 + 1).read_to_end(&mut got);
        read.is_ok() && got == want && executable == file.executable
    })
}

#[cfg(unix)]
fn remove_dir_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with(".mast-"))
            .collect();
        names.sort();
        names
    }

    fn skill(name: &str, body: &str) -> LaunchSkill {
        LaunchSkill {
            name: name.into(),
            files: vec![crate::agent_tools::LaunchSkillFile {
                path: "SKILL.md".into(),
                content: body.into(),
                executable: false,
            }],
        }
    }

    fn home_with(dir: &Path, config: Option<&str>, auth: bool) -> PathBuf {
        let real = dir.join("home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("AGENTS.md"), "home rules").unwrap();
        if let Some(config) = config {
            std::fs::write(real.join("config.toml"), config).unwrap();
        }
        if auth {
            std::fs::write(real.join("auth.json"), "{}").unwrap();
        }
        real
    }

    #[test]
    fn native_agent_files_shadow_root_follows_the_mast_data_dir() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| OsString::from(v))
        };
        assert_eq!(
            root_with(&env(&[("MAST_DATA_DIR", "/data"), ("HOME", "/h")])),
            Some(PathBuf::from("/data/codex-homes"))
        );
        assert_eq!(root_with(&env(&[("HOME", "/h")])), Some(PathBuf::from("/h/.mast/codex-homes")));
        assert_eq!(root_with(&env(&[])), None);
    }

    #[test]
    fn native_agent_files_home_without_agents_file_gets_no_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("auth.json"), "{}").unwrap();
        std::fs::write(real.join("AGENTS.md"), "  \n").unwrap();
        let root = dir.path().join("shadows");
        assert_eq!(prepare(&real, &root, &[]), None);
        assert!(!root.exists(), "nothing is created for a home with no agents file");
    }

    #[test]
    fn native_agent_files_shadow_links_everything_but_the_agents_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(real.join("sessions")).unwrap();
        // Links name the canonical home.
        let real = std::fs::canonicalize(&real).unwrap();
        std::fs::write(real.join("auth.json"), "{\"a\":1}").unwrap();
        std::fs::write(real.join("config.toml"), "model = \"x\"\n").unwrap();
        std::fs::write(real.join("AGENTS.md"), "home rules").unwrap();
        std::fs::write(real.join("AGENTS.override.md"), "").unwrap();
        let before = names(&real);
        let root = dir.path().join("shadows");

        let shadow = prepare(&real, &root, &[]).expect("a home with an agents file is shadowed");
        assert_eq!(names(&shadow), ["auth.json", "config.toml", "sessions"]);
        for name in ["auth.json", "config.toml", "sessions"] {
            assert_eq!(std::fs::read_link(shadow.join(name)).unwrap(), real.join(name));
        }
        // Writes through the links land in the real home.
        std::fs::write(shadow.join("sessions/rollout-th-1.jsonl"), "{}").unwrap();
        assert!(real.join("sessions/rollout-th-1.jsonl").is_file());
        assert_eq!(names(&real), before, "the real home's entries are untouched");
        assert_eq!(std::fs::read_to_string(real.join("AGENTS.md")).unwrap(), "home rules");

        // A shadow-owned entry survives; stale links go; new real entries link.
        std::fs::write(shadow.join("thread_history_1.sqlite"), "own").unwrap();
        std::fs::remove_file(real.join("config.toml")).unwrap();
        std::fs::write(real.join("models_cache.json"), "[]").unwrap();
        std::fs::write(real.join("thread_history_1.sqlite"), "real").unwrap();
        std::fs::write(shadow.join("AGENTS.md"), "planted").unwrap();
        assert_eq!(prepare(&real, &root, &[]), Some(shadow.clone()));
        assert_eq!(
            names(&shadow),
            ["auth.json", "models_cache.json", "sessions", "thread_history_1.sqlite"]
        );
        assert_eq!(std::fs::read_to_string(shadow.join("thread_history_1.sqlite")).unwrap(), "own");

        // Once shadowed, a home stays shadowed after its agents file goes.
        std::fs::remove_file(real.join("AGENTS.md")).unwrap();
        assert_eq!(prepare(&real, &root, &[]), Some(shadow));
    }

    #[test]
    fn native_agent_files_keyring_sign_in_is_never_shadowed() {
        for (config, auth, shadowed) in [
            (Some("cli_auth_credentials_store = \"keyring\"\n"), true, false),
            (Some("cli_auth_credentials_store = \"keyring\"\n"), false, false),
            (Some("cli_auth_credentials_store = \"auto\"\n"), false, false),
            (Some("cli_auth_credentials_store = \"auto\"\n"), true, true),
            (Some("cli_auth_credentials_store = \"file\"\n"), true, true),
            (Some("model = \"x\"\n[profiles.p]\ncli_auth_credentials_store = \"keyring\"\n"), true, true),
            (None, false, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let real = home_with(dir.path(), config, auth);
            let root = dir.path().join("shadows");
            assert_eq!(prepare(&real, &root, &[]).is_some(), shadowed, "{config:?} auth.json={auth}");
            if !shadowed {
                assert!(!root.exists(), "nothing is created for a keyring home");
            }
        }
    }

    #[test]
    fn native_agent_files_links_use_the_canonical_home() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let root = dir.path().join("shadows");
        let via_alias = prepare(&alias, &root, &[]).unwrap();
        let canonical = std::fs::canonicalize(&real).unwrap();
        assert_eq!(std::fs::read_link(via_alias.join("auth.json")).unwrap(), canonical.join("auth.json"));
        // The same home by either path is one shadow, and its links stay put.
        assert_eq!(prepare(&real, &root, &[]), Some(via_alias.clone()));
        assert_eq!(std::fs::read_link(via_alias.join("auth.json")).unwrap(), canonical.join("auth.json"));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn native_agent_files_concurrent_launches_all_get_the_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        for n in 0..20 {
            std::fs::write(real.join(format!("file-{n}")), "x").unwrap();
        }
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        // Break every link at once, then let launches repair them together.
        for n in 0..20 {
            std::fs::remove_file(real.join(format!("file-{n}"))).unwrap();
        }
        let results: Vec<Option<PathBuf>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8).map(|_| scope.spawn(|| prepare(&real, &root, &[]))).collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect()
        });
        assert!(results.iter().all(|result| result.as_ref() == Some(&shadow)), "{results:?}");
        assert_eq!(names(&shadow), ["auth.json"]);
    }

    #[test]
    fn native_agent_files_a_replaced_link_relinks_once_the_bytes_match() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), Some("model = \"a\"\n"), true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        // Codex wrote a new copy and renamed it over the link.
        std::fs::remove_file(shadow.join("config.toml")).unwrap();
        std::fs::write(shadow.join("config.toml"), "model = \"b\"\n").unwrap();
        prepare(&real, &root, &[]).unwrap();
        assert!(!std::fs::symlink_metadata(shadow.join("config.toml")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(shadow.join("config.toml")).unwrap(), "model = \"b\"\n");
        // The same bytes: a link again.
        std::fs::write(real.join("config.toml"), "model = \"b\"\n").unwrap();
        prepare(&real, &root, &[]).unwrap();
        assert_eq!(std::fs::read_link(shadow.join("config.toml")).unwrap(), std::fs::canonicalize(&real).unwrap().join("config.toml"));
    }

    #[test]
    fn native_agent_files_home_skills_and_prompts_are_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(real.join("skills/.system/builtin")).unwrap();
        std::fs::create_dir_all(real.join("prompts")).unwrap();
        std::fs::write(real.join("auth.json"), "{}").unwrap();
        let root = dir.path().join("shadows");
        // Only Codex's own skills and an empty prompts folder: nothing to hide.
        assert_eq!(prepare(&real, &root, &[]), None);
        std::fs::create_dir_all(real.join("skills/mine")).unwrap();
        let shadow = prepare(&real, &root, &[]).expect("the home's own skills are hidden");
        assert_eq!(names(&shadow), ["auth.json"]);
        // A link left by an older Mast is dropped.
        std::os::unix::fs::symlink(real.join("prompts"), shadow.join("prompts")).unwrap();
        prepare(&real, &root, &[]).unwrap();
        assert_eq!(names(&shadow), ["auth.json"]);
    }

    #[test]
    fn user_config_passthrough_codex_skills_land_in_the_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("auth.json"), "{}").unwrap();
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[skill("notes", "v1"), skill("fmt", "f")]).expect("skills need a shadow");
        let skills = shadow.join("skills");
        assert_eq!(std::fs::read_to_string(skills.join("notes/SKILL.md")).unwrap(), "v1");
        assert_eq!(names(&skills), ["fmt", "notes"]);
        // Codex's own skills are left alone and win a name clash.
        std::fs::create_dir_all(skills.join(".system/x")).unwrap();
        std::fs::create_dir_all(skills.join("codex-own")).unwrap();
        prepare(&real, &root, &[skill("notes", "v2"), skill("Codex-Own", "mine")]).unwrap();
        assert_eq!(std::fs::read_to_string(skills.join("notes/SKILL.md")).unwrap(), "v2");
        assert_eq!(names(&skills), [".system", "codex-own", "notes"]);
        assert!(!skills.join("Codex-Own").exists());
        // A skill dropped from the set is removed; Codex's are kept.
        prepare(&real, &root, &[]).unwrap();
        assert_eq!(names(&skills), [".system", "codex-own"]);
        // The real home never gained a skills folder.
        assert!(!real.join("skills").exists());
    }

    #[test]
    fn native_agent_files_a_divergent_copy_warns_once() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), Some("model = \"a\"\n"), true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        let copy = shadow.join("config.toml");
        std::fs::remove_file(&copy).unwrap();
        std::fs::write(&copy, "model = \"b\"\n").unwrap();
        assert!(!divergent_copies().contains(&copy));
        // The first launch that finds it warns and remembers it, so the
        // launches after it find it remembered and log at debug only.
        prepare(&real, &root, &[]).unwrap();
        assert!(divergent_copies().contains(&copy));
        prepare(&real, &root, &[]).unwrap();
        assert!(divergent_copies().contains(&copy));
        // Relinked, it is forgotten: a later divergence warns again.
        std::fs::write(real.join("config.toml"), "model = \"b\"\n").unwrap();
        prepare(&real, &root, &[]).unwrap();
        assert!(std::fs::symlink_metadata(&copy).unwrap().file_type().is_symlink());
        assert!(!divergent_copies().contains(&copy));
    }

    #[test]
    fn user_config_passthrough_codex_a_bad_manifest_name_removes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("auth.json"), "{}").unwrap();
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[skill("notes", "v1")]).unwrap();
        // Folders a path-escaping manifest name would reach: beside `skills/`
        // in the shadow, and beside the shadow itself.
        std::fs::create_dir_all(shadow.join("x")).unwrap();
        std::fs::create_dir_all(root.join("victim")).unwrap();
        let manifest = serde_json::json!({ "../x": "h", "../../victim": "h", "/abs": "h", "notes": "stale" });
        std::fs::write(shadow.join(SKILLS_MANIFEST), manifest.to_string()).unwrap();

        // The next launch drops every skill, so each manifest name is a
        // removal candidate; only the valid one is removed.
        prepare(&real, &root, &[]).unwrap();
        assert!(shadow.join("x").is_dir(), "nothing outside skills/ is removed");
        assert!(root.join("victim").is_dir(), "nothing outside the shadow is removed");
        assert!(!shadow.join("skills/notes").exists(), "the valid entry is still removed");
        let kept: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(shadow.join(SKILLS_MANIFEST)).unwrap()).unwrap();
        assert!(kept.is_empty(), "the bad entries are dropped from the manifest: {kept:?}");
    }

    /// With no skills to deliver and no valid entry left, `deliver_skills`
    /// returns early; a manifest holding only bad names is dropped before
    /// that return, so it does not linger and warn on every launch.
    #[test]
    fn user_config_passthrough_codex_a_bad_manifest_is_dropped_before_the_early_return() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        std::fs::create_dir_all(shadow.join("x")).unwrap();
        let manifest_path = shadow.join(SKILLS_MANIFEST);
        std::fs::write(&manifest_path, serde_json::json!({ "../x": "h", "/abs": "h" }).to_string()).unwrap();

        prepare(&real, &root, &[]).unwrap();
        assert!(!manifest_path.exists(), "the manifest of bad names is dropped");
        assert!(shadow.join("x").is_dir(), "nothing outside skills/ is removed");
        assert!(!shadow.join("skills").exists(), "no skills folder is made for nothing");
    }

    /// A manifest that does not parse is dropped on the early return too.
    #[test]
    fn user_config_passthrough_codex_an_unparseable_manifest_is_dropped_before_the_early_return() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        let manifest_path = shadow.join(SKILLS_MANIFEST);
        std::fs::write(&manifest_path, "not json").unwrap();

        prepare(&real, &root, &[]).unwrap();
        assert!(!manifest_path.exists(), "the unparseable manifest is dropped");
    }

    /// With skills to deliver, a bad manifest is rewritten with only the
    /// delivered skills.
    #[test]
    fn user_config_passthrough_codex_a_bad_manifest_is_rewritten_when_skills_are_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[]).unwrap();
        let manifest_path = shadow.join(SKILLS_MANIFEST);
        std::fs::write(&manifest_path, "not json").unwrap();

        prepare(&real, &root, &[skill("notes", "v1")]).unwrap();
        let kept: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["notes"]);
        assert!(shadow.join("skills/notes").is_dir());
    }

    /// With an unparseable manifest, a folder Mast wrote earlier (it holds
    /// exactly the skill's files) is adopted, not skipped as Codex's own; a
    /// same-name folder with other content is still Codex's and is kept.
    #[test]
    fn user_config_passthrough_codex_an_unparseable_manifest_adopts_folders_mast_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[skill("notes", "v1"), skill("mine", "mast")]).unwrap();
        let manifest_path = shadow.join(SKILLS_MANIFEST);
        // Codex's own folder now sits where Mast's "mine" was.
        std::fs::remove_dir_all(shadow.join("skills/mine")).unwrap();
        std::fs::create_dir_all(shadow.join("skills/mine")).unwrap();
        std::fs::write(shadow.join("skills/mine/SKILL.md"), "codex").unwrap();
        std::fs::write(&manifest_path, "not json").unwrap();

        prepare(&real, &root, &[skill("notes", "v1"), skill("mine", "mast")]).unwrap();
        let kept: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["notes"], "the folder Mast wrote is adopted");
        assert_eq!(std::fs::read_to_string(shadow.join("skills/notes/SKILL.md")).unwrap(), "v1");
        assert_eq!(
            std::fs::read_to_string(shadow.join("skills/mine/SKILL.md")).unwrap(),
            "codex",
            "a same-name folder with other content is Codex's and is kept"
        );
        // Tracked again, a later change rewrites it.
        prepare(&real, &root, &[skill("notes", "v2")]).unwrap();
        assert_eq!(std::fs::read_to_string(shadow.join("skills/notes/SKILL.md")).unwrap(), "v2");
    }

    #[test]
    fn user_config_passthrough_codex_folder_holds_skill_matches_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("notes");
        crate::account_home::write_skill(&folder, &skill("notes", "v1")).unwrap();
        assert!(folder_holds_skill(&folder, &skill("notes", "v1")));
        assert!(!folder_holds_skill(&folder, &skill("notes", "v2")), "other content");
        std::fs::write(folder.join("extra.md"), "x").unwrap();
        assert!(!folder_holds_skill(&folder, &skill("notes", "v1")), "an extra file");
        assert!(!folder_holds_skill(&dir.path().join("missing"), &skill("notes", "v1")));
    }

    /// Recovery never restages a folder it adopts: with `skills/` unwritable
    /// (any staging write fails), the matched skill survives unchanged, the
    /// same folder, and is recorded in the rewritten manifest.
    #[test]
    fn user_config_passthrough_codex_a_failed_staging_write_keeps_the_adopted_skill() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let real = home_with(dir.path(), None, true);
        let root = dir.path().join("shadows");
        let shadow = prepare(&real, &root, &[skill("notes", "v1")]).unwrap();
        let skills = shadow.join("skills");
        let target = skills.join("notes");
        let inode = std::fs::metadata(&target).unwrap().ino();
        std::fs::write(shadow.join(SKILLS_MANIFEST), "not json").unwrap();
        std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the mode; the staging failure cannot be forced then.
        let forced = std::fs::write(skills.join(".probe"), "x").is_err();

        let result = deliver_skills(&shadow, &[skill("notes", "v1")]);
        std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o755)).unwrap();
        if forced {
            result.expect("an adopted skill needs no staging write");
        }
        assert_eq!(std::fs::read_to_string(target.join("SKILL.md")).unwrap(), "v1");
        assert_eq!(std::fs::metadata(&target).unwrap().ino(), inode, "the matched folder is not replaced");
        let kept: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(shadow.join(SKILLS_MANIFEST)).unwrap()).unwrap();
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["notes"]);
    }

    /// A same-name folder with a path the skill does not have, or an expected
    /// file far larger than the skill's, is not a match; the oversized file
    /// (sparse, 8 GiB) is read only up to the expected size plus one byte.
    #[test]
    fn user_config_passthrough_codex_folder_holds_skill_rejects_unexpected_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let unexpected = dir.path().join("unexpected");
        crate::account_home::write_skill(&unexpected, &skill("notes", "v1")).unwrap();
        std::fs::create_dir_all(unexpected.join("assets")).unwrap();
        std::fs::write(unexpected.join("assets/big.bin"), "x").unwrap();
        assert!(!folder_holds_skill(&unexpected, &skill("notes", "v1")), "an unexpected path");

        let oversized = dir.path().join("oversized");
        crate::account_home::write_skill(&oversized, &skill("notes", "v1")).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(oversized.join("SKILL.md")).unwrap();
        file.set_len(8 << 30).unwrap();
        drop(file);
        assert!(!folder_holds_skill(&oversized, &skill("notes", "v1")), "an oversized file");

        let executable = dir.path().join("executable");
        let mut script = skill("notes", "v1");
        script.files[0].executable = true;
        crate::account_home::write_skill(&executable, &script).unwrap();
        assert!(folder_holds_skill(&executable, &script));
        assert!(!folder_holds_skill(&executable, &skill("notes", "v1")), "a different executable bit");
    }
}
