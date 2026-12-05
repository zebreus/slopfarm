#!/usr/bin/env bash
# Stop hook. When a turn changed the project:
# 1. If Rust sources or manifests changed, formatting, clippy, unused dependencies and
#    the tests must pass; else the turn goes on with their output. They run again after
#    every fix, up to three failures in a row. Cargo builds incrementally, so this takes
#    seconds; `nix flake check`, which builds from scratch, is only for changes to Nix.
# 2. Once per set of changes, one pass that fits them into the rest of the project.
set -euo pipefail

input=$(cat)
active=$(jq -r '.stop_hook_active // false' <<<"$input")
state="${TMPDIR:-/tmp}/slopfarm-stop-$(jq -r '.session_id // "unknown"' <<<"$input")"
mkdir -p "$state"
cd "${CLAUDE_PROJECT_DIR:-$(jq -r '.cwd' <<<"$input")}"

# The working tree: tracked changes and untracked files with their content.
fingerprint=$({
    git diff HEAD
    git ls-files --others --exclude-standard -z | xargs -0 -r sha256sum
} | sha256sum | cut -d' ' -f1)
[ "$fingerprint" = "$(cat "$state/checked" 2>/dev/null)" ] && exit 0

changed=$({
    git diff HEAD --name-only
    git ls-files --others --exclude-standard
})
if grep -qE '\.rs$|Cargo\.(toml|lock)$|rustfmt\.toml$' <<<"$changed"; then
    checks='cargo fmt --all --check && cargo machete --skip-target-dir >/dev/null'
    checks+=' && cargo clippy --workspace --all-targets --features server -q -- -D warnings'
    if grep -q '^crates/app/' <<<"$changed"; then
        checks+=' && cargo clippy -p slopfarm --target wasm32-unknown-unknown --features web -q -- -D warnings'
    fi
    checks+=' && cargo test --workspace --features server -q'
    if ! output=$(nix develop --quiet --command sh -c "$checks" 2>&1); then
        failures=$(($(cat "$state/failures" 2>/dev/null || echo 0) + 1))
        if [ "$failures" -gt 3 ]; then
            rm -f "$state/failures"
            jq -n '{systemMessage: "slopfarm: fmt, clippy, cargo machete or the tests still fail after three tries"}'
            exit 0
        fi
        echo "$failures" >"$state/failures"
        output=$(grep -v 'Git tree .* is dirty' <<<"$output" | tail -c 6000)
        jq -n --arg output "$output" '{decision: "block",
            reason: ("fmt, clippy, cargo machete or the tests fail. Fix the cause, then stop again:\n" + $output)}'
        exit 0
    fi
fi
rm -f "$state/failures"

if [ "$active" != true ] && [ "$fingerprint" != "$(cat "$state/reviewed" 2>/dev/null)" ]; then
    echo "$fingerprint" >"$state/reviewed"
    jq -n '{decision: "block", reason: "Before finishing, fit this turn'"'"'s changes into the whole project. If the work is still under way, for example while background agents run, say so in one line and stop.
- Every layer they touch agrees: the crates, the dashboard (crates/app), journal columns and their migration, config.rs and builtin.toml.
- README.md, builtin.toml and docs/ describe what the code does now.
- Tests cover the new behaviour and would fail without it.
- The touched code and its neighbours are as small as they can be: no duplication, dead code, leftovers or workarounds. Prefer deleting to adding.
- Run nix build or nix flake check only if flake.nix, flake.lock or nix/ changed; to see the dashboard, use dx serve. (fmt, clippy, unused dependencies and the tests are checked for you.)
If all of this already holds, say so in one line and stop."}'
    exit 0
fi
echo "$fingerprint" >"$state/checked"
