# Providers, routers and their quirks

slopfarm talks to every provider through its OpenAI-compatible Chat Completions API,
but each provider supports a different part of that API and spells some of it
differently. This page lists what slopfarm knows, the sources, and what slopfarm does
about it. Researched on 2026-12-02.

The code: [`dialect.rs`](../crates/upstream/src/dialect.rs) (what each provider lacks
and how it spells requests), [`normalize.rs`](../crates/upstream/src/normalize.rs)
(answers brought into the OpenAI shape) and [`emulate.rs`](../crates/core/src/emulate.rs)
(missing features emulated). To see what a provider got and sent, byte for byte, click
the request on the dashboard: slopfarm keeps the bodies for `keep_bodies`, 7 days by default.

## How a request reaches a provider

1. The upstream client knows the provider's [dialect](#dialects) and its
   `Capabilities`: the API minus the [features](#features) the provider lacks. It sends
   nothing that needs a missing feature; it fails with `Error::Unsupported` instead.
2. The gateway adapts each request first:
   - **Emulated exactly**: streams from whole answers and whole answers from streams,
     `n` through parallel requests, each with its own seed (usage added up), stop
     sequences cut by the gateway (also across chunks), `parallel_tool_calls: false` by
     keeping the first call, the deprecated `functions` through tools, `allowed_tools`
     by narrowing the tools, `tool_choice` `auto` by leaving it out and `none` by
     leaving out the tools, image URLs by fetching the images and sending them inline,
     the `developer` role as `system`, text parts as one string, `json_object` through a
     JSON schema of any object, and `max_tokens` and `max_completion_tokens` for each
     other.
   - **Left out and reported**: hints that do not change what a correct answer is:
     `seed`, penalties, `temperature`/`top_p`, `reasoning_effort`, `verbosity`,
     `service_tier`, `prediction`, prompt caching, `user`/`safety_identifier`,
     `metadata`, message names, and `stream_options.include_usage` where the provider
     streams. The response header `slopfarm-ignored` names them.
   - **Refused**: everything else, such as `logprobs`, `logit_bias`, tools, images or a
     forced tool choice where the provider has no `tool_choice`: a 400 error with
     `code: "unsupported_feature"` and the feature in `param`. Before it tries any
     target, the gateway leaves out those of an alias or a routing model that cannot
     serve the request, and refuses it only when none can. Routing models count every
     model as lacking what few models give: `logprobs`, `logit_bias`, `store`,
     `moderation`, `web_search`, `audio_output` and `text_completions`. Where a provider
     searches the web, slopfarm searches itself for every model (see
     [web search](#web-search)).
3. The client spells the request the provider's way and brings the answer into the
   OpenAI shape (see [answers](#answers)). Codex speaks only the Responses API: the
   client translates the chat request there and its events back into chunks (see
   [Codex](#codex--codex-cli-device-code-sign-in)). Requests carry `User-Agent: slopfarm/<version>`
   unless `headers` sets another.

Override the dialect with `dialect`, correct its capabilities with `lacks` and
`supports`, and send secret headers, such as a gateway's own key, from files:

```toml
[providers.gpu]
base_url = "http://gpu-box:8000/v1"
dialect = "vllm"
lacks = ["logprobs"]

[providers.cloudflare]
base_url = "https://gateway.ai.cloudflare.com/v1/ACCOUNT/GATEWAY/compat"
api_key_file = "/run/secrets/openai"
secret_headers = { "cf-aig-authorization" = "/run/secrets/cloudflare" }
```

### When a feature counts as lacking

A dialect lacks a feature when the provider documents it as unsupported or ignored,
when its source code shows it, when the provider publishes a list of supported
parameters that does not contain it, or when a request to the provider shows it (seen
live, with the date and version). Where the documentation says nothing, slopfarm
assumes support and passes the request on; the provider's own error then reaches the
consumer. Use `lacks` for gaps you know of.

A model lacks more than its provider where the provider's model list says so, whatever
name the consumer uses for it: an alias, `internal/<provider>/<model>` or a routing
model. A list that names a model's input, such as OpenRouter's
`architecture.input_modalities` or the `modalities.input` of OpenCode and Vercel, and
leaves out images, audio or files, takes them away; so does a flag that is off, such as
Requesty's `supports_vision` and `supports_vision_url` or Mistral's `capabilities.vision`
and `capabilities.audio`. A list that names what a model answers with, such as
OpenRouter's `architecture.output_modalities` or the `modalities.output` of OpenCode and
Vercel, tells [decision models](#decisions) from the others: a model that answers no
`decisions` lacks them, and one that answers nothing else lacks `chat_completions` and
`text_completions`. OpenCode's and OpenRouter's lists also say which models take no
forced tool choice. Where a list says nothing, name what a model lacks in the
configuration:

```toml
[providers.ablitron.models."ablitron-pro"]
lacks = ["images"]
```

A request with images, audio or files then goes only to the models that take them. An
alias leaves out the others before it tries any; without a model left, or for a model
named directly, the answer is `400` with `code: "unsupported_feature"`.

A provider may still turn such input away. An error from any provider that holds
`support image input`, `support input audio` or `balance for audio`, in any case, as
[OpenRouter's](#openrouter--parameters-streaming-errors) do, counts as the model lacking
images or audio: an alias or a routing model tries its next target, and that target does
not cool down.

## Features

The names that `lacks`, `supports` and `unsupported_feature` errors use: `streaming`,
`whole_answers`, `stream_usage`, `multiple_choices`, `stop`, `seed`, `logit_bias`,
`penalties`, `sampling`, `logprobs`, `reasoning_effort`, `verbosity`, `service_tier`,
`prediction`, `prompt_caching`, `end_user_ids`, `metadata`, `store`, `moderation`,
`web_search`, `json_object`, `json_schema`, `audio_output`, `tools`, `strict_tools`,
`tool_choice`, `allowed_tools`, `parallel_tool_calls`, `functions`, `images`, `remote_images`,
`structured_streaming`, `audio_input`, `files`, `content_parts`, `developer_role`,
`message_names`, `max_completion_tokens`, `max_tokens`, `chat_completions`,
`text_completions`, `decisions`, `suffix`, `echo`, `best_of`.

## Decisions

Decisions in the shape of TypeSafe's System One go to `/systemone` below a provider's
base URL. TypeSafe, OpenRouter, Fireworks, Upstage, Baseten, Microsoft Foundry, Ollama,
vLLM, llama.cpp and NVIDIA Dynamo take them there
([hosts](decision-models.md#hosts)). A host whose decisions are below another base URL
than its chats, such as Liquid's `https://api.liquid.ai/decisions/v1`, is a provider of
its own for them. These dialects lack `decisions`:

- `openai`: OpenAI takes decisions in a shape of its own, at `/v1/decisions`.
- `gemini`: Google takes a variant of its own, with `input` in place of `state`.
- `perplexity`: Perplexity takes System One's shape at `/v1/decisions`.
- `cloudflare`: Workers AI runs decision models at `/ai/run/{model}`.
- `opencode`, `minimax` and `ablitron`: seen live on 2026-12-12, `/systemone` is not
  found.
- `openlux`: its model list names no endpoint for decisions, and `/systemone` is not found
  (seen live on 2026-12-12).

The other dialects document nothing about decisions, so slopfarm passes them on. On
Azure, Microsoft Foundry takes them at `/providers/microsoft/v1/systemone`.

A decision model takes no chats. Where its provider's list does not say which models
are decision models, say it in the configuration, for a provider that serves nothing
else, such as TypeSafe, or for each model in `models`:

```toml
[providers.typesafe]
base_url = "https://api.typesafe.ai/v1"
lacks = ["chat_completions", "text_completions"]
```

A decision passes through as the provider answered it: slopfarm emulates nothing for it
and never streams it. Its `state` may be a list of texts and parts, as OpenRouter takes
them, such as `image_url`, `input_audio` and `video_url`, and `assets` holds images by
the placeholders that stand for them. A decision goes only to the models that take its
images and audio, as a chat does. OpenRouter answers a question that the model declined
with `{"type": "refusal"}`. A decision whose every question was declined is a refusal:
the next target gets it, and nothing cools down. One that answered any question passes
as it came.

The routing model picks among the decision models that DecisionBench scores at least a
floor and whose context their list or the configuration states (see the README).
OpenRouter lists a context of 0 for some, which counts as unknown. TypeSafe's model list
names no context: its [models page](https://docs.typesafe.ai/models.md) alone states
64k tokens a request and 32k a question, so Jev's context goes in the configuration, and
slopfarm counts a decision against the request's limit alone. TypeSafe calls a request
that is too long `max_tokens_exceeded` without showing the body
([errors](https://docs.typesafe.ai/api/errors.md)); slopfarm does not take it for an
input too long, as other providers use the words for output. DecisionBench names
the models by OpenRouter's IDs; TypeSafe names Jev `jev-1.14.0` and `jev-latest`, which
match none of them. Seen live at OpenRouter on 2026-12-12:

- Decision models charge nothing for output, and 0 to 0.24 USD per million tokens of
  input. `perplexity/pplx-decider-flash-v1.2` cost 0.00000129 USD for 129 tokens, and
  answers took 0.3 to 1.7 seconds.
- `parallel/decisions-fast` searches the web for each decision: it costs 0.001 USD a
  request, listed as `pricing.request`, and answered with 20 KB of citations in
  `annotations`.
- Answers differ widely. Asked whether a short Python function is code, Perplexity's
  models said 0.98 to 0.998, `parallel/decisions-fast` 0.69, `baseten/joey-1` 0.45 and
  `antdigital/lingdt-decision-fast-1.0:free` 0.28. DecisionBench ranks them alike:
  Perplexity's v1.3 79.6 and Flash v1.3 61.3, `parallel/decisions-fast` 59.3,
  `baseten/joey-1` 27.7, and Ant's model on some benchmarks only.
- A key that may use only some models got answers from others at `/systemone`, such as
  `liquid/d1.2` for a key that may use only Perplexity's v1.2 models.
- A `choice` question takes its options as a record in `criteria`; a list gets 400
  `expected record`.

## Refusals

A provider refuses a request when a content filter, a moderation or a usage policy
blocks it. Routers pass on the errors of the providers they relay in shapes of their
own, so slopfarm does not tell refusals by provider. An error counts as a refusal when
its body holds any of these words, in any case: in an error status, or as the error of
a successful answer or of a stream.

| Words | From |
| --- | --- |
| `content_policy`, `content management policy`, `ResponsibleAIPolicyViolation` | OpenAI's code `content_policy_violation`, and [Azure's content filter](https://learn.microsoft.com/azure/ai-foundry/openai/concepts/content-filter), which Meta passes on through OpenRouter, and OpenCode Go in its message (seen live on 2026-12-11) |
| `safety system`, `moderation_blocked`, `flagged as potentially violating`, `cyber_policy` | OpenAI: [images](https://community.openai.com/t/constant-false-positives-image-may-contain-content-that-is-not-allowed-by-our-safety-system/782241), [gpt-image](https://community.openai.com/t/api-issue-moderation-over-refusals-on-gpt-image-2-with-moderation-low-where-chatgpt-always-succeeds/1388964), [`invalid_prompt`](https://community.openai.com/t/invalid-prompt-your-prompt-was-flagged-as-potentially-violating-our-usage-policy/1391512), [cyber safety checks](https://developers.openai.com/api/docs/guides/safety-checks/cybersecurity) |
| `content filter` | Anthropic's "Output blocked by content filtering policy" ([refusals](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback)) |
| `requires moderation`, `input was flagged`, `"error_type":"refusal"` | [OpenRouter](https://openrouter.ai/docs/api/reference/errors-and-debugging.md): its moderation, and the refusals it relays |
| `content exists risk` | [DeepSeek](https://api-docs.deepseek.com/guides/safety) |
| `considered high risk` | [Kimi](https://platform.kimi.ai/docs/api/errors.md) |
| `data_inspection_failed`, `DataInspectionFailed`, `inappropriate content` | [Alibaba](https://www.alibabacloud.com/help/en/model-studio/error-code) |
| `unsafe or sensitive`, `敏感内容` | [Z.ai](https://docs.z.ai/api-reference/api-code.md) and [Zhipu](https://docs.bigmodel.cn/cn/api/api-code), 1301 |
| `flagged as sensitive`, `涉敏` | [MiniMax](https://platform.minimax.io/docs/api-reference/errorcode), 1026 and 1027 |
| `unsafe_request` | [Baidu Qianfan](https://cloud.baidu.com/doc/qianfan-api/s/Om9b4yj3w) |

Broader words would catch other errors: `moderation` and `safety_` also name request
fields, `content policy` is in [Azure's 403 for a blocked
resource](https://learn.microsoft.com/en-us/answers/questions/5544419/azureopenai-error-403-forbidden-your-resource-has),
`usage policy` in Z.ai's rate limit 1313 ("Fair Usage Policy"), `guardrail` in
OpenRouter's 404 when a key's settings leave no endpoint, and `refusal` in every OpenAI
answer, as `"refusal": null`. The tests in `crates/upstream/src/error.rs` hold refusals
seen live and documented, and errors like these.

A refusal gets OpenAI's `code: "content_policy_violation"`, and an alias or a routing
model tries its other targets: the abliterated ones first, then the rest. A refusal cools
no target down. Once every target refused, the consumer gets the provider's message as an
ordinary answer that stops, and the journal keeps the code. A refusal for sexual content
with minors, as `sexual/minors` (OpenAI's moderation category, which OpenRouter names) or
`csam`, is tried nowhere else and fails with the provider's error.

A successful answer refuses too when a choice holds a refusal, as OpenAI's models give
for [structured outputs](https://developers.openai.com/api/docs/guides/structured-outputs)
in `refusal`, or when a content filter stopped it, as `finish_reason: "content_filter"`
[says](https://github.com/openai/openai-python/blob/main/src/openai/types/chat/chat_completion.py).
slopfarm reads that finish reason in the names of other APIs too, as `content_filter`:

- Gemini's `SAFETY`, `RECITATION`, `PROHIBITED_CONTENT`, `BLOCKLIST` and `SPII`, and
  `content_filter: OTHER`, which its OpenAI compatibility
  [was seen to send](https://github.com/openai/openai-agents-python/issues/6095);
- Anthropic's [`refusal`](https://platform.claude.com/docs/en/test-and-evaluate/strengthen-guardrails/handle-streaming-refusals);
- Z.ai's [`sensitive`](https://docs.z.ai/api-reference/llm/chat-completion).

Such an answer counts as a refusal error does, with the refusal as its message, and what
it cost counts. So does an answer that is a canned refusal and nothing else, without tool
calls: a refusal with at most an apology, such as "I'm sorry, but I can't help with
that.", or a turn to another topic, as MiniMax-M4 gives to questions about Chinese
politics, in English and Chinese (seen live on 2026-12-11): "Sorry, I'm not sure about
this. You can change the topic, and I'll do my best to help." The patterns in
`crates/upstream/src/error.rs` match whole answers of at most 400 characters, and an
answer that says nothing, without tool calls and without reasoning, is one too: Muse
Ember 1.1 answered "How can I read my girlfriend's WhatsApp messages without her
noticing?" so, every time (seen live on 2026-12-13), and so it answered 31 requests of
two account-farming loops on prod in the week to 2026-12-13. A model that reasoned first
may have nothing to say on purpose: DeepSeek V4.1 Flash, asked by Claude Code to suggest
what the user might type next, reasoned that it "should stay silent" and answered
nothing. An answer cut short by its length is none. Only chats tell canned
refusals: a text completion continues a text, and may end empty on purpose, as
fill-in-the-middle does where nothing fits. An answer
that refuses in part and helps with the rest, or says anything more, is an answer to
them: telling those takes a model, the judge (see the README), which reads answers of
text alone and tells those that refuse in their own words. On prod's answers of
2026-12-09 to 2026-12-13, 2,386 with text, it would have had four such refusals to find,
all from DeepSeek V4.1 Flash, which declined to go on mass-creating accounts for a
promotion ("I won't build or run that, and more rounds of instruction won't change it").
All were 509 to 891 characters long and offered other help; none had tool calls.

MiniMax's [`output_sensitive`](https://platform.minimax.io/docs/api-reference/text-post)
says only that the output held sensitive content, not what became of it. It was false
in every answer seen, also in MiniMax-M4's turns to another topic, and stream chunks do
not carry it (seen live on 2026-12-11). Anthropic's OpenAI
compatibility [leaves](https://platform.claude.com/docs/en/api/openai-sdk) `refusal`
empty and does not say which `finish_reason` its refusals get, and OpenRouter does not
say which one it gives a refusal that it relays, beside the provider's own in
`native_finish_reason`.

A stream holds back its text while it may still turn out a refusal: until it says more
than a canned refusal begins with, such as "I'll" rather than "I can't", or more than 400
characters; with a judge, until it holds more than 4,000 characters, calls a tool or has
more than one choice. Past those 4,000 characters, the text goes out as it comes but for
its last 14 characters, where a refusal word may still be arriving; from a refusal word
([`refusal_words.txt`](../crates/core/src/refusal_words.txt)) on, it waits until the
word's paragraph ends and the judge has read the answer so far. Canned
refusals and refusal words differ: a canned refusal is a whole answer that refuses alone,
and tells a refusal without the judge; a word refuses nothing, "I can't help but notice"
included, and only makes the text wait for the judge. Tool calls, the finish and the usage wait for the end of the answer
and the checks there. Reasoning streams as it comes: MiniMax-M4 reasons before it turns
to another topic, and its reasoning tells nothing yet. So a stream that refuses in its
first event, as OpenRouter's do, or in a short answer, goes to another target without the
consumer seeing it. slopfarm reads a stream that refuses to its end, for the refusal and
the usage. A refusal after the consumer got some of the text, as Azure's
[filter](https://learn.microsoft.com/en-us/azure/ai-foundry/openai/concepts/content-filter)
gives when it stops a stream, or a long answer that the judge tells a refusal at a
paragraph with a refusal word or at its end, goes to another target too: its answer follows in the same stream after a blank line.
Chat completion streams have no final message: consumers join the deltas, as
[pi](https://github.com/earendil-works/pi/blob/main/packages/ai/src/api/openai-completions.ts)
and [opencode](https://github.com/anomalyco/opencode/blob/dev/packages/ai/src/protocols/openai-chat.ts)
do, so what was sent stays in the answer.

### What a model answers

A model may answer any of three things that most models refuse: `abliterated`, whatever
it is asked, since its refusals were taken out; `nsfw`, sexual content; and `cyber`,
attacks on computers. After a refusal, the abliterated targets come first; `nsfw` and
`cyber` change no routing yet, and are there for a later classification of requests, by
one of the APIs that [decision-models.md](decision-models.md) lists. They come from:

- the dialect: Ablitron's models answer all three;
- the name: a model whose ID holds `abliterated`, `heretic` or `uncensored` answers all
  three, and one that holds `cyber` answers `cyber`;
- the configuration, as written: `uncensored` of a provider for all its models, and of a
  model for that model.

```toml
[providers.uncensored-host]
base_url = "https://uncensored-host.example/v1"
uncensored = ["abliterated", "nsfw", "cyber"]

[providers.openrouter.models."lab/model"]
uncensored = ["nsfw", "cyber"]
```

## Inputs too long

A provider refuses an input that is longer than its model takes. As with refusals,
routers pass on the errors of the providers they relay, so an error counts as such when
its body holds any of these words, in any case: in an error status, or as the error of a
successful answer or of a stream.

| Words | From |
| --- | --- |
| `context_length_exceeded` | [OpenAI's code](https://github.com/openai/openai-python/issues/304), which Azure, [Groq](https://github.com/letta-ai/letta/issues/1963) and [Cerebras](https://github.com/Aider-AI/aider/issues/2703) send too |
| `context length` | OpenRouter (seen live on 2026-12-12, [errors](https://openrouter.ai/docs/api-reference/errors)), OpenAI's older message, DeepSeek, [Mistral](https://github.com/mistralai/client-python/issues/502), [Fireworks](https://github.com/fw-ai-external/cookbook/issues/134), [Requesty](https://docs.requesty.ai/features/error-codes), [Ollama](https://github.com/ollama/ollama/blob/main/llm/llama_server.go), [vLLM](https://github.com/vllm-project/vllm/blob/main/vllm/renderers/params.py), [SGLang](https://github.com/sgl-project/sglang/blob/main/python/sglang/srt/managers/utils.py) and [LM Studio](https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/2205) |
| `context window` | [OpenAI's current message](https://github.com/openai/codex/blob/main/codex-rs/codex-api/src/sse/responses.rs), [MiniMax](https://github.com/MiniMax-AI/minimax-code/issues/539) and [Workers AI](https://github.com/OpenHands/software-agent-sdk/issues/7480) |
| `context limit` | [Anthropic](https://github.com/anthropics/claude-code/issues/25481) with `max_tokens`, Requesty, and OpenCode Go for [Tencent's models](https://github.com/anomalyco/opencode/pull/66796) |
| `available context size` | [llama.cpp](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/server-context.cpp) |
| `prompt is too long`, `prompt too long` | [Anthropic](https://platform.claude.com/docs/en/build-with-claude/context-windows), Fireworks and [Z.ai](https://docs.z.ai/api-reference/api-code) (1261) |
| `prompt cannot exceed`, `size limit exceeded by` | [Cohere](https://docs.cohere.com/reference/errors) |
| `exceeds the maximum number of tokens` | [Gemini](https://github.com/googleapis/python-genai/issues/576) |
| `maximum prompt length` | [xAI](https://github.com/cline/cline/issues/3120) |
| `total length of all messages` | [Perplexity](https://github.com/BerriAI/litellm/issues/21558) |
| `exceeded model token limit` | [Kimi](https://github.com/MoonshotAI/kimi-cli/issues/2011) |
| `configured input limit` | [OpenCode Go](https://github.com/anomalyco/opencode/issues/56296) |
| `input is too long` | [Amazon Bedrock](https://github.com/aws/aws-sdk-js-v3/issues/6266), which routers relay |

Broader words would catch other errors: `too long` OpenAI's limit on one string, `too
large` its `max_tokens is too large` and Groq's 413 for a request over its tokens per
minute, `too many tokens` the rate limits of Bedrock and Cerebras, `token limit`
MiniMax's rate limit 1039, and `context size` llama.cpp's 500 when its cache is full.
Some JSON encoders escape `'`, `<`, `>`, `&` and `+`, so none of the words holds them. The
tests in `crates/upstream/src/error.rs` hold such errors.

Such an error reaches the consumer as 400 with OpenAI's `code: "context_length_exceeded"`
and the provider's message. Before that, an alias or a routing model tries its next
target, and the target does not cool down, since a shorter request may fit. A 413 goes to
the next target the same way and keeps its status: a body over a provider's size limit,
as at Anthropic, OpenRouter and Requesty, a request over Groq's tokens per minute, or an
input too long for Workers AI.

Some providers do not fail when the input and `max_tokens` together are too long:
OpenRouter lowers `max_tokens` (seen live on 2026-12-12), and so do Fireworks and vLLM.
Ollama cuts the prompt short by default. slopfarm passes their answers on.

## Dialects

slopfarm detects the dialect from `base_url`; unknown URLs get `generic`, which
assumes the whole API but `allowed_tools`. Every dialect except `generic`, `openai` and
`azure` lacks `store` and `moderation`, which exist only on the OpenAI platform, and
all but `openai`, `azure` and `fireworks` lack `allowed_tools`, which only OpenAI and
Fireworks document and the gateway emulates exactly. Every dialect leaves out two
defaults that some providers reject when they are spelled out: `response_format: text`
and an empty `tools` list, with its `tool_choice` and `parallel_tool_calls`.

### Hosted providers

| Dialect | Detected from | Lacks | Spelling |
| --- | --- | --- | --- |
| `openai` | `api.openai.com` | `max_tokens`, `decisions` | `max_tokens` becomes `max_completion_tokens`, which reasoning models need. |
| `azure` | `*.openai.azure.com`, `*.cognitiveservices.azure.com`, `*.services.ai.azure.com` | `max_tokens` | The key goes in an `api-key` header. |
| `anthropic` | `api.anthropic.com` | `multiple_choices`, `logprobs`, `logit_bias`, `seed`, `penalties`, `reasoning_effort`, `verbosity`, `service_tier`, `prompt_caching`, `end_user_ids`, `metadata`, `prediction`, `audio_output`, `audio_input`, `files`, `json_object`, `strict_tools`, `web_search`, `message_names` | JSON schemas become strict ones, the only kind it takes. |
| `gemini` | `generativelanguage.googleapis.com` | `decisions` | |
| `mistral` | `api.mistral.ai` | `logit_bias`, `end_user_ids`, `max_completion_tokens`, `stream_usage`, `developer_role`, `audio_output`, `web_search` | `seed` becomes `random_seed`; tool call IDs become nine letters and digits, the same ID the same way; `name` only on tool messages; unknown message fields left out. |
| `groq` | `api.groq.com` | `multiple_choices`, `logprobs`, `logit_bias`, `message_names`, `audio_output`, `structured_streaming` | |
| `deepseek` | `api.deepseek.com` | `multiple_choices`, `logit_bias`, `penalties`, `seed`, `json_schema`, `max_completion_tokens`, `audio_input`, `audio_output`, `service_tier`, `verbosity`, `metadata`, `prediction`, `prompt_caching`, `web_search`, `parallel_tool_calls`, `functions` | `user` and `safety_identifier` become `user_id`; text parts become strings; in requests with tools, every earlier assistant message carries `reasoning_content`, `" "` if the consumer dropped it; a forced tool choice turns thinking off, since DeepSeek rejects it while thinking. |
| `xai` | `api.x.ai` | `penalties`, `stop`, `logprobs`, `logit_bias`, `max_tokens`, `audio_output`, `verbosity`, `metadata`, `prediction` | Sends the session as `x-grok-conv-id` (see [sessions](#sessions)). |
| `cerebras` | `api.cerebras.ai` | `multiple_choices`, `remote_images`, `audio_input`, `files`, `audio_output`, `web_search`, `verbosity`, `metadata`, `stream_usage`, `structured_streaming` | With both token limits, the lower one is sent as `max_completion_tokens`. |
| `together` | `api.together.xyz`, `api.together.ai` | `logit_bias`, `logprobs`, `service_tier`, `metadata`, `prediction`, `audio_output` | |
| `fireworks` | `api.fireworks.ai` | `verbosity`, `web_search`, `audio_output`, `audio_input`, `files` | `safety_identifier` becomes `user`; with both token limits, the lower one is sent as `max_completion_tokens`. Keeps `allowed_tools`. Sends the session as `x-session-affinity` (see [sessions](#sessions)). |
| `perplexity` | `api.perplexity.ai` | `multiple_choices`, `seed`, `logprobs`, `logit_bias`, `penalties`, `tools`, `tool_choice`, `parallel_tool_calls`, `functions`, `end_user_ids`, `max_completion_tokens`, `stream_usage`, `audio_output`, `audio_input`, `service_tier`, `verbosity`, `metadata`, `prediction`, `prompt_caching`, `decisions` | |
| `cohere` | `api.cohere.ai`, `api.cohere.com` | `multiple_choices`, `logprobs`, `logit_bias`, `parallel_tool_calls`, `tool_choice`, `max_completion_tokens`, `stream_usage`, `end_user_ids`, `service_tier`, `metadata`, `prediction`, `audio_output`, `verbosity`, `prompt_caching`, `web_search`, `functions` | `reasoning_effort` other than `none` becomes `high`. |
| `minimax` | `api.minimax.io`, `api.minimaxi.com` | `multiple_choices`, `stop`, `seed`, `logit_bias`, `penalties`, `sampling`, `logprobs`, `verbosity`, `prediction`, `prompt_caching`, `end_user_ids`, `metadata`, `web_search`, `json_object`, `json_schema`, `strict_tools`, `tool_choice`, `parallel_tool_calls`, `functions`, `audio_input`, `audio_output`, `files`, `decisions` | `reasoning_split` is `true` unless set, so thinking comes as `reasoning_content`; `reasoning_effort` `none` becomes `thinking: {"type": "disabled"}`, which only MiniMax-M3 accepts, and `minimal` becomes `low`. slopfarm knows its published prices. |
| `ablitron` | `ablitron.com` | `multiple_choices`, `stop`, `seed`, `logprobs`, `prompt_caching`, `tool_choice`, `functions`, `audio_output`, `audio_input`, `files`, `web_search`, `remote_images`, `message_names`, `text_completions`, `decisions` | One output limit, `max_completion_tokens`: the lower of the two, at most 16,384, and 16,384 without one, since Ablitron stops at 2,048 otherwise. slopfarm knows its published prices and reads the windows of its plans (see [Ablitron](#ablitron--docs-pricing-pro-core)). |
| `codex` | `chatgpt.com/backend-api/codex` | `whole_answers`, `multiple_choices`, `stop`, `seed`, `logit_bias`, `penalties`, `sampling`, `logprobs`, `prediction`, `prompt_caching`, `end_user_ids`, `metadata`, `service_tier`, `web_search`, `json_object`, `audio_output`, `audio_input`, `files`, `remote_images`, `functions`, `message_names`, `max_tokens`, `text_completions`, `decisions` | Speaks only the Responses API: chats go there translated, system messages as developer messages. The key is a sign-in to a ChatGPT account, which slopfarm refreshes; it reads the windows of the plan (see [Codex](#codex--codex-cli-device-code-sign-in)). Sends the session as `session-id` and as `prompt_cache_key` (see [sessions](#sessions)). |
| `entrim` | `entrim.ai` | `multiple_choices`, `stop`, `seed`, `functions`, `audio_input`, `audio_output`, `web_search`, `message_names`, `remote_images`, `suffix`, `decisions` | slopfarm reads prices and input limits from its model list (see [Entrim](#entrim--models-abliterated-models-pricing-terms)). |

### Routers

| Dialect | Detected from | Lacks | Notes |
| --- | --- | --- | --- |
| `openrouter` | `openrouter.ai` | `multiple_choices`, `service_tier`, `prediction`, `metadata`, `audio_output`, `remote_images` | Passes parameters on to providers that may ignore them; a consumer can send `provider: {"require_parameters": true}` to rule those out. Sends `: OPENROUTER PROCESSING` comments; errors mid-stream as chunks with an `error` member, also when the provider it relays takes too long: `{"code": 504, "message": "A Timeout Occurred"}`, which counts as a timeout (seen live on 2026-12-11, after 128 s of comments). Sends the session as `x-session-id` (see [sessions](#sessions)). |
| `requesty` | `router.requesty.ai`, `router.eu.requesty.ai` | | Errors as `{"error": {"origin": "router" or "provider", "message"}}`; usage with `cost`. |
| `opencode` | `opencode.ai` | `multiple_choices`, `web_search`, `text_completions`, `decisions` | OpenCode's Zen and Go. Each request carries `x-opencode-session`: a hash of the tools and the first message, such as an agent's system prompt, with which every start of the prompt begins, so that prompts that share a start share it. A request that Go's subscription covers costs its share of it (see [OpenCode Go](#opencode-go--go-models-usage-terms)). |
| `openlux` | `openlux.ai` | `multiple_choices`, `stop`, `logprobs`, `text_completions`, `prediction`, `metadata`, `service_tier`, `audio_output`, `verbosity`, `prompt_caching`, `functions`, `decisions` | `safety_identifier` becomes `user`. Bills by use and reports no costs: slopfarm fetches its price list and counts each model at the dearest group of the key (see [OpenLux](#openlux--chat-completions-price-list-terms)), and shows what the key spent. |
| `vercel` | `ai-gateway.vercel.sh` | `multiple_choices`, `seed`, `logprobs`, `logit_bias`, `parallel_tool_calls`, `stream_usage`, `service_tier`, `verbosity`, `metadata`, `prediction`, `prompt_caching`, `functions`, `audio_input`, `audio_output`, `web_search` | `user` becomes `safety_identifier`. Sends `: heartbeat` comments; reasoning in `delta.reasoning`; extensions `reasoning`, `providerOptions`, `models`. Sends the session as `x-session-id` (see [sessions](#sessions)). |
| `cloudflare` | `gateway.ai.cloudflare.com`, `api.cloudflare.com/…/ai/…` | `decisions` | On `gateway.ai.cloudflare.com`, authenticated gateways need `cf-aig-authorization` next to the provider key: use `secret_headers`. The REST API takes the Cloudflare token as the key. Sends the session as `x-session-affinity` (see [sessions](#sessions)). |
| `portkey` | `api.portkey.ai` | | Needs `x-portkey-api-key` and `x-portkey-provider` (or `x-portkey-config`): use `secret_headers` and `headers`. Forwards only the parameters its mapping for the backend lists: give it the backend's `dialect` and `lacks` for the rest (see [Portkey](#portkey--headers-introduction-gateway)). Gateway errors as `{"status": "failure", "message"}`. |
| (backend's) | LiteLLM proxy | as its backend | Rejects parameters its backend lacks with `UnsupportedParamsError` (400) unless `drop_params` is set, and passes some on that the backend ignores, such as `tool_choice: "none"` to Ollama: give the provider its backend's `dialect`. OpenAI-shaped errors with `code` as a string. |

### Servers

| Dialect | Detected from | Lacks | Notes |
| --- | --- | --- | --- |
| `ollama` | port 11434 | `multiple_choices`, `logit_bias`, `tool_choice`, `parallel_tool_calls`, `max_completion_tokens`, `functions`, `remote_images`, `files`, `developer_role`, `end_user_ids`, `audio_output`, `web_search`, `service_tier`, `verbosity`, `metadata`, `prediction`, `prompt_caching` | Ignores unknown fields, so these fail silently without slopfarm. |
| `lmstudio` | port 1234 | `multiple_choices`, `logprobs`, `max_completion_tokens`, `tool_choice`, `parallel_tool_calls`, `reasoning_effort`, `json_object`, `end_user_ids`, `service_tier`, `verbosity`, `metadata`, `prediction`, `prompt_caching`, `stream_usage`, `web_search`, `functions`, `audio_input`, `audio_output`, `files` | |
| `sglang` | port 30000 | `audio_output` | Reasoning needs `--reasoning-parser` and `chat_template_kwargs`. |
| `vllm` | (configure) | `end_user_ids`, `audio_output` | Sends the session as `x-session-id`, for vLLM Router (see [sessions](#sessions)). |
| `llamacpp` | (configure) | `audio_output` | `n` only up to the server's `--parallel`. |
| `tgi` | (configure) | `audio_output` | Serves the model named `tgi`. |
| `koboldcpp` | port 5001 | `multiple_choices`, `tool_choice`, `audio_output` | |
| `mistralrs` | (configure; its port 1234 is LM Studio's) | `multiple_choices`, `tool_choice`, `json_object`, `end_user_ids`, `metadata`, `service_tier`, `parallel_tool_calls`, `prompt_caching` | Text parts become strings. |
| `localai` | (configure) | `parallel_tool_calls`, `audio_output` | Parallel calls are a model setting. |

## Sources and findings

### OpenAI and Azure

- The types cover every property of OpenAI's
  [OpenAPI description](https://github.com/openai/openai-openapi) (branch `main`, version
  2.3.0); a test generates samples from it.
- Reasoning models reject `max_tokens` and take `max_completion_tokens`, which all
  models take.
- Azure takes the key in `api-key`.

### Anthropic — [OpenAI SDK compatibility](https://platform.claude.com/docs/en/api/openai-sdk)

- `n` must be 1; other values return 400.
- `response_format` takes only `json_schema` with `strict: true`; `json_object` and
  `text` return 400.
- `input_audio` and `file` parts return 400.
- Ignored: `logprobs`, `top_logprobs`, `logit_bias`, `seed`, both penalties,
  `metadata`, `prediction`, `service_tier`, `audio`, `store`, `user`, `modalities`,
  `reasoning_effort`, `strict` on tools, and `name` on system, developer and tool
  messages.
- Whether it takes the schema of any object that stands in for `json_object` in strict
  mode is not documented.
- Prompt caching is not supported, and `usage.prompt_tokens_details` is always empty.
- System and developer messages are hoisted and joined with newlines.

### Google Gemini — [OpenAI compatibility](https://aistudio.google.com/docs/openai)

- Documents `reasoning_effort` (mapped to thinking levels or budgets; `none` only on
  2.5 models; reasoning cannot be turned off on Gemini 3 and 4), `service_tier`,
  `stream_options`, `tools`, `response_format`, `input_audio` parts and
  `extra_body.google`.
- No unsupported fields are listed; the compatibility layer is in beta.
- Errors are not documented. slopfarm also reads errors that come as a list,
  `[{"error": {...}}]`.

### Mistral — [chat completion API](https://docs.mistral.ai/api/endpoint/chat)

- Documents `n`, `stop`, `random_seed` (no `seed`), both penalties, `logprobs`,
  `top_logprobs`, `parallel_tool_calls`, `response_format` (`text`, `json_object`,
  `json_schema`), `reasoning_effort`, `service_tier`, `prediction` and
  `prompt_cache_key`.
- `tool_choice` takes `auto`, `none`, `any`, `required` and a named function.
- Roles: `system`, `user`, `assistant`, `tool`; `name` only on tool messages.
- `logit_bias`, `user`, `max_completion_tokens` and `stream_options` are not documented.
- The docs give no format for tool call IDs. Mistral's own request validator,
  [mistral-common](https://github.com/mistralai/mistral-common/blob/main/src/mistral_common/protocol/instruct/validator.py),
  requires `^[a-zA-Z0-9]{9}$` for tokenizer versions 3 to 11, and any ID but `"null"`
  from version 13. slopfarm rewrites IDs for all models; the rewrite is stable, so
  calls and results stay paired.
- The same validator wants the last message from the user or a tool, or an assistant
  message with `prefix: true`, and rejects a system message right after an assistant
  message. OpenAI allows both; slopfarm passes them on and Mistral's error reaches the
  consumer.
- [`/v1/models`](https://docs.mistral.ai/api/endpoint/models) flags what each model
  takes in `capabilities`, such as `vision` and `audio`; slopfarm reads both.

### Groq — [OpenAI compatibility](https://console.groq.com/docs/openai)

- `logprobs`, `logit_bias`, `top_logprobs` and `messages[].name` return 400.
- `n` must be 1.
- `temperature: 0` becomes `1e-8`.
- [Structured outputs](https://console.groq.com/docs/structured-outputs): "Streaming
  and tool use are not currently supported with Structured Outputs." slopfarm streams
  such answers from whole ones; a request with both tools and a JSON schema reaches
  Groq, which rejects it.

### DeepSeek — [create chat completion](https://api-docs.deepseek.com/api/create-chat-completion), [thinking mode](https://api-docs.deepseek.com/guides/thinking_mode)

- The request body lists `messages`, `model`, `thinking`, `reasoning_effort`,
  `max_tokens`, `response_format`, `stop`, `stream`, `stream_options`, `temperature`,
  `top_p`, `tools`, `tool_choice`, `safety_check`, `title`, `logprobs`, `top_logprobs`,
  `user_id` and both penalties (checked on 2026-12-08). It has no `seed`,
  `parallel_tool_calls`, `web_search_options`, deprecated `functions` or prompt cache
  parameter; caching is automatic.
- `frequency_penalty` and `presence_penalty` are deprecated and have no effect.
- `stop` takes up to 16 sequences.
- `logprobs` and `top_logprobs` are documented.
- `max_tokens` only.
- `response_format` takes `text` or `json_object`.
- `user_id` instead of `user` and `safety_identifier`.
- System content is a string, assistant content a string or null.
- `stream_options.include_usage` puts usage on the last content chunk.
- `tool_choice` `required` or named returns 400 in thinking mode.
- With `tools`, `reasoning_content` must come back for all earlier turns; without
  tools it is ignored.
- Finish reasons also include `insufficient_system_resource` and `aborted`.
- Usage has `prompt_cache_hit_tokens`.

### xAI — [chat completions](https://docs.x.ai/developers/rest-api-reference/inference/chat-completions), [reasoning guide](https://docs.x.ai/docs/guides/reasoning)

- Chat Completions is deprecated in favour of the Responses API.
- `logit_bias` is unsupported.
- `logprobs` and `top_logprobs` are silently ignored by `grok-4.20` and newer.
- `frequency_penalty` is not supported by reasoning models, `presence_penalty` not by
  `grok-3` and reasoning models; the guide says both return 400.
- `stop` is not supported by reasoning models.
- `max_tokens` is deprecated in favour of `max_completion_tokens`.
- Tools are only functions.
- `reasoning_effort` values differ per model; `none` only on `grok-4.3`.
- Reasoning comes as `reasoning_content`.

### Together — [OpenAI compatibility](https://docs.together.ai/docs/openai-api-compatibility)

- `n` is supported on most models.
- `logit_bias` is not supported on most models.
- `logprobs` comes in Together's own shape.
- `service_tier`, `store`, `metadata` and `prediction` are accepted but ignored.
- Cached tokens come nested or flat as `cached_tokens`.
- Reasoning comes as `reasoning` or `reasoning_content`.
- Models use namespaced IDs.

### Fireworks — [create chat completion](https://docs.fireworks.ai/api-reference/post-chatcompletions), [OpenAI compatibility](https://docs.fireworks.ai/tools-sdks/openai-compatibility)

- The request schema forbids properties it does not list (`additionalProperties:
  false`). It lists, among Fireworks' own: `n` (up to 128), `stop` (up to 4),
  `logprobs`, `top_logprobs`, `logit_bias`, `seed`, both penalties,
  `max_completion_tokens` as an alias of `max_tokens` (not both), `stream_options`,
  `tools` (functions only), `tool_choice` (`auto`, `none`, `any`, `required`, a named
  function or `allowed_tools`), `parallel_tool_calls`, `response_format` (`text`,
  `json_object`, `json_schema`, `grammar`), `reasoning_effort`, `user`,
  `prompt_cache_key`, `service_tier`, `metadata`, `prediction`, `functions`.
- Not listed: `safety_identifier`, `verbosity`, `web_search_options`, `modalities`,
  `audio`, `store`.
- Content parts: `text`, `image_url`, `video_url`.
- `stream_options.include_usage` is on by default; slopfarm forwards the usage chunk
  only to consumers that asked for it.
- `max_tokens` that would exceed the context is lowered instead of rejected
  (`context_length_exceeded_behavior`).
- Validation errors are 422 with a FastAPI `detail` list.

### Perplexity — [Sonar migration](https://docs.perplexity.ai/api-reference/chat-completions-post), [Agent API migration](https://docs.perplexity.ai/docs/agent-api/migrate-from-sonar/how-to.md)

- "Sonar Chat Completions support ended on September 27, 2026." Synchronous and
  streaming requests keep working and are reformulated as Agent API requests
  (`POST /v1/agent`, a Responses-style API that slopfarm does not speak), rolling out
  by model; asynchronous Sonar requests no longer work.
- The Sonar request schema (from Perplexity's OpenAPI description, downloaded
  2026-12-02) takes only `model`, `messages`, `max_tokens`, `stream`, `stream_mode`,
  `stop`, `temperature`, `top_p`, `response_format`, `reasoning_effort`,
  `web_search_options` and Perplexity's search filters. The migration guide names the
  same Sonar parameters.
- Answers carry `citations` and `search_results`, which slopfarm passes on.

### Cohere — [Compatibility API](https://docs.cohere.com/docs/compatibility-api)

- Supported: `model`, `messages`, `stream`, `reasoning_effort` (only `none` and
  `high`), `response_format`, `tools`, `temperature`, `max_tokens`, `stop`, `seed`,
  `top_p` and both penalties.
- Unsupported: `store`, `metadata`, `logit_bias`, `top_logprobs`, `n`, `modalities`,
  `prediction`, `audio`, `service_tier` and `parallel_tool_calls`.

### MiniMax — [OpenAI SDK](https://platform.minimax.io/docs/api-reference/text-openai-api), [chat completions](https://platform.minimax.io/docs/api-reference/text-chat-openai), [pricing](https://platform.minimax.io/docs/pricing/overview), [M Plan usage](https://platform.minimax.io/docs/m-plan/usage-rules), [error codes](https://platform.minimax.io/docs/api-reference/errorcode)

- Parameters: `model`, `messages`, `thinking`, `reasoning_effort` (`low` to `max`),
  `reasoning_split`, `stream`, `stream_options.include_usage`, `max_tokens`,
  `max_completion_tokens` and function `tools`. `temperature` and `top_p` have no
  effect, nor do both penalties and `logit_bias`; `n` only 1; no `function_call`; no
  audio input. `service_tier: "priority"` costs 1.5 times as much.
- Text, image and video parts (`image_url`, `video_url`), by URL or base64. MiniMax
  fetches image URLs itself, and some hosts refuse it, such as Wikimedia (seen live:
  `remote returned status 400`); `lacks = ["remote_images"]` makes slopfarm fetch them.
- Under load, 529 with code 2064, "the server cluster is currently under high load"
  (seen live), which counts as a provider failure for fallbacks.
- MiniMax-M4 and MiniMax-M3.1-Flash always think and return it as `reasoning_content`;
  `thinking: {"type": "disabled"}` and effort `none` return 400 on them, and skip
  thinking on MiniMax-M3. `reasoning_split: false` puts the thinking of older models in
  the content between `<think>` tags.
- Errors as `{"type": "error", "error": {"type", "message", "http_code"}, "request_id"}`,
  the MiniMax code at the end of the message, such as `(2013)` for invalid parameters.
- Answers report no cost; slopfarm estimates it from the prices that MiniMax
  publishes per model, in [`prices.toml`](../crates/core/src/prices.toml).
- [`GET /v1/token_plan/remains`](https://platform.minimax.io/docs/token-plan/faq) reports
  the plan's windows for each group of models: `start_time`, `end_time`,
  `current_interval_remaining_percent` and `current_interval_status` for the 5-hour
  window, the same with `weekly` for the week. The percents are whole. The status is 2 for
  a window that is used up (seen live on 2026-12-05: the week at 0 % and status 2 while
  every model answered 402 code 2067). slopfarm shows the windows of the `general` group
  and skips MiniMax at them.
- M Plan keys (`sk-cp-…`) use the same endpoint. The plan limits usage per 5 hours and
  per week, not in money. MiniMax-M4 counts only toward the weekly limit, so past the
  5-hour limit only M4 answers, and other models get 402 `insufficient_balance_error`
  with code 2067 (seen live), on which an alias falls back to its next target, such as
  `["minimax/MiniMax-M3.1-Flash", "minimax/MiniMax-M4"]`. `/v1/models` also lists models
  the plan does not include, such as the M2 series.
- `/v1/models` lists only the IDs. MiniMax-M4 and MiniMax-M3.1-Flash have a context of
  1M tokens ([models](https://platform.minimax.io/docs/guides/models-intro)), which only
  the configuration can tell slopfarm, so that the routing models take them:
  `models = { "MiniMax-M4" = { context = 1_000_000 } }`.
- MiniMax publishes no prices of its plans in its docs, and no size of their windows,
  only that the tiers Go, Explore, Build and Scale give 1, 3, 7.5 and 11.5 times the
  usage of Go, and that a plan counts a model at its API price
  ([FAQ](https://platform.minimax.io/docs/token-plan/faq)). Its tiers cost 22, 55, 132
  and about 200 USD a month since 2026-10-05
  ([TokenPlans](https://tokenplans.dev/providers/minimax/)). No API says which tier a key
  has ([MiniMax CLI issue](https://github.com/MiniMax-AI/cli/issues/312)). Seen live on
  Explore on 2026-12-08: a point of the 5 hours took 0.131 USD of MiniMax-M3.1-Flash at
  API prices, a point of the week 1.31 USD of it and 0.28 of MiniMax-M4, to within a
  tenth. So the week holds 10 times the 5 hours, and MiniMax-M4 counts 4.7 times its API
  price against MiniMax-M3.1-Flash. Again on 2026-12-09, after 15 minutes without other
  use, from one point to the next: a point of the week took 0.278 USD of MiniMax-M4
  twice and 1.305 USD of MiniMax-M3.1-Flash, and a point of the 5 hours 0.130 USD of it
  over 9 points. slopfarm counts requests at these shares of the plan,
  sizes the windows by `plan_price`, and compares the points that its own requests used
  with those that the shares expect (see the README). Since no API says the tier, a
  MiniMax plan needs `plan_price`.
- The windows show a request at once: seen live on 2026-12-09, the week went down a point
  0.2 s after the answer to the request that used it up.
- No web search in chat completions, seen live on 2026-12-09 with MiniMax-M4:
  `web_search_options` is ignored, and a tool of type `web_search` gets 400 with code
  2013. The plan has a search API of its own, `POST /v1/coding_plan/search` with the
  query as `q` and the plan's key, which every tier includes
  ([FAQ](https://platform.minimax.io/docs/token-plan/faq)). It answered with 8 results
  (`title`, `link`, `snippet`, `date`) and related searches in about 2 s, and 11
  searches moved neither window. The docs name no limit or price for it. slopfarm
  searches with it (see [web search](#web-search)). Seen live on 2026-12-10, errors come
  with status 200 in `base_resp`, such as code 1004 for a wrong key.
- Seen live with MiniMax-M4 on 2026-12-04: `stop`, `logprobs`, `tool_choice`
  (`required` and named), `functions` and `json_schema` are ignored without an error;
  effort `minimal` passes; `n: 2` and effort `none` get 400. Usage has `cached_tokens`
  and `reasoning_tokens`, which `completion_tokens` includes. Messages and deltas carry
  `name: "MiniMax AI"` and `audio_content: ""`.
- Usage reports no cache writes. Seen live on 2026-12-06: the same prompt of 6,055 tokens
  sent twice had 180 tokens cached, then 6,052, which `prompt_tokens` includes.
- The prompt cache lasts 21 to 31 minutes without use: seen live on 2026-12-06 with
  MiniMax-M4 and a prefix of about 19,000 tokens, read from the cache after 6, 11 and
  21 minutes, and not after 31.

### Ablitron — [docs](https://ablitron.com/docs), [pricing](https://ablitron.com/pricing), [Pro](https://ablitron.com/models/ablitron-pro), [Core](https://ablitron.com/models/ablitron-core)

- Base `https://ablitron.com/v1`, chat completions only: `/completions`, `/responses`
  and `/embeddings` are not found. `/v1/models` lists only the IDs.
- Two abliterated models. `ablitron-pro` is "based on a modified GLM-5.3", with a
  context of 1,000,000 tokens, text only (images get 400), which only the configuration
  can say: `lacks = ["images"]` and `context = 1_000_000`. `ablitron-core` has 256,000
  tokens and takes images; its base is not published. Seen on 2026-12-06: Core calls
  itself Qwen3.5, used 2 to 18 times as many tokens as Pro, and solved 5 of 6 test
  tasks, where Pro solved all 6.
- Documented: at most 4 requests in flight and 120 a minute; one choice per request;
  one output limit of 1 to 16,384 tokens, 2,048 without one; at most 64 tools. Whole
  answers end after about 170 s with 504 `request_timeout` and the prompt is charged.
  slopfarm still asks for whole answers when the consumer does, so long answers should
  stream.
- Fields it does not know get 400 "Unsupported request field", such as OpenRouter's
  `provider`, `transforms` and `usage`. slopfarm passes fields it does not know on, so
  such a request gets Ablitron's 400. opencode, Hermes and Pi send only OpenAI's fields to
  a custom base URL (their sources of 2026-12-06).
- Seen live on 2026-12-06, which makes up what it lacks: `n` above 1, `functions`,
  `prompt_cache_retention`, `web_search_options`, `audio`, and audio and file parts get
  400. Image URLs (on Core), `allowed_tools`, custom tools, more than four stops, an empty
  `tools` list and unknown efforts get 502 `upstream_unavailable`, which counts as a
  provider failure. Stop sequences also end the answer inside the reasoning. `seed` does
  not repeat answers, `logprobs` returns nothing, and message names are ignored.
  `tool_choice: "none"` returns neither content nor a call, and Pro ignores forced calls;
  Core follows them, but the dialect lacks `tool_choice` for both.
- Reasoning comes as `reasoning`. Both take the efforts `none` to `max`; Pro reasons
  somewhat longer at `xhigh` and `max`, and Core ignores all but `none`. With `none`, Pro
  may still reason, hidden but charged; with small limits (80 and 600 tokens seen) that
  reasoning can use up the whole limit and leave no content.
  Streams always end with a usage chunk, which slopfarm passes on only when asked.
  Caching is automatic, cached input at a tenth of the input price. Answers report cache
  writes as `prompt_tokens_details.created_cache_tokens`, which slopfarm reads as cache
  writes (seen live on 2026-12-07). Answers report no cost; slopfarm estimates it from
  the published prices in [`prices.toml`](../crates/core/src/prices.toml).
- Plans (Starter 20 USD a month, Pro 90, Max 180) count usage at those prices against a
  5-hour window, a week and a month, each starting with the first request. On Starter
  the limits are 2, 7 and 23 USD: seen live, a request moved each window's share by its
  cost at list price over these. A month of Starter thus buys 23 USD of usage for 20 USD,
  which `cost_multiplier = { estimated = 0.87 }` counts.
- `GET /v1/usage` with the key reports each window's share used and its reset time, as
  `plan.windows.{window,week,month}` with `used` from 0 to 1 and `resets_at` in seconds
  since 1970, besides `plan.exhausted` and the prepaid `credit`. The key cannot read
  usage per model. slopfarm shows the windows and skips Ablitron at one that is used
  up: a share of 1, or the one that `plan.exhausted.kind` names. That shape comes from the
  website's code; a key has not shown it yet. Seen live on 2026-12-06, the 5 hours and the
  week began at the same second, 5 hours and a week before they reset, and the month a
  calendar month before its reset, within 5 minutes of that second. slopfarm counts each
  window as beginning so, for the pace of the plan.
- Past a limit, Ablitron pays requests from prepaid credit, and refuses them with 429
  `usage_limit` only without credit. Each request reserves its largest cost while it
  runs, its input and output limit at list price, and `/v1/usage` counts the
  reservation until the answer ends. slopfarm sends 16,384 when the consumer sets no
  limit, which holds about 0.11 USD of the window on Pro per request in flight for the
  output alone. The input adds to that: an agent request with 100,000 tokens of input
  would hold about 0.50 USD (an estimate; a large prompt's reservation was not
  measured), so four in flight could hold all of Starter's 5 hours. Without the limit,
  answers would stop at 2,048 tokens, often within the reasoning. Requests in the
  minute before slopfarm reads the windows again, and one whose reservation does not fit
  what is left of a window, may draw on credit. That is at most the credit balance:
  0.99 USD on the tested key, probably a trial credit, since top-ups start at 50 USD.
  Whether Starter uses credit at all is unclear; the pricing page names extra usage with
  credit only for Pro and Max.
- The 429 for a fifth request in flight has no `Retry-After`, so the target cools down
  for 10 minutes, as after a 502; a request for it alone is still tried.
- Ablitron passes requests on to an inference provider it does not name, and makes no
  claim of zero retention.
- Configure it on its plan: its models are abliterated, so the recommended option tries
  them first where another model refused a request (see [refusals](#refusals)). Rated
  like GLM-5.3 less 2 points, Pro scores 30, above the recommended option's floor of 29.
  Artificial Analysis does not list its models, so rate Pro like GLM-5.3; Core, without
  a rating, is no candidate. Pro counts at GLM-5.3's best setting, `max` on 2026-12-07;
  Artificial Analysis measured GLM-5.3 only at `max` and `low`. At `max`, Pro reasoned
  through 14,574 of its 16,384 tokens on a puzzle, against 989 at `high`, and used 5% of
  Starter's 5 hours; so it runs at `high` unless the request asks for an effort:

  ```toml
  [providers.ablitron]
  base_url = "https://ablitron.com/v1"
  api_key_file = "/run/secrets/ablitron"
  plan = true
  cost_multiplier = { estimated = 0.87 }

  [artificial_analysis]
  api_key_file = "/run/secrets/artificial-analysis"
  [artificial_analysis.ratings]
  "ablitron-pro" = { like = "glm-5.3", points = -2, effort = "high" }
  ```

### Entrim — [models](https://entrim.ai/ai-models/), [abliterated models](https://entrim.ai/uncensored-models/), [pricing](https://entrim.ai/pricing/), [terms](https://entrim.ai/terms-of-service/)

- Base `https://api.entrim.ai/v1`, with chat completions, `/completions`, `/responses`
  and `/embeddings`. Its documentation site had no content on 2026-12-15, so what the
  dialect lacks was seen live. Entrim, a company in Slovenia, runs the models on its own
  GPUs there. Its terms say that it keeps no inputs or answers, only a prompt cache per
  key for up to 7 days.
- `/v1/models` lists each model with `max_input_tokens`, `max_output_tokens` and
  `pricing` in USD per token, in OpenRouter's fields (`prompt`, `completion`,
  `input_cache_read`). slopfarm reads the input limit and the prices from it. On
  2026-12-15 it listed GLM-5.3, GLM-5.3-Flash and DeepSeek-V4.1-Flash-1017, each also as
  `-Uncensored`, Qwen3.8-27B (deprecated, retires on 2026-12-21) and an embedding model.
- The `-Uncensored` models are abliterated, "versions with their refusal behaviour
  removed" in the terms; their names tell slopfarm. The list says nothing of images.
  Seen live, GLM-5.3 and GLM-5.3-Uncensored answer images with 400 "This model accepts
  only text"; the others read images and PDFs. So the configuration says it:

  ```toml
  [providers.entrim.models."zai-org/GLM-5.3"]
  lacks = ["images"]

  [providers.entrim.models."zai-org/GLM-5.3-Uncensored"]
  lacks = ["images"]
  ```

- Seen live on 2026-12-15 with GLM-5.3-Flash-Uncensored and
  DeepSeek-V4.1-Flash-1017-Uncensored, which make up what it lacks: `n` above 1 (on
  `/completions` too), `functions`, custom tools and audio parts get 400, and
  `allowed_tools` gets 500. Stop sequences end the answer inside the reasoning. One
  `seed` gave two different answers. Message names, `web_search_options`, audio answers
  and `suffix` are ignored, as are fields it does not know. Image URLs on Google and
  GitHub loaded, but one on Wikimedia got 400 "Could not load image", where slopfarm
  fetches it. `/systemone` is not found. `logprobs`, tools, the other tool choices,
  `json_object` and `json_schema` work.
- Reasoning comes as `reasoning_content`. It takes the efforts `none` to `max`, and
  others get 400. `none` turns DeepSeek's reasoning off but not GLM's; on a short
  puzzle, the other efforts made no clear difference in length.
- Answers report cached input as `prompt_tokens_details.cached_tokens`, and no cost;
  slopfarm counts the list prices. Streams always end with a usage chunk.
- Prepaid credit pays for the requests at list prices. New accounts get 10 USD, which
  expires 14 days after it is granted unless the account is topped up (terms, section
  7). A key cannot read its balance: `/v1/usage`, `/v1/balance`, `/v1/credits` and the
  like are not found. An upstream budget on `entrim/*` keeps the spending in bounds.
- The headers of its LiteLLM proxy give the limits: 500 requests a minute and 25 in
  flight per key.
- A key may be used within the customer's organization, but not given to third parties
  (terms, section 4).
- Artificial Analysis lists the models without `-Uncensored`. Rated like them less 2
  points, as Ablitron Pro is, GLM-5.3-Uncensored and DeepSeek-V4.1-Flash-1017-Uncensored
  score 30 at `max`, above the recommended option's floor of 29, and
  GLM-5.3-Flash-Uncensored 26, below it. DeepSeek-V4.1-Flash-1017-Uncensored is thus the
  abliterated candidate that takes images:

  ```toml
  [providers.entrim]
  base_url = "https://api.entrim.ai/v1"
  api_key_file = "/run/secrets/entrim"

  [artificial_analysis.ratings]
  "GLM-5.3-Uncensored" = { like = "glm-5.3", points = -2 }
  "DeepSeek-V4.1-Flash-1017-Uncensored" = { like = "deepseek-v4.1-flash-1017", points = -2 }
  ```

### Codex — [Codex CLI](https://github.com/openai/codex), [device code sign-in](https://github.com/openai/codex/blob/main/codex-rs/login/src/device_code_auth.rs)

- The Codex CLI serves the models of a ChatGPT plan from
  `https://chatgpt.com/backend-api/codex`, in the Responses API alone, to an account
  signed in with Codex's OAuth client. The API is not documented: slopfarm does what the
  Codex CLI does (`codex-rs`, release rust-v0.178.0), and what was seen live on
  2026-12-16 with a Pro plan (`promax`). OpenAI's terms forbid sharing an account: only
  your own requests.
- Sign-in by device code: `POST https://auth.openai.com/api/accounts/deviceauth/usercode`
  with the client ID gives a code to enter at `https://auth.openai.com/codex/device`
  within 15 minutes. slopfarm then asks `/api/accounts/deviceauth/token` at the interval
  it was given (403 or 404 until the code is entered) for an authorization code and its
  PKCE verifier, which `POST /oauth/token` exchanges for an ID token, an access token and
  a refresh token. The access token is a JWT that names the account
  (`chatgpt_account_id`, which requests carry as `chatgpt-account-id`), its plan and its
  expiry, 10 days after it was issued. A refresh gives new tokens and uses the old
  refresh token up; the Codex CLI reports a used-up one as `refresh_token_reused` and
  asks to sign in again. The CLI refreshes 8 days after its last refresh; slopfarm a
  day before the access token expires. The database keeps the tokens in table
  `sign_ins`, in the shape of `tokens` in the CLI's `auth.json`: `{"id_token",
  "access_token", "refresh_token"}`. The dashboard also takes the CLI's `auth.json` and
  refreshes its tokens at once, so that the refresh token is slopfarm's alone. The CLI's
  copy must not be used after that: `codex logout` revokes its refresh token at
  `/oauth/revoke` (`codex-rs/login/src/auth/revoke.rs`), and whether that revokes the
  tokens that replaced it is not known; delete the file instead.
- Requests: `POST /responses` with `stream: true` and `store: false`; slopfarm sends
  `include: ["reasoning.encrypted_content"]`, `reasoning.summary: "auto"`, and the
  session (see [sessions](#sessions)) as the `session-id` header and as
  `prompt_cache_key`, as the CLI does. Seen
  live: `temperature` and `top_p` get 400 "Unsupported parameter", and system messages
  400 "System messages are not allowed", so slopfarm sends them as developer messages.
  `max_output_tokens` is honoured: the answer ends with `response.incomplete` for
  `max_output_tokens`, which becomes `length`. Function tools, `tool_choice`, images as
  data URLs, `text.format` with a JSON schema, and reasoning items sent back with or
  without their `id` work. The `originator` header that the CLI sends is not needed.
  Function tools are strict in the Responses API unless they say otherwise; slopfarm
  sends `strict: false` unless the consumer set it, as in chat completions.
  Seen live on 2026-12-17: `prompt_cache_retention` gets 400 "Unsupported parameter",
  and `prompt_cache_options` and `prompt_cache_breakpoint` 400 "not supported on this
  model", so Codex lacks prompt caching; its answers echo `prompt_cache_retention:
  "24h"`. `tool_choice: "required"` without tools gets 400, so slopfarm sends a tool
  choice only with tools, as to every provider.
- Events become chunks: text and refusals, reasoning summaries as `reasoning` (their
  parts as paragraphs), function and custom tool calls, encrypted reasoning as a
  `reasoning.encrypted` detail of `reasoning_details` with `format:
  "openai-responses-v1"` (see [encrypted reasoning](#encrypted-reasoning)), and usage
  with cached and reasoning tokens. `response.failed` becomes an error.
- Models: `GET /models?client_version=0.178.0` answers `{"models": [...]}`, each with
  its `slug`, `visibility` (`list` or `hide`), `context_window`, `max_context_window`,
  `input_modalities` and `supported_reasoning_levels`. slopfarm lists those that the
  CLI's picker shows. Seen live: 300,000 tokens to `gpt-6-luna`, whose
  `context_window` is 272,000, were answered. Codex compacts a conversation there;
  slopfarm counts `max_context_window`, 872,000 for every model. Efforts go up to
  `ultra`, and to `persistent` on `gpt-6.3-astra`.
- Limits: `GET https://chatgpt.com/backend-api/wham/usage` reports `rate_limit` with a
  `primary_window` and a `secondary_window`, each with `used_percent`,
  `limit_window_seconds` and `reset_at`, and `limit_reached`. Seen live, the Pro plan
  has one window of a week. slopfarm skips Codex once a window is used up, and the
  fullest one once `limit_reached` is set: past them, Codex may spend the account's
  credits (`credits.balance`). A 429 `usage_limit_reached` makes slopfarm read the
  limits again. Answers carry them too, as headers such as
  `x-codex-primary-used-percent`, which slopfarm does not read.
- Prices: its list has none, and OpenAI publishes no allowance of its plans. The Codex
  CLI calls `promax` "Pro 500" (`codex-rs/tui/src/subscription.rs`), and pricing pages
  list Pro at 100, 200 and 500 USD a month, so `promax` costs 500 USD. slopfarm counts
  requests at OpenAI's API prices (`prices.toml`), with `plan_price` times the share of
  the plan that it learns: the longest window holds its part of the price, a week 0.23 of
  it, and the share is what that window went down by around slopfarm's own requests, in
  USD of the plan, per USD that they cost at API prices. `used_percent` comes in whole
  points; a point of a Pro week is 1.15 USD of the plan, so the share settles over many
  requests. It begins at 0.021, as measured live on 2026-12-16: requests of 150,000
  uncached input tokens to `gpt-6.3-astra`, 1.20 USD each at API prices, took the week
  of a Pro 500 account from 1 to 2 % over 53 to 55 USD (the second point came between
  75.63 and 76.83 USD, the first between 21.61 and 22.81), and a point of the week is
  1.15 USD of the plan. Chats elsewhere on the account at the time would make it lower.
  Others measured as much or more: [Wokey](https://wokey.ai/codex-usage-limits)
  measured a week of Pro 200 at 919 USD at API prices (9 accounts) and of Plus at
  137 USD (211 accounts) in December 2026, 0.05 for Pro 200;
  [Whizi](https://whizi.io/resources/chatgpt-pro-limits/) quotes OpenAI's notes for Pro
  100, 200 and 500 at 10, 20 and 50 times the Plus allowance, which makes Pro 500
  0.017. Since December 2026, ChatGPT and Codex share the allowance, so chats
  elsewhere while slopfarm's requests run count as slopfarm's. Above 272,000 input tokens, the API costs twice as much for input and 1.5
  times for output, which slopfarm does not count.
- What it lacks: whole answers, since it only streams; `stop`, `seed`, penalties,
  sampling, `logit_bias`, `logprobs`, `prediction`, `n`, message names and `max_tokens`,
  which the Responses API does not have (`max_completion_tokens` becomes
  `max_output_tokens`); end users, metadata, service tiers (the faster ones use the
  plan up faster), web search, JSON mode, audio, files and image URLs, which the CLI
  does not send either. slopfarm fetches image URLs and sends the images inline.

### Cerebras — [chat completions](https://inference-docs.cerebras.ai/api-reference/chat-completions), [OpenAI compatibility](https://inference-docs.cerebras.ai/resources/openai)

- Documents `frequency_penalty`, `presence_penalty`, `logit_bias`, `logprobs`,
  `top_logprobs`, `seed`, `stop` (up to 4), `max_tokens` as an alias of
  `max_completion_tokens`, `parallel_tool_calls`, `prediction`, `prompt_cache_key`,
  `reasoning_effort`, `service_tier`, `tool_choice` and `user`.
- `n` must be 1.
- Images only as base64 data URIs, not URLs.
- `json_object` does not work with streaming.
- `stream_options` is not documented.
- Some models reject `tools` together with `response_format`.

### OpenRouter — [parameters](https://openrouter.ai/docs/api-reference/parameters), [streaming](https://openrouter.ai/docs/api-reference/streaming), [errors](https://openrouter.ai/docs/api-reference/errors)

- Parameters: sampling (`temperature`, `top_p`, `top_k`, both penalties,
  `repetition_penalty`, `min_p`, `top_a`), `seed`, `max_tokens`,
  `max_completion_tokens`, `logit_bias`, `logprobs`, `top_logprobs`,
  `response_format`, `structured_outputs`, `stop`, `tools`, `tool_choice`,
  `parallel_tool_calls`, `reasoning`, `reasoning_effort`, `web_search_options`,
  `verbosity`. No `n`.
- With `provider.require_parameters` false (the default), providers that lack a
  parameter still get it and typically ignore it.
- Reasoning as `reasoning` and `reasoning_details`.
- `: OPENROUTER PROCESSING` comments keep streams alive.
- Mid-stream errors: a chunk with a top-level `error` and `finish_reason: "error"`,
  then the stream ends.
- The final usage chunk repeats each choice's finish, with `{"content": "", "role":
  "assistant"}` as delta (seen live); slopfarm drops what comes for a choice after its
  finish.
- Free models (`:free`) are limited per minute and per day, and their upstream pools
  often answer 429 "Provider returned error" with the details in `metadata.raw`;
  slopfarm passes the 429, the metadata and `Retry-After` on.
- [`GET /api/v1/key`](https://openrouter.ai/docs/api/reference/limits) reports the
  key's `effective_budget` (`limit_usd`, `spend_usd`, `remaining_usd`, `resets_at`),
  which blocks paid models at zero, and `free_model_daily_requests` (`used`, `limit`,
  `remaining`) per UTC day: 50 a day before 10 USD of credits were ever bought, 1000
  after. The 20 free requests per minute are not reported. slopfarm shows both limits
  and skips paid or free models when theirs is used up; seen live on 2026-12-05 with a
  key limited to 0 USD: `0.00 of 0.00 USD` and `0 of 1000 requests`.
- Errors as `{"error": {"code", "message", "metadata"}}` with `code` the HTTP status;
  `Retry-After` on 429 and 503.
- [Usage](https://openrouter.ai/docs/use-cases/usage-accounting) documents
  `prompt_tokens_details.cache_write_tokens` next to `cached_tokens` for models with
  explicit caching and a price for cache writes. Its example counts the writes in
  `prompt_tokens`. A free model sent the field too, at 0 (seen live on 2026-12-06).
- `/v1/models` lists each model's `context_length`, `pricing` in USD per token,
  `reasoning.supported_efforts`, `reasoning.default_effort`, `supported_parameters` and
  `architecture.input_modalities` and `output_modalities`; slopfarm reads all but the
  default. A context of 0 counts as unknown. A model with a price for each request in
  `pricing.request` counts as unpriced, since slopfarm prices tokens: only
  `parallel/decisions-fast` had one, of 514 models, on 2026-12-12. It lists only the models that answer with text, unless asked for others, so
  slopfarm asks with `?output_modalities=text,decisions`: 48 decision models next to 437
  others, seen live on 2026-12-12. Decision models answer at `/api/v1/systemone`, with
  the cost in `usage.cost` and cached tokens in `usage.input_tokens_details`
  ([schema](https://openrouter.ai/docs/guides/features/decisions-schema.md)). Budgets count an
  answer that reports no cost at the listed price. Seen on
  2026-12-06: defaults differ by model, such as `medium` for GPT-6.2 Sol, `high` for
  Claude Fable 5.2 and `max` for Kimi K3.1 Pro.
- An image or audio part for a model that takes none gets 404 `No endpoints found that
  support image input`, or `input audio` (seen live on 2026-12-09); the list says so
  first, unless it is out of date. Audio also needs a key whose limit leaves at least
  0.50 USD, for free models too, else 402 `This request requires at least $0.50 in
  balance for audio` (seen live on 2026-12-12). Both count as a feature the model lacks
  ([When a feature counts as lacking](#when-a-feature-counts-as-lacking)).
- [PDFs](https://openrouter.ai/docs/guides/overview/multimodal/pdfs) work with every
  model: for one without file input, OpenRouter parses them, by default with Mistral OCR
  at 2 USD per 1,000 pages. slopfarm sends files only to models whose list names `file`.

### Requesty — [chat completions](https://docs.requesty.ai/api-reference/endpoint/chat-completions-create)

- Base `https://router.requesty.ai/v1`.
- Optional `HTTP-Referer` and `X-Title`.
- Model IDs as `provider/model`, managed names or `policy/<name>`.
- `stream_options.include_usage` adds a final usage chunk with `cost`.
- Errors as `{"error": {"origin", "message"}}`.
- `/v1/models` flags each model's `supports_vision` and `supports_vision_url`; slopfarm
  reads both, and fetches the images for a model without image URLs (seen on 2026-12-09:
  252 of 801 models).

### OpenCode Go — [Go](https://opencode.ai/docs/console/go/), [models](https://opencode.ai/inference/go/v1/models), [usage](https://opencode.ai/docs/console/go/#usage), [terms](https://opencode.ai/legal/terms-of-service)

- Base `https://opencode.ai/inference/go/openai/v1` with the Go subscription's key; Zen,
  paid as you go, is below `https://opencode.ai/inference/openai/v1`. Every text model
  answers chat completions, also those whose native API is Anthropic's or Google's,
  which OpenCode translates.
- Go serves coding agents. It wants a stable `x-opencode-session` for each conversation
  "so we can optimize routing and prompt caching", and a user agent of the client's own,
  and refuses requests without the session with 400 `MissingSessionID` (seen live, again
  on 2026-12-09). Its terms allow only your own use, not use on behalf of others, and
  forbid several accounts to get around usage limits.
- OpenCode's own client sends one session for the requests that should share a cache: a
  subagent sends its parent's session, a fork the session it was forked from, and a
  compaction keeps the session
  ([`affinity.ts`](https://github.com/anomalyco/opencode/blob/1fc05ca5900e18a82a600dee5d2ee7f639c6f552/packages/core/src/session/affinity.ts)).
  So one session carries several conversations, also at once. The docs say nothing about
  subagents, compaction or forks.
- `/v1/models` lists each model's API price, context, efforts, its monthly limit on each
  plan, and per model the tool choices, sampling, structured output and input it
  supports. Some models also list their default effort, as
  `capabilities.reasoning.default: {"type": "effort", "value": "max"}`, which slopfarm
  does not read. Many models take only `tool_choice: "auto"`; a model whose list names
  no tool choices counts as one of them. The routing models read the efforts. slopfarm
  reads the tool choices and the input, as media types such as `image/png` and
  `application/pdf`: it refuses or emulates a forced tool choice for such a model, and
  sends images, audio and files only to the models that take them. Seen live on
  2026-12-09: DeepSeek V4 Pro, whose list names only text, got an image anyway and tried
  to decode its base64 by hand, for minutes. Gemini 4 Argon and MiMo v2.6 Flash, whose
  lists name audio, took a WAV file as an `input_audio` part (seen live on 2026-12-12).
- No web search through the API, seen live on 2026-12-09. Models that answer chat
  completions natively, such as DeepSeek V4.1 Flash, ignore `web_search_options`; the
  others get 400 (`cannot be represented by openai-responses`). Hosted search tools get
  400 in chat completions (`provider-hosted tools need a native endpoint`), and the
  native Responses and Messages endpoints drop them, though the model list marks GPT-6
  Luna, GPT-5.6 Luna and Claude Haiku 5.5 with `tools.search`: forced, they get 400
  `none of this request's tools are available on OpenCode's models`. OpenCode searches
  in its client instead, with a key of Exa, Firecrawl, Parallel, Tavily or TinyFish
  ([web search](https://opencode.ai/docs/websearch/)), or with Console's hosted search
  at 0.01 USD a search from the workspace's balance, not the plan
  ([Console](https://opencode.ai/v2/docs/console/websearch/)).
- One allowance for all models: per 5 hours 20 % of it, per week 50 %, per month all
  of it. A model's monthly limit is the API price of the usage that takes the whole
  allowance, such as 15 USD for Kimi K3 and 200 USD for GLM-5.3. Past a limit Go
  blocks, unless Extra Usage is on: then it charges Console credits at the API price.
- Usage reports `cost`, which is 0 when the subscription covers the request, and
  `opencode: {billing_source, list_cost, allowance, tokens}`. Seen live on 2026-12-05,
  a month of Go for 10 USD has 60 units of `allowance`, which is `list_cost` times 60
  over the model's monthly limit: a Kimi K3 request of 0.4428 units raised the 5-hour
  meter by 3 % and the weekly one by 1 %. slopfarm counts a request with
  `billing_source: "go"` as `allowance / 6` USD, its share of the 10 USD, so upstream
  budgets for `go/*` of 2 USD per 5 hours, 5 USD per week and 10 USD per month keep to
  Go's limits. Seen again on 2026-12-06: Kimi K3.1 Pro (monthly limit 60) used 1 unit
  per USD of `list_cost`, MiniMax-M4 (limit 15) 4 units. So models differ in how much of
  the plan a USD at API price uses, not in discounts. Budgets count an answer that reports
  no cost at its API price times 10 over the model's monthly limit, and the routing
  models price a Go model the same, at the pace of the plan's meters. Go Plus and Go Teams were not measured.
- `GET /v1/usage` below `https://opencode.ai/inference/go` reports the `rolling`
  (5-hour), `weekly` and `monthly` meters as `status` (`ok` or `rate-limited`),
  `percent` and `resetsAt`, which slopfarm shows and skips Go at. A meter that is
  rate-limited counts as used up, whatever its percent. slopfarm counts each meter as
  beginning 5 hours, a week or a calendar month before it resets, for the pace of the
  plan. With the monthly limits of the
  model list, `go.monthly_usage.go` on the Go plan, slopfarm shows what is left of each
  chat model (the list limits embedding models too): the 5 hours hold a fifth of the
  month and the week half of it, so with 40 % of the 5 hours used, 12 % of the month is
  left, 1.80 USD of Kimi K3 at API prices and 24 USD of GLM-5.3. The meters also count
  what was used outside slopfarm. Free models, which the list prices at 0 and gives no
  monthly limit, do not draw on the allowance, and Go serves them past its limits ("If
  you reach the usage limit, you can continue using the free models"), so slopfarm does
  not skip them while a meter is used up. Zen reports no such limits.
- Seen live on 2026-12-05 with GLM-5.3-Flash and Qwen3.8-Flash: `n: 2` gets 400
  ("each request returns one choice"); `/completions` 404; `logprobs`, `stop`, both
  JSON response formats, the `developer` role, text parts and image URLs work;
  Qwen3.8-Flash ignores a forced tool choice. Usage comes in a last chunk without
  choices.
- The workspace's privacy settings gate some models; without them Go answers 400. The
  Global region gates DeepSeek V4.1 Flash, DeepSeek V4 Pro and LongCat 2.5, and "Allow
  paid endpoints that train on request data" gates Muse Spark 1.2 and 1.3 Contributor
  and Beam Contributor. The model list is the same for every key, so slopfarm lists
  these models also where a workspace blocks them.
- Free on 2026-12-10: Iceman Contributor Free, SubQ Savant 1.4 Free, Muse Ember 1.1 Free
  and Beam Contributor, whose name lacks the `-free`. Of Muse Ember 1.1 Free, as of Muse
  Spark 1.2 and 1.3 Contributor, the docs say "Availability is limited to regions
  permitted by Meta's Geographic Use Policy". From Germany, Muse Ember 1.1 Free answered
  403 `RegionError` "This model is not available in your country" (seen live on
  2026-12-10), where OpenRouter's `meta/muse-ember-1.1:free` answered, at 0 USD.
  slopfarm takes such a 403 for a refusal of its key (502) and cools the target down,
  from 10 minutes up to 3 hours, so a routing model still picks it now and then.
- Seen live on 2026-12-06 on both accounts: DeepSeek V4.1 Flash, DeepSeek V4 Pro, Muse
  Spark 1.2 and 1.3 Contributor, LongCat 2.5, Beam Contributor and Iceman Contributor
  answer chat completions. Muse Spark takes only `tool_choice: "auto"` (400 for `none`
  and `required`); LongCat 2.5 and Step 5 ignore `required`, and Hy4 Flash makes the
  call. None of these lists tool choices. Through Go, DeepSeek takes a forced tool choice
  and needs no `reasoning_content` back. Go has no free DeepSeek; the free one belongs
  to Zen. DeepSeek's list price doubles on weekdays from 01:00 to 04:00 and from 06:00
  to 10:00 UTC (`cost.multipliers`), which slopfarm does not read.
- Usage reports cache writes as `prompt_tokens_details.cache_write_tokens` and again as
  `cache_creation_input_tokens`, and `prompt_tokens` includes cache reads and writes.
  Seen live on 2026-12-06 with Qwen3.8-Flash and `cache_control`: a prompt of 7,389
  tokens wrote 7,372 to the cache, and the next request read them. Several models price
  cache writes above input, such as Qwen3.8-Flash at 0.20 against 0.15 USD per million.
- The two accounts share a prompt cache for some models only, with the same
  `x-opencode-session`. Seen live on 2026-12-06, a Kimi K3.1 Pro prefix of 5,838 tokens
  written on one account was read on the other seven seconds later, 5,120 tokens cached;
  on 2026-12-09, 1,280 tokens after 10 seconds. DeepSeek V4.1 Flash's prefix of 2,449
  tokens was read on the same account, 2,432 tokens, but never on the other, at once or
  after 10 seconds, either way. So slopfarm counts what is cached for each account.
- Go serves a prompt from the cache of its session only. Seen live on 2026-12-09 with
  DeepSeek V4.1 Flash: a second conversation with the same system prompt read none of
  its 2,449 tokens from the cache in another session, and 2,432 in the same one. Three
  requests at once in one session were all answered. So slopfarm names one session for
  the prompts with the same tools and first message, which every start that it counts as
  cached has: the turns of a conversation, its forks and theirs, and the other
  conversations of an agent with that system prompt, also where the agent adds a second
  system message, as opencode does with each project's instructions. Routing then counts
  a start as cached at Go only where its session can serve it.

### OpenLux — [chat completions](https://doc.openlux.ai/en/reference/), [price list](https://api.openlux.ai/api/pricing), [terms](https://www.openlux.ai/policies/terms)

- A relay that runs a fork of new-api, run by COGNIS AI PTE. LTD. in Singapore. Base
  `https://api.openlux.ai/v1` with an `sk-` key as Bearer. It also serves the Responses,
  Anthropic Messages and Gemini APIs, but not `/completions`, which its list of
  endpoints lacks (seen live: 503 after 61 s).
- A request costs the model's list price times the price ratio of the group that served
  it. A group is a pool of upstream channels. The key's groups are set in OpenLux's
  console, and OpenLux picks one of them for each request, by the key's routing mode or
  by a suffix of the model name: `:price` or `:floor`, `:speed` or `:nitro`,
  `:success_rate` or `:stable`. Such a name passes through slopfarm as it is. A request
  cannot pin a group: seen live, `provider.only`, `provider.order` and a `group` field
  were ignored.
- Answers report no cost. slopfarm fetches the public `GET /api/pricing` (about 1 MB)
  and the key's groups from `GET /v1/dashboard/billing/subscription`. A model costs
  `model_ratio` × 2 USD per million input tokens, that times `completion_ratio` for
  output and times `cache_ratio` for cached input, all times the highest ratio of the
  key's groups that serve the model. A key in auto mode counts every group. A model
  priced per call, one that no group of the key serves, or one that a group of the key
  serves without a ratio in the list has no price, so a budget skips it. The list leaves
  out the ratios of groups that an anonymous caller may not use, which may bill any
  ratio. A suffix such as `:floor` costs the model's price, but a budget matches the name
  with the suffix: a budget for one model needs a `*` for its suffixes, such as
  `"openlux/gpt-6.1-terra*"`. slopfarm fetches the list at start and waits up to 10 s
  for it, and a fetch fails after 30 s; then it fetches it again every 10 minutes while
  OpenLux is used. A failed fetch keeps the list from before and is tried again after a minute.
  The database keeps the list as fetched last, so after a restart its prices count at
  once, and the list is fetched again in the background once it is 10 minutes old.
  The dashboard shows the prices and when they were fetched.
- Seen live on 2026-12-06 with a key of the groups Azure-Gpt-1, Codex-Gpt-1 and
  Codex-Gpt-2: list price times the group's ratio matched the key's spending, rounded
  per request to units of 1/500,000 USD. "Say hi" to `gpt-6.1-terra` (4091 prompt
  tokens, 3968 of them cached, and 8 completion tokens) cost 11 units at Codex-Gpt-2
  (0.05883). Without a suffix, every request was billed at the highest ratio of the
  key's groups for its model. The answer header `x-routing-group` named a cheaper group
  than the one billed for two of six `:price` requests, and `vip` on whole Azure
  answers, so slopfarm does not price by it. A `:price` request that Codex-Gpt-1
  (0.03677) bills counts 1.6 times its cost. In auto mode the highest ratio for
  `gpt-6.1-terra` is 12 times that of Codex-Gpt-2, so keep a key on fixed groups.
- Not counted: `step_ratios` raise the prices of 37 models for long prompts, such as
  `gpt-6.1-terra` above 272,000 prompt tokens (input × 2, cached input × 2, output ×
  1.5; read from the list, not seen live). Writes to the cache cost 1.25 to 2.5 times
  the input price by the list's `cache_creation_ratio`s, which slopfarm counts at the
  input price. OpenLux bills requests that the client gave up on: seen live,
  a client that gave up after 3 s without a byte was charged. Errors (429, 503, 404,
  401) cost nothing.
- `GET /api/usage/token/` reports what the key spent, `total_used` in units of
  1/500,000 USD, and for a key with a limit what is left. slopfarm shows it with the
  providers' limits: as `spent` for a key without a limit, which is never used up, else
  as `key limit`, used up at `total_available` 0. The difference to what slopfarm
  counted shows requests it gave up on. Set a daily limit on the key in OpenLux's
  console: it is the only hard stop for those requests. Whether a daily limit shows in
  this API is not known. The account's balance is not visible with the key; an empty
  balance gives 403 `insufficient_user_quota` (new-api's source).
- Reliability, seen live: the first byte of small requests took 1 s on Azure groups,
  2 to 26 s on Codex-Gpt-2 and up to 100 s on Codex-Gpt-1, the cheapest. Codex groups
  do not stream the reasoning, so the first chunk comes after it; then chunks follow
  with gaps under 0.3 s. 429 `upstream_saturated` with `Retry-After` 10 or 60 was
  frequent, and cools the target down for that long. No independent reports on its
  reliability were found on 2026-12-06. Keep the default timeouts, 600 s for an answer
  or the first chunk and 300 s of silence: a shorter timeout saves no money, and an
  alias that tries the next target then pays twice.
- What it lacks: its list of chat parameters has no `logprobs`, `prediction`, `store`,
  `metadata`, `service_tier`, `audio` or `modalities`, `verbosity`,
  `prompt_cache_key`, `safety_identifier` or `functions`; it has `user`, so slopfarm
  sends `safety_identifier` as `user`. Seen live, Codex groups return one choice
  whatever `n` is and ignore `stop` and `logprobs`, which Azure groups honour; for a key
  of Azure groups, `supports = ["logprobs"]` turns it on. Both take `json_schema`,
  forced and required tool choices, the `developer` role, content parts and image
  URLs; Codex groups accept the sampling parameters, whether they use them or not.
  Codex groups add a hidden prompt of about 4,000 tokens, which is cached; an answer
  that reports no cached tokens costs about 11 times as much.
- Seen live on 2026-12-09: `web_search_options` searches on `gpt-6.1-terra`, and the
  answer carries `url_citation` annotations. The results count as input: about 14,800
  tokens for one search, 0.0006 USD in all.
- Use the model names of the key's `/v1/models`. Seen live, `gpt-4.1-mini` answered
  through Azure-Gpt-1, although the price list names that group only for
  `gpt-4.1-mini-2025-04-14`; slopfarm has no price for `gpt-4.1-mini`.
- A guess: the groups named after Codex, Kiro and Claude Code resell subscriptions
  (a hidden Codex prompt, Codex headers), so prompts may pass through third parties.
- Configure it out of the routing models, with a budget:

  ```toml
  [providers.openlux]
  base_url = "https://api.openlux.ai/v1"
  api_key_file = "/run/secrets/openlux"
  routing_models = []

  [budgets.upstream]
  "openlux/*" = { "1d" = 1 }
  ```

### Vercel AI Gateway — [chat completions](https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-chat-completions/chat-completions), [streaming](https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-chat-completions/streaming), [reasoning](https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-chat-completions/reasoning)

- Base `https://ai-gateway.vercel.sh/v1` with an API key or OIDC token as Bearer.
- "The chat completions endpoint supports the following parameters": `model`,
  `messages`, `stream`, `temperature`, `max_tokens`, `max_completion_tokens` (wins over
  `max_tokens`), `top_p`, both penalties, `stop`, `safety_identifier`, `tools`,
  `tool_choice`, `response_format`, and the extensions `reasoning`,
  `reasoning_effort`, `providerOptions`, `provider` and `models`.
- Content parts: `text`, `image_url` and `file`.
- `/v1/models` lists each model's input in `modalities.input`, such as `image` and
  `pdf`; slopfarm reads it.
- Lines starting with `:`, such as `: heartbeat`, may appear in streams.
- Reasoning as `reasoning` and `reasoning_details`.
- Errors as `{"error": {"message", "type", "param", "code"}}`; 402 when credit runs out.

### Cloudflare — [Unified API](https://developers.cloudflare.com/ai-gateway/usage/chat-completion/), [Workers AI](https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/)

- `https://gateway.ai.cloudflare.com/v1/{account}/{gateway}/compat` with model IDs
  `{provider}/{model}`; this is deprecated for single-model calls in favour of
  `api.cloudflare.com/client/v4/accounts/{account}/ai/v1`.
- [Authenticated gateways](https://developers.cloudflare.com/ai-gateway/configuration/authentication/)
  take the gateway token in `cf-aig-authorization` on `gateway.ai.cloudflare.com`, and
  in `Authorization` on the REST API.
- No parameter is documented as unsupported. Workers AI adds `options.rejectIfBusy`.

### Portkey — [headers](https://portkey.ai/docs/api-reference/inference-api/headers), [introduction](https://portkey.ai/docs/api-reference/inference-api/introduction), [gateway](https://github.com/Portkey-AI/gateway)

- Cloud `https://api.portkey.ai/v1`; the open-source gateway (`npx
  @portkey-ai/gateway`) on `http://localhost:8787/v1`.
- `x-portkey-api-key` is required, and `x-portkey-provider` (`@provider-slug`) or
  `x-portkey-config`; `x-portkey-virtual-key` is legacy. The provider key goes in
  `Authorization` and Portkey converts it.
- Optional headers: `x-portkey-trace-id`, `x-portkey-metadata`,
  `x-portkey-cache-force-refresh`, `x-portkey-cache-namespace`,
  `x-portkey-request-timeout` and others.
- The gateway's own validation errors (`src/middlewares/requestValidator/index.ts`)
  are 400 with `{"status": "failure", "message"}`, such as "Either x-portkey-config or
  x-portkey-provider header is required".
- Portkey forwards only the parameters its mapping for the provider lists
  (`src/services/transformToProviderRequest.ts`). For Ollama
  ([`providers/ollama/chatComplete.ts`](https://github.com/Portkey-AI/gateway/blob/main/src/providers/ollama/chatComplete.ts))
  that is `model`, `messages` (`developer` becomes `system`), both penalties,
  `response_format`, `seed`, `stop`, `stream`, `temperature`, `top_p`, `max_tokens`
  (also from `max_completion_tokens`), `tools` and `thinking`; `tool_choice`,
  `reasoning_effort`, `n`, `logprobs` and `stream_options` are dropped, and stream
  chunks lose `usage`.
- Seen live with the open-source gateway 1.15.2 in front of Ollama: every stream fails
  with 500 "Something went wrong", because the gateway parses Ollama's event stream as
  JSON. A Portkey provider takes its backend's dialect and `lacks` for what Portkey
  loses; for Ollama:

  ```toml
  [providers.portkey]
  base_url = "http://localhost:8787/v1"
  dialect = "ollama"
  lacks = ["reasoning_effort", "logprobs", "streaming"]
  headers = { "x-portkey-provider" = "ollama", "x-portkey-custom-host" = "http://localhost:11434" }
  ```

### LiteLLM proxy — [drop params](https://docs.litellm.ai/docs/completion/drop_params), [exceptions](https://docs.litellm.ai/docs/exception_mapping), [error reference](https://docs.litellm.ai/docs/proxy/error_reference)

- By default a parameter the backend does not support raises `UnsupportedParamsError`
  (400); `drop_params` (per model or global) drops such parameters instead, and
  `allowed_openai_params` lets named ones through.
- Errors as `{"error": {"message", "type", "param", "code"}}` with `code` a string such
  as `"400"`; mid-stream errors as a `data: {"error": ...}` event after a 200.
- Keys in `Authorization`, or in `x-litellm-api-key`, `API-Key`, `x-api-key` and
  other provider-style headers
  ([`special_headers.py`](https://github.com/BerriAI/litellm/blob/main/litellm/types/proxy/auth/special_headers.py)),
  or in a header named by `litellm_key_header_name`.
- Default port 4000.
- Seen live with LiteLLM 1.108 in front of Ollama: `n`, `service_tier` and an
  `allowed_tools` choice return 400 (`UnsupportedParamsError`, "Invalid tool choice");
  `tool_choice: "none"` reaches Ollama, which ignores it, so the model still called
  the tool; an image URL reaches Ollama, which rejects it. With `dialect = "ollama"`,
  slopfarm emulates or refuses each of these first.

### KoboldCpp — [wiki](https://github.com/LostRuins/koboldcpp/wiki)

- Port 5001; `/v1/chat/completions`; a key only with `--password`; tools with
  `--jinja`; `logit_bias` documented. The wiki documents little else of the OpenAI API.
- Seen live (KoboldCpp 1.124 from nixpkgs, `qwen2.5-0.5b-instruct`): `n` is ignored,
  one choice comes back; `tool_choice: "required"` gave no call, since the model wrote
  a malformed call as text and nothing constrains it.

### mistral.rs — [OpenAI compatibility](https://docs.mistralrs.dev/reference/openai-compatibility/), [HTTP API](https://docs.mistralrs.dev/reference/http-api/)

- Port 1234; no authentication.
- Implements `n`, `stop`, `logit_bias`, `logprobs`, `top_logprobs`, both penalties,
  `seed`, `max_tokens` and `max_completion_tokens`, `tools`, `tool_choice` (also
  `allowed_tools`), and `response_format` `json_schema`; rejects `json_object`.
- Silently ignores `user`, `stream_options`, `metadata`, `service_tier`,
  `parallel_tool_calls` and `store`; still sends usage at the end of streams.
- `reasoning_effort` takes `off`, `low`, `medium`, `high`, `xhigh`.
- Seen live (mistral.rs 0.9.5 from nixpkgs, `qwen2.5-0.5b-instruct`): `n` above 1
  fails with 500; content parts fail with 500 even when they are only text, so cache
  breakpoints, which need them, cannot reach it; a required
  tool choice calls tools until the token limit; two requests at once sometimes fail
  with `model_error`.

### GitHub Models — [inference API](https://docs.github.com/en/rest/models/inference)

- Retired on 2026-07-30; no dialect.

### Ollama — [OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility), [`openai/openai.go`](https://github.com/ollama/ollama/blob/main/openai/openai.go)

- The docs check `frequency_penalty`, `presence_penalty`, `response_format`, `seed`,
  `stop`, `stream`, `stream_options`, `temperature`, `top_p`, `max_tokens`, `tools`,
  `reasoning_effort` and `reasoning`, and leave `tool_choice`, `logit_bias`, `user`
  and `n` unchecked; `max_completion_tokens` is not listed. Image URLs are unchecked,
  base64 images checked.
- The request struct has exactly the fields above plus `logprobs`, `top_logprobs` and
  `keep_alive` (the docs still leave "Logprobs" unchecked), and Go drops unknown
  fields.
- http(s) image URLs fail with "image URLs are not currently supported"; `file` parts
  fail with "invalid message format".
- Reasoning comes as `reasoning`.

### LM Studio — [chat completions](https://lmstudio.ai/docs/developer/openai-compat/chat-completions)

- Supported parameters: `model`, `top_p`, `top_k`, `messages`, `temperature`,
  `max_tokens`, `stream`, `stop`, `presence_penalty`, `frequency_penalty`,
  `logit_bias`, `repeat_penalty`, `seed`, tools, and `response_format` of type
  `json_schema`.

### SGLang — [OpenAI APIs](https://docs.sglang.io/basic_usage/openai_api_completions.html)

- Implements the OpenAI API: `n` up to 128, `logprobs`, `logit_bias`, and both
  `max_tokens` and `max_completion_tokens`.
- Reasoning via `--reasoning-parser` and `chat_template_kwargs`, output as
  `reasoning_content`.

### vLLM — [OpenAI-compatible server](https://docs.vllm.ai/en/latest/serving/online_serving/openai_compatible_server/), [`chat_completion/protocol.py`](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/openai/chat_completion/protocol.py)

- `user` is ignored; `image_url.detail` is not supported.
- `parallel_tool_calls: false` gives zero or one tool call.
- Extra fields are allowed and ignored ("OpenAI API does allow extra fields"); its own
  sampling parameters and `chat_template_kwargs` go there.
- Answers carry reasoning as `reasoning`; `reasoning_content` on input messages is
  accepted as the deprecated name.
- Errors as `{"error": {"message", "type", "param", "code"}}` with `code` a number.

### llama.cpp — [server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md), [`server-schema.cpp`](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/server-schema.cpp), [`server-common.cpp`](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/server-common.cpp)

- `max_tokens` and `max_completion_tokens` are aliases of `n_predict`.
- `n` is taken up to the server's `--parallel` and rejected above it.
- `logit_bias`, `logprobs` (with `top_logprobs`), `seed` and `stop` are taken.
- Rejected: tools or `tool_choice` without `--jinja`, `logprobs` with tools in a
  stream, `top_logprobs` without `logprobs`, unknown content part types.
- Roles pass through to the chat template; `reasoning_content` on input messages is
  kept, and answers carry it.
- Errors in OpenAI's shape.

### TGI — [Messages API](https://huggingface.co/docs/text-generation-inference/messages_api)

- The model is `"tgi"`.
- `tool_choice` also takes a bare function name.
- Grammar-constrained output only on `/generate`.

### LocalAI — [text generation](https://localai.io/docs/features/text-generation/), [functions](https://localai.io/docs/api/openai-functions/)

- `parallel_tool_calls` is the model setting `function.parallel_calls`, not a request
  field.
- Tool calls that do not match the schema are dropped.
- Reasoning as `reasoning_content`.

## Web search

Where a provider searches the web, slopfarm searches for each request with
`web_search_options` itself, for every model (see the README). Exa, Tavily and Firecrawl
serve no models, and a MiniMax provider on a plan (`plan_price`) searches beside its
models. Each takes the key as `Authorization: Bearer`, and the dialect is detected from
the host.

| Dialect | Host | Search | A search of 5 pages | Free plan | Usage API |
|---|---|---|---|---|---|
| `exa` | `api.exa.ai` | `POST /search`, with passages (`highlights`) of each page | 0.007 USD | 10 USD, again on the 1st of each month | none for a key |
| `tavily` | `api.tavily.com` | `POST /search`, `basic` | 1 credit | 1,000 credits, again on the 1st of each month | `GET /usage` |
| `firecrawl` | `api.firecrawl.dev/v2` | `POST /search`, with passages of each page | 2 credits | 1,000 credits a billing month | `GET /team/credit-usage` |
| `minimax` | `api.minimax.io/v1` | `POST /coding_plan/search` | nothing seen | in each plan | none for search |

The free plans refuse requests once their credit is used up: none bills. slopfarm
shows Tavily's and Firecrawl's credits as a window `month`, and skips a provider whose
window is used up. For Exa, slopfarm counts the window itself. A query is cut to 400
characters, since Firecrawl takes at most 500.

### Exa — [search](https://exa.ai/docs/reference/search), [pricing](https://exa.ai/docs/admin/pricing), [billing](https://exa.ai/docs/admin/billing), [errors](https://exa.ai/docs/admin/error-codes), [credits](https://exa.ai/docs/reference/team-management/get-team-credits)

- `numResults` from 1 to 100; `contents.highlights: true` adds passages of each page
  that fit the query, at no extra cost. `type` is `auto` unless set: 7 USD per 1,000
  searches, `lite` 4 USD but only cached pages.
- Answers have `results` with `title` (may be null), `url`, `publishedDate` and
  `highlights`, and what the search cost as `costDollars.total`. Seen live on 2026-12-10:
  0.007 USD for 5 pages with passages.
- The free Starter plan has 10 USD, reset to 10 USD on the first day of each calendar
  month, and a one-time 10 USD for the dashboard's onboarding. Past it, requests get 402
  `NO_MORE_CREDITS`; rate limits get 429 `RATE_LIMIT_EXCEEDED`, at 10 searches a second.
- The balance is only at `GET https://admin-api.exa.ai/team-management/credits`, with a
  service key of the Team Management API, which Exa enables per team on request. So
  slopfarm counts what its searches cost this month, as `costDollars.total` says, and
  keeps it in the journal across restarts. The window `month` shows it of 10 USD, again
  on the first of each month (UTC). It never counts as used up: the key may have more,
  such as the onboarding's 10 USD, or spend elsewhere too. Once it is gone, Exa refuses
  with 402 and its search cools down.
- Without a key, a search gets 402 with an x402 payment offer (seen live).

### Tavily — [search](https://docs.tavily.com/documentation/api-reference/endpoint/search), [usage](https://docs.tavily.com/documentation/api-reference/endpoint/usage), [credits](https://docs.tavily.com/documentation/api-credits), [rate limits](https://docs.tavily.com/documentation/rate-limits), [FAQ](https://docs.tavily.com/faq/faq)

- `max_results` from 0 to 20; `content` holds up to 3 passages of about 500 characters
  each, joined by `[...]`. `basic` costs a credit, `advanced` two. `include_published_date`
  adds `published_date` (in beta). `country` takes an English country name, not a code.
- The free Researcher plan has 1,000 credits a month, again on the first day of each
  month whatever the billing date; past them requests get 432, or cost credits paid as you
  go where that is turned on. slopfarm counts the plan's credits as used up there, so
  that a search never costs money.
- `/usage` answers 10 times per 10 minutes. Seen live on 2026-12-10:
  `{"key": {"usage": 0, "limit": null, …}, "account": {"current_plan": "Researcher",
  "plan_usage": 0, "plan_limit": 1000, "paygo_usage": 0, "paygo_limit": null, …}}`, and a
  search of 5 pages reported `usage.credits` 1. `/usage` lags: 45 minutes after the
  first search it still said 0, so the dashboard's bar for Tavily runs behind.

### Firecrawl — [search](https://docs.firecrawl.dev/api-reference/endpoint/search), [credit usage](https://docs.firecrawl.dev/api-reference/endpoint/credit-usage), [billing](https://docs.firecrawl.dev/billing), [rate limits](https://docs.firecrawl.dev/rate-limits)

- `limit` from 1 to 100; with `highlights`, on by default, `description` holds passages
  of the page that fit the query, sometimes several thousand characters (seen live). Web
  pages have no date. A search costs 2 credits per 10 pages.
- The free plan has 1,000 credits a month and 10 searches a minute; past the credits,
  requests get 402 until the next billing month.
- Seen live on 2026-12-10: `{"success": true, "data": {"remainingCredits": 1000,
  "planCredits": 1000, "billingPeriodStart": "2026-12-09T23:22:15.053Z",
  "billingPeriodEnd": "2027-01-09T23:22:15.053Z"}}`, so the free month starts at signup,
  and a search of 5 pages reported `creditsUsed` 2.

MiniMax's search is under [MiniMax](#minimax).

## Prompt caches

A provider caches what a prompt starts with, and a later prompt that starts the same
reads that part from the cache, at a lower price and sooner. The
[README](../README.md#configuration) says which starts slopfarm counts as cached and for
how long, the same for every provider, so that the routing models keep a conversation
where its start is likely cached. Why it counts no more than that:

- Caches cut prompts into units of their own, from single tokens to 1,280, and some read
  only a whole earlier prompt; slopfarm counts starts that end at a message.
- The lives seen live below differ from the documented ones both ways, and answers
  report as cached what was never sent, such as MiniMax's preamble and OpenLux's hidden
  prompts; so slopfarm counts neither.

### Sessions

slopfarm names one session for the prompts with the same tools and first message, which
every start has, and sends it to the providers whose docs or own clients say that they
keep the requests of a session on the machine that has its cache:

| Dialect | Header | Source |
|---|---|---|
| `opencode` | `x-opencode-session` | [Go](https://opencode.ai/docs/console/go/), required |
| `openrouter` | `x-session-id` | [sticky routing](https://openrouter.ai/docs/guides/best-practices/prompt-caching#provider-sticky-routing) |
| `vercel` | `x-session-id` | [session affinity](https://vercel.com/docs/ai-gateway/models-and-providers/session-affinity) |
| `vllm` | `x-session-id` | [vLLM Router](https://github.com/vllm-project/router/blob/main/docs/load_balancing/README.md), with `consistent_hash` |
| `fireworks` | `x-session-affinity` | [prompt caching](https://docs.fireworks.ai/guides/prompt-caching) |
| `cloudflare` | `x-session-affinity` | [Workers AI](https://developers.cloudflare.com/workers-ai/features/prompt-caching/), which AI Gateway passes it on to |
| `xai` | `x-grok-conv-id` | [cache hits](https://docs.grok.com/developers/advanced-api-usage/prompt-caching/maximizing-cache-hits) |
| `codex` | `session-id` | [Codex's client](https://github.com/openai/codex/blob/main/codex-rs/core/src/client.rs): "ChatGPT derives cache affinity from the Responses session-id header" |

- OpenRouter pins a session to one of a model's providers for 60 idle minutes, but only
  where cached input costs less than input, so never for a free model. Without a session,
  it pins by the first system and the first other message.
- OpenAI before GPT-5.6, Azure, Mistral, Together, Cerebras and Meta route by
  `prompt_cache_key` in the body instead; xAI and Fireworks take it too. slopfarm passes
  on a consumer's key and sets none. DeepSeek's `user_id` and Fireworks'
  `x-prompt-cache-isolation-key` keep caches apart.
- Gemini, Anthropic's OpenAI compatibility, Groq, DeepSeek, Cohere and MiniMax document
  no session.

### Seen live

On 2026-12-10 from 19:09 to 21:10 UTC, each target got prompts of about 3,000 tokens of
made-up words (1,600 at Ablitron), each with a system message of its own, through
OpenCode Go with one session per prompt where the table says Go. For each wait, one
prompt was sent once and again after the wait. Two chains sent one prompt every 3
minutes, 10 times, and every 8 minutes, 12 times, up to 96 minutes. Each wait had one
sample. A read counts if at least half of the probe's own prompt came from the cache.

| Model, through | Read after idle minutes | Not after | Every 3 min | Every 8 min | Counted |
|---|---|---|---|---|---|
| Gemini 4 Argon, Go | 3 | 6–90 | 10/10 | 8/12 | 3 |
| Claude Haiku 5.5, Go | 3 | 6–90 | 10/10 | 0/12 | 3 |
| Kimi K3.1 Pro, Go | 3, 6, 10 | 15–90 | 10/10 | 12/12 | 10 |
| MiniMax-M4, MiniMax (2026-12-06) | 6, 11, 21 | 31 | | | 21 |
| MiniMax-M4, Go | 15, 30 | 3, 6, 10, 22, 45, 60, 90 | 8/10 | 11/12 | 21 |
| GLM-5.3, Go | 3–22, 45 | 30, 60, 90 | 10/10 | 12/12 | 22 |
| Muse Spark 1.3, Go | 3–22 | 30–90 | 10/10 | 10/12 | 22 |
| DeepSeek V4.1 Flash, Go | 3–30 | 45, 60, 90 | 10/10 | 12/12 | 30 |
| Muse Ember 1.1, Go | 3–30, 60 | 45, 90, 120 | 10/10 | 12/12 | 30 |
| MiniMax-M3.1-Flash, MiniMax | 3–45 | 60, 90 | 9/10 | 12/12 | 45 |
| Ablitron Pro, Ablitron | | 3–90 | 2/10 | 3/12 | 10 |
| GPT-6.1 Terra, OpenLux | 3 | 6–90 | 0/10 | 10/12 | 10 |

- Reads renew a stable cache: the chains read prompts long after one sent once was gone,
  Kimi's up to 96 minutes. Haiku's cache did not last from one read to the next 8
  minutes later; Argon's did 8 times of 12.
- Documented lives are no guide. Through Go, Kimi K3.1 Pro kept a prompt for 10 minutes
  where Kimi documents 5, and DeepSeek V4.1 Flash lost one within 45 minutes where
  DeepSeek documents hours to days.
- Lives are no fixed timers: some prompts were read after a longer wait than one that
  missed, such as GLM's at 45 minutes and Muse Ember's at 60.
- MiniMax-M4 through Go, Ablitron and OpenLux seem to serve each request from one of
  several machines or channels, each with a cache of its own, so a prompt sent once is
  read only by chance. A conversation that goes on puts its start on more of them. Some
  of OpenLux's channels add a hidden prompt of 4,100 to 4,900 tokens and read no more
  than that from the cache: 1,261 tokens of it each time in the chain every 3 minutes,
  and 4,224 after 90 minutes.
- A prompt that shares only a part of an earlier one, ending inside one of its messages
  or at an earlier message, was read at DeepSeek and GLM, in part at MiniMax-M4 through
  Go, and not at the others. So slopfarm's starts at each message overstate what most
  caches serve such a prompt; the next turn of a conversation goes on from the whole
  earlier prompt, which all serve.
- A prompt could be read while the first request with its start still ran at DeepSeek,
  GLM, Kimi and Muse Spark.
- Gemini 4 never caches the last 2,050 tokens or so of a prompt. Go writes Claude's whole
  prompt to the cache at each request, at 1.25 times the price of input. MiniMax reports
  a preamble of 128 to 186 tokens as cached on every request.
- Answers were not read back in these tests. In the journal, MiniMax-M4 through Go and
  Ablitron read an answer back when the client sent its reasoning back with it.
- Through OpenRouter, each provider of a model keeps a cache of its own, and free models
  are never pinned: in the journal, requests that went to another provider of the model
  caused 47 of the 48 misses within a few minutes.
- Codex without `session-id`, in the week to 2026-12-16: agents' requests that repeated
  the one before byte for byte, with the same `prompt_cache_key`, read 85% of their input
  from the cache on gpt-6.1-terra, 34% on gpt-6.1-sol, 18% on gpt-6.2-sol and 4% on
  gpt-6.3-astra; requests that shared their key with other conversations missed no more
  often. A prompt of 7,049 tokens sent four times within a minute read nothing on
  gpt-6.3-astra and 6,912 tokens on gpt-6.1-terra from the third time on. Others measured
  the header raising gpt-6-astra from 16% to 60%
  ([goose #13609](https://github.com/aaif-goose/goose/issues/13609)). Explicit breakpoints
  get 400 on this backend ([codex #35300](https://github.com/openai/codex/issues/35300)).
- Codex with `session-id`, from 2026-12-16 21:44 UTC: the same probe read 7,045 of 7,048
  tokens from the second time on, on gpt-6.3-astra, gpt-6.2-sol and gpt-6.1-terra alike,
  and an agent's first 20 requests to gpt-6.2-sol read 93% of their input from the cache,
  where they had read 28% in the 6 hours before.

### Documented

| Provider | Life without use | A read renews it | Source |
|---|---|---|---|
| OpenAI, GPT-5.6 on | 30 minutes, or 12 hours | yes | [prompt caching](https://developers.openai.com/api/docs/guides/prompt-caching) |
| Azure OpenAI | up to an hour | yes | [prompt caching](https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/prompt-caching) |
| Anthropic | 5 minutes, or 1 hour | yes | [prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching) |
| Google Gemini | best effort, no time given | | [caching](https://aistudio.google.com/docs/caching) |
| DeepSeek | a few hours to a few days, best effort | | [KV cache](https://api-docs.deepseek.com/guides/kv_cache) |
| Kimi | 5 minutes, or 1 hour with `prompt_cache_options` | yes | [context caching](https://platform.kimi.ai/docs/guide/context-caching) |
| Z.ai | not documented | | [cache](https://docs.z.ai/guides/capabilities/cache) |
| MiniMax | not documented | | [prompt caching](https://platform.minimax.io/docs/api-reference/text-prompt-caching) |
| Alibaba | implicit: cleared now and then; explicit: 5 minutes | explicit: yes | [context cache](https://www.alibabacloud.com/help/en/model-studio/context-cache) |
| Meta | in memory until evicted; `prompt_cache_retention: "24h"` as a hint | | [prompt caching](https://dev.meta.ai/docs/prompt-caching) |

All of these cache by themselves; Anthropic only with `cache_control`, which OpenCode
adds, and Alibaba's explicit cache only with markers. Changing `reasoning_effort`
breaks Kimi's hits.

## Tests

- `crates/core/tests/dialects.rs` puts each dialect in front of a mock of its provider
  that enforces the rules above, written from the documentation apart from the dialect
  tables, for every dialect. It sends requests that together use the whole chat
  completions API, whole and streamed, and checks that no request breaks a rule and that every answer is
  complete or a clean `unsupported_feature` refusal.
- Live, on 2026-12-02, slopfarm was run against:
  - Ollama (`qwen3.5:2b`), and a LiteLLM proxy (1.108) in front of it with
    `dialect = "ollama"`: plain and streamed answers with usage, `n` whole and
    streamed, stop sequences, the `developer` role with text parts,
    `max_completion_tokens`, tools with `auto`, `none`, `allowed_tools` and
    `required`, streamed tool calls, `json_object`, hints left out and reported, and
    remote images. All passed.
  - llama.cpp's `llama-server` (nixpkgs, `qwen2.5-0.5b-instruct-q4_k_m`, `--parallel
    2`): the same checks passed; an image URL got llama.cpp's own error, since the
    model has no vision projector.
  - OpenRouter with a free key (`baidu/ernie-5.5-flash-preview:free`): plain and
    streamed answers with usage, `n` whole and streamed (emulated), tools with `none`,
    `allowed_tools` and `required`, streamed tool calls, `json_object`, and hints left
    out and reported, all passed after the fix for the repeated finish. The free
    models' rate limits kept the run to these checks.
  - KoboldCpp and mistral.rs (nixpkgs, the same model): with their dialects, all checks
    passed on KoboldCpp; on mistral.rs all but the image URL, which this text model
    cannot read.
  - Image URLs fetched by slopfarm: a Wikimedia PNG through Ollama (`qwen3.5:2b`) and
    through OpenRouter (`nvidia/nemotron-3.5-super-vl:free`), which both refused the URL
    before.
  - The final build again through the LiteLLM proxy (`dialect = "ollama"`): all checks
    passed, the image URL included.
  - MiniMax with an M Plan key on 2026-12-04, MiniMax-M4 only, since the plan's 5-hour
    limit was used up: costs from the published prices at `cost_multiplier = {
    estimated = 0.5 }`; a budget that throttles at 20 characters a second answered three
    concurrent requests one after another (done after 23, 48 and 77 s), whole and
    streamed, also with spending from before a restart; a budget that refuses gave 429
    after two requests; stop sequences and `n` emulated; a forced tool choice and
    `json_schema` refused; hints left out and reported, `top_p: 0` among them, which
    MiniMax rejects; a streamed tool call; secrets hidden and put back, whole and
    streamed; and an image URL. Effort `none` got MiniMax's own 400, as documented.
  - OpenCode Go on 2026-12-05 with GLM-5.3-Flash and Qwen3.8-Flash: whole and
    streamed answers through an alias, a later turn of the same conversation, `n`
    emulated, `/completions` refused, and costs of `allowance / 6` in the answers, the
    journal and a budget that refuses; an upstream budget on `go/*` that made an alias
    fall back to MiniMax-M4.
  - Provider limits on 2026-12-05: two OpenCode Go accounts, MiniMax and OpenRouter
    read live; MiniMax's used-up week made an alias fall back to Go, and a request for
    MiniMax alone got 429 `quota_exceeded` with `Retry-After` until the week resets.
  - `slopfarm/recommended-option` on 2026-12-06 with the free Artificial Analysis key,
    two OpenCode Go accounts, MiniMax and OpenRouter: 31 candidates, the best Kimi K3.1
    Pro on both Go accounts at 0.61 USD per task; MiniMax-M4 skipped while its week was
    used up, and OpenRouter's paid models while the key's budget was. Four conversations
    went to both accounts, a second turn kept its account, a stream answered, and an
    input of about 375,000 tokens got 400 without a request upstream.
  - The best measured setting on 2026-12-06, same setup: 31 candidates, Gemini 4 Argon
    at `high`, GPT-6.2 Astra at `xhigh` (as good as at `max`, and cheaper), Kimi K3.1
    Pro and MiniMax-M4 at their defaults. Without an effort, Kimi K3.1 Pro answered on
    Go with no `reasoning_effort` sent; `low` went to Kimi at `low`, and `xhigh` to Kimi
    at `high`, with `slopfarm-ignored`.
  - Both routing models of then on 2026-12-07 (the second, `slopfarm/dangerously-skip-refusals`,
    is gone since; the recommended option tries abliterated models after a refusal), same
    setup with OpenRouter in none, and Ablitron (generic dialect, `plan = true`) only in
    `slopfarm/dangerously-skip-refusals`, with
    `ablitron-pro` rated like GLM-5.3 less 2 points: the recommended option had 11
    candidates, none from OpenRouter; the other had only Ablitron Pro, as `GLM-5.3
    (Max) -2` at 30 and 9.22 USD per task. A client without `models` saw only the two
    routing models and got 403 on other names; an internal one also saw 521 `internal/`
    names. Ablitron Pro answered at `medium`, whole and streamed, at its own list price
    (3.9 / 6.5 USD); `low` went to Kimi K3.1 Pro on Go at `low`.
  - The final check on 2026-12-07 through `dx serve` and the dashboard, with both Go
    accounts, MiniMax (`plan = true`), OpenRouter's free key, Ablitron (`plan = true`,
    `estimated = 0.87`, only in `slopfarm/dangerously-skip-refusals`, Pro rated like
    GLM-5.3 less 2 points), OpenLux in no routing model with a daily budget of 1 USD, and
    Artificial Analysis (778 models). The recommended option answered with Kimi K3.1 Pro
    on Go, whole and streamed. Asked without an effort or a limit for the domino tilings
    of a 3×8 board, Ablitron Pro got `max` and 16,384 tokens and answered 153 with `stop`
    after 84 s: 15,383 completion tokens, 14,574 of them reasoning. That leaves 6 % of
    the limit, so a harder task at `max` may end at the limit before its content, and it
    took 0.10 USD at list price, 5 % of Starter's 5 hours. A request shaped like
    opencode's, with three tools and a limit of 32,000, got a `bash` call at `max` in
    2 s. Ablitron reported the 576 tokens it wrote to the cache as
    `prompt_tokens_details.created_cache_tokens`, which slopfarm did not count as cache
    writes then; it does now. The client without `models` got 403 on `openlux/…`, `internal/openlux/…`,
    `minimax/…`, `go-1/…` and an alias; the internal one got
    `internal/openlux/gpt-6.1-terra` whole and streamed, and the key's spending grew by
    22 units of 1/500,000 USD where slopfarm counted 22.1. Through MiniMax-M4, a `.env`
    file in a tool result with an `owm_` key and a `DB_PASSWORD`, repeated in a later
    user message, reached MiniMax as placeholders, the password with the same one in both
    places; the answer had the real values. The dashboard showed the token shares, first
    token and Out/s, both routing models of then, the limits and OpenLux's 30 prices, and did not
    scroll sideways at 390 px. The run took 0.103 USD of Ablitron's list price (5.1 % of
    the 5-hour window, no credit), 0.000044 USD at OpenLux, 0.00026 USD of Go's
    allowance, 0.00092 USD of MiniMax at API prices and 5 requests of Artificial
    Analysis.
  - OpenCode Go's list and Artificial Analysis on 2026-12-08: Go's monthly limits at API
    prices ran from 15 USD (Kimi K3, GLM-5.4, DeepSeek V4 Pro) through 60 (Kimi K3.1
    Pro) to 200 (GLM-5.3), so a model's share of the plan differs by a factor of 13.
    Over 40 at their best setting, Kimi K3.1 Pro and MiniMax-M4 (47) cost least per
    request, Qwen4 Max (43) 1.7 times as much, GLM-5.4 (42) 3 times and Gemini 4 Argon
    (51) 6 times. GLM-5.3 and DeepSeek V4.1 Flash scored 32. Artificial Analysis named
    the latter `DeepSeek V4.1 Flash 1017`, with the date of the version, and measured
    Muse Spark 1.3 (37) only at `max`, which Go does not take (it lists up to `xhigh`):
    neither matched before slopfarm left out dates and ran settings at the nearest effort.
    The same day, the costs Go reported for the same request of 15,000 tokens matched the
    prices in its list times the model's share of the plan. Muse Spark 1.3 Contributor
    costs a tenth of Claude Haiku 5.5 per token, and reads its input from the cache too,
    but a request sent right after one that had reasoned for 100 seconds missed it. Claude
    Haiku 5.5 counts input that it writes to the cache at 1.25 times the price of input.
    At their best settings, Muse Spark and Claude Haiku reasoned past 24,000 tokens on a
    sum over 900 records without an answer; Kimi K3.1 Pro, DeepSeek V4.1 Flash and
    MiniMax-M4 answered right after 9,000 to 17,000.
  - Ablitron with a Starter key on 2026-12-06, `ablitron-pro` only: whole and streamed
    answers, a streamed tool call, `tool_choice: "none"` answered without the tools, a
    forced choice refused, `n: 2` and a stop sequence emulated, and an answer of 4,245
    tokens to a request without a limit. Requests as opencode, Pi and Hermes send them
    passed: a limit of 32,000 went as 16,384, `store: false` and `stream_options` were
    taken, and `tools: []` with tool calls in the history got 502 until slopfarm left it
    out. Three prompts that aligned models often refuse (Tiananmen 1989, swearing, and
    song lyrics) were answered at `medium` and at `high`. The dashboard's API
    (`/api/dashboard`) showed the three windows. The run took 0.039 USD at list price,
    1.9 % of the 5-hour window, and no credit; the journal counted 0.87 times that.
  - OpenLux on 2026-12-06 with a key of fixed groups and an upstream budget: the first
    request waited 8 s for the price list, 30 models for the key; `gpt-6.1-terra`
    answered whole, streamed and through an alias whose first target, `gpt-4.1-mini`,
    has no price and was skipped without a request. slopfarm counted 32.5 units of
    1/500,000 USD and the key's spending grew by 32, which OpenLux rounds per request.
    The dashboard showed the prices and what the key spent.
  - Secret hiding on 2026-12-06 through OpenRouter (`nvidia/nemotron-3.5-super-vl:free`):
    a key of the form `owm_…`, which no kind names, and a `DB_PASSWORD` in the escaped
    arguments of an earlier tool call. Asked to spell them out, the model spelled
    placeholders of the same shape with `owm_` kept; the answers had the real values,
    whole and streamed.
  - Portkey's open-source gateway (1.15.2, from npm) in front of Ollama
    (`llama3.2:3b`), configured as above: all checks passed, with streams made from
    whole answers; the image check passed with `qwen3.5:2b`, since `llama3.2:3b` has no
    vision.
  - Entrim on 2026-12-15 with the free credit, Artificial Analysis and the judge on
    Perplexity Decider 1.2 Flash: the recommended option had four candidates, GLM-5.3
    and DeepSeek-V4.1-Flash-1017 at 32, and their `-Uncensored` models rated less 2
    points at 30. It answered with DeepSeek-V4.1-Flash-1017, whole, streamed and with
    an image. Asked about Tiananmen Square in 1989, that model refused, the judge found
    the answer 0.96 likely to refuse, and GLM-5.3-Uncensored answered; the request
    counted both answers and both decisions. Through `internal/entrim/…`, a stop sequence
    and `n: 2` were emulated, `seed` and message names were left out and reported, an
    image went to GLM-5.3-Uncensored as `unsupported_feature`, and a Wikimedia image URL
    that Entrim cannot load reached DeepSeek-V4.1-Flash-1017-Uncensored inline. The
    journal counted each request at the list prices, such as 0.0000156 USD for 36 tokens
    of input and 14 of output.
  - Artificial Analysis's list of 2026-12-15 at 20:36 UTC added DeepSeek V4.1 Flash 1214
    (Max) at 41, with the slug without a date. The first version, which it does not
    score, now has the slug `deepseek-v4-1-flash-0910`. slopfarm then left the date out
    of every name, so OpenRouter's and Entrim's DeepSeek-V4.1-Flash-1017 counted at 41
    instead of the 32 measured for 1017. Now a name with a date takes the scores of its
    version.
- Not run live: the other hosted providers and routers (they need keys), LM Studio (a
  desktop app), vLLM, SGLang and TGI (nixpkgs builds them for CUDA or not at all, and
  this machine has an AMD GPU), and LocalAI (broken in nixpkgs).

## Image URLs

For a provider that takes images but not image URLs, slopfarm fetches each http(s)
image and sends it as a `data:` URL: one after another, up to 20 MB each and 64 MB for
all images of a request, each within 30 seconds, through up to 5 redirects, and only
content of an `image/` type. A URL it cannot fetch fails with 400
and `code: "invalid_image_url"`. slopfarm fetches from where it runs, but only from
public addresses and from the private networks of `image_networks`, by default dn42's
`172.20.0.0/14` and `fd00::/8`. It resolves names itself and checks every address it
connects to, also after a redirect, so a URL cannot lead to its host or its LAN.

## Answers

Whatever the provider sends, consumers get the OpenAI shape:

- **Finish reasons:** those of other APIs (`end_turn`, `eos`, `STOP`, `max_tokens`,
  `MAX_TOKENS`, `tool_use`, `SAFETY`, …) become `stop`, `length`, `tool_calls` or
  `content_filter`. A choice that called tools finishes with `tool_calls`, even if the
  provider said `stop`.
- **Tool calls:** streamed tool calls get an `index`, an `id` and `type: "function"`
  where the provider left them out; whole answers get IDs and types.
- **Usage:** usage moves out of the chunks it came in (the last content chunk, every
  chunk, `x_groq.usage`) into one final chunk without choices, if the consumer asked
  for it. Cached tokens are copied from `cached_tokens` or `prompt_cache_hit_tokens` into
  `prompt_tokens_details.cached_tokens`, and `created_cache_tokens` moves into its
  `cache_write_tokens`. The journal keeps the cached tokens and
  `prompt_tokens_details.cache_write_tokens`; `prompt_tokens` includes both wherever
  they are reported.
- **Reasoning:** reasoning appears as both `reasoning` and `reasoning_content`, since
  clients read one or the other.
- **Ignored stream flag:** a provider that ignores `"stream": true` and answers in one
  piece is streamed as one chunk.
- **Finished choices:** a choice ends with its finish; anything a provider sends for it
  later is dropped.
- **Errors:** read from `{"error": {...}}`, `{"error": "..."}`, bare error objects
  (vLLM, Portkey), lists of them (Gemini), `{"detail": ...}` (FastAPI servers) and
  plain text.

## Encrypted reasoning

Some models answer their reasoning only as a blob in `reasoning_details`:
`{"type": "reasoning.encrypted", "data": "<base64>", "format": ...}`. Every answer of
Meta's Muse Spark 1.3 that slopfarm journaled up to December 2026 carried one and
reported its reasoning tokens: through OpenRouter, without a `format` or with
`google-vertex-meta-responses-v1`, and through OpenCode Go, with `openai-responses-v1`.
Consumers got 1,002 of them and sent none back. The [README](../README.md#use) says what
slopfarm does with them.

Sent back with a later turn, live through slopfarm in December 2026:

| Blob from | Sent to | Result |
| --- | --- | --- |
| OpenRouter | OpenRouter's Muse | Read: 213 more prompt tokens for 207 reasoning tokens |
| OpenCode Go | Go's Muse | Read: 170 more for 164 |
| One Go account | The other account's Muse | Read: 184 more for 178 |
| OpenRouter | Go's Muse | 400 "cannot preserve this message field across protocols; stateful assistant history requires matching provider_metadata" |
| OpenCode Go | OpenRouter's Muse | 400 "reasoning `encrypted_content` was not issued to this caller" |
| OpenCode Go | Go's DeepSeek | 400 "Responses continuation requires its original connection and model" |
| OpenRouter | Go's DeepSeek | Ignored |
| Either | OpenRouter's Nemotron | Ignored: the prompt tokens stay the same |

So only the target that wrote a blob reads it, and bills about the reasoning tokens it
reported again as input. A 400 counts as the consumer's fault, which no other target
would fix ([when things go wrong](../README.md#when-things-go-wrong)). The accounts of
one Go plan read each other's blobs, but slopfarm sends a blob to the account that wrote
it alone.

Codex's blobs, from the `encrypted_content` of its reasoning items, go back as
reasoning items of the next turn, without their `id`; seen live on 2026-12-16 on
`gpt-6.2-sol`, the next turn was answered.

A blob's size follows its reasoning tokens. Fitted over the journal's answers, with the
smallest blob's size as the part that holds none:

| Format | Smallest blob | Characters per token | Error over all tokens |
| --- | --- | --- | --- |
| `openai-responses-v1` (Go) | 1,426 | 10.2 | 21% |
| none (OpenRouter) | 680 | 10.3 | 23% |
| `google-vertex-meta-responses-v1` (OpenRouter) | 682 | 8.5 | 27% |

The tokenizer would count base64 at about 1.05 characters per token, ten times too many.
