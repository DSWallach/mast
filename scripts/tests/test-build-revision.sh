#!/bin/sh
# Tests that scripts/build-revision.sh stamps a checkout and that every build entry point uses it.
# Run: sh scripts/tests/test-build-revision.sh
set -u

here=$(cd "$(dirname "$0")" && pwd)
root=$here/../..
tmp=$(mktemp -d /tmp/br-test.XXXXXX)
failures=0
trap 'rm -rf "$tmp"; exit "$failures"' EXIT INT TERM

check() {
    if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; failures=1; fi
}

mkdir -p "$tmp/repo/scripts"
cp "$root/scripts/build-revision.sh" "$tmp/repo/scripts/"
git -C "$tmp/repo" init -q
git -C "$tmp/repo" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m one
head=$(git -C "$tmp/repo" rev-parse HEAD)
check "clean tree stamps the full HEAD" "$(sh "$tmp/repo/scripts/build-revision.sh")" "$head"

printf x > "$tmp/repo/tracked"
git -C "$tmp/repo" add tracked
check "a dirty tree appends -dirty" "$(sh "$tmp/repo/scripts/build-revision.sh")" "$head-dirty"

rm -rf "$tmp/repo/.git"
check "outside a checkout the stamp is unknown" "$(sh "$tmp/repo/scripts/build-revision.sh")" "unknown"

for s in package-macos.sh run-macos-dev.sh dev-demo.sh e2e-smoke.sh check-installed-clean.sh remote-cargo.sh run_release_tests.sh; do
    if grep -q "build-revision.sh" "$root/scripts/$s"; then echo "ok   $s stamps its build"; else echo "FAIL $s does not stamp its build"; failures=1; fi
done
for s in package-macos.sh check-installed-clean.sh; do
    if grep -q "unknown" "$root/scripts/$s"; then echo "ok   $s refuses unknown"; else echo "FAIL $s accepts unknown"; failures=1; fi
done
