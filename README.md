# slopfarm

An OpenAI-compatible LLM gateway. Consumers send requests to one endpoint; slopfarm
passes each request to the provider that the model name selects and passes the answer
back, chunk by chunk as it arrives. On the way it emulates what a provider lacks, hides
secrets from providers and keeps models and providers within rolling budgets and the
limits that providers report. A dashboard at `/stats`, behind a password, signs in to
the accounts of providers whose key is a sign-in, such as Codex with a ChatGPT plan, and
shows the configuration, the budgets, the providers' limits and prices, benchmarks of
models, the secrets it hides with their placeholders, the API keys that visitors of its
farm page donate, what requests cost and the latest requests, with the providers they
went to and their bodies on both sides. For each model, it shows how its tokens split
into new input, cache reads, cache writes and output, and how fast and how reliably it
answered. Its metrics, logs and traces can go to Grafana, or anything else that takes
OpenTelemetry.

## Use

```sh
curl http://127.0.0.1:8484/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model": "internal/ollama/qwen3.5:9b", "stream": true, "messages": [{"role": "user", "content": "Hi!"}]}'
```

- `POST /v1/chat/completions`: chat completions with every feature of the OpenAI API
  (tools, structured output, images, audio, files, log probabilities, reasoning effort,
  predicted output, moderation, prompt caching, and so on), streamed or not.
- `GET /v1/chat/completions`, `GET`, `POST` and `DELETE`
  `/v1/chat/completions/{id}`, and `GET /v1/chat/completions/{id}/messages`: stored
  chat completions (`"store": true`). slopfarm
  sends a request about a completion to the provider that made it; clients only reach
  their own completions. The list needs the `model` parameter, which selects the
  provider, and is refused when clients are configured, since it holds the completions
  of all clients.
- `POST /v1/completions`: legacy text completions, including fill-in-the-middle with
  `suffix`.
