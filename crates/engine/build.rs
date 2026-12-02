#![allow(clippy::disallowed_methods)] // build script (post-mortem P3)

fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn valid_explicit_revision(value: &str) -> bool {
    !value.is_empty()
        && value != "unknown"
        && value.len() <= 80
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

/// Mirror `scripts/build-revision.sh`: a tree with tracked changes is not its commit. The check runs
/// when this script runs (new commit, branch move or a changed env var). Edits made after that do not
/// re-run it, so the suffix can lag; `scripts/build-revision.sh` is the accurate stamp for releases.
fn stamp_dirty(sha: String) -> String {
    match git(&["status", "--porcelain", "--untracked-files=no"]) {
        Some(_) => format!("{sha}-dirty"),
        None => sha,
    }
}

fn main() {
    // Explicit invocation metadata (such as `scripts/build-revision.sh`, which also
    // marks dirty trees) takes precedence. Inside a Git checkout without the env var,
    // fall back to `git rev-parse HEAD` and watch only Git refs (never source trees,
    // so unrelated UI edits do not rebuild `mast-engine`).
    println!("cargo:rerun-if-env-changed=MAST_USAGE_BUILD_REVISION");
    println!("cargo:rerun-if-changed=build.rs");
    let revision = std::env::var("MAST_USAGE_BUILD_REVISION")
        .ok()
        .filter(|s| valid_explicit_revision(s))
        .or_else(|| git(&["rev-parse", "HEAD"]).map(|sha| stamp_dirty(sha)))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=MAST_USAGE_BUILD_REVISION={revision}");
    for path in ["HEAD", "packed-refs"] {
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", &branch])
    {
        println!("cargo:rerun-if-changed={path}");
    }
}
