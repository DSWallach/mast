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
        .or_else(|| git(&["rev-parse", "HEAD"]))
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