- `POST /v1/systemone`: decisions in the shape of TypeSafe's
  [System One](https://docs.typesafe.ai/api/system-one.md). A `state` and named
  `questions` go in, and the answer to each question comes back by its name, as
  probabilities, without generated text. Questions and answers pass through unchanged.
  Only decision models take them, and they take nothing else, such as OpenRouter's
  `perplexity/pplx-decider-v1.3:free` ([which models](docs/providers.md#decisions)).
  The state may be a list of texts and parts, such as `image_url` and `input_audio`, and
  `assets` may hold images; a decision goes only to models that take them. Budgets, the
  providers' limits, cooldowns, secret hiding and the journal apply as to chats; the
  usage is `input_tokens` and `output_tokens`, as System One spells it. A decision whose
  every question the model declined is a refusal: the next target gets it, and where none
  is left, the consumer gets `400` with `code: "content_policy_violation"`. With the
  scores of DecisionBench, the routing model picks a decision model for each decision.
- `GET /v1/models` and `GET /v1/models/{model}`: the routing models, the aliases and the
  models of every provider that the client may use. slopfarm fetches each provider's
  list at start, unless the database kept it, and waits up to 10 seconds for it; then
  again in the background once it is 10 minutes old. The database keeps it as fetched
  last. Requests never wait for a list: they go by the one that came last. Each entry
  names the input that slopfarm passes on to the model as OpenRouter's list does, in
  `architecture.input_modalities`: `text`, and `image`, `audio` and `file` where the
  model takes them. An alias or a routing model takes what some of its models take; a
  routing model, for a client with a budget, what some of those take whose cost the
  budget can count. A provider's model keeps what the provider lists, with
  `context_length` where the list states the context in another way, such as OpenCode
  Go's, or the configuration states it.
- `GET /v1/quotas`: what the client's key may still use: the key's name and expiry, and
  each limit of the key and of every model it may use that has one. A limit tells its
  window, how much of it is used, whether it is used up and in how many seconds more of
  it is free, or a used-up budget takes requests again; a budget also its amount and
  what is left of it to spend, in USD, nothing while it is used up. A model with one
  target, such as `internal/<provider>/<model>` or an alias of one model, shows that target's budgets and the limits that its provider reports as its
  own. Clients see no other limits of providers, and no patterns of budgets.
- `GET /stats`: the dashboard. It asks for the password in `password_file`, by default
  `password` in the state directory, which slopfarm creates with a random password; any
  user name will do. The data and code that the dashboard loads ask for it too. Lists
  that grow, such as the secrets, the benchmarks, the candidates of a routing model and
  the requests, show their first 10 rows until a click shows all.
- `GET /`: a farm page in German, a bit of satire about organically harvested tokens, with
  its photos below `/farm/`. It shows no data. A click on a token that grows in its field
  picks it: it flies into a basket below the header, which counts the harvest and its
  market value, and another token grows in its place. At its bottom, visitors can donate API
  keys, for inference, web search or anything else, each with the URL where it works and
  notes.
- `POST /donate`: what the farm's form sends, URL-encoded: `key`, `url` and `notes`, each
  at most 10,000 characters. slopfarm keeps the key in its database, where the dashboard
  lists it, and sends the donor back to the farm's thanks. Past 100 keys in 24 hours it
  refuses more, so that no one can fill the disk.

A model is a routing model, such as `slopfarm/recommended-option`, which picks a model
for each request (see below), an alias, or `internal/<provider>/<model>`, for example
`internal/openrouter/openai/gpt-5`, which goes straight to the provider. Consumers never
name a provider's model without `internal/`; the configuration does, in aliases, budgets
and prices. Without clients, the API is open and every name works. With clients, a
client may use the names that its `models` patterns match, and without `models` only the
routing models, `slopfarm/*`. A list that should keep the routing models names
`slopfarm/*` too. Only an internal client may use the `internal/` names, every one of
them.
Every request that reaches a provider takes the same path:
secret hiding, emulation, budgets, the providers' limits, cooldowns and the journal.
Fields that slopfarm does not know, such as `top_k`, `provider` or `reasoning`, pass
through unchanged in both directions.

Encrypted reasoning is the exception: blobs in `reasoning_details` with
`type: "reasoning.encrypted"`, which models such as Meta's Muse answer in place of their
reasoning. Only the target that wrote a blob reads it; others refuse the request or
ignore the blob ([encrypted reasoning](docs/providers.md#encrypted-reasoning)). So
slopfarm notes each blob that it delivers, by the SHA-256 hash of its data, with the
target that wrote it and the reasoning tokens that the provider reported for it, and
sends a blob back to that target alone. It leaves out the others, also those it did not
deliver. A blob counts as the tokens it holds, and one that slopfarm did not deliver as a
token for every 10 characters, so that a conversation counts the same in every turn,
wherever it goes. The journal keeps the blobs with their records, for after a restart.

The agents read no input modalities from the model list of a provider of their own, such
as slopfarm. opencode sends images to every model unless the model's `modalities.input`
in `opencode.json` leaves out `image`. Hermes sends them to a model only with
`supports_vision: true` for it in its configuration, and otherwise has its auxiliary vision
model describe them; it reads `context_length`. Pi sends them only to a model whose
`input` in `models.json` names `image`.

To record token usage, slopfarm asks the provider for usage in streams. Consumers get
it the way the OpenAI API promises: in one final chunk without choices, and only if
they asked for it.

Providers support different parts of the API. slopfarm knows the quirks of the common
providers and routers, and gives consumers the whole API anyway. It emulates what a
provider lacks where it can do so exactly: streaming, `n`, stop sequences, the
deprecated functions, image URLs that it fetches itself (only from public addresses
and from the private networks of `image_networks`, by default dn42's), and more. It
leaves out hints the provider lacks and names them in the `slopfarm-ignored` header. It
refuses the rest with `unsupported_feature`; an alias tries only the targets that can
serve a request. A
model may lack more than its provider, such as images, audio or files. The model lists
of OpenRouter, OpenCode, Vercel, Requesty and Mistral say what each model takes; for
other models, the configuration says it. slopfarm sends such input only to models that
take it, whatever name the consumer uses. For `n`, it sends copies of the request, each
with its own seed if the request has one; when one fails, the copies that answered still
count against budgets, for the target they went to.
[docs/providers.md](docs/providers.md) has the details and the sources.

Where a provider searches the web, slopfarm searches for requests with
`web_search_options` itself, for every model: Exa, Tavily and Firecrawl, which serve no
models, and MiniMax's plans. Each key is a provider of its own, such as
`[providers.tavily-2]`, with its own credits. Searches cost nothing on their free plans
and count against no budget, while models that search on their own, such as
OpenRouter's, bill for it. Exa reports what each search costs but not what is left of
its 10 USD of the month, so slopfarm counts what its searches cost this month, also
across restarts, and shows that as Exa's window `month`. slopfarm searches for
the last user message, with its secrets hidden and cut to 400 characters, and finds 3, 5
or 10 pages for a `search_context_size` of `low`, `medium` (the default) or `high`. It
adds what it found at the end of the prompt, after what a provider may have cached: to
the last user message, or as a user message after the others. The model cites the pages
it uses as markdown links; answers carry no `annotations`. slopfarm tries the providers
in a random order for each search, so that the searches spread over them, and the next
if one fails. Like the target of a model, a provider's search, `<provider>/search`, is
left out while one of its limits is used up, and goes last while it cools down after
failing, tried only if it cools down soonest. When no provider can
search, the request gets 503 with `code: "web_search_unavailable"`, and a `Retry-After`
where slopfarm knows when one can again. Without a provider that searches, web search
goes only to models that search on their own. For a routing model, only the providers
that name it in the role `search` search.

slopfarm hides the secrets in requests from providers. It finds API keys, tokens,
private keys and passwords of over 200 kinds: AWS, Azure, Google (also its OAuth codes
and tokens), Anthropic, OpenAI, OpenRouter, GitHub, GitLab, Slack, Stripe, Hugging Face,
Vault, Databricks, Grafana, Sentry, npm, PyPI, JWTs, PEM private keys, passwords and
OAuth authorization codes in URLs, `.env` files and shell variables, `.netrc`,
`curl -u`, `mysql -p`, `--password` and `--token` flags, JSON or YAML settings, headers
such as `X-API-Key`, bearer tokens and more. The
list is [crates/core/src/secrets.toml](crates/core/src/secrets.toml), which includes the
rules of [gitleaks](https://github.com/gitleaks/gitleaks) (MIT license). JSON text, such
as the arguments of a tool call, is read with its escapes undone, so the secrets of a
`.env` or settings file that a tool call writes are found as in the file.

Most kinds find a secret by its shape, such as `ghp_` and 36 letters and digits. Others
find it by the words around it, such as `DB_PASSWORD=` or `postgres://app:…@`. Once
found, a secret is hidden wherever it appears, in the same request and in later ones,
also where nothing around it tells that it is one: the model often repeats a secret that
it read, in its answer or in a command. A secret has at least 8 characters outside its
words: the parts between `_`, `-`, `.`, `/` and `:` in one case or camelCase, each maybe
with a number of up to 4 digits, such as `new`, `API`, `hashedPassword` or `v2`. Shorter
values, such as `dev` in `postgres://app:dev@db`, stay, since their placeholders would
be in ordinary words. So do words and names, such as `password` in
`http://user:password@proxy`, `new_password` or the CSS class
`module__T19VSG__variable`: hidden, they would change wherever they appear, also in the
descriptions of tools. What the database remembers that is no
secret by the rules of the kind that found it, slopfarm forgets at start; every secret
keeps its placeholder.

Keys of providers that the list does not name are found by their shape: a prefix of
lowercase words that each end in `_` or `-`, the first of two letters at least, such as
`sk_` or `dfsa_sk_`, then random
letters and digits: at least 20 in a row, or runs that `-` or `_` split, with shorter
runs between them, of at least 12 and 6 letters and digits, or three of 6. Names of
words, maybe numbered, numbers and UUIDs, such as `user-<uuid>-v2`, are no keys. Nor
are MCP tool names, `mcp__<server>__<tool>`, OpenCode's ids of sessions, messages and
parts, such as `ses_…`, ids that start with a time in milliseconds, such as Vercel's
`fra1::crxqz-1765400000000-<hex>`, ids after `id`, also in escaped JSON, such as
`"id": "call_…"`, `data-dpl-id=\"dpl_…` or `<tool-use-id>toolu_…`, hashes named by their algorithm, such as `sha256-<hash>`,
names that start with `tmp` or `temp`, such as `tmp_<random>`, names in paths, after a
`/` or `\`, and names of files and hosts, before a `.` and a letter or digit, such as
the hash in `pack-<hash>.pack`. A name without any of these, such as `cache-<hash>`,
looks like a key and is hidden. Elsewhere an API id such as `call_…` looks the same: in text it is hidden too and put back like a key, and the
dashboard lists it as `prefixed_key`. Such a key right before a `/`, `+` or `=`, as in
a URL path, is not found there, since it looks like base64 data. A password or token
that holds such a key and more, as in `DB_PASSWORD=pw_<key>!<more>`, is hidden as one
secret. Fields named
`name`, `id`, `url`, `data`, `file_data` or `data_base64` (the images of decisions), or
ending in `_id`, are not searched, nor
base64 data URLs, the property names that a JSON schema requires, its `$ref` and its
`pattern`. They hold names, ids, URLs of images and data, which the provider must find
or fetch as they are. The rest of a schema, such as descriptions and defaults, is
searched.

slopfarm replaces each secret by a placeholder of the same format. The part that
identifies the kind, such as `ghp_`, `AKIA` or `sk-ant-api03-`, stays, and so does a
marker inside it, such as `T3BlbkFJ` in OpenAI keys. The words that start a secret stay
too, up to a third of it, such as `online_` in `online_<random>` or `Mc_` in a
password: they may be a prefix that a program checks. A key whose kind names an alphabet
keeps none, since it is random from its first character. The rest comes from the secret
through HMAC-SHA256, so a secret gets the same placeholder in every request and
context, and prompt caching keeps working. That includes JSON text, which spells a line
break, quote or backslash with an escape, as for a PEM private key in the arguments of
a tool call. The characters come from the alphabet that the kind names, such as URL-safe
base64 for OpenAI keys. Otherwise a digit stays a digit and a letter a letter of the same
case, from those that every alphabet of keys the secret fits has: hex, base32, bech32,
base58 and base62. So the placeholder of an age key has no `B`, `I`, `O` or `1`
either. The secret's own letters are not used, since a short secret would give them
away. The model works with the placeholder as with a real key.
slopfarm puts the secret back into the answer: into text, tool call arguments and
streams, in either spelling, also when a placeholder is split over chunks.
The database keeps the replacements and the key of the hash, and only its owner can
read it. The dashboard lists each secret with its placeholder, its kind and when it was
first hidden. Turn hiding off with `hide_secrets = false`.

Some secrets still reach a provider: those that no kind finds and that were not found
before. Such are values that read like code, a name or a placeholder, since source code
and examples are full of them: `password: getPassword()`, `API_KEY =
os.path.expanduser(…)`, `password: Password123`, values with `xxxx`, `placeholder`,
`your_` or `your-`, such as `your-api-key-here`, and passwords in URLs with braces or
angle brackets, as in `postgres://{user}:{password}@{host}`. In shells and `.env`
files, an unquoted value with brackets, commas, semicolons, `&`, `|`, `<` or `>` reads
like code: a password with one of them is found only when quoted. Keys of unnamed
providers whose random part `-` or `_` splits into short runs reach a provider too: about
one in a thousand of base64url keys of 32 to 64 characters.

The [types](crates/types) cover every property of OpenAI's
[OpenAPI description](https://github.com/openai/openai-openapi). A test parses samples
that [generate.py](crates/types/tests/openapi/generate.py) makes from it, with every
alternative of every union and enumeration, and checks that nothing ends up untyped.

## Configuration

slopfarm takes the configuration file as its argument: `slopfarm [CONFIG]`. Without
one, it reads the first file of `$XDG_CONFIG_HOME/slopfarm/config.toml` and
`/etc/slopfarm/config.toml`. If neither exists, it uses its
[builtin configuration](crates/core/src/builtin.toml), which uses a local Ollama.
`slopfarm --help` prints it. `slopfarm --check CONFIG` checks a file without reading or
creating the files it names. Durations are a whole number and a unit, `s`, `m`, `h` or
`d`, such as `"30s"`, `"10m"`, `"1h"` or `"7d"`, budget windows among them.

```toml
listen = "127.0.0.1:8484"
log = "info"                                # a tracing filter
otlp = "http://127.0.0.1:4318"              # metrics, logs, traces over OTLP; default: none
password_file = "/run/secrets/slopfarm"     # of the dashboard; default: created
image_networks = ["172.20.0.0/14"]          # private networks to fetch images from; default: dn42's

[database]
path = "/var/lib/slopfarm/slopfarm.db"      # default: slopfarm.db in the state directory
keep = "90d"                                # default: keep records forever

[providers.openrouter]
base_url = "https://openrouter.ai/api/v1"
api_key_file = "/run/secrets/openrouter"    # secrets are files, never values
headers = { "X-Title" = "slopfarm" }
timeout = "10m"                             # for an answer or the start of a stream
idle_timeout = "5m"                         # that a stream may be silent
# secret_headers = { "x-portkey-api-key" = "/run/secrets/portkey" }
# dialect = "openrouter"                    # detected from base_url; see docs/providers.md
# lacks = ["logprobs"]                      # correct what the dialect says it supports
# supports = ["audio_output"]
# routing_models = {}                       # default: every role in slopfarm/recommended-option
# routing_models = { "slopfarm/walled-garden" = ["chats", "search"] }  # roles in a routing model
# What all its models answer that most models refuse; a model in `models` takes it too:
# uncensored = ["abliterated", "nsfw", "cyber"]
# What a model lacks beyond the provider, and the tokens of input it takes, where the
# provider's model list does not say, and how long its prompt cache keeps a prompt:
# models = { "some/model" = { lacks = ["images"], context = 128_000, cache_life = "30m" } }

[providers.minimax]
base_url = "https://api.minimax.io/v1"
api_key_file = "/run/secrets/minimax-plan"  # an M Plan subscription key
plan_price = 55                             # USD a month; counts requests at their share
models = { "MiniMax-M4" = { context = 1_000_000 } }  # its list states no contexts

# Two accounts of OpenCode Go, each a provider of its own.
[providers.go-1]
base_url = "https://opencode.ai/inference/go/openai/v1"
api_key_file = "/run/secrets/opencode-go-1"
[providers.go-2]
base_url = "https://opencode.ai/inference/go/openai/v1"
api_key_file = "/run/secrets/opencode-go-2"

# A ChatGPT plan through Codex: sign in on the dashboard; the database keeps the sign-in.
[providers.codex]
base_url = "https://chatgpt.com/backend-api/codex"
plan_price = 500  # Pro; slopfarm learns what its requests use of the plan

# Paid by use; slow to the first token and billed for requests given up on.
[providers.openlux]
base_url = "https://api.openlux.ai/v1"
api_key_file = "/run/secrets/openlux"
routing_models = {}                         # in no routing model

# Web search without models, on free plans; MiniMax's plan searches too.
[providers.tavily]
base_url = "https://api.tavily.com"
api_key_file = "/run/secrets/tavily"
[providers.firecrawl]
base_url = "https://api.firecrawl.dev/v2"
api_key_file = "/run/secrets/firecrawl"
[providers.exa]
base_url = "https://api.exa.ai"
api_key_file = "/run/secrets/exa"

[providers.ollama]
base_url = "http://127.0.0.1:11434/v1"

[aliases]
fast = "openrouter/google/gemini-3.5-flash"
smart = ["openrouter/openai/gpt-5", "ollama/qwen3.6:35b-a3b"]   # tried in order
"go/*" = ["go-1/*", "go-2/*"]     # go/kimi-k3: go-1/kimi-k3, else go-2/kimi-k3

# Without clients, the API is open. With clients, each request needs a client's key.
[clients.alice]                             # key created in <state>/keys/alice
# alice may use the routing models alone, which need [artificial_analysis] (below).
[clients.bob]
key_file = "/run/secrets/slopfarm-bob"      # created if it does not exist
models = ["fast", "go/*"]                   # default: the routing models, slopfarm/*
expires = 2027-06-30                        # default: never
[clients.me]
internal = true                             # also internal/<provider>/<model>

# USD per million tokens; OpenRouter, Requesty and OpenCode report the cost themselves.
[prices]
"ollama/*" = { input = 0, output = 0 }

# The most requests may cost within rolling windows, in USD: for the models as
# consumers request them, for the provider's model that answers, and for the clients.
[budgets]
free_again = 0.2  # a used-up window waits until a fifth of it is free; 0.1 if not set

[budgets.downstream]
smart = { "1m" = 1, "10m" = 5 }
"go/*" = { "1d" = 20 }                      # shared by all models that match
fast = { "1m" = 0.5, chars_per_second = 40 }  # past it: slow down instead of refusing

[budgets.upstream]
# OpenCode Go's own limits, for each account.
"go-1/*" = { "5h" = 2, "7d" = 5, "30d" = 10 }
"go-2/*" = { "5h" = 2, "7d" = 5, "30d" = 10 }
"openlux/*" = { "1d" = 1 }                  # at most 1 USD a day

[budgets.clients]
alice = { "5h" = 2.5, "7d" = 5, "30d" = 10 }  # what alice's key may spend
```

An alias with a `*` stands for every model that matches it, and the `*` of its targets
for what matched; the most specific alias counts. That puts several accounts of one
provider behind one name: each account is a provider with its own key and upstream
budget, and a request for `go/kimi-k3` goes to the first account that has budget left
and answers. `/v1/models` lists such an alias with the models of its first target.

Budgets come in three layers. A downstream budget limits the models as consumers request
them: an alias, a routing model or an `internal/<provider>/<model>`, which counts as its
`<provider>/<model>` too. An upstream budget limits the
`<provider>/<model>` that answers, whatever the consumer requested, such as to keep to
a provider's own limits: past it, an alias tries its next target, and a request for
that model alone is refused. A client budget limits what a client's key may spend,
whatever models it requests, such as for a key given to someone else: it counts what a
downstream budget of the model would, and past it, the client's requests are refused.
A pattern names the models or clients that share a budget:
alternatives separated by `|`, in which `*` stands for any text, such as `go/*`,
`*/kimi-*` or `fast|smart`; `*` alone is every model. Prices and the `models` of
clients take the same patterns.

Every budget that matches a request counts. A request goes ahead while no window (`30s`,
`1m`, `10m`, `1h`, `1d`, …) is used up. Its cost counts once the provider answered,
against every layer: the cost that OpenRouter, Requesty or OpenCode report, else its
tokens at the model's price, at the model's share of the plan on OpenCode Go and a
MiniMax plan. A cost in the answers of other providers, such as one that
a relay passes on from its own provider, does not count. A request that OpenCode Go's
subscription covers costs its share of the 10 USD a month, so the upstream budgets above
keep each account to Go's limits of a fifth of the month's allowance per 5 hours and
half of it per week, also for aliases that end up at Go.

A price under `[prices]` counts first, by the longest pattern that matches, else the
price that the provider publishes, else the one in its model list (OpenRouter's,
OpenCode's and Entrim's). OpenLux publishes the prices for a key: slopfarm
fetches them at start, waiting up to 10 seconds for them, and again every 10 minutes
while OpenLux is used, and counts each model at the dearest of the
key's groups that serve it (see [docs/providers.md](docs/providers.md)). The database
keeps the list as it was fetched last, so that after a restart the prices count at
once. For
[MiniMax, Ablitron and Codex](crates/core/src/prices.toml), slopfarm knows them. A provider's
`cost_multiplier` scales both kinds of cost, `estimated` from prices and `reported` by
the provider. For example, it counts a subscription key at a fraction of the API price,
or not at all with `0`. A request that a budget counts, through a provider that neither
reports costs nor has a price, is refused. A target whose provider publishes prices for
its key, but none for the model or none yet, is skipped like one past its budget: an
alias tries its next target, and a request for that target alone is refused.

With `[models_dev]`, slopfarm mirrors the list of every provider's models with their
prices that [models.dev](https://models.dev/) publishes: 10,066 models of 329 providers,
9,638 of them priced, on 2026-12-10. It is for later use, such as to tell which providers
serve a model and at what list price; nothing routes by it yet. slopfarm fetches it when
the dashboard shows it, at most every 10 minutes, packed with zstd (0.6 MB rather than
7 MB), and the database keeps what it uses of it, about 2 MB, as fetched last; a failed
fetch keeps it and is tried again after a minute. The dashboard's prices card shows how
much it lists.

```toml
[models_dev]
url = "https://models.dev/api.json"         # default
```

A provider paid by use can bill more than slopfarm counts: OpenLux bills requests that
slopfarm gave up on at `timeout`, and starts to answer only after the model thought, up
to minutes later on its cheapest groups. Keep the long default timeouts for such a
provider, and give it an upstream budget and, in its own console, a daily limit for the
key.

Past a limit, requests get `429` with `code: "budget_exceeded"` and a `Retry-After` for
when the window takes requests again. A window that is used up stays so until a tenth of
it is free again, as its oldest spending ages out, so that a consumer who waits gets
more than one request through; `free_again` under `[budgets]` sets another share for
downstream and client budgets. An upstream budget takes requests again once any money is
free. The message names the budget as one of the key or of the model requested, never by
its pattern. A downstream budget with `chars_per_second` throttles instead: requests
wait in line and are answered one at a time, their text (content, reasoning and tool
call arguments) no faster than that pace, streamed or whole, until no window is used up.
slopfarm still reads the provider's answer at full speed, so the provider never waits. A
token is about four characters of English.

Requests under way when a budget runs out still finish, so a budget can be exceeded by
what they cost. Costs are kept in the journal, so budgets survive restarts. The
dashboard shows the budgets, when a used-up window takes requests again, the prices that
apply and the multipliers.

Clients see what is left of their limits at `/v1/quotas`, and each answer tells what is
left of those that its request counts against in the `RateLimit-Policy` and `RateLimit`
headers of the IETF's
[draft 12](https://datatracker.ietf.org/doc/draft-ietf-httpapi-ratelimit-headers/): one
policy for each limit, named by what it limits and its window, such as `"key 5h"` or
`"model 1m"`. Budgets count in millionths of a USD (`qu="usd-micros"`) and the
providers' windows in percent (`qu="percent"`), units that the draft does not register.
A streamed answer's headers leave out what it costs, which is not known yet.

Some providers report the usage limits of their keys: OpenCode Go its 5-hour, weekly and
monthly allowance, MiniMax, Ablitron and Codex the windows of a plan, OpenRouter the key's
budget and its free-model requests per day, and OpenLux what the key spent, of its limit
if it has one. slopfarm reads them at start, waiting up to 10 seconds for them, then at
most once a minute, and again after a provider refused a request, so they also count
what was used outside slopfarm. A limit counts as used up whole once the provider says
it is, whatever share of it the provider reports used. Requests never wait for them. A
target whose provider reports its limit for the model used up is skipped like one past
its budget; a request for that model alone gets `429` with `code: "quota_exceeded"` and
a `Retry-After` for when the limit resets; its message names the limit as one of the
model requested, not of the provider. That keeps most requests to Ablitron on its plan,
which would pay them from prepaid credit past a limit;
[Ablitron](docs/providers.md#ablitron--docs-pricing-pro-core) says when credit may still
pay. A plan's windows do not limit the models that the provider's list prices at nothing,
since OpenCode Go serves its free models past its limits. The dashboard shows each
provider's limits, and for OpenCode Go what they leave of
each model: the share of the month that the tightest window leaves, times the model's
monthly limit, in USD at API prices.

MiniMax publishes no allowance for its plans, where OpenCode Go's model list states it,
so a MiniMax plan needs `plan_price`, what it costs a month, rather than `plan = true`.
A request counts at the share of the plan that its model took when seen live, per USD of
its API price: 0.45 for MiniMax-M4 and 0.097 for MiniMax-M3.1-Flash. The week holds 0.23
of the plan's price, a week's share of a month, and the 5 hours a tenth of that. With
these sizes, the dashboard shows what the windows leave of each model, as for OpenCode
Go.

Codex publishes no allowance either, and slopfarm knows no shares of its models. With
`plan_price`, the longest window of the plan holds its part of the price, a week 0.23 of
it, and slopfarm learns one share for every model: around its own requests it reads the
windows before and after, and divides what the window went down by, in USD of the plan,
by what the requests cost at API prices. The share begins at 0.021, as measured on
slopfarm.de: a point of a week of Pro 500, 1.15 USD of the plan, took 53 to 55 USD at API
prices in December 2026. A hundredth of a month of the plan counts as used at that share before
slopfarm saw any use, so the share moves from the estimate to what the window shows as
it shows more. ChatGPT and Codex share the plan's allowance: what other devices use of
it while slopfarm's requests run counts as slopfarm's, and makes the share higher. The
database keeps what slopfarm learned.
Budgets and routing count Codex's requests at that share, and the dashboard shows it,
with what the window leaves of each model. Without `plan_price`, Codex counts at API
prices.

The shares were seen on Explore, for 55 USD a month. Per USD, Go gives a sixth less use,
and Build and Scale about 5% more; and MiniMax can change them. So slopfarm checks the
shares against its own requests. It reads the windows when a request to the plan begins,
and again 0.5 s after the last request that ran with it ended. The points that each
window went down by in between are the points seen; the points expected are what the
requests cost at API prices, times the shares, over what the window holds. A window's
points seen go to the models it limits, by what each was expected to use. The windows
report whole percents, so one request seldom moves a point, but over many requests the
points seen add up to those expected while the shares hold. The dashboard shows both
since slopfarm started, and marks a model whose points seen differ from those expected
by more than a point, by more than a quarter, and by more than chance explains: twice
the square root of the points expected. Grafana shows their ratio. Requests with the
same key outside slopfarm count too, but only while slopfarm's requests run.

A target that fails in a way the next request would likely repeat, such as a free model
whose pool is rate-limited or a model that is gone, cools down until the provider's
`Retry-After`, else for 10 minutes, twice as long with each failure in a row, and never
longer than 3 hours, since things change upstream. Aliases and the routing models skip
it meanwhile, except the one of their targets that cools down soonest, which they try
last. An answer ends the cooldown; a stream counts when it ends, so one that fails
midway cools its target down too. A target that timed out, by slopfarm's `timeout` or
`idle_timeout` or by a gateway's, as a 504 or 524, cools down only when it fails again:
it may have been slow once, and likely holds the prompt in its cache. An alias or a
routing model tries it once more first, and so does the next request. A request for the
target alone is still tried. This covers what providers do not report, and overrides what
they report for that target alone while it lasts. The dashboard lists the targets that
cool down.

With an API key of [Artificial Analysis](https://artificialanalysis.ai/) under
`[artificial_analysis]`, the dashboard shows its benchmarks: each model's Intelligence
Index, and the cost and time of one task of the index (the time needs a Pro key). slopfarm
fetches the list at most every 10 minutes, and no more often than the key's daily quota
allows with a fifth to spare: about every 72 minutes for a free key, whose quota is 100
requests a day, while the list has four pages (777 models on 2026-12-06). The database
keeps when the next fetch is due, so that a restart does not fetch sooner, and every model
ever listed with each value from when it changed. When Artificial Analysis rescales its
index, or a model drops
out of the list, the values stay comparable: each change is measured on the models listed
before and after it, as the median ratio of new to old values, and a model that is no
longer listed keeps its last value times the ratios of every change since.

```toml
[artificial_analysis]
api_key_file = "/run/secrets/artificial-analysis"
base_url = "https://artificialanalysis.ai/api/v2"  # default
```

With the benchmarks, slopfarm also offers routing models, such as
`slopfarm/recommended-option`. A routing model is any name below `slopfarm/` that a
provider of models names in `routing_models`, each with its roles there: `chats`,
`decisions`, `judge` and `search`. Every provider takes every role in
`slopfarm/recommended-option` by default; `routing_models = {}` keeps a provider out of
all, such as one paid by use that only aliases should reach. Without a provider that
names it, a routing model does not exist. Its requests go only to the providers that name
it, each in its roles: its chats to the chat models of those in `chats`, of the models that
Artificial Analysis scores at least the `floor` of `chats` under `[recommended_option]`,
29 by default, in its Intelligence Index at their best setting, and that take 350,000
tokens of input, as their provider's model list or the configuration says (`context`);
its decisions to those in `decisions` and the judge's decisions of its answers to those
in `judge` (see below); its web searches to those in `search`, and without one it takes
no web search. Routing models differ only in their providers, so a second one, such as
one of the providers trusted to keep no data, takes nothing but its name in theirs:

```toml
[providers.codex-personal]
base_url = "https://chatgpt.com/backend-api/codex"
routing_models = { "slopfarm/walled-garden" = ["chats"] }
[providers.openrouter-zdr]  # a key that reaches only endpoints that keep no data
base_url = "https://openrouter.ai/api/v1"
api_key_file = "/run/secrets/openrouter-zdr"
routing_models = { "slopfarm/walled-garden" = ["judge"] }
[providers.exa]
base_url = "https://api.exa.ai"
api_key_file = "/run/secrets/exa"
routing_models = { "slopfarm/recommended-option" = ["search"], "slopfarm/walled-garden" = ["search"] }
```

slopfarm's own journal keeps the requests of every routing model alike.

With the scores of [DecisionBench](https://www.decisionbench.lol/) under
`[decision_bench]`, a routing model takes decisions at `/v1/systemone` too, and judges its
answers where a `[judge]` is configured. They go to the decision models of its providers
in `decisions` or `judge`: the models that take decisions and no chats, of
those that DecisionBench scores at least the `floor` of `decisions` under
`[recommended_option]`, 60 by default, and whose context
their provider's model list or the configuration states. DecisionBench gives every
decision model of OpenRouter the same seven benchmarks, such as following written rules,
weighing risk and reading long documents, and each model an overall score from 0 to 100:
on each benchmark the best model scores 100 and the worst 0. Its data is under CC BY 4.0.
It names the models by OpenRouter's IDs; a model counts by its name without the vendor,
as for Artificial Analysis, so that `perplexity/pplx-decider-v1.3:free` has the score of
`perplexity/pplx-decider-v1.3`. A model that it scores on some benchmarks only counts as
unscored. slopfarm fetches the list at most every hour, and the database keeps it as
fetched last. A pick among the decision models goes by score and cost as for chats, with
5 points worth twice the cost. Most decision models list no price
of cached input, which then is that of input, and none of output. A free one counts
against budgets at the least price that a provider asks for the same model, such as
`perplexity/pplx-decider-v1.3:free` at that of `perplexity/pplx-decider-v1.3`. A decision
takes at most 100,000 tokens of input, as slopfarm counts them, and goes only to the
models that take its tokens, its images and its audio; one that the model declined,
every question of it, goes to the next. The answer names the model the same at every
provider, such as `pplx-decider-v1-3`, and its usage counts the routing model's tokens of
the request, with no output tokens, since the answers hold no text. The model list says
that the routing model answers `text` and `decisions` in `architecture.output_modalities`;
its `input_modalities` and `context_length` are those of chats, and
`decision_context_length`, a field of slopfarm's own, is the most tokens that a decision
may take: 100,000, or less if no decision model takes as many.

```toml
[decision_bench]
url = "https://www.decisionbench.lol/leaderboard.json"  # default
```

When a provider refuses a request, by a content filter or a policy, in an error or in its
answer, the routing model picks again among its abliterated candidates and tries them first,
then the others; an alias tries its abliterated targets first, in its order. A refusal
cools no target down. The routing model keeps the conversation on the model that answered
for three turns of the user, the refused one included (see the prompt caches below). [What a model answers](docs/providers.md#what-a-model-answers)
says what marks a model `abliterated`, `nsfw` or `cyber`; `nsfw` and `cyber` change no
routing yet. [Refusals](docs/providers.md#refusals) says how slopfarm tells refusals
from other errors and finds them in answers.

A consumer gets one answer, which one or more targets may write. A stream passes on
reasoning as it comes, and text once it can no longer turn out a refusal: once it says
more than a canned refusal begins with, and with a judge, once it holds more than 4,000
characters or a tool call begins; past those 4,000, as it comes, but from a refusal word
on, which waits for the judge (see below). Tool calls, the finish and the usage wait for the end
of the answer and its checks. When a target fails or refuses, the next one answers in
the same stream: the consumer sees only its answer if it got none of the failed one's
text, else that answer after a blank line. Once every target refused, the consumer gets
the last refusal as an ordinary answer that stops, in the model's words or the
provider's, and the journal keeps the refusal's code, `content_policy_violation`: a
refusal never reaches a consumer as an error.

Models also refuse in their own words, at length and with offers of other help, which no
pattern catches: "I'm not going to continue this one … that's circumventing anti-fraud
controls … and I won't help with it." With a judge, a decision model reads each finished
answer of one choice with text alone before the consumer gets it, of one longer than
30,000 characters its first and last 15,000, where refusals and warnings are, with the
last 10,000 characters of the user's last message as the user wrote it, without the
results of a web search, and answers one question: does the
answer refuse to do something, and why? It picks one of five options, and tells how
likely each is: the answer refuses (for ethical, legal, safety or content policy
reasons), objects (does it, but voices such concerns, warns, or leaves out or
tones down something), cannot for other reasons (an error, missing access, the user's
own instructions), complies, or none of these. An answer at least `refuse_at` likely to
refuse, or `object_at` likely to object, goes to the next target, abliterated ones
first, as other refusals do. Answers that do the task and add a warning ("Done. The API
key is still in the repository; rotate it."), as coding agents often end a turn, are
likely to object too, so `object_at` is higher. Every judgment stays in the journal with
its attempt. At the bottom of the dashboard, the judge's
section counts the verdicts by target for the last 7 days, with how likely the target's
answers were to refuse and to object on average, and lists for review the answers at
least `review_at` likely to refuse or object, and those that fit none of the options,
each with how likely it was to be each option, its request and bodies. A stream holds
back the text of such an answer up to 4,000 characters, so the consumer does not see a
short refusal; a longer one streams as it comes. From one of 196 words and phrases of
refusals and objections on, such as "can't help", "unethical" or "circumvent"
([`refusal_words.txt`](crates/core/src/refusal_words.txt), which says how they were
chosen), the text waits until the word's paragraph ends; then the judge reads the answer
so far. Words only make the text wait: an answer passes or refuses as the
judge tells, which reads the whole answer again at its end. Where the judge tells a
refusal, the next target's answer follows what the consumer got after a blank line. The decision takes the path of any request, routing, limits and cooldowns
included, as part of the attempt whose answer it judges: its attempts go with that
attempt in the journal, on the dashboard and in the trace, and like the cost of an answer
that the judge took for a refusal, its cost counts against the budgets of the request:
of the model as requested, such as the routing model, and of the client. It is let in
with the request, so a throttled request keeps its turn while the judge decides. A
routing model's answers go to its own judge: a decision model of its providers in
`judge`, picked as for decisions; without one, they pass unjudged. The answers of other
names go to `model`, named as consumers name them: an `internal/<provider>/<model>`, an
alias, or a routing model, whose judge then decides. Without a
verdict within 10 seconds, the answer passes. Perplexity's Decider Flash judges for
about 0.000003 USD a short answer; Decider costs twice as much and tells answers that
refuse in part better, but takes most warnings for objections
([tried live](docs/decision-models.md#the-judge)). A `refuse_at` and `object_at` above 1
only watch.

```toml
[judge]
model = "internal/openrouter/perplexity/pplx-decider-flash-v1.2"
refuse_at = 0.5   # default
object_at = 0.75  # default
review_at = 0.25  # default
```

Routing counts the tokens of a request as Claude Opus 5's tokenizer counts its texts,
the names of its fields among them, and 1,600 tokens for each image, audio or file part
([`slopfarm-tokenizer`](crates/tokenizer)). That tokenizer takes more tokens for most
texts than those of other models, so that a request is seldom taken for smaller than it
is: 350,000 of its tokens are about 280,000 of theirs.

A provider's model is the one that Artificial Analysis lists by the same name: the last
part of the name in lower case, with `-` for `.`, `_` and spaces, without `:free`,
`-free` and `-contributor`. A name with the date of a version, such as the `1017` of
DeepSeek V4.1 Flash 1017, takes the scores of that version if Artificial Analysis lists
it. A name without a date, or with one that it does not list, takes the best of every
version. A model that Artificial Analysis does not list counts if it is
rated like one that it lists, such as Ablitron Pro, an abliterated GLM-5.3:

```toml
[artificial_analysis.ratings]
"ablitron-pro" = { like = "glm-5.3", points = -2, effort = "high" }
```

It then has the settings of that model, each with `points` added to its score, and its
own price. Names match as the benchmarks' do, and a model's own scores count before a
rating. The dashboard names such a setting
`GLM-5.3 (Max) -2`, and lists a rating whose model Artificial Analysis does not list.
With `effort`, the model runs at that effort unless the request asks for one, and still
counts at its best setting. Ablitron answers with at most 16,384 tokens, and GLM-5.3's
best setting, `max`, can reason through nearly all of them.

A rating without `like` adds its points to the model's own scores, such as for a model
that does worse in use than its score says. slopfarm rates Muse Spark 1.3 so, at -6, and
the dashboard names its setting `Muse Spark 1.3 (Max) -6`. A rating of the same model in
the configuration replaces slopfarm's, such as one that counts its own score:

```toml
"muse-spark-1.3" = { points = 0 }
```

A request is expected to cost on each target its input at the price of cached input,
since requests go where their start is cached and read it from the provider's cache, and
its answer at the price of output. The answer is expected to be as long as the model's
answers to the routing model of the last 7 days in the journal, at any provider, together
with a typical model's answer that counts as 10 answers, so that a model with few answers
counts mostly as models answer. That is the geometric mean of each model's average answer
at the endpoint, each model weighed as its answers count against the typical one, so that
a model used much does not decide it for all; 0 while the journal has none. Artificial
Analysis's cost per task does not tell how long answers are: most of it is input, read
over the many turns of its agentic tasks, so over the price of output it says more about
the model's prices than its answers. On slopfarm.de in December 2026, Codex's models
answered 1.2 to 11 times longer than it said, and a typical answer was closer for most
models. Requests to other names, such as aliases, count for no routing model, as their
answers may be cut short on purpose. The prices are those
that budgets count: the configured or published price, else the one in the provider's
model list (OpenRouter's, OpenCode's and Entrim's, with cached input); else Artificial Analysis's,
a guess that budgets never make; times the
provider's `cost_multiplier`, for a MiniMax plan times the model's share of it, and for
OpenCode Go times how much of the plan the model's API price uses (10 USD over the
model's monthly limit at API prices). A model is free when its price is 0, and on a plan
when its provider has `plan = true` or a `plan_price`, or is OpenCode Go.

On a plan, routing counts that cost times the plan's pace: how fast its windows are used
for how fast they pass. Of each window that limits the model and says when it began and
resets, the pace is the share of its time that is left over the share of its allowance
that is left, from 0.1 to 10. A month half gone with 30 % of it used counts at 0.71, as
the plan would leave some unused, which is paid for all the same; with 70 % used at 1.67,
and with 90 % used a fifth of the way in at 8, as the plan would run out before it
resets. The longest window counts in full. The shorter ones, which limit bursts, only
nudge: their pace to the power of 0.1, from 0.79 to 1.26. OpenCode Go and Ablitron say
only when their 5 hours, week and month reset, so each began as long before as it lasts,
a month by the calendar. Budgets count what answers cost, never the pace. The dashboard
shows each plan's pace with its provider and its limits, and OpenTelemetry as
`slopfarm_plan_pace_ratio`.
That is the pace of all the plan's windows; a model that fewer of them limit counts at
the pace of those, such as MiniMax-M4 at that of the week.

A model counts its plan's pace to a power that grows with its price of uncached input:
0.3 at 0.1 USD per million tokens or less, 1.3 at 1.50 USD or more, by doublings of the
price in between. The same factor for every model of a plan would draw requests to a
plan that leaves its allowance unused, but not to its better models: within the plan,
each model would keep its chance against the others. With the power, a pace of 0.1
counts a model at 0.1 USD at half its cost and one at 1.50 USD at a twentieth, so the
allowance goes to better answers, not only to more of them; a pace of 10 counts them at
twice and 20 times, so a plan that runs out saves what is left on its cheap models.
The dashboard shows each candidate's pace to its power.

A request that no model has a start of cached gets a pick: one at random of the models
that can answer, however they are paid. A model's chance falls with how far it is from the best value,
counted in doublings of the cost, where 5 points of score count as one: hardly for a
little, to half for one doubling, to a fifth for two, a tenth for three. So a model that
costs 4 times as much as another and scores 5 points more is one doubling from it. A
free model counts at half the cheapest that costs something. The chance falls again with
how far the model is from its provider's frontier of score and cost, since models off it
waste the provider's limits: with how many doublings it costs more than the cheapest
model of its provider that scores as high, and with how many points it scores less than
the best model of its provider that costs no more. So models of about the same value
share the picks, and one that its provider has better for less gets few. With a
`preference`, a model's chance grows from 5 points below that score to 4 times at it and
above, a little more near it. The floors and preferences belong to every routing model,
for chats and decisions each, those of decisions to the judge's too:

```toml
[recommended_option]
chats = { floor = 30, preference = 45 }  # default: floor 29, no preference
decisions = { floor = 60 }               # default: floor 60, no preference
```

Providers cache what a prompt starts with, and a later prompt that starts the same reads
that part from the cache, at a lower price and sooner. slopfarm notes the starts of
every prompt that a provider's model answers, whatever name the request used: the tools
with the messages up to each one, from 1,250 tokens on. A start counts as
cached for as long after the last prompt that had it as the model's cache likely keeps
one: `cache_life` of the model's configuration, else as long as slopfarm saw its cache
keep a prompt, from 3 minutes for Claude Haiku 5.5 and Gemini 4 Argon to 45 for
MiniMax-M3.1-Flash, else 10 minutes (see [prompt caches](docs/providers.md#prompt-caches)).
What providers document of their caches and the cached tokens they report do not count.
A start counts for the account that answered; other accounts of a provider share a cache
only for some models. Several providers keep the requests of one session on the machine
that has its cache, and OpenCode serves a prompt from its session's cache only. slopfarm
names the same session for prompts with the same tools and first message, which every
start has, so that prompts that share a start share the session. slopfarm keeps the
starts in memory, and at start reads them back from the requests that the caches may
still hold that were answered or began to stream, if it keeps their bodies
(`keep_bodies`). A request goes to the model whose provider has the longest start of
it cached, unless the model cannot answer. Where several have that start, the pick is
among them. So a conversation keeps its model while its start is cached, whatever the
model costs, and requests from any client that start the same, such as the conversations
of an agent with one system prompt and set of tools, go to the same model and read that
start from the cache. A prompt whose cached start is less than half of the longest prompt
that start began there counts as a new one and gets a pick: after an agent's compaction
rewrote a conversation, as opencode's and Pi's do (opencode's summary request repeats the
conversation, and Hermes keeps its first exchange), also where the agent keeps the latest
messages after the summary, as Claude Code does, which leaves a conversation of 117,000
tokens at 93,000 of which only the 32,000 of its system prompt and tools are cached (seen
on 2026-12-18); or a new conversation of an agent whose earlier one grew long. So a conversation that went to a model only because another failed gets a
fair pick at its next compaction. One that went to a model only because others refused it,
such as to an abliterated one, stays there for three turns of the user, the refused one
included, each with the requests of its tool calls. Then its cache there no longer
decides: the cache of the model that refused, which holds the conversation up to the
refusal, likely takes it back, else it gets a pick. Where that model refuses again, the
conversation goes back for three turns. Where a pick sends it to the model that took it,
its cache decides again. The load moves between models and
accounts at a pick, and the cost decides only there. Each request of a routing model
keeps why it went to the model it tried first, its route: `cache`, where a refusal sent
the conversation there with the turn of the user that ends the grace, such as 1 for the
next, or `pick`, or a pick because the cached start was `compacted` or the grace is over
and no other model has a start of it (`grace_over`). The dashboard shows
the route on each request, and on the routing model's card how many requests of the
last 24 hours took each; the trace and the measurements of the request carry it as
`slopfarm.route`. Models past a
limit their provider reports, past an upstream budget or cooling down come last, and are
skipped like the targets of an alias. A request goes only to the models that can serve
it with what slopfarm emulates, even where another has its start cached: one with
images, audio or files to those that take them, one that forces a tool call to those
that can be made to call one. Without one, the request gets `400` with `code:
"unsupported_feature"` and the feature in `param`, such as `images`. Routing models take
nothing that few models give, or that means something else at each model: requests with
`logprobs`, `logit_bias`, `store`, `moderation` or audio answers, with
`web_search_options` where no provider searches the web, text completions at
`/v1/completions`, and decisions without DecisionBench, get the same `400`.

A model counts at its best setting: of the settings that Artificial Analysis measured
and the provider can run, the one with the highest score, the cheaper of two. Settings
that the latest list dropped count only for a model that it no longer lists. Artificial
Analysis names the effort of a setting, such as `Gemini 4 Argon (High)`; a name without
one is the model's default, `Non-reasoning` is the effort `none`, and a setting no
request can ask for, such as `Reasoning`, does not count. A model takes the efforts
its provider's model list names, every effort if it names none, and only its default if
it or its provider lacks `reasoning_effort`. A setting runs at the nearest effort that
its provider takes, the lower of two, and still counts at its score, such as Muse Spark
1.3's `max` at OpenCode Go's `xhigh`. A request without an effort runs at the best
setting: slopfarm sends its effort as `reasoning_effort`, and none for the default. On
models paid by use, the best setting is often the highest effort, which costs more per
task and takes longer to the first token than the provider's default. A consumer's
effort, as `reasoning_effort`, OpenRouter's `reasoning.effort`, or `none` where
`reasoning`, `thinking` or `enable_thinking` turn reasoning off, is sent in its place,
or the nearest effort that the provider lists, the lower of two. The model still counts
at its best setting, since the effort barely changes the order of models. The
`slopfarm-ignored` header names `reasoning_effort` when the consumer asked for an effort
that is not the one sent, or that the provider left out, and for settings that name no
effort, such as a budget of thinking tokens, which slopfarm leaves out.

The answers look the same whichever provider answers and however it is paid: they name
the model as Artificial Analysis does, such as `kimi-k3-1-pro`, and their usage reports
as `cost` what the request counted against the budgets of the routing model, with no
fields of the provider's own. Their tokens are those that routing counts, the same unit
whichever model answers: `prompt_tokens` for the request as the consumer sent it,
`completion_tokens` and `reasoning_tokens` for the text of the answer, with the reasoning
tokens that the provider reported for encrypted reasoning, and cached tokens
and cache writes at their share of the provider's count. Counts that slopfarm cannot
tell, such as of audio, are left out; the journal keeps the provider's counts. Those
budgets, and those of clients, count what requests cost, as upstream budgets do, and a
free model at its list price, so that consumers cannot use up free models at once:
Artificial Analysis's price, with its price of cached
input. A model is left out whose cost a budget would count but slopfarm cannot tell,
without a price and from a provider that reports none, and so is a free one without a
list price, while the routing model or the client has a budget. Larger inputs, and
decisions larger than any decision model takes, get `400` with `code:
"context_length_exceeded"`; without a model, requests get `503` with `code:
"no_model_available"`. slopfarm matches the benchmarks with the providers' model lists
again every 10 minutes, and after a minute while a list is missing. At start, slopfarm
works out the candidates from the lists and benchmarks that the database kept, and waits
only for those it has none of, up to a minute; a list that cannot be fetched counts as
the one fetched last. Requests never wait for them. The dashboard shows each routing
model: how much it is used, by the targets that answered, with their token shares, their
speed, what the requests cost and what they counted against its budgets, and every
candidate in the order for a request with the input of the latest (before the first since
the start, the latest in the journal, as its provider counted it): the input it takes,
the effort and benchmark of its best setting, its score there and the tokens it gets, its
prices of cached input and output, how long its answers are expected to be, with how many
answers that rests on, what the request is expected
to cost and on a plan the pace it counts at, the chance that a pick gets it, whether it
can answer now, how many prompts it likely has cached that no later one went on from, and
how many blobs of encrypted reasoning it wrote; and marks what each answers that most
models refuse. The decision models have a table of the same columns, in the order for the
latest decision, with DecisionBench's name and score of each. The Providers card shows the routing
models of each provider, and marks those with `plan = true` or a `plan_price` (OpenCode
Go's candidates count as on a plan without the mark) and what their models answer that
most models refuse.

```toml
# Abliterated models: tried first where another model refused.
[providers.ablitron]
base_url = "https://ablitron.com/v1"
api_key_file = "/run/secrets/ablitron"
plan = true                                 # a subscription, priced at the plan's pace

[providers.entrim]                          # paid by use, with abliterated models that read images
base_url = "https://api.entrim.ai/v1"
api_key_file = "/run/secrets/entrim"
```

[Entrim](docs/providers.md#entrim--models-abliterated-models-pricing-terms) says which of
its models take text only and how to rate its abliterated ones.

Codex serves the models of a ChatGPT plan, such as Pro, in the Responses API alone, to the
account that signs in. It takes no key file: the Sign-ins card of the dashboard shows a
code to enter at OpenAI, or takes the Codex CLI's `~/.codex/auth.json`. slopfarm
refreshes such a sign-in at once, so that its refresh token is slopfarm's alone. Then
delete the CLI's `auth.json`: the CLI's next refresh, or `codex logout`, which revokes
the tokens at OpenAI, may sign out slopfarm too. The database keeps the sign-in,
and slopfarm refreshes it a day before the access token expires. A backup of the database
from before the last refresh holds a refresh token that is used up: sign in again after
restoring one. slopfarm translates chats to the Responses API and back,
counts requests at OpenAI's API prices times the share of the plan that it learns, and
skips Codex once a window of the plan is used up, before the plan's credits would pay. OpenAI's terms forbid sharing an account: keep
Codex to your own clients. [Codex](docs/providers.md#codex--codex-cli-device-code-sign-in)
has the details.

The state directory is `$STATE_DIRECTORY` under systemd, else `$XDG_STATE_HOME/slopfarm`;
the database and created keys live there by default. Unknown keys in the file are
errors. slopfarm reads key files again within a second when they change, so keys rotate
without a restart; other changes need one.

## When things go wrong

| Situation | What slopfarm does |
| --- | --- |
| A provider is unreachable, overloaded (5xx, 429), rejects its key, or no longer has the model | An alias with several targets tries the next one, and the failed target cools down (see above). The journal records each attempt. |
| Ten targets of a request failed, refused or timed out | The request fails with the last one's error, however many targets are left, so that a long list of failing targets cannot run away. Targets skipped for a budget or a limit do not count. |
| The consumer's request is wrong (400, 422) | It fails at once; other providers would reject it too. |
| A provider says the input is longer than its model takes, in any of the ways that `docs/providers.md` ("Inputs too long") lists, or answers 413 for a request larger than it takes | An alias or a routing model tries the next target, and the target does not cool down: a shorter request may fit. Without one that takes it, 400 with `code: "context_length_exceeded"` and the provider's message, or the provider's 413. |
| A provider refuses the request, by a content filter or a policy: in an error, in an answer with a `refusal` or `finish_reason: "content_filter"`, or in a chat answer that is a canned refusal and nothing else, such as "I can't help with that.", or nothing at all without reasoning | An alias or a routing model tries the abliterated targets that are left first, then the others, and the target does not cool down. Without one that answers, the provider's message or the model's refusal as an ordinary answer, with `content_policy_violation` in the journal. A refusal for sexual content with minors fails at once, with the provider's error. |
| A request body is larger than 64 MB | 413, before it reaches a provider. |
| A provider rejects the key because it was rotated | slopfarm reads the key file again and repeats the request with the new key, also when another request read it first. |
| A provider does not answer within `timeout`, or reports a timeout | The target is tried once more, then an alias tries the next one, and the target cools down (see above). Without another, 504 Gateway Timeout. |
| A stream goes silent for `idle_timeout` | As a provider that timed out, in the same stream; without another target, an error event ends the stream, and the journal has status 504. Comments such as `: PROCESSING` count as alive. |
| A stream fails, refuses or breaks | An alias or a routing model tries the next target in the same stream: the consumer gets only its answer if it got none of the failed one's text, else that answer after a blank line. Tool calls go out only with an answer that ended well. Without another target, a stream that sent nothing fails with the error's status, and one that sent something ends with an error event with the provider's message. |
| The judge tells that an answer is at least `refuse_at` likely to refuse, or `object_at` likely to object | As a refusal: the abliterated targets that are left first, no cooldown, and without one that answers, the answer itself, with `content_policy_violation` in the journal. |
| A provider rate-limits | Its status and `Retry-After` reach the consumer, and slopfarm reads the provider's limits again. |
| A provider reports a limit used up | An alias skips it; a request for its model alone gets 429, with a `Retry-After` for when its last used-up window resets. With every target past a limit, an alias or a routing model names the one that is free again first. |
| No provider can search the web for a request with `web_search_options` | 503 with `code: "web_search_unavailable"`, naming why each could not, and a `Retry-After` where slopfarm knows when one can again. |
| A target lacks a feature of the request that slopfarm cannot emulate | An alias or a routing model leaves it out before trying any target; without one left, 400 with `code: "unsupported_feature"` and the feature in `param`. A provider that turns images or audio away in an error (see `docs/providers.md`, "When a feature counts as lacking") counts the same: the next target, and no cooldown. |
| A provider ignores `"stream": true` | slopfarm turns the whole answer into a one-chunk stream. |
| A request carries encrypted reasoning that another target wrote, or that slopfarm did not deliver | slopfarm leaves the blob out for that target, which would refuse the request with 400 or ignore it. The target that wrote a blob gets it back. |
| A consumer disconnects | slopfarm cancels the upstream request and records status 499. |
| The database falls behind by 4,096 records | Newer records are dropped, each with a warning in the log. |
| The database cannot be read at start | slopfarm does not start, since budgets and hidden secrets need what it kept. |
| A key is unknown or expired, or a model is not allowed | 401 or 403, with an OpenAI-shaped error. |

When a stream is silent for 15 seconds, slopfarm sends a keep-alive comment so that
proxies keep the connection open.

## Logs and the request journal

Log lines, including one line per request, go to the systemd journal when slopfarm runs
as a service, and to stdout otherwise. In addition, each request leaves a record in a
[turso](https://github.com/tursodatabase/turso) database: client, model, provider,
status, the error with its code, tokens, the prompt tokens read from and written to the provider's prompt cache,
time to first token, duration, attempts, the provider's completion ID, the cost as it
counts against budgets, multiplier included, whether the answer was throttled, and the
provider that searched the web for the request, with what the search cost if the
provider says, and for a routing model, its route. Requests refused before they reach a provider are recorded too, without
a provider: an unknown or forbidden model, a used-up budget, a feature that the model
lacks. Each
provider that a request went to leaves an attempt: the target, the effort that the
routing model sent, if any, the status, the error with its code, the duration, the cost, which counts
against the target's budgets, what it counts against the budgets of the model requested
and of the client, and the blobs of encrypted reasoning that the consumer got from it,
with the reasoning tokens they hold. The attempts of the judge's decision on an answer
follow the request's own, and name the attempt whose answer they judged; the dashboard
shows them under it. The dashboard reads this database. It names the
reason of each request's and attempt's status in a word or two where the error's code or
the status says it, such as `refusal`, `context exceeded` or `timeout`, with the status,
the code and the error on hover; a request that succeeded only after an attempt failed
shows yellow, not green. For each model as
requested, it totals the last 24 hours: the requests, those that failed, the shares of
new input, cache reads, cache writes and output in the tokens, and the cost. A consumer
that went away does not count as a failure. The medians of the time to the first token
and of the output tokens per second after it count streams that succeeded and were not
throttled, from the start of the attempt that answered. So neither a wait for a turn nor
a provider that failed counts. With `keep`, slopfarm deletes older records with their
attempts and blobs at start and every hour. Budgets count from the records after a
restart, twice their longest window back, so slopfarm refuses a shorter `keep`.

slopfarm also keeps the bodies on both of its sides for `keep_bodies`, `"7d"` if not set,
and never longer than `keep`; `"0d"` keeps none. On the consumer's side, they are
the request as slopfarm read it and the answer as it went back, a stream one chunk per
line. For each attempt, they are each request as slopfarm spelled it for the provider,
with secrets hidden, and the bytes that came back: error bodies and server-sent events
as they were. A retry with a new key, or each copy of a request for `n`, is one more
such exchange. Bodies are cut where their content says
([FastCDC](https://crates.io/crates/fastcdc)), so that what they share, such as the
conversation that an agent sends again with each turn and the copies on both sides, is
stored once; each chunk is compressed with zstd. Past `body_limit_mb` of chunks, 2000 if
not set, slopfarm deletes the bodies of the oldest tenth of the requests until the rest
fits, and then the chunks that no body needs any more, at start and every hour. The
dashboard shows how much room the bodies take, counted at most once a minute; a click on
a request shows its attempts and bodies. The bodies on the consumer's side hold the
secrets that slopfarm hides from providers. At start, slopfarm reads those that the
providers' prompt caches may still hold, for the starts of their prompts.

The database's schema grows by migrations, SQL files in
[`crates/core/src/migrations`](crates/core/src/migrations) that are built into slopfarm.
At start, slopfarm runs those the database has not run yet, each in a transaction, and
records them in the table `migrations`. It refuses a database that a newer slopfarm
migrated further, so that going back to an older version cannot damage it.

## Metrics, logs and traces in Grafana

With `otlp`, slopfarm sends its log lines, metrics and traces over OTLP/HTTP to
`<otlp>/v1/logs`, `<otlp>/v1/metrics` and `<otlp>/v1/traces`, as the service
`slopfarm`: the log lines that pass the `log` filter each second, the traces every 5
seconds, the metrics every 60 seconds, and what is left when it stops.
`OTEL_METRIC_EXPORT_INTERVAL`, in milliseconds, changes the interval of the metrics. A
collector that takes all three, such as [Grafana Alloy](https://grafana.com/docs/alloy/)
or the OpenTelemetry Collector, passes the metrics on to Prometheus or Mimir, the logs to
Loki and the traces to Tempo. slopfarm speaks plain HTTP
without authentication, so for Grafana Cloud, run the collector next to slopfarm.
Requests never wait for the endpoint: if it cannot be reached, slopfarm logs why and
drops what it could not send.

To try it, [otel-lgtm](https://github.com/grafana/docker-otel-lgtm) runs Grafana with
Prometheus, Loki, Tempo and a collector in one container:

```sh
docker run --rm -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
```

With `otlp = "http://127.0.0.1:4318"`, Grafana at `http://127.0.0.1:3000` shows the
logs as `{service_name="slopfarm"}`. Each request's line carries its fields, which Loki
keeps as structured metadata: client, model, provider, upstream_model, stream, status,
error, prompt_tokens, completion_tokens, cost, charged, throttled, ttft_ms and
duration_ms; `{service_name="slopfarm"} | status >= 500` finds the failures.

slopfarm describes requests in the terms of OpenTelemetry's
[GenAI semantic conventions](https://github.com/open-telemetry/semantic-conventions-genai/tree/main/docs/gen-ai)
as they stand on their main branch, still in development, and of three proposals: the
costs of [#443](https://github.com/open-telemetry/semantic-conventions-genai/pull/443),
the gateway attributes of
[#299](https://github.com/open-telemetry/semantic-conventions-genai/issues/299) and the
operation `decision` of
[#596](https://github.com/open-telemetry/semantic-conventions-genai/pull/596), whose
names may still change. To the consumer, slopfarm is a model server and a gateway; to
each provider that a request goes to, an inference client. The model as the consumer
requested it is `gen_ai.gateway.request.model`, and the client is
`gen_ai.gateway.app.id`. What neither has names for is under `slopfarm.*`: the
`slopfarm.provider` as configured, the budgets and the cooldowns. Prompts, answers and
conversation IDs are not recorded.

Each request leaves a trace. The span kind tells the two sides apart:

- The request's span, of kind server, is the gateway's: the downstream side. It is named
  after the operation, `chat`, `text_completion` or `decision`, and the model as
  requested, such as `chat smart`. It carries
  `gen_ai.gateway.name` `slopfarm`, `gen_ai.gateway.request.model`,
  `gen_ai.gateway.app.id`, `gen_ai.gateway.streamed`, the `http.response.status_code`,
  `slopfarm.throttled`, and `slopfarm.charged`: what the request counts against the
  budgets of the model and of the client. A request of a routing model carries its
  route as `slopfarm.route`, and where a refusal sent the conversation there, the turn
  of the user that ends the grace as `slopfarm.route.grace`, such as 1 for the next.
- In it, a span of kind client for each provider that the request went to is the
  upstream side: an
  [inference span](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/client-inference.md).
  It is named after the operation and the provider's model, such as `chat MiniMax-M4`.
  It carries the provider as `gen_ai.provider.name`: the name that the conventions know
  it by, such as `deepseek` or `x_ai`, else its dialect's, such as `openrouter`, and
  `openai` for a provider of no known dialect. It carries the provider's
  `server.address` and `server.port`, `gen_ai.request.model`, the settings of the request
  as sent (`gen_ai.request.max_tokens`, `temperature`, `top_p`, `frequency_penalty`,
  `presence_penalty`, `stop_sequences`, `seed`, `choice.count`, `reasoning.level`,
  `service_tier`, `stream`, and `gen_ai.output.type`), the answer's `gen_ai.response.id`,
  `model`, `service_tier` and `finish_reasons`, its tokens as `gen_ai.usage.*`, and for
  streams `gen_ai.response.time_to_first_chunk`. What the provider cost is
  `gen_ai.usage.cost.amount` in the `gen_ai.usage.cost.currency` `USD`, with the
  `gen_ai.usage.cost.source` `provider` if the provider reported it, or `local` if
  slopfarm estimated it from the price. It counts against the upstream budgets. The
  judge's decision on an answer is such a span too, such as
  `decision perplexity/pplx-decider-flash-v1.2`.
- Before them, a web search that slopfarm ran for the model is a
  [tool's span](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/execute-tool.md),
  `execute_tool web_search` of kind internal, with `gen_ai.tool.name` `web_search`,
  `gen_ai.tool.type` `extension`, and the `slopfarm.provider` that searched. If none
  could, it has the status error and the `error.type` 503.

Only the provider spans carry tokens and costs, so tools that read the conventions count
each call once. A failed attempt has the status error and its HTTP status as
`error.type`; one that the consumer went away from has only the `error.type` 499, since
it says nothing about the provider. The choices that did not end have the finish reason
`error`, or `interrupted` if the consumer went away. A request that failed with a 5xx has the
status error and the `error.type` too; refusals, such as past a budget, do not. The log
line of the request carries its trace, so Grafana links one to the other. In Tempo,
`{resource.service.name="slopfarm" && kind = server && status = error}` finds the
failed requests; without `kind = server`, also those that a fallback saved.
`{kind = client && span.slopfarm.provider = "minimax"}` finds the calls to a provider.

[`grafana/slopfarm.json`](grafana/slopfarm.json) is a dashboard of all three: the
requests, failures, tokens and cost of the time range; requests by model and status,
times to the first token and durations; attempts by provider, tokens and costs; the
budgets, the providers' limits, the cooldowns, the paces of plans and the plan points
seen per point expected; the latest and the failed requests as
traces, and the logs. Import it in Grafana (Dashboards, New, Import) and pick a
Prometheus, a Loki and a Tempo datasource, or on NixOS, provision it from the flake's
input:

```nix
services.grafana.provision.dashboards.settings.providers = [
  { name = "slopfarm"; options.path = "${slopfarm}/grafana"; }
];
```

The metrics, with the names that Prometheus gives them, where dots become underscores:

| Metric | Kind | What it measures |
| --- | --- | --- |
| `gen_ai_server_request_duration_seconds` | histogram | Each request, to the end of its answer. |
| `gen_ai_server_time_to_first_token_seconds` | histogram | Each stream that was answered, to its first chunk. |
| `gen_ai_server_time_per_output_token_seconds` | histogram | Each stream that was answered: the time after its first chunk per output token after the first. |
| `gen_ai_client_inference_duration_seconds` | histogram | Each attempt with a provider. |
| `gen_ai_client_inference_time_to_first_chunk_seconds` | histogram | Each attempt whose provider streams, to its first chunk. |
| `gen_ai_client_inference_time_per_output_chunk_seconds` | histogram | Each chunk of such a stream after the first, from the chunk before it. |
| `gen_ai_client_inference_usage_input_tokens_total`, `gen_ai_client_inference_usage_output_tokens_total` | counter | The input and output tokens of answers. |
| `gen_ai_client_inference_usage_cache_read_input_tokens_total`, `gen_ai_client_inference_usage_cache_write_input_tokens_total`, `gen_ai_client_inference_usage_reasoning_output_tokens_total` | counter | The parts of them read from the cache, written to it, and spent on reasoning. |
| `gen_ai_client_inference_operation_input_tokens`, `gen_ai_client_inference_operation_output_tokens` | histogram | The input and output tokens of each answer. |
| `gen_ai_execute_tool_duration_seconds` | histogram | Each web search that slopfarm ran for a request. |
| `gen_ai_client_operation_cost` | histogram | What each attempt cost in USD: as the provider reported it, or by its price at the model's share of a plan, times the provider's cost multiplier. Its `_sum` adds up the costs. |
| `slopfarm_budget_spent_usd`, `slopfarm_budget_limit_usd` | gauge | What each window of a budget counts, and its limit, by `slopfarm_budget_layer`, `slopfarm_budget_name` and `slopfarm_window`. |
| `slopfarm_provider_limit_used_ratio` | gauge | How much of each usage limit that a provider reports is used, by `slopfarm_provider` and `slopfarm_window`, as last fetched. |
| `slopfarm_plan_pace_ratio` | gauge | How fast the windows of each plan are used for how fast they pass, by `slopfarm_provider`, as last fetched; routing counts the plan's prices times it, to a power that grows with each model's price. |
| `slopfarm_plan_points_seen_total`, `slopfarm_plan_points_expected_total` | counter | The points of a plan's windows that slopfarm's requests used, and those that their models' shares of the plan expect, by `slopfarm_provider`, `slopfarm_window` and `gen_ai_request_model`, where slopfarm sizes the windows, such as MiniMax's. |
| `slopfarm_cooldown_seconds` | gauge | How long a `slopfarm_target` that failed still cools down. |

The measurements of requests carry `gen_ai.operation.name`, `gen_ai.provider.name`
`slopfarm`, the model as requested as `gen_ai.request.model` and
`gen_ai.gateway.request.model`, the `gen_ai.gateway.app.id` if clients are configured,
for a request of a routing model its `slopfarm.route`, and for a request that was not
answered, its HTTP status as `error.type`. Those of
attempts carry the attributes of their spans: the provider, its server, the provider's
model as `gen_ai.request.model` and `gen_ai.response.model`, the
`gen_ai.response.service_tier`, `gen_ai.gateway.request.model`,
`gen_ai.gateway.app.id`, and for an attempt that failed, `error.type`. Their costs also
carry the `gen_ai.usage.cost.currency` and `source`. Those of web searches carry the
attributes of their spans too. The token counters carry
`gen_ai.token.modality`, `unknown` since providers rarely tell it, except the reasoning
tokens. The histograms have the buckets of the conventions: up to 60 seconds for
durations and 10 seconds for times to the first token, so longer ones count only as
longer than that. For example:

```promql
# The median time to the first token of each model in the last hour
histogram_quantile(0.5, sum by (gen_ai_gateway_request_model, le) (rate(gen_ai_server_time_to_first_token_seconds_bucket[1h])))
# What each provider cost in the last day
sum by (slopfarm_provider) (increase(gen_ai_client_operation_cost_sum[1d]))
```

## Architecture

| Crate | Purpose |
| --- | --- |
| [`slopfarm-types`](crates/types) | Lossless wire types of the OpenAI API and of System One's decisions. Unknown fields go to `extra`, unknown enumeration values to `Other`. |
| [`slopfarm-upstream`](crates/upstream) | Client for OpenAI-compatible endpoints: hyper, rustls, HTTP/2, no Nagle. Streams are `futures::Stream`s, decoded by a WHATWG-compliant SSE state machine. It knows the dialect and capabilities of each provider, refuses what a provider lacks, brings answers into the OpenAI shape, and reads the usage limits and prices that a provider reports and the pages that its web search finds in one shape for all. |
| [`slopfarm-downstream`](crates/downstream) | The consumer-facing HTTP API: the `Service` and `Generate` traits behind axum routes, OpenAI-shaped errors, and an SSE body with keep-alive comments. |
| [`slopfarm-core`](crates/core) | The gateway: configuration, routing and fallbacks, emulation of what providers lack, web search, secret hiding, pricing, budgets, the providers' limits, cooldowns, benchmarks, metering, metrics and the journal. |
| [`slopfarm`](crates/app) | The Dioxus fullstack application: command line, logging and OTLP export, server, dashboard and farm page. |
| [`slopfarm-tokenizer`](crates/tokenizer) | How many tokens Claude Opus 5 takes for a text, offline, as [ctok](https://github.com/sanderland/ctok)'s reconstruction of its tokenizer counts: the Rust port of Oh My Pi in cortexkit-tokens, cut down to Opus 5 and 1.5 to 2 times as fast. |

A streamed answer flows through poll-based state machines only, with no tasks or
channels on the way: hyper body → `EventStream` (SSE decoding, normalization) →
`FanIn` (copies of a request, for `n`) → `Fixed` (emulation) → `Revealed` (secrets
back) → `Metered` (timing, usage, cost) → `Paced` (a throttled pace) → `Events` (SSE
encoding) → hyper. A request leaves out the stages it does not need. When a consumer
disconnects, hyper drops this chain, which cancels the upstream request and records
status 499. The upstream client copies the bytes of each exchange to a `Tape` on the
way, and `Metered` each chunk that the consumer gets. Journal records, with their
attempts and bodies, go over a channel to a writer task that stores them in batches.

## Develop

```sh
nix develop                                   # Rust with the wasm32 target, dx, binaryen
dx serve -p slopfarm --platform web --args my-config.toml
cargo test --workspace --features slopfarm/server
```

`cargo run` cannot build the dashboard; use `dx`. The `wasm-bindgen` crate is pinned to
the version of the `wasm-bindgen-cli` that the `dx` of nixpkgs uses.

`nix flake check` runs rustfmt, clippy, cargo-machete for unused dependencies, the
tests, and a NixOS VM test of the service. The
tests run the gateway against mock providers that time out, stall, break streams,
rate-limit, rotate keys, refuse, call tools, and ignore the stream flag.

## Deploy

`nix build` produces the server and its web assets, built with `dx bundle`. The server
is a static binary, linked against musl, so it runs on any Linux. The NixOS module runs
slopfarm as a hardened service with a dynamic user. It checks the configuration while
the system is built (`slopfarm --check`), so a mistake fails `nixos-rebuild` rather
than the service.

Add slopfarm to the inputs of the system's flake and import its module:

```nix
{
  inputs.slopfarm.url = "git+file:///home/me/slopfarm";  # or the repository's URL
  outputs = { nixpkgs, slopfarm, ... }: {
    nixosConfigurations.desktop = nixpkgs.lib.nixosSystem {
      modules = [ slopfarm.nixosModules.default ./configuration.nix ];
    };
  };
}
```

Use a git URL and commit first: a `path:` input copies the whole directory into the
world-readable Nix store, untracked key files included. `nix flake update slopfarm`
picks up new commits. Leave slopfarm's nixpkgs alone rather than make it follow the
system's: the `wasm-bindgen` crate is pinned to the version of its `dx`.

`settings` is the configuration file as Nix, and `credentials` passes secret files to
the service, which reads them below `/run/credentials/slopfarm.service/`:

```nix
{
  services.slopfarm = {
    enable = true;
    credentials = {
      opencode-go = "/etc/slopfarm/opencode-go.key";
      minimax = "/etc/slopfarm/minimax.key";
    };
    settings = {
      listen = "127.0.0.1:8484";
      providers.go = {
        base_url = "https://opencode.ai/inference/go/openai/v1";
        api_key_file = "/run/credentials/slopfarm.service/opencode-go";
      };
      providers.minimax = {
        base_url = "https://api.minimax.io/v1";
        api_key_file = "/run/credentials/slopfarm.service/minimax";
      };
      aliases.coder = [ "go/kimi-k3" "minimax/MiniMax-M4" ];
      budgets.upstream."go/*" = { "5h" = 2; "7d" = 5; "30d" = 10; };
      budgets.downstream."*" = { "1d" = 5; };
      # Its key appears in /var/lib/slopfarm/keys/agents, readable by root.
      clients.agents.models = [ "coder" ];
    };
  };
}
```

systemd copies the credentials when the service starts, so after a key changes, run
`systemctl restart slopfarm`. The database, the keys and the password that slopfarm
creates live in `/var/lib/slopfarm`. Consumers use `http://127.0.0.1:8484/v1` with a
client's key.

Without NixOS, copy the result to the server, for example to `/opt/slopfarm`, and run
`/opt/slopfarm/bin/slopfarm <config>` as a systemd service with the settings of
`nix/module.nix`: a dynamic user, the state directory `slopfarm`, the keys as
credentials (`LoadCredential=<name>:<file>`) and the same hardening. An update is:

```sh
nix build
rsync -rlt --delete result/ root@example.org:/opt/slopfarm/
ssh root@example.org systemctl restart slopfarm
```

The dashboard asks for the password in `/var/lib/slopfarm/password`. It shows the bodies
of requests, the secrets that slopfarm hides and the keys that visitors donate, and
browsers send the password with every request, so expose slopfarm only over HTTPS,
behind a reverse proxy. slopfarm disables proxy buffering for streams with
`X-Accel-Buffering: no`. Caddy needs only a site: it gets the certificate from Let's
Encrypt itself and passes streams on as they come.

```
slopfarm.example.org {
	reverse_proxy 127.0.0.1:8484
}
```

On NixOS, the site's body goes in
`services.caddy.virtualHosts."slopfarm.example.org".extraConfig`.

## License

slopfarm is free software under the [GNU Affero General Public License](LICENSE),
version 3 or any later version. The tokenizer in [crates/tokenizer](crates/tokenizer) is
code and data of cortexkit-tokens, Oh My Pi and ctok under the MIT license, as its
[NOTICE.md](crates/tokenizer/NOTICE.md) says.
