<p align="center">
  <img src="assets/abacus-card.svg" alt="Abacus: the coding agent for your terminal" width="840" />
</p>

<p align="center">
  <a href="https://github.com/empero-org/abacus/releases/latest"><img src="https://img.shields.io/github/v/release/empero-org/abacus?label=release&color=7b3fe4" alt="Latest release" /></a>
  <a href="https://github.com/empero-org/abacus/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/empero-org/abacus/ci.yml?branch=main&label=CI" alt="CI status" /></a>
  <a href="https://github.com/empero-org/abacus/releases"><img src="https://img.shields.io/github/downloads/empero-org/abacus/total?label=downloads&color=7b3fe4" alt="Downloads" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT%20with%20attribution-7b3fe4" alt="License: modified MIT with attribution" /></a>
  <img src="https://img.shields.io/badge/rust-1.88%2B-7b3fe4" alt="Rust 1.88 or newer" />
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-7b3fe4" alt="macOS, Linux and Windows" />
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#your-first-five-minutes">Get started</a> ·
  <a href="#documentation">Documentation</a> ·
  <a href="https://github.com/empero-org/abacus-desktop">Desktop app</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

Abacus is a coding agent that lives in your terminal. Open it in a repository,
tell it what you need, and it reads the code, makes the change, runs the tests
and shows you what it did.

You choose the model. Abacus works with any OpenAI-compatible API, the OpenAI
Responses API and the Anthropic Messages API, and with models on your own machine
through Ollama, llama.cpp or LM Studio. It is one binary, with no runtime to
install and no account to make.

## Why people use it

- **You stay in control.** Everyday work runs without interrupting you. Anything
  risky is checked first by a second model against what you actually asked for,
  and when that is not clear, you decide.
- **Mistakes are cheap.** Abacus keeps a checkpoint of every turn that edits
  files. `/rollback` puts one file, or everything, back to how it was.
- **No lock-in.** Switch models mid-conversation. Use a strong model for the work
  and a cheap one for the chores around it.
- **It finishes things.** Give it a goal and it keeps going, turn after turn. If
  you like, a second agent checks the result before it counts as done.
- **It runs where you do.** In the terminal, in a
  [desktop app](https://github.com/empero-org/abacus-desktop), in CI, on a
  schedule, or followed from your phone.

## Install

macOS and Linux:

```sh
curl -fsSL https://abacus.empero.org/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://abacus.empero.org/install.ps1 | iex
```

This puts `abacus` in `~/.local/bin` and asks whether you want the desktop app
too. Add `-s -- --cli` or `-s -- --desktop` after `sh` to skip the question (on
Windows, set `$env:ABACUS_INSTALL` to `"cli"` or `"desktop"` first).
`abacus update` gets you the newest release later.

<details>
<summary>Build it from source</summary>

You need Rust 1.88 or newer, and git.

```sh
git clone https://github.com/empero-org/abacus
cd abacus
cargo install --path .
```

</details>

<details>
<summary>Install with Nix</summary>

Run directly without installing (Linux and Apple silicon), or add to your profile:

```sh
nix run github:empero-org/abacus
nix profile install github:empero-org/abacus
```

These commands follow `main`. To pin a release, append a release tag that
includes Nix support in place of `<release-tag>`:

```sh
nix run github:empero-org/abacus/<release-tag>
nix profile install github:empero-org/abacus/<release-tag>
```

</details>

## Your first five minutes

```sh
abacus setup        # connect a provider and pick a model
cd your-project
abacus              # start working
```

Setup asks where your models come from and points out what will work straight
away, such as a key already in your environment or a local server that is
running. If something seems off later, `abacus doctor` checks your setup and
tells you what it finds.

Then just ask:

```text
Why does the login test fail on Windows?
Add pagination to the orders endpoint, with tests.
Explain how @src/scheduler.rs decides what runs next.
```

`@` attaches a file and `/` lists every command. Changed your mind while it is
working? Type a message and it reads it after the current step, or press `Esc` to
stop it at once.

## You decide how much it may do

Two modes, switched with `Shift+Tab`:

| Mode | What happens |
| --- | --- |
| **AUTO** (default) | Reading, edits inside your project and commands that only look just run. Everything else goes to a reviewer model first, which compares it with your request. If the reviewer is unsure, or cannot be reached, you are asked. |
| **YOLO** | Everything runs. Best kept for containers and throwaway machines. |

And when a change turns out wrong:

```text
/checkpoints        what each turn changed
/rollback           put back the last one
/rollback 3         go back to before turn 3
```

If you edited one of those files yourself in the meantime, Abacus tells you
instead of overwriting your work.

> [!IMPORTANT]
> These are guardrails, not a sandbox. The reviewer is a model and can be wrong,
> and an approved command runs as your user. For code you do not trust, or for
> unattended work, use a container or a VM. See [SECURITY.md](SECURITY.md).

## Bigger jobs

**Goals.** `/goal get the whole test suite green` keeps Abacus working until it is
done or needs you. Turn on goal audit in `/config` and a separate, read-only agent
checks the result against your files first, and sends back what is missing.
[More about goals](docs/how-to-use-goals.md)

**Subagents.** Ask it to split the work and up to eight workers run in parallel,
each in a git worktree of its own, so nobody edits over anybody.

**Scripts and CI.** One prompt in, one result out, as text or JSON:

```sh
abacus -p "Run the tests and fix failures" --yolo
abacus -p "List the TODOs" --output-format json
```

**Schedules.** `abacus cron` runs prompts on a timetable, with a background service
on macOS, Linux and Windows. [More about automation](docs/automation.md)

## Make it yours

Abacus reads your project's `AGENTS.md`, finds your skills, and connects to MCP
servers. Plugins bundle skills, commands, hooks and servers so a team can share
them. Whatever a project brings along stays off until you run `abacus trust`
there. [More about extending Abacus](docs/extending.md)

## Your code and your data

- Your prompts and code go to the model provider you chose, and with a local
  model they stay on your machine.
- Sessions are stored locally. They sync between your devices only if you sign
  in with `abacus sync login`.
- Anonymous usage events, without prompts or code, help us see what is used. `ABACUS_NO_ACTIVITY=1` turns them off.

[Privacy](docs/privacy.md) lists every kind of data Abacus sends, and its switch.

## Documentation

| Guide | What is in it |
| --- | --- |
| [The terminal UI](docs/terminal.md) | Keys, commands, checkpoints, sessions, memory |
| [Configuration](docs/configuration.md) | Providers, models, roles, keys, web search |
| [Goals](docs/how-to-use-goals.md) | Long-running work, and having it checked |
| [Automation](docs/automation.md) | Headless runs, schedules, the app server, traces |
| [Extending](docs/extending.md) | Skills, plugins and MCP servers |
| [Plugin guide](docs/plugin_guide.md) | Writing, testing and sharing a plugin |
| [Sync and remote](docs/sync-and-remote.md) | Your sessions on every device, and from your phone |
| [Privacy](docs/privacy.md) | What is sent, where, and how to turn it off |

## Getting help

- **Something broke, or an idea?** Open an
  [issue](https://github.com/empero-org/abacus/issues), or type `/feedback` in
  Abacus.
- **Found a security problem?** Please do not post the details publicly.
  [SECURITY.md](SECURITY.md) says what to do and what to include.
- **Want to contribute?** [CONTRIBUTING.md](CONTRIBUTING.md) gets you from a clone
  to a pull request.

## License

Abacus is made by Leon Lehmann and [Empero AI](https://empero.org), and released
under a modified MIT license: use it, change it and build on it freely, as long as
you credit the original project. See [LICENSE](LICENSE).
