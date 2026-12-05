# slopfarm

An OpenAI-compatible LLM gateway in Rust. `README.md` says what it does;
`docs/providers.md` holds what each provider lacks, with sources and live findings.

## Commands

This is NixOS: run tools in the dev shell, `nix develop --command sh -c "<command>"`.

- Format: `cargo fmt --all`
- Lint: `cargo clippy --workspace --all-targets --features server -- -D warnings`, and for the
  dashboard's WASM side `cargo clippy -p slopfarm --target wasm32-unknown-unknown --features web -- -D warnings`
- Unused dependencies: `cargo machete`
- Test: `cargo test --workspace --features server`
- Everything CI would check: `nix flake check` (fmt, clippy, unused dependencies, tests, a NixOS
  VM test). It builds from scratch and takes minutes, so run it before a commit and when
  `flake.nix`, `flake.lock` or `nix/` change, not after every change. Flakes see only files
  git knows: `git add -A` first.
- Release build: `nix build .#default` runs `dx bundle` for the server and the WASM dashboard;
  `cargo run` cannot build the dashboard.

The Stop hook (`.claude/hooks/stop.sh`) runs fmt, clippy, cargo machete and the tests when Rust
files changed, and asks once per set of changes to fit them into the project.

## Where things go

- `types`: the OpenAI wire types. `upstream`: the provider client; `Dialect` holds what each
  provider lacks, how it spells the API and whether it reports costs. `downstream`: the API
  consumers call. `core`: the gateway, for every provider alike: routing and fallbacks,
  emulation of what providers lack, secret hiding, budgets, pricing, the journal. `app`:
  command line, server and the Dioxus dashboard.
- Data files in `crates/core/src`: `secrets.toml` (secret kinds), `prices.toml` (published
  API prices), `builtin.toml` (the commented default configuration).

## Conventions

- Less code is better. Fix root causes. No compatibility shims unless asked.
- A feature is done when it is configured in `config.rs` and `builtin.toml`, shown on the
  dashboard, described in `README.md` and `docs/`, and tested: unit tests next to the code,
  end-to-end tests in `crates/core/tests` against mock providers.
- What a dialect lacks follows the rule in `docs/providers.md` ("When a feature counts as
  lacking"); `crates/core/tests/dialects.rs` checks every dialect against its provider's
  documented rules.
- Comments and docs: short, plain sentences.
- Secrets are files named in the configuration, never values in it. The `*.key` files in the
  repository root are local test keys, excluded in `.git/info/exclude`; never stage them.

## Live tests

- OpenRouter free models with `openrouter-free.key`, and MiniMax with the M Plan key in
  `minimax-plan.key` (after its 5-hour quota only `MiniMax-M4` answers; send
  `reasoning_effort: "low"`). Not the local Ollama.
- Claude in Chrome screenshots may time out; check the dashboard through its DOM instead.

## Maintenance

`/cleanup` reviews the whole codebase with fresh eyes and applies the findings that hold.
