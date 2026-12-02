# slopfarm

An OpenAI-compatible LLM gateway. Consumers send requests to one endpoint; slopfarm
passes each request to the provider that the model name selects and passes the answer
back, chunk by chunk as it arrives. A read-only dashboard shows the configuration and
the latest requests.

For now slopfarm is a passthrough. The design leaves room for throttling, rolling
quotas and automatic routing.

## Use

```sh
curl http://127.0.0.1:8484/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model": "ollama/qwen3.5:9b", "stream": true, "messages": [{"role": "user", "content": "Hi!"}]}'
```

- `POST /v1/chat/completions`: chat completions with every feature of the OpenAI API
  (tools, structured output, images, audio, files, log probabilities, reasoning effort,
  predicted output, moderation, prompt caching, and so on), streamed or not.
- `GET /v1/chat/completions` and `GET`, `POST`, `DELETE` below
  `/v1/chat/completions/{id}`: stored chat completions (`"store": true`). slopfarm
  sends a request about a completion to the provider that made it; clients only reach
  their own completions.
- `POST /v1/completions`: legacy text completions, including fill-in-the-middle with
  `suffix`.
- `GET /v1/models` and `GET /v1/models/{model}`: the aliases and the models of every
  provider that the client may use.
- `GET /`: the dashboard.

A model is `<provider>/<model>`, for example `openrouter/openai/gpt-5`, or an alias.
slopfarm changes only the model name. Fields that slopfarm does not know, such as
`top_k`, `provider` or `reasoning`, pass through unchanged in both directions.

To record token usage, slopfarm asks the provider for usage in streams. Consumers get
it the way the OpenAI API promises: in one final chunk without choices, and only if
they asked for it.

Providers support different parts of the API. slopfarm knows the quirks of the common
providers and routers, and gives consumers the whole API anyway: it emulates what a
provider lacks where it can do so exactly (streaming, `n`, stop sequences, the
deprecated functions, image URLs it fetches itself, …), leaves out hints the provider lacks and names them in the
`slopfarm-ignored` header, and refuses the rest with `unsupported_feature`, or tries
the next provider of an alias. [docs/providers.md](docs/providers.md) has the details
and the sources.

