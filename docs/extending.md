# Skills, plugins and MCP

[← README](../README.md)

## Skills

Skills are folders with a `SKILL.md` file. Abacus finds them in
`~/.abacus/skills/`, `~/.agents/skills/`, and `.abacus/skills/` or
`.agents/skills/` inside the workspace. Only each skill's name and description
are sent to the model up front; the body loads when needed. Type `/<skill-name>`
in the TUI to run one yourself. `abacus skills` lists them and
`abacus skills inspect <name>` prints one.

## Plugins

Plugins are directories with a `plugin.toml` that bundle skills, slash commands,
hooks and MCP servers. Manage them with
`abacus plugins list|install|inspect|enable|disable|remove`. Plugins and MCP
servers defined inside a project stay disabled until you run `abacus trust` in
that workspace (`abacus untrust` reverses it). The
[plugin guide](plugin_guide.md) covers the manifest, hooks and testing.

## MCP servers

MCP servers are configured in `config.toml`:

```toml
[mcp.local]
transport = "stdio"
command = "my-mcp-server"
args = ["--stdio"]
```

For a remote server, use `transport = "http"` with `url` and optional `headers`.
In AUTO, each call to an MCP tool goes to the safety reviewer unless the server
has `auto_approve = true`. Its tools appear to the agent as
`mcp__<server>__<tool>`.
`abacus mcp` lists connected servers and their tools.
