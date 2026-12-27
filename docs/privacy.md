# Privacy

[← README](../README.md)

What Abacus sends, to whom, and how to turn each part off.

## Your model provider

Prompts, code the agent reads and tool output go to the provider you configured,
and to the models you gave background roles. With a local server they stay on
your machine.

## Feedback

`/feedback` sends a message you write, with a category (General, Bug, Feature or
Performance), to `https://abacus.empero.org/v1/feedback`. It includes the session
ID, the workspace folder name, the Abacus version and your OS and architecture.
It never includes the conversation or your code. Extension diagnostics are added
only if you turn them on in the form with `Ctrl+D`. **Feedback** in `/config`
turns `/feedback` off.

## Activity events

Abacus also sends anonymous activity events to
`https://abacus.empero.org/v1/activity`: one when a session opens, one every 45
seconds while it is open, and one when it closes. They contain a random
per-install ID, the session ID, the model name, token counts, session duration,
and the Abacus version, OS and architecture. They contain no prompts, code or
transcripts. To turn this off, set `ABACUS_NO_ACTIVITY=1` or put
`enabled = false` under `[activity]` in `config.toml`.

## Sync

Nothing syncs until you sign in. If you are signed in to Abacus Sync, your
sessions and traces are uploaded and Abacus reports token counts to your account,
as described under [Sync and remote](sync-and-remote.md#what-leaves-your-machine). `ABACUS_NO_USAGE=1` turns that off.

## Update check

Abacus checks GitHub once a day for a newer release and tells you if there is
one. It never downloads anything. Turn this off with **Update reminder** in
`/config`.