The [types](crates/types) cover every property of OpenAI's
[OpenAPI description](https://github.com/openai/openai-openapi). A test parses samples
that [generate.py](crates/types/tests/openapi/generate.py) makes from it, with every
alternative of every union and enumeration, and checks that nothing ends up untyped.

## Configuration

The only command-line argument is the configuration file: `slopfarm [CONFIG]`. Without
one, slopfarm reads the first file of `$XDG_CONFIG_HOME/slopfarm/config.toml` and
`/etc/slopfarm/config.toml`. If neither exists, it uses its
[builtin configuration](crates/core/src/builtin.toml), which uses a local Ollama.
`slopfarm --help` prints it.

```toml
listen = "127.0.0.1:8484"
log = "info"                                # a tracing filter

[database]
keep_days = 90                              # default: keep records forever

[providers.openrouter]
base_url = "https://openrouter.ai/api/v1"
api_key_file = "/run/secrets/openrouter"    # secrets are files, never values
headers = { "X-Title" = "slopfarm" }
timeout = 600                               # seconds for an answer or the start of a stream
idle_timeout = 300                          # seconds a stream may be silent
# secret_headers = { "x-portkey-api-key" = "/run/secrets/portkey" }
# dialect = "openrouter"                    # detected from base_url; see docs/providers.md
# lacks = ["logprobs"]                      # correct what the dialect says it supports
# supports = ["audio_output"]

[providers.ollama]
base_url = "http://127.0.0.1:11434/v1"

[aliases]
fast = "openrouter/google/gemini-3.5-flash"
smart = ["openrouter/openai/gpt-5", "ollama/qwen3.6:35b-a3b"]   # tried in order

# Without clients, the API is open. With clients, each request needs a client's key.
[clients.alice]                             # key created in <state>/keys/alice
[clients.bob]
key_file = "/run/secrets/slopfarm-bob"      # created if it does not exist
models = ["fast", "ollama/*"]               # default: all models
expires = 2027-06-30                        # default: never
```

The state directory is `$STATE_DIRECTORY` under systemd, else `$XDG_STATE_HOME/slopfarm`;
the database and created keys live there by default. Unknown keys in the file are
errors. slopfarm reads key files again within a second when they change, so keys rotate
without a restart; other changes need one.

## When things go wrong

| Situation | What slopfarm does |
| --- | --- |
| A provider is unreachable, overloaded (5xx, 429), too slow, or rejects its key | An alias with several targets tries the next one. The journal records the number of attempts. |
| The consumer's request is wrong (400, 413, 422) | It fails at once; other providers would reject it too. |
| A provider rejects the key because it was rotated | slopfarm reads the key file again and repeats the request once. |
| A provider does not answer within `timeout` | 504 Gateway Timeout. |
| A stream goes silent for `idle_timeout` | An error event ends the stream; status 504 in the journal. Comments such as `: PROCESSING` count as alive. |
| A stream breaks or reports an error in the middle | An error event with the provider's message ends the stream. |
| A provider rate-limits | Its status and `Retry-After` reach the consumer. |
| A provider ignores `"stream": true` | slopfarm turns the whole answer into a one-chunk stream. |
| A consumer disconnects | slopfarm cancels the upstream request and records status 499. |
| A key is unknown or expired, or a model is not allowed | 401 or 403, with an OpenAI-shaped error. |

While a stream waits for its first token, slopfarm sends keep-alive comments every 15
seconds so that proxies keep the connection open.

## Logs and the request journal

Log lines, including one line per request, go to the systemd journal when slopfarm runs
as a service, and to stdout otherwise. In addition, each request leaves a record in a
[turso](https://github.com/tursodatabase/turso) database: client, model, provider,
status, tokens, time to first token, duration, attempts and the provider's completion
ID. Prompts and answers are not stored. The dashboard reads this database. With
`keep_days`, slopfarm deletes older records at start and every hour.

## Architecture

| Crate | Purpose |
| --- | --- |
| [`slopfarm-types`](crates/types) | Lossless wire types of the OpenAI API. Unknown fields go to `extra`, unknown enumeration values to `Other`. |
| [`slopfarm-upstream`](crates/upstream) | Client for OpenAI-compatible endpoints: hyper, rustls, HTTP/2, no Nagle. Streams are `futures::Stream`s, decoded by a WHATWG-compliant SSE state machine. It knows the dialect and capabilities of each provider, refuses what a provider lacks, and brings answers into the OpenAI shape. |
| [`slopfarm-downstream`](crates/downstream) | The consumer-facing HTTP API: a `Service` trait behind axum routes, OpenAI-shaped errors, and an SSE body with keep-alive comments. |
| [`slopfarm-core`](crates/core) | The gateway: configuration, routing, emulation of what providers lack, metering and the request journal. |
| [`slopfarm`](crates/app) | The Dioxus fullstack application: command line, logging, server and dashboard. |

A streamed answer flows through poll-based state machines only, with no tasks or
channels on the way: hyper body → `EventStream` (SSE decoding) → `Metered` (timing,
usage) → `Events` (SSE encoding) → hyper. When a consumer disconnects, hyper drops this
chain, which cancels the upstream request and records status 499. Journal records go
over a channel to a writer task that stores them in batches.

## Develop

```sh
nix develop                                   # Rust with the wasm32 target, dx, binaryen
dx serve -p slopfarm --platform web --args my-config.toml
cargo test --workspace --features slopfarm/server
```

`cargo run` cannot build the dashboard; use `dx`. The `wasm-bindgen` crate is pinned to
the version of the `wasm-bindgen-cli` that the `dx` of nixpkgs uses.

`nix flake check` runs clippy, the tests, and a NixOS VM test of the service. The
tests run the gateway against mock providers that time out, stall, break streams,
rate-limit, rotate keys, refuse, call tools, and ignore the stream flag.

## Deploy

`nix build` produces the server and its web assets, built with `dx bundle`. The NixOS
module runs slopfarm as a hardened service with a dynamic user:

```nix
{
  imports = [ slopfarm.nixosModules.default ];
  services.slopfarm = {
    enable = true;
    credentials.openrouter = "/run/secrets/openrouter";
    settings = {
      listen = "127.0.0.1:8484";
      providers.openrouter = {
        base_url = "https://openrouter.ai/api/v1";
        api_key_file = "/run/credentials/slopfarm.service/openrouter";
      };
    };
  };
}
```

The dashboard has no authentication. Expose slopfarm only behind a reverse proxy that
protects `/` and passes `/v1`. slopfarm disables proxy buffering for streams with
`X-Accel-Buffering: no`.
