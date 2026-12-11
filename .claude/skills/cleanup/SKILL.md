---
name: cleanup
description: Fresh-eyes cleanup of the whole slopfarm codebase - duplication, dead code, leftovers, workarounds, inconsistent patterns, concerns in the wrong layer, docs that drifted from the code - with every finding verified before it is applied.
disable-model-invocation: true
---

# Clean up slopfarm

Code written turn by turn drifts: helpers get copied, designs leave leftovers, the same
concern gets solved a second way, docs stop matching. Each of these is a broken window
that invites the next. This pass looks at the whole codebase, not at one change.

## 1. Mechanical checks

In the dev shell (`nix develop --command sh -c "..."`):

- `cargo machete` for unused dependencies.
- Lints that the configuration does not enable yet, as leads:
  `cargo clippy --workspace --all-targets --features server -- -W clippy::pedantic -W clippy::nursery -W unreachable_pub`.
  Most of these are noise; look for redundant clones, `async` without `.await`, arguments
  taken by value and not consumed, and `pub` items nothing outside uses.

## 2. Reviewers

Start read-only `general-purpose` agents in parallel, one per area, so each reads its files
fully with fresh eyes:

1. `crates/core/src`: gateway, emulate, meter, cost (with `cost/prices.rs`), budget, images, config.
2. `crates/core/src`: hiding, journal, bodies, secret; and the dashboard in `crates/app`,
   CSS included.
3. `crates/types`, `crates/upstream`, `crates/downstream`.
4. Tests in `crates/*/tests` (shared helpers, overlap, tests that cannot fail) and the docs
   (`README.md`, `docs/`, `crates/core/src/builtin.toml`) against the code.
5. `crates/core/src`: recommend, benchmarks, quota, cooldown, lib.
6. Across all crates, which the others cannot see: the same concern solved one way
   everywhere (cached fetches, locking, errors, time, the dashboard's views), and each
   responsibility in the layer that "Where things go" in `CLAUDE.md` names. This one greps
   for patterns across the workspace instead of reading every file.

Every source file belongs to one of the first five areas; give a new file to the area it
fits. Give each reviewer the context: what slopfarm is, that the owner wants minimal code,
root-cause fixes and no compatibility shims, that comments are short plain sentences. They
must not edit files or run cargo. Ask for at most 15 findings, most valuable first, each
with file:line, the problem, the concrete fix and a confidence, and to say so when an area
is clean instead of padding the list.

## 3. Verify and apply

- Check every finding against the code before acting; reviewers are often wrong about
  what is unused or how something is called.
- Apply what makes the code smaller, clearer or more correct. Skip what adds more than it
  removes, and naming or style preferences. A concern solved two ways is not a
  preference: make it one way, the simpler one.
- Bugs found on the way get a test that fails without the fix.

## 4. Finish

Run fmt, both clippy targets and the tests, and `nix flake check` if `flake.nix`,
`flake.lock` or `nix/` changed. Report what changed, and which findings were rejected
and why.
