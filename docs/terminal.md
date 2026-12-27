# The terminal UI

[← README](../README.md)

Type a prompt and press `Enter`. Type `@` to attach a file from the workspace.
`Ctrl+V` pastes text, or an image if the clipboard holds one; an image file
dropped on the terminal is attached too. If the workspace has an `AGENTS.md`,
Abacus reads it at startup and follows it.

## While it works

`Esc` or `Ctrl+C` stops the turn, and a command that is running with it: the
command is ended at once, its output is lost, and the agent is told so.

A message you type meanwhile goes to the agent after its current tool call, so
you can correct it without stopping it. `/btw <note>` passes a side note the
same way, without making it an instruction.

When an action needs your answer, Abacus shows it, as a diff for file changes,
and waits. `y` allows it. `n` rejects it, and you can say in the chat what to do
instead. `v` switches between the semantic and the raw diff.

## Keys

| Key | Effect |
| --- | --- |
| `Enter` | Send |
| `Ctrl+J`, `Shift+Enter` | New line |
| `Shift+Tab` | Switch between AUTO and YOLO |
| `Esc` twice | Go back to an earlier message |
| `Ctrl+O` | Open the newest tool output, or hide an open dialog |
| `Ctrl+P` | What each subagent is doing |
| `F1` | Key reference |
| `F2` | Release the mouse so you can select text with drag |
| `F3` | Show or hide model reasoning |
| `Ctrl+C` twice, `Ctrl+Q` | Quit |

With Vim keys on (the default), `Esc` in an idle composer enters normal mode:
`j`/`k` move between transcript blocks, `o` folds a tool result, `y` copies the
selected block, `Y` copies the last reply, `i` returns to typing. Press `F1` or
`?` for the full list.

## Commands

| Command | Effect |
| --- | --- |
| `/model` | Search and switch models across every provider, pin favourites |
| `/providers` | Add or edit providers: URL, key, headers, body fields |
| `/mode [auto\|yolo]` | Show or set the permission mode |
| `/effort <level>` | Reasoning effort: `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `auto` |
| `/config` | Settings, by tab |
| `/config raw` | Edit the whole config file inside Abacus (`Ctrl+S` saves) |
| `/goal` | Long-running work; see [goals](how-to-use-goals.md) |
| `/btw <note>` | Note something for the running turn without derailing it |
| `/checkpoints` | What each turn changed in your files |
| `/rollback [n] [file]` | Put files back to before a turn |
| `/new`, `/fork` | Start a fresh session, or continue this one in a copy |
| `/resume [id]`, `/rename <title>` | Resume a saved session (a list without an id), rename this one |
| `/compact` | Shrink the conversation context now |
| `/repair` | Fix session history that a provider keeps rejecting |
| `/memory` | What Abacus remembers here: list, or forget one |
| `/tools` | Tools, skills, plugin commands and MCP tools |
| `/usage` | Local token usage and activity |
| `/theme` | Switch theme, or export one to edit |
| `/remote [on\|off\|qr\|url\|status]` | Share this session live; see [sync and remote](sync-and-remote.md) |
| `/feedback` | Send feedback to the maintainers |
| `/help`, `/quit` | Keys and commands; exit |

The names older versions used still work as aliases.

## Checkpoints

Abacus keeps a copy of every file the agent's file tools change, turn by turn.
After a turn that edited files it says so: `Edited 3 files +12 −4`.

```text
/checkpoints                  every turn that edited files, newest first
/rollback                     put everything back to before the last one
/rollback 3                   ... to before turn 3, undoing the later ones too
/rollback 3 src/main.rs       ... only that file
/rollback 3 --force           ... even over changes made since by something else
```

If you or another program changed one of those files in the meantime, nothing is
touched and Abacus names the files. With `--force` it goes ahead, and what was
there becomes a checkpoint of its own, so you can still get it back. The agent is
told what was undone.

Checkpoints cover the agent's file tools. What a shell command changed is not in
them; use git for that. They work in folders that are not git repositories, and
never touch your git history or index.

## Sessions

Sessions are saved per workspace. `abacus --continue` reopens the latest one,
`abacus --resume <id>` opens one by ID or unique prefix, and `abacus sessions`
lists them. `abacus sessions --all` lists every workspace that has sessions, and
`--json` prints either list for a front end.

The agent can list, read and message the other sessions of a project. It knows
which are related to the one it works in (the session it was forked from, its
forks, and those forked from the same session) and whether each is open or
working. Since they share the project's files, it tells a working one before it
changes files that session may be changing. A closed session reads its messages
when it is next opened.

## Long sessions

When a conversation outgrows the model's context, Abacus folds its older part
into a rolling summary and keeps the opening and the recent work; `/compact`
shrinks it now. A divider shows where the summary took over.

A long session (about 100k tokens or more) that sits idle for 4½ minutes after a
turn is summarised early, while the provider still has the conversation cached,
so your next message does not send the whole history again at full price. The
transcript says "Compacted while you were away", and typing holds it off. It
never runs against a model server on this machine or the local network.
`idle_compaction = false` under `[agent]`, or the switch in `/config`, turns it
off.

## Memory

The agent records facts, decisions and conventions about your project as
memories, and they are added to every later session in the same workspace (or
every workspace, for a global one). `/memory` lists them, numbered, and
`/memory forget m2` removes one. They are stored in `~/.abacus/memories.json`.

## Subagents

Ask the agent to split work up and it runs up to eight workers in parallel, each
in its own git worktree seeded with your current changes, so their edits do not
land in your checkout. A worker is `general`, or `explore`, which can only read.
They run in the session's mode and cannot ask you anything: in AUTO, what the
reviewer cannot clear is not run. Each returns a summary and a patch, and a patch
is applied only if `git apply --check` passes.
