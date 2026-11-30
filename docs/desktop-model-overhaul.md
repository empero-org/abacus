# Abacus Desktop: Model-First Overhaul Spec

This spec mirrors the Abacus CLI v4 overhaul so the terminal and desktop share one mental model, one `config.toml` (version 4), and one `app-server` JSON-RPC contract.

---

## 1. Core Mental Model Change

**Before (v3):** Three concepts — **Providers** → **Models** → **Profiles**. Every model pick silently created a profile; settings were duplicated across Profile pickers, `/config → Profile`, and `/config → Providers` (16-row editor).

**Now (v4):** Two concepts only — **Providers** (connections) and **Models** (`provider/model`).

- **No Profiles UI.** Drop the Profiles list, profile creation/rename/delete modals, and `profiles/*` primary flows.
- **Model-first selection:** Users switch models directly (`provider/model`).
- **Favorites & Recents:** Users can pin favorite models (`★`) and quickly jump between recent models (last 8, maintained automatically on switch).
- **Per-model overrides (optional):** Context window, max output tokens, reasoning effort, tool format, and OpenRouter upstreams live under `[models."provider/model"]` only when non-default.
- **Global background roles:** `aux`, `review`, `subagent`, and `compaction` models live at top-level `settings.roles`, so switching your main conversation model never drops your fast/cheap auxiliary or safety-reviewer model.
- **Automatic migration:** On startup, `abacus app-server` automatically migrates v2/v3 `config.toml` to v4 (backing up `config.toml.v3.bak`).

---

## 2. Desktop UI Translation

### A. Unified Model Switcher (Popover / Command Modal)
Replaces the old Profile Picker + per-provider model browser.

- **Trigger:** Clicking the model pill in the composer/header (or `Cmd/Ctrl+K` / `Cmd/Ctrl+M`).
- **Top bar:**
  - Live search input focused immediately (`Search models across all providers…`).
  - Provider filter pills: `[All]` · `Kojo (12)` · `OpenRouter (501)` · `Ollama (4)` · `+ Add provider`.
  - Inline **Reasoning Effort** segmented control or dropdown (`Auto | Minimal | Low | Medium | High | XHigh | Max`).
- **List body:**
  - **When search is empty:** Grouped sections:
    1. **Pinned** (starred models, with star toggle button on hover/row)
    2. **Recent** (most recently used models)
    3. **All models** (across all configured providers, or filtered to the selected pill)
  - **When searching:** Flat fuzzy-ranked list across all providers (`provider/model` + display name), with pinned/recent models tie-broken to the top.
- **Row anatomy:**
  - Star icon (`★` / outline) to pin/unpin (`model/favorite`)
  - Active dot (`●`) if currently selected
  - `provider/` (muted) + `model` (primary) + optional override badge (`1m ctx`)
  - Right-aligned metadata: context window (`200k`), price (`$15/$75`), capability icons (reasoning, vision)
- **Single-click switch:** Clicking a model calls `model/select` and closes the popover immediately.

### B. Settings → Model Tab
Replaces the 13-row `Profile` settings tab.

- **Primary section (always visible):**
  1. **Active model** — opens the unified Model Switcher.
  2. **Reasoning effort** — `auto | minimal | low | medium | high | xhigh | max`.
- **Background Roles section:**
  - **Auxiliary model** (pages, large outputs, drafts) — model picker + `Inherit` clear button.
  - **Safety reviewer** (AUTO mode judgment) — model picker + `Inherit` clear button.
  - **Subagent model** (delegated agents) — model picker + `Inherit` clear button.
  - **Compaction model** (session summaries) — model picker + `Inherit` clear button.
- **Collapsible "Advanced overrides for `<current model>`" disclosure (closed by default):**
  - Context window override (`auto` / token count)
  - Max output tokens override (`auto` / token count)
  - Tool-call format (`auto`, `none`, `hermes`, …)
  - **OpenRouter only** (hidden for all other providers): Upstream routing order + Allow fallbacks toggle.

### C. Settings → Providers Tab
Replaces the 16-row provider form.

- **Provider list:** Shows each configured provider with display name, base URL, key status badge (`✓ env`, `✓ stored`, `● local`, `! missing key`), model count, and `Active` pill, plus `+ Add provider` (presets + custom).
- **Provider editor (4 essential fields + collapsible Advanced):**
  1. **Name**
  2. **Base URL**
  3. **API key** (password input, stored in `credentials.toml`, never echoed back)
  4. **Browse models** button (opens unified Model Switcher filtered to this provider)
  - **Collapsible "Advanced connection" disclosure (closed by default):**
    - Protocol (`Chat Completions`, `Responses`, `Anthropic`)
    - Environment variable name (`apiKeyEnv`)
    - Auth header & format (`authHeader`, `authFormat`)
    - Token command (`tokenCommand`)
    - Extra headers (`headers`)
    - Body overrides (`body`) & Removed fields (`remove`)
    - System prefix (`systemPrefix`)
    - Request URL / Models URL overrides (`requestUrl`, `modelsUrl`)
    - Extra models (`models`)
  - **Remove provider** (destructive button with confirmation).

---

## 3. `app-server` JSON-RPC Contract

All new methods are live in `src/app_server.rs`. Legacy `profiles/*` and `model/list` methods remain as backwards-compatible shims during rollout.

