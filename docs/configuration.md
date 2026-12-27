# Configuration

[← README](../README.md)

Settings live in `~/.abacus/config.toml`. `abacus setup`, `/config` and the
desktop app write it for you; you can also edit it by hand.

A **provider** is an API connection: where it is, which protocol it speaks and
where its key comes from. A **model** is written `provider/model`, such as
`openrouter/openai/gpt-5` or `llama/qwen-3-4b`. Abacus asks each provider for its
models and caches the lists for a day.

```toml
version = 4
model = "openrouter/anthropic/claude-sonnet-4.5"   # the one in use
effort = "medium"                                  # omit for the model's default

[roles]
review = "openrouter/openai/gpt-5-mini"            # any provider's model

[providers.openrouter]
name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"
protocol = "chat-completions"      # chat-completions | responses | anthropic
api_key_env = "OPENROUTER_API_KEY"

[providers.llama]
name = "llama.cpp"
base_url = "http://localhost:8080/v1"

[models."llama/qwen-3-4b"]         # only for what differs from the defaults
context_window = 32000
max_output_tokens = 8000
reasoning_effort = "low"

[agent]
mode = "auto"                      # or "yolo"
```

Switch models with `/model`, the desktop's model picker or `abacus --model`. For
the `anthropic` protocol, set `base_url` to the host without a path, for example
`https://api.anthropic.com`.

A configuration from an older version is converted the first time it is loaded,
and the original is kept beside it as `config.toml.v<version>.bak`.

## Roles

Background jobs can go to other models, on any provider. A role left unset
follows the one named here:

| Role | Does | Falls back to |
| --- | --- | --- |
| `aux` | Reads fetched pages and large outputs, drafts your next message | the model in use |
| `review` | Judges risky actions in AUTO | `aux` |
| `subagent` | Works on delegated tasks | the model in use |
| `audit` | Checks finished goals, when goal audit is on | `subagent` |
| `compaction` | Summarises long sessions | the model in use |

A small, fast model for `review` makes AUTO noticeably quicker.

## API keys

Abacus looks for a key in this order: `--api-key` or `ABACUS_API_KEY`, the
environment variable named by the provider's `api_key_env`, then the key stored
for that provider in `~/.abacus/credentials.toml`, which only you can read. Local
servers need no key. Keys are never shown back, in the terminal or the desktop
app.

`ABACUS_MODEL` and `ABACUS_BASE_URL` override the model and URL. `ABACUS_HOME`
moves everything Abacus stores somewhere other than `~/.abacus`.

## Headers, body fields and tokens

Whatever a backend needs beyond that is set on its provider, in `/providers`, in
the desktop app or by hand:

```toml
[providers.openrouter.headers]
HTTP-Referer = "https://example.com"
X-Title = "my-tool"

[providers.openrouter.body]        # merged into every request body
provider = { sort = "throughput" }
```

| Setting | Effect |
| --- | --- |
| `remove` | Body fields the API rejects |
| `auth_header`, `auth_format` | Where the key goes (`x-api-key`) and how (`Bearer {key}`) |
| `system_prefix` | A fixed line before the system prompt |
| `token_command` | A command that prints a short-lived token, run for every request |
| `token_file`, `token_field` | Read the token from a JSON file |
| `request_url`, `models_url` | Replace the derived endpoints |
| `models` | The models of an API that has no listing |

Examples for Grok, ChatGPT/Codex and Anthropic OAuth are in
[docs/providers](providers).

## Agent

| Setting under `[agent]` | Default | Effect |
| --- | --- | --- |
| `mode` | `"auto"` | `auto` reviews risky actions, `yolo` runs everything |
| `max_steps` | `128` | Model round trips one turn may take |
| `tool_output_limit` | `30000` | Characters of each tool result the model sees |
| `max_timers` | `16` | Wake-up timers the model may have waiting; `0` offers none |
| `idle_compaction` | `true` | Summarise a long session left idle |
| `goal_audit` | `false` | Have another agent check a goal before it counts as complete |
| `token_compression` | `false` | Trim redundant tokens on long threads |

## Web search

```toml
[search]
backend = "auto"                        # auto | searxng | brave | firecrawl
instance_url = "http://localhost:8888"  # your SearXNG instance
```

`auto` uses your SearXNG instance if `instance_url` is set, then Brave if
`BRAVE_API_KEY` is set, then Firecrawl. Firecrawl's search API works without a
key; `FIRECRAWL_API_KEY` raises its rate limits. When the chosen engine fails,
the others that can run are tried, Firecrawl last, and the results say which
engine answered and why the chosen one did not.

For search that never leaves your own infrastructure, run SearXNG (enable the
JSON format in its `settings.yml`). `enabled = false` removes the web tools.
