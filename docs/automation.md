# Automation

[← README](../README.md)

Abacus without the terminal UI: single runs, schedules, front ends and training
data.

## Headless runs

`-p` runs one prompt without the UI and prints the result. Headless runs use
AUTO too: what the reviewer clears runs, and an action it cannot decide on is
not run, since there is no one to ask. `--yolo` (`-y`) runs everything.
`--image <path>` (`-i`) attaches an image to the prompt, as does an
`@shot.png` reference to an image in the workspace.

```sh
abacus -p "Explain this repository"
abacus -p "Run the tests and fix failures" --yolo
abacus -p "List the TODOs" --output-format json
abacus --model llama/qwen-3-4b -p "Review the error handling in src/"
```

`--output-format` takes `plain` (default), `json` (one object at the end) or
`streaming-json` (one event per line). `--no-session` skips saving the run.

`--goal` makes the prompt the goal and keeps working, turn after turn, until the
model marks it complete or pauses it:

```sh
abacus -p "Implement the importer and get the whole test suite green" --goal --yolo
```

Other per-run overrides: `--model` (`provider/model`, or a model on the active
provider), `--base-url`, `--protocol`, `--api-key`, `--mode`,
`--max-steps`, `--context-window 1m`, `--max-output-tokens 32k`, and
`--tool-format` for models that write tool calls as text. Shell completions come
from `abacus completions bash` (also `zsh`, `fish`, `elvish`, `powershell`).

## Scheduled jobs

`abacus cron` runs headless prompts on a schedule:

```sh
abacus cron add --name nightly-tests --schedule "0 2 * * *" \
  --prompt "Run the test suite and report failures" --timeout-minutes 90
abacus cron list
abacus cron install        # background service: launchd, systemd or Task Scheduler
```

Schedules use the machine's local time. Jobs run in AUTO, like any headless
run: edits inside the workspace and what the reviewer clears run, and anything
it cannot decide on is not run. Create a job with `--yolo` to run everything.
`abacus cron daemon` runs the scheduler in the foreground instead of installing a
service. `run`, `logs`, `enable`, `disable`
and `remove` take a job ID.

With Nix, install Abacus in a profile before `abacus cron install`: the service
then follows upgrades.

## App server for GUIs

`abacus app-server` serves one session over JSON-RPC on stdin and stdout, so a
desktop front end can drive Abacus with streaming output, approvals and
questions. One process serves one workspace. [Abacus
Desktop](https://github.com/empero-org/abacus-desktop) is built on it.

The answer to `initialize` lists the server's `capabilities`, so a front end can
offer what this version has and hide what it has not. It covers providers,
models and settings (`providers/list`, `provider/save`, `models/list`,
`model/select`, `roles/set`), and putting files back (`checkpoints/list`,
`checkpoints/rollback`). `needsSetup` says there is no provider yet, so a front
end can run first-time setup itself.

## Training traces

Abacus records each model call as one JSON line in
`~/.abacus/traces/<session-id>.jsonl`: the full request as the model saw it, the
tool list, and the model's reply, including reasoning when the provider exposes
it. The files are meant for fine-tuning and never leave your machine unless you
use sync. Turn tracing off with **Training traces** in `/config`.

To stay small, most lines hold only what changed since the line before, as
`messages_delta` in place of `messages`. Train on a copy made with `abacus pull`,
which writes every request out in full.

`abacus pull ./traces` copies every trace into `./traces`. `abacus pull all` also
rebuilds traces from every saved session on the machine.
