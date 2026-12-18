# slopfarm

An OpenAI-compatible LLM gateway in Rust. `README.md` says what it does;
`docs/providers.md` holds what each provider lacks, with sources and live findings;
`docs/decision-models.md` the APIs that could classify requests before routing.

## Commands

This is NixOS: run tools in the dev shell, `nix develop --command sh -c "<command>"`.

- Format: `cargo fmt --all`
- Lint: `cargo clippy --workspace --all-targets --features server -- -D warnings`, and for the
  dashboard's WASM side `cargo clippy -p slopfarm --target wasm32-unknown-unknown --features web -- -D warnings`
- Unused dependencies: `cargo machete`
- Test: `cargo test --workspace --features server`
- See the app with the dashboard: `dx serve -p slopfarm --platform web --args <config.toml>`;
  `cargo run` cannot build the dashboard.
- `nix build` and `nix flake check` (fmt, clippy, unused dependencies, tests, a NixOS VM test)
  build from scratch and take many minutes. Run them only when `flake.nix`, `flake.lock` or
  `nix/` changed; for everything else, cargo and dx build incrementally. Flakes see only
  files git knows: `git add -A` first.

The Stop hook (`.claude/hooks/stop.sh`) runs fmt, clippy, cargo machete and the tests when Rust
files changed, and asks once per set of changes to fit them into the project.

## Where things go

- `types`: the OpenAI wire types. `upstream`: the provider client, and the web client
  for everything else slopfarm fetches; `Dialect` holds what each
  provider lacks, how it spells the API, whether it reports costs and what its models
  answer that most models refuse, `error.rs` tells refusals and inputs too long from other
  errors and finds refusals in answers, `quota.rs` reads the usage limits a provider reports, `offer.rs` what its model list and the
  model's name say about each model, `price.rs` what models cost and the price lists a
  provider publishes for a key,
  `search.rs` the web search of providers that search, some of which serve no models,
  `tape.rs` records what goes over the wire, `reach.rs` which addresses a client may
  connect to, public ones only for consumers' image URLs, `responses.rs` the
  translation of chats to the Responses API and back, which Codex alone speaks, and
  `signin.rs` the sign-in to a ChatGPT account by device code and its refresh. Provider-specific APIs stay in
  `upstream` behind types that are the same for every provider. `downstream`: the API
  consumers call. `core`: the gateway, for every provider alike: routing and fallbacks,
  after a refusal to the abliterated models first, emulation of what providers lack, web
  search for every model (`search.rs`), encrypted reasoning, which goes back only to the
  target that wrote it and counts as the tokens it holds (`blobs.rs`), secret
  hiding, budgets, what requests cost and are expected to cost, with the pace of plans
  (`cost.rs`), and the prices of the models, wherever they come from
  (`cost/prices.rs`), the providers' limits
  (`quota.rs`) and lists (`lists.rs`), what it fetches and keeps, one way (`cache.rs`), cooldowns of
  targets that failed, what the providers' prompt caches likely hold (`prefixes.rs`),
  how many tokens a request takes, the unit routing measures in (`tokens.rs`),
  the benchmarks of Artificial Analysis, DecisionBench's scores of decision models
  (`decisionbench.rs`), models.dev's list of every provider's models and
  prices, mirrored for later use (`directory.rs`), the routing models
  such as `slopfarm/recommended-option`, which the providers' configured roles make, with
  candidates of their own for each role, chats, decisions and the judge (`recommend.rs`), the judge, a decision model that tells refusals in
  a model's own words (`judge.rs`), the journal with each request's
  attempts and, deduplicated and compressed, its bodies (`bodies.rs`), the keys that
  visitors of the farm donate (`donations.rs`), the sign-ins of providers whose key is
  one, kept in the database and refreshed (`signin.rs`), and for OpenTelemetry the instruments
  (`metrics.rs`) and each request's spans and measurements in the terms of the GenAI
  semantic conventions (`trace.rs`).
  `app`: command line, server, logging and the OTLP export (`telemetry.rs`), the Dioxus
  dashboard at `/stats` behind a password, which also starts sign-ins, and the farm page at `/` with its photos (`farm/`)
  and its form for donated keys. `tokenizer`: how many tokens Claude Opus 5 takes for a
  text, which `tokens.rs` counts with; vendored MIT code, whose sources `NOTICE.md` names.
- Data files in `crates/core/src`: `secrets.toml` (secret kinds), `prices.toml` (published
  API prices), `builtin.toml` (the commented default configuration), `refusal_words.txt`
  (the words that hold a stream's text for the judge).
- `grafana/slopfarm.json`: the Grafana dashboard; `crates/core/tests/telemetry.rs` checks
  that it queries only metrics that slopfarm exports.
- The database schema: `crates/core/src/migrations/<n>_<name>.sql`, listed in
  `MIGRATIONS` in `journal.rs`. A change to the schema is a new migration; a pushed one
  never changes.

## Conventions

- Less code is better. Fix root causes. No compatibility shims unless asked.
- Every consumer request that reaches a provider takes one path, `Gateway::generate`:
  permission, routing, budgets, the providers' limits, cooldowns, secret hiding, web
  search, emulation, metering and the journal. New ways to name or pick models (aliases,
  `internal/`, the routing models) change only routing: the targets to try, each with
  what its model lacks and, for a routing model, the effort to send, the
  model's name for answers and the list price its budgets count.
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

- Artificial Analysis with the free key in `artificial-analysis.key`: 100 requests a day, and
  a fetch of the list takes five (the Pro list refuses it, then four pages).
- OpenRouter free models with `openrouter-free.key`, and MiniMax with the M Plan key in
  `minimax-plan.key` (after its 5-hour quota only `MiniMax-M4` answers; send
  `reasoning_effort: "low"`). Not the local Ollama.
- OpenCode Go with `opencode-go.key` and `opencode-go-2.key` (two accounts of one plan).
- Ablitron with `ablitron.key` (a plan: 2 USD per 5 hours at list price). Read `/v1/usage`
  before and after, and stay well inside the window so prepaid credit is never touched.
- OpenLux with `openlux.key` costs real money (about 0.00002 USD per short answer on
  `gpt-6.1-terra`). Read `/api/usage/token/` before and after.
- Entrim with `entrim.key` spends prepaid credit at list prices (about 0.00002 USD per
  short answer on DeepSeek-V4.1-Flash-1017), and the key cannot read its balance; keep
  live tests small.
- Claude in Chrome screenshots may time out; check the dashboard through its DOM instead.

## Maintenance

`/cleanup` reviews the whole codebase with fresh eyes and applies the findings that hold.