### `models/list`
Fetch the unified model catalog across all configured providers (or one provider).

**Request:**
```json
{
  "provider": null,
  "refresh": false
}
```

**Response:**
```json
{
  "models": [
    {
      "id": "openrouter/anthropic/claude-opus-4",
      "provider": "openrouter",
      "providerName": "OpenRouter",
      "model": "anthropic/claude-opus-4",
      "name": "Claude Opus 4",
      "description": "...",
      "contextLength": 200000,
      "maxOutputTokens": 32000,
      "inputCost": 15.0,
      "outputCost": 75.0,
      "reasoning": true,
      "vision": true,
      "active": true,
      "favorite": true,
      "recent": true,
      "overrides": {
        "context_window": null,
        "max_output_tokens": null,
        "reasoning_effort": "high",
        "tool_format": null,
        "upstreams": [],
        "allow_fallbacks": true
      }
    }
  ],
  "active": "openrouter/anthropic/claude-opus-4",
  "favorites": ["openrouter/anthropic/claude-opus-4"],
  "recent": ["openrouter/anthropic/claude-opus-4", "ollama/qwen3-coder"],
  "effort": "high",
  "roles": {
    "aux": "ollama/qwen3-coder"
  }
}
```

### `model/select`
Switch the active session and default model. Updates `recent_models` and emits `thread/model/updated` (and legacy `thread/profile/updated`).

**Request:**
```json
{ "model": "openrouter/anthropic/claude-opus-4" }
```
**Response:** Updated `config_state` object (`model`, `favorites`, `recentModels`, `roles`, `reasoningEffort`, `contextWindow`, `compaction`, `needsSetup`, …).

### `model/favorite`
Pin or unpin a model. Omit `favorite` to toggle.

**Request:**
```json
{ "model": "openrouter/anthropic/claude-opus-4", "favorite": true }
```
**Response:**
```json
{
  "model": "openrouter/anthropic/claude-opus-4",
  "favorite": true,
  "favorites": ["openrouter/anthropic/claude-opus-4"]
}
```

### `model/overrides/save`
Save optional per-model overrides (passing `null` clears an override back to auto/default; empty override entries are pruned from `config.toml`).

**Request:**
```json
{
  "model": "openrouter/anthropic/claude-opus-4",
  "contextWindow": 200000,
  "maxOutputTokens": null,
  "reasoningEffort": "high",
  "toolFormat": null,
  "upstreams": ["Anthropic"],
  "allowFallbacks": false
}
```
**Response:** `{ "model": "...", "overrides": { ... }, "state": { ... } }`

### `roles/set`
Assign or clear a background role (`aux`, `review`, `subagent`, `compaction`). Pass `model: null` or `""` to inherit the fallback chain.

**Request:**
```json
{ "role": "aux", "model": "ollama/qwen3-coder" }
```
**Response:** `{ "roles": { "aux": "ollama/qwen3-coder" }, "state": { ... } }`

### `providers/list`, `provider/save`, `provider/remove`, `presets/list`
- `providers/list` now includes `"active": true|false` and `"modelCount"` instead of `"profiles"`.
- `provider/remove` returns `"removedModels"` (and `"removedProfiles"` as a legacy alias) plus updated `"providers"` and `"state"`.

### Notifications
- `thread/model/updated` — emitted whenever the active model, overrides, effort, or roles change. Payload matches `config_state`.
- `thread/profile/updated` — emitted with the same payload for backwards compatibility with older Desktop builds.

---

## 4. Harness & Runtime Notes for Abacus Desktop

The following harness improvements live in `abacus-agent` (so `abacus app-server` gets them automatically), with a few UI/UX notes for Desktop:

- **Workspace-aware `VerificationLedger` (`src/agent.rs`):** Tracks a lightweight `workspace_fingerprint` before and after shell calls so read-only checks do not wipe the dedup ledger. Works transparently over `app-server` with no Desktop UI changes required.
- **Deferred Tool Loading (No Hard Pruning) (`src/agent.rs`):** No tools are removed from the agent's capability set (all `git_*`, workspace, and extension tools remain available). `handle_*` tool schemas are deferred until `HandleStore::bind()` actually binds an oversized payload, then loaded dynamically mid-turn. Desktop does not need any special handling, and if Desktop displays active tool counts or tool lists, it should expect `handle_*` tools to appear once a large payload is bound.
- **Faster `--mode auto` Safety Reviewer (`src/safety.rs`, `src/provider.rs`):**
  - Reviewer calls now strip high reasoning effort and cap output tokens (`Provider::for_review()`), send a compact intent/history window, normalize `bash` cache keys (ignoring cosmetic `description`/`timeout_seconds`), and recognise Windows read-only inspection verbs deterministically.
  - **Desktop UX tip:** Surface **Safety reviewer** (and **Auxiliary model**) clearly under **Settings → Model → Background Roles** with a short hint that assigning a fast/small model makes AUTO approvals near-instant.
- **Windows Shell DX (`src/tools.rs`):**
  - `glob` now normalizes path separators to `/` across all platforms.
  - `cmd.exe` tool descriptions and failure outputs include quoting hints (`"..."` vs `'...'`, `&&` chaining).
  - Desktop's **Settings → Agent → Windows shell** (`windows_shell`: `cmd` | `powershell`) should remain easily reachable on Windows installs.

