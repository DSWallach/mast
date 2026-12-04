#!/usr/bin/env bash
# Exercise the public dry run in an isolated repo with stub workspace metadata.
set -euo pipefail

gate="$(cd "$(dirname "$0")/.." && pwd)/run_release_tests.sh"
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"
git init -q repo
mkdir bin
cat > bin/cargo <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == 'metadata --format-version 1 --no-deps --offline' ]]
printf '{"workspace_root":"%s","packages":[
  {"id":"core","name":"core","manifest_path":"%s/crates/core/Cargo.toml","dependencies":[]},
  {"id":"client","name":"client","manifest_path":"%s/crates/client/Cargo.toml","dependencies":[{"name":"core"}]},
  {"id":"other","name":"other","manifest_path":"%s/crates/other/Cargo.toml","dependencies":[]}
]}\n' "$PWD" "$PWD" "$PWD" "$PWD"
MOCK
chmod +x bin/cargo
export PATH="$fixture/bin:$PATH"
cd repo
mkdir -p crates/{core,client,other} docs
echo original > crates/core/source.rs
touch Cargo.lock
git add .
git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm base
base="$(git rev-parse HEAD)"
touch docs/release.md
git add docs/release.md
git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm docs

expect_selection() {
  local expected="$1" output
  shift
  output="$(bash "$gate" --dry-run "$base" "$@")"
  if ! grep -Fxq "base: $base   selection: $expected" <<<"$output"; then
    printf 'Expected selection %s, got:\n%s\n' "$expected" "$output" >&2
    return 1
  fi
  grep -Fq "ui-driver scenarios: ${scenarios:-0}" <<<"$output"
}

# Untracked leftovers in a shared checkout do not affect a docs-only release.
touch crates/core/leftover.rs
mkdir .config
touch .config/leftover.toml
expect_selection '<none>'
scenarios=1 expect_selection '<none>' --ui-driver-scenarios

echo edited > crates/core/source.rs
expect_selection 'client core'
git add crates/core/source.rs
echo original > crates/core/source.rs
expect_selection 'client core'
git add crates/core/source.rs

# A docs file a crate compiles in (include_str!/include_bytes!) selects that crate and its dependents;
# other docs still select nothing.
mkdir -p docs/kit
echo '{}' > docs/kit/example.json
printf 'const K: &[u8] = include_bytes!(\n    "../../docs/kit/example.json");\n' > crates/core/kit.rs
git add docs/kit/example.json crates/core/kit.rs
git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm kit
base="$(git rev-parse HEAD)"
echo '{"a":1}' > docs/kit/example.json
expect_selection 'client core'
echo edit >> docs/release.md
git checkout -q -- docs/kit/example.json
expect_selection '<none>'
git checkout -q -- docs/release.md

# Renames across crates must cover the source crate and its dependents too.
git mv crates/core/source.rs $'crates/other/source\nrenamed.rs'
git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm rename
expect_selection 'client core other'
echo changed > Cargo.lock
expect_selection all

echo "release selection checks passed"
