//! How to connect each AI client to this server: one table, shown by
//! `hardware-mcp setup`, written out as `docs/CLIENTS.md` and offered by the
//! daemon's live view. Client products change quickly; every entry names the
//! page it was taken from and the day it was checked.

use serde::Serialize;

/// The day the vendor pages were last read.
pub const CHECKED: &str = "2026-12-20";

/// Whether a client can reach a server on the user's own machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Runs on the user's machine: starts the server itself, or reaches the daemon on 127.0.0.1.
    Local,
    /// Runs in the vendor's cloud: needs a public HTTPS address, see the `tunnel` topic.
    Cloud,
}

pub struct Client {
    pub id: &'static str,
    pub name: &'static str,
    pub vendor: &'static str,
    /// "CLI", "Desktop app", "Web app", "IDE", ...
    pub kind: &'static str,
    pub reach: Reach,
    /// Markdown. `{bin}` is the server binary for a shell, `{bin_json}` the same inside a JSON or
    /// TOML string, `{url}` the daemon's MCP address, `{public}` a public address with a token.
    pub body: &'static str,
    pub sources: &'static [&'static str],
}

const STDIO_JSON: &str =
    r#"{ "mcpServers": { "hardware": { "command": "{bin_json}", "args": ["serve"] } } }"#;
const HTTP_JSON: &str =
    r#"{ "mcpServers": { "hardware": { "url": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }"#;

pub const CLIENTS: &[Client] = &[
    Client {
        id: "claude-code",
        name: "Claude Code",
        vendor: "Anthropic",
        kind: "CLI",
        reach: Reach::Local,
        body: r#"Let Claude Code start the server itself:

```sh
claude mcp add hardware -- {bin} serve
```

Or share a running daemon (`hardware-mcp daemon`) with other clients:

```sh
claude mcp add --transport http hardware {url}
# daemon started with --token:
claude mcp add --transport http --header "Authorization: Bearer TOKEN" hardware {url}
```

To share it with everyone who opens a project, put this in `.mcp.json` at the project root:

```json
{STDIO_JSON}
```

Check: `claude mcp list`, or `/mcp` inside a session."#,
        sources: &["https://code.claude.com/docs/en/mcp"],
    },
    Client {
        id: "claude-desktop",
        name: "Claude Desktop",
        vendor: "Anthropic",
        kind: "Desktop app",
        reach: Reach::Local,
        body: r#"1. Open Settings, the Developer tab, then "Edit Config". This opens `claude_desktop_config.json`
   (macOS: `~/Library/Application Support/Claude/`, Windows: `%APPDATA%\Claude\`, Linux: `~/.config/Claude/`).
2. Add the server, with the full path to the binary:

```json
{STDIO_JSON}
```

3. Quit Claude Desktop completely and start it again.

Only this form (a command the app starts) is documented for the config file; whether it also accepts the
daemon's HTTP address there is not documented. A newer support article shows a different settings layout,
so "Edit Config" may sit elsewhere in your version."#,
        sources: &["https://modelcontextprotocol.io/docs/develop/connect-local-servers"],
    },
    Client {
        id: "claude-web",
        name: "Claude on the web (claude.ai)",
        vendor: "Anthropic",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"claude.ai calls connectors from Anthropic's servers, so it cannot see a server on your machine.
Use Claude Code or Claude Desktop where you can. Otherwise:

1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. On claude.ai open the Connectors page, choose "Add" and then "Add custom connector" (Team and
   Enterprise: Organization settings, Connectors), and enter `{public}`.

Whether a custom connector can send a fixed bearer token is not documented, which is why the token is in
the address. Claude Enterprise also has "MCP tunnels", an outbound-only tunnel an organization Owner sets
up; it is not available on individual plans."#,
        sources: &[
            "https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp",
            "https://platform.claude.com/docs/en/agents-and-tools/mcp-tunnels/overview",
        ],
    },
    Client {
        id: "codex",
        name: "Codex (CLI, IDE extension, ChatGPT desktop app)",
        vendor: "OpenAI",
        kind: "CLI and desktop app",
        reach: Reach::Local,
        body: r#"The Codex CLI, the Codex IDE extension and the ChatGPT desktop app share one configuration.

```sh
codex mcp add hardware -- {bin} serve
# or a running daemon:
codex mcp add hardware --url {url}
```

The same in `~/.codex/config.toml`:

```toml
[mcp_servers.hardware]
command = "{bin_json}"
args = ["serve"]
```

```toml
[mcp_servers.hardware]
url = "{url}"
# daemon started with --token:
http_headers = { "Authorization" = "Bearer TOKEN" }
```

In the desktop app: Settings, "MCP servers", "Add server" (STDIO or Streamable HTTP), Save, restart.
In the IDE extension: the gear menu, "MCP servers", "Add server", then restart the extension.

Check: `codex mcp list`, or `/mcp` in the terminal UI or the desktop composer."#,
        sources: &["https://learn.chatgpt.com/docs/extend/mcp?surface=cli"],
    },
    Client {
        id: "chatgpt",
        name: "ChatGPT on the web",
        vendor: "OpenAI",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"ChatGPT on the web reaches MCP servers from OpenAI's cloud and only speaks HTTP. For work on your own
machine the ChatGPT desktop app is simpler: see `hardware-mcp setup codex`. For the web there are two ways.

**A public address.** Give the daemon a public address and a token (`hardware-mcp setup tunnel`), then on
chatgpt.com/plugins choose the plus button, "Add custom MCP server", give it a name, pick "Server URL",
enter `{public}`, choose "No authentication", confirm, create it as a plugin and install the plugin.
The documented authentication choices are OAuth or none, which is why the token is in the address.

**OpenAI's Secure MCP Tunnel.** OpenAI's `tunnel-client` makes outbound connections only and can start
this server itself. It needs a tunnel id and an API key from the OpenAI Platform tunnel settings:

```sh
export CONTROL_PLANE_API_KEY="sk-..."
tunnel-client init --sample sample_mcp_stdio_local --profile hardware --tunnel-id tunnel_... --mcp-command "{bin} serve"
tunnel-client run --profile hardware
```

Then add the custom MCP server as above and pick "Tunnel" instead of "Server URL".

Which ChatGPT plans can add custom servers is not stated consistently in OpenAI's pages; check your plan."#,
        sources: &[
            "https://developers.openai.com/api/docs/guides/developer-mode",
            "https://developers.openai.com/api/docs/guides/custom-mcp-server.md",
            "https://developers.openai.com/api/docs/guides/secure-mcp-tunnels.md",
        ],
    },
    Client {
        id: "grok-build",
        name: "Grok Build",
        vendor: "xAI",
        kind: "CLI",
        reach: Reach::Local,
        body: r#"```sh
grok mcp add hardware -- {bin} serve
# or a running daemon:
grok mcp add --transport http hardware {url}
grok mcp add --transport http hardware {url} --header "Authorization: Bearer TOKEN"
```

The same in `~/.grok/config.toml` (or `.grok/config.toml` in a project):

```toml
[mcp_servers.hardware]
command = "{bin_json}"
args = ["serve"]
```

```toml
[mcp_servers.hardware]
url = "{url}"
headers = { "Authorization" = "Bearer TOKEN" }
```

Check: `grok mcp list`, `grok mcp doctor hardware`, or `/mcps` in the terminal UI."#,
        sources: &["https://docs.grok.com/build/features/mcp-servers.md"],
    },
    Client {
        id: "grok",
        name: "Grok (grok.com)",
        vendor: "xAI",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"Grok's connectors must be reachable over the public internet.

1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. Open grok.com/connectors, choose "New Connector", then "Custom", and enter `{public}`.

Which authentication options the form offers is not documented, which is why the token is in the address.
Through the xAI API the same server is a tool of type `mcp` with `server_url` and `authorization` fields."#,
        sources: &[
            "https://docs.grok.com/grok/connectors.md",
            "https://docs.grok.com/docs/guides/tools/remote-mcp-tools",
        ],
    },
    Client {
        id: "gemini-cli",
        name: "Gemini CLI",
        vendor: "Google",
        kind: "CLI",
        reach: Reach::Local,
        body: r#"Google's pages say Gemini CLI was replaced by Antigravity CLI for unpaid and Google One users in June
2026; if `gemini` is gone on your machine, see `hardware-mcp setup antigravity`.

```sh
gemini mcp add -s user hardware {bin} serve
# or a running daemon:
gemini mcp add -s user --transport http hardware {url}
gemini mcp add -s user --transport http --header "Authorization: Bearer TOKEN" hardware {url}
```

The same in `~/.gemini/settings.json`:

```json
{STDIO_JSON}
```

```json
{ "mcpServers": { "hardware": { "httpUrl": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }
```

Check: `gemini mcp list`, or `/mcp` in a session. A server started by command shows as disconnected in a
folder you have not trusted (`gemini trust`)."#,
        sources: &["https://geminicli.com/docs/tools/mcp-server/"],
    },
    Client {
        id: "antigravity",
        name: "Antigravity (CLI and IDE)",
        vendor: "Google",
        kind: "CLI and IDE",
        reach: Reach::Local,
        body: r#"```sh
agy mcp add hardware {bin} serve
# or a running daemon:
agy mcp add --type http hardware {url}
agy mcp add --type http -H "Authorization: Bearer TOKEN" hardware {url}
```

The CLI and the IDE share `~/.gemini/config/mcp_config.json`:

```json
{STDIO_JSON}
```

```json
{ "mcpServers": { "hardware": { "serverUrl": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }
```

In the IDE: the "…" menu at the top of the agent side panel, "MCP Servers", "Manage MCP Servers", "View
raw config".

Check: `agy mcp list`, or `/mcp`."#,
        sources: &[
            "https://www.antigravity.google/docs/cli/mcp",
            "https://antigravity.google/docs/ide-mcp",
        ],
    },
    Client {
        id: "gemini-app",
        name: "Gemini app (gemini.google.com)",
        vendor: "Google",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. On gemini.google.com (on a computer) open Settings, "Connected Apps", "Custom apps", "Add a custom
   app", and enter `{public}` as the MCP server URL.

Google lists conditions for custom apps: a personal Google account, age 18 or over, the United States,
English, and activity history switched on."#,
        sources: &["https://support.google.com/gemini/answer/17209137"],
    },
    Client {
        id: "vscode",
        name: "VS Code with GitHub Copilot",
        vendor: "Microsoft / GitHub",
        kind: "IDE",
        reach: Reach::Local,
        body: r#"From a terminal:

```sh
code --add-mcp '{"name":"hardware","type":"stdio","command":"{bin_json}","args":["serve"]}'
```

Or in the editor: the command palette, "MCP: Add Server", then "Command (stdio)" or "HTTP".

By hand, in `.vscode/mcp.json` of a workspace (note the key is `servers`):

```json
{ "servers": { "hardware": { "type": "stdio", "command": "{bin_json}", "args": ["serve"] } } }
```

```json
{ "servers": { "hardware": { "type": "http", "url": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }
```

VS Code's pages call this `servers` format deprecated, to be removed in February 2027, in favour of
`~/.copilot/mcp-config.json` and a workspace `.mcp.json` with the key `mcpServers` (see
`hardware-mcp setup copilot-cli`).

Check: the command palette, "MCP: List Servers", pick the server, "Show Output"."#,
        sources: &[
            "https://code.visualstudio.com/docs/agents/reference/mcp-configuration",
            "https://code.visualstudio.com/docs/copilot/customization/mcp-servers",
        ],
    },
    Client {
        id: "copilot-cli",
        name: "GitHub Copilot CLI",
        vendor: "Microsoft / GitHub",
        kind: "CLI",
        reach: Reach::Local,
        body: r#"```sh
copilot mcp add hardware -- {bin} serve
# or a running daemon:
copilot mcp add --transport http hardware {url}
copilot mcp add --transport http hardware {url} --header "Authorization: Bearer TOKEN"
```

The same in `~/.copilot/mcp-config.json`:

```json
{ "mcpServers": { "hardware": { "type": "local", "command": "{bin_json}", "args": ["serve"], "tools": ["*"] } } }
```

```json
{ "mcpServers": { "hardware": { "type": "http", "url": "{url}", "headers": { "Authorization": "Bearer TOKEN" }, "tools": ["*"] } } }
```

Check: `copilot mcp list`, or `/mcp` in a session."#,
        sources: &["https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers"],
    },
    Client {
        id: "copilot-studio",
        name: "Microsoft Copilot Studio",
        vendor: "Microsoft / GitHub",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. In your agent: Tools, "Add a tool", "New tool", "Model Context Protocol". Enter `https://YOUR-HOST/mcp`
   and choose "API key" authentication, sent as the header `Authorization` with the value `Bearer TOKEN`.

Whether the consumer Copilot app can add MCP servers is not documented."#,
        sources: &["https://learn.microsoft.com/en-us/microsoft-copilot-studio/mcp-add-existing-server-to-agent"],
    },
    Client {
        id: "le-chat",
        name: "Le Chat",
        vendor: "Mistral",
        kind: "Web app",
        reach: Reach::Cloud,
        body: r#"1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. In Le Chat open the Connectors page, "+ Add Connector", the "Custom MCP Connector" tab. Enter a name and
   `https://YOUR-HOST/mcp`, choose "HTTP Bearer Token" and paste the token, then "Connect".

Adding connectors is for the account's administrator; on a personal plan that is you."#,
        sources: &["https://docs.mistral.ai/vibe/work/connectors/mcp-connectors"],
    },
    Client {
        id: "perplexity",
        name: "Perplexity",
        vendor: "Perplexity",
        kind: "Web and desktop app",
        reach: Reach::Cloud,
        body: r#"Perplexity's Mac app does not currently start local servers, so it needs a public address too.

1. Give the daemon a public address and a token: see `hardware-mcp setup tunnel`.
2. In the sidebar: Plugins, "Add custom", "Add MCP connector", "Remote". Enter a name and
   `https://YOUR-HOST/mcp`; under Advanced choose "API Key" authentication and paste the token.

If the API-key form does not send it as a bearer token, choose "None" and enter `{public}` instead."#,
        sources: &[
            "https://www.perplexity.ai/help-center/en/articles/11502712-local-and-remote-mcps-for-perplexity",
            "https://www.perplexity.ai/help-center/en/articles/13915507-adding-custom-remote-connectors",
        ],
    },
    Client {
        id: "cursor",
        name: "Cursor",
        vendor: "Editors and terminals",
        kind: "IDE",
        reach: Reach::Local,
        body: r#"In `~/.cursor/mcp.json` (every project) or `.cursor/mcp.json` (one project):

```json
{STDIO_JSON}
```

```json
{HTTP_JSON}
```

In the editor the servers are under "Customize" in the sidebar.

Check: the tools appear under "Available Tools"; the Output panel has an "MCP Logs" channel.

Cursor's documentation addresses now redirect to docs.grok.com, where the same file format is described
under the name "Grok Build"."#,
        sources: &["https://docs.grok.com/build/agents-window/mcp"],
    },
    Client {
        id: "windsurf",
        name: "Windsurf / Devin Desktop",
        vendor: "Editors and terminals",
        kind: "IDE",
        reach: Reach::Local,
        body: r#"Windsurf's documentation now redirects to Devin Desktop, which is what these steps describe. The older
Windsurf file (`~/.codeium/windsurf/mcp_config.json`) is no longer mentioned there.

```sh
devin mcp add hardware -- {bin} serve
# or a running daemon:
devin mcp add hardware {url}
```

The same in `~/.config/devin/mcp_config.json` (Windows: `%APPDATA%\devin\mcp_config.json`):

```json
{STDIO_JSON}
```

```json
{HTTP_JSON}
```

In the app: the Customize page, "MCPs". Check: `devin mcp list`."#,
        sources: &[
            "https://docs.devin.ai/desktop/cascade/mcp",
            "https://docs.devin.ai/cli/extensibility/mcp/configuration.md",
        ],
    },
    Client {
        id: "cline",
        name: "Cline",
        vendor: "Editors and terminals",
        kind: "IDE extension",
        reach: Reach::Local,
        body: r#"In the Cline panel: the MCP Servers icon, the "Configure" tab, "Configure MCP Servers". This opens
`cline_mcp_settings.json`:

```json
{ "mcpServers": { "hardware": { "command": "{bin_json}", "args": ["serve"], "disabled": false, "autoApprove": [] } } }
```

For a running daemon the type must be given, or Cline assumes an older transport:

```json
{ "mcpServers": { "hardware": { "type": "streamableHttp", "url": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }
```

Check: the server's tools appear in the MCP Servers panel."#,
        sources: &["https://docs.cline.bot/mcp/configuring-mcp-servers"],
    },
    Client {
        id: "continue",
        name: "Continue",
        vendor: "Editors and terminals",
        kind: "IDE extension",
        reach: Reach::Local,
        body: r#"MCP servers work in Continue's agent mode. In `~/.continue/config.yaml`:

```yaml
mcpServers:
  - name: hardware
    type: stdio
    command: {bin}
    args: ["serve"]
```

For a running daemon:

```yaml
mcpServers:
  - name: hardware
    type: streamable-http
    url: {url}
```

How to send a token header is not shown in Continue's pages; use the first form, or a daemon without a
token on this machine."#,
        sources: &["https://docs.continue.dev/customize/deep-dives/mcp"],
    },
    Client {
        id: "zed",
        name: "Zed",
        vendor: "Editors and terminals",
        kind: "IDE",
        reach: Reach::Local,
        body: r#"Settings, "AI", "MCP Servers", "Add Server", then "Add Local Server" or "Add Remote Server".

Or in `settings.json` (the action `zed: open settings file`):

```json
{ "context_servers": { "hardware": { "command": "{bin_json}", "args": ["serve"], "env": {} } } }
```

```json
{ "context_servers": { "hardware": { "url": "{url}", "headers": { "Authorization": "Bearer TOKEN" } } } }
```

Check: a green dot next to the server, with the tooltip "Server is active"."#,
        sources: &["https://zed.dev/docs/ai/mcp"],
    },
    Client {
        id: "jetbrains",
        name: "JetBrains AI Assistant and Junie",
        vendor: "Editors and terminals",
        kind: "IDE",
        reach: Reach::Local,
        body: r#"**AI Assistant:** Settings, Tools, AI Assistant, "Model Context Protocol (MCP)", "Add", paste the JSON,
OK, Apply.

```json
{STDIO_JSON}
```

**Junie:** the same JSON in `~/.junie/mcp/mcp.json` (or `.junie/mcp/mcp.json` in a project). For a running
daemon:

```json
{HTTP_JSON}
```

Check: the Status column in the AI Assistant settings; `/mcp` in the Junie CLI."#,
        sources: &[
            "https://www.jetbrains.com/help/ai-assistant/mcp.html",
            "https://junie.jetbrains.com/docs/junie-cli-mcp-configuration.html",
        ],
    },
    Client {
        id: "kiro",
        name: "Kiro and Amazon Q Developer CLI",
        vendor: "Editors and terminals",
        kind: "IDE and CLI",
        reach: Reach::Local,
        body: r#"**Kiro:** in `~/.kiro/settings/mcp.json` (the command palette has "Kiro: Open user MCP config (JSON)"):

```json
{ "mcpServers": { "hardware": { "command": "{bin_json}", "args": ["serve"], "disabled": false, "autoApprove": [] } } }
```

```json
{HTTP_JSON}
```

Check: the MCP servers tab in the Kiro panel, or `kiro-cli mcp list`.

**Amazon Q Developer CLI:**

```sh
q mcp add --name hardware --command {bin} --args '["serve"]'
```

Check: `/mcp` or `/tools` in a chat."#,
        sources: &[
            "https://kiro.dev/docs/mcp/configuration/",
            "https://docs.aws.amazon.com/amazonq/latest/qdeveloper-ug/command-line-mcp-config-CLI.md",
        ],
    },
    Client {
        id: "warp",
        name: "Warp",
        vendor: "Editors and terminals",
        kind: "Terminal",
        reach: Reach::Local,
        body: r#"Settings, "Agents", "MCP servers", "+ Add", and paste:

```json
{STDIO_JSON}
```

or, for a running daemon:

```json
{HTTP_JSON}
```

Check: start the server in that list; a running server shows its tools."#,
        sources: &["https://docs.warp.dev/agent-platform/capabilities/mcp"],
    },
    Client {
        id: "lm-studio",
        name: "LM Studio",
        vendor: "Local and open models",
        kind: "Desktop app",
        reach: Reach::Local,
        body: r#"In the right sidebar: the "Program" tab, "Install", "Edit mcp.json". The file uses Cursor's notation:

```json
{STDIO_JSON}
```

```json
{HTTP_JSON}
```

LM Studio's pages show only the second form as an example; the first follows from "Cursor's notation".
The model you load must support tool calling. LM Studio asks before each tool call."#,
        sources: &["https://lmstudio.ai/docs/app/mcp"],
    },
    Client {
        id: "goose",
        name: "Goose",
        vendor: "Local and open models",
        kind: "CLI and desktop app",
        reach: Reach::Local,
        body: r#"Run `goose configure`, choose "Add Extension", then "Command-Line Extension" (enter `{bin} serve`) or
"Remote Extension (Streamable HTTP)" (enter `{url}`). In the desktop app: Extensions in the sidebar, "Add
custom extension".

Or in `~/.config/goose/config.yaml` (Windows: `%APPDATA%\Block\goose\config\config.yaml`):

```yaml
extensions:
  hardware:
    type: stdio
    name: hardware
    enabled: true
    cmd: {bin}
    args: ["serve"]
    timeout: 300
```

For one session only: `goose session --with-extension "{bin} serve"`."#,
        sources: &[
            "https://goose-docs.ai/docs/getting-started/using-extensions",
            "https://goose-docs.ai/docs/guides/config-files",
        ],
    },
    Client {
        id: "opencode",
        name: "opencode",
        vendor: "Local and open models",
        kind: "CLI",
        reach: Reach::Local,
        body: r#"```sh
opencode mcp add hardware -- {bin} serve
# or a running daemon:
opencode mcp add hardware --url {url}
```

The same in `~/.config/opencode/opencode.json`:

```json
{ "mcp": { "servers": { "hardware": { "type": "local", "command": ["{bin_json}", "serve"] } } } }
```

```json
{ "mcp": { "servers": { "hardware": { "type": "remote", "url": "{url}", "oauth": false, "headers": { "Authorization": "Bearer TOKEN" } } } } }
```

Check: `opencode mcp list`, or `/mcps` in the terminal UI."#,
        sources: &["https://opencode.ai/docs/mcp-servers/"],
    },
    Client {
        id: "open-webui",
        name: "Open WebUI",
        vendor: "Local and open models",
        kind: "Web app you host",
        reach: Reach::Local,
        body: r#"Open WebUI speaks MCP over HTTP only, so run the daemon (`hardware-mcp daemon`) and, as an
administrator: Admin Settings, "External Tools", "+", type "MCP (Streamable HTTP)", URL `{url}`.

If Open WebUI runs in a container, 127.0.0.1 is the container itself. The daemon then has to listen on an
address the container can reach, which requires a token:
`hardware-mcp daemon --listen 0.0.0.0:7878 --token YOUR-TOKEN`.

This entry comes from search excerpts of Open WebUI's documentation; the page itself could not be opened
when it was checked."#,
        sources: &["https://docs.openwebui.com/features/extensibility/mcp"],
    },
    Client {
        id: "jan",
        name: "Jan",
        vendor: "Local and open models",
        kind: "Desktop app",
        reach: Reach::Local,
        body: r#"Settings, "MCP Servers", "+". Give it the name `hardware`, the transport "STDIO", the command `{bin}`
and the argument `serve`; or the transport "HTTP" and the URL `{url}`. Switch the server on.

From a terminal:

```sh
jan cli mcp add hardware --command {bin} --arg serve
```

A new server starts switched off. The model must have tool calling enabled."#,
        sources: &["https://docs.jan.ai/desktop/mcp"],
    },
];

/// For clients in the cloud: how to give the daemon a public address without leaving it open.
pub const TUNNEL: &str = r#"Clients that run in a vendor's cloud (ChatGPT on the web, claude.ai, grok.com, the Gemini app, Le Chat,
Perplexity, Copilot Studio) cannot reach `127.0.0.1` on your machine. They need a public HTTPS address
that forwards to the daemon. Prefer a client that runs on your machine when you have the choice: nothing
then leaves your computer.

**1. Start the daemon with a token.** Without one it refuses everything that arrives through a tunnel.

```sh
hardware-mcp daemon --token "$(openssl rand -hex 24)"
```

Any string of at least 16 characters works; `HARDWARE_MCP_TOKEN` sets it too.

**2. Open a tunnel to port 7878** with one of:

```sh
ngrok http 7878
tailscale funnel 7878
cloudflared tunnel --url http://127.0.0.1:7878
```

Each prints a public `https://...` address. Cloudflare states that its quick tunnels do not support
server-sent events, which MCP uses for streaming, so that one may not work.

**3. Give the client the address.** Where the client can send a bearer token, use
`https://YOUR-HOST/mcp` and the token. Where it offers only "no authentication" or OAuth, put the token in
the address: `https://YOUR-HOST/mcp?token=YOUR-TOKEN`.

**Know what you are opening.** Anyone who has the address and the token can use your instruments, within
the safety policy. Keep the default policy (nothing that energizes an output) unless you need more, stop
the tunnel when you are done, and change the token afterwards. A token in an address can end up in the
logs of the tunnel provider and of the client's vendor. None of these tunnels has been tested with this
server.

OpenAI and Anthropic also offer their own outbound-only tunnels: see `hardware-mcp setup chatgpt` and
`hardware-mcp setup claude-web`."#;

const TUNNEL_SOURCES: &[&str] = &[
    "https://ngrok.com/docs/agent/cli",
    "https://tailscale.com/kb/1223/funnel",
    "https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/trycloudflare/",
];

/// What the placeholders in a client's instructions stand for.
pub struct Setup {
    /// The server binary, as a path.
    pub bin: String,
    /// The daemon's MCP address.
    pub url: String,
}

impl Setup {
    /// For documentation: no real paths.
    pub fn generic() -> Self {
        Self {
            bin: "/path/to/hardware-mcp".into(),
            url: "http://127.0.0.1:7878/mcp".into(),
        }
    }

    /// For this installation: the binary that is running.
    pub fn here(url: Option<String>) -> Self {
        let bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_string))
            .unwrap_or_else(|| "hardware-mcp".into());
        Self {
            bin,
            url: url.unwrap_or_else(|| Self::generic().url),
        }
    }

    fn fill(&self, text: &str) -> String {
        // Inside JSON and TOML strings a Windows path needs its backslashes doubled.
        let quoted = self.bin.replace('\\', "\\\\").replace('"', "\\\"");
        // On a command line a path with spaces needs quotes.
        let shell = if self.bin.contains(' ') {
            format!("\"{}\"", self.bin)
        } else {
            self.bin.clone()
        };
        text.replace("{STDIO_JSON}", STDIO_JSON)
            .replace("{HTTP_JSON}", HTTP_JSON)
            .replace("{bin_json}", &quoted)
            .replace("{bin}", &shell)
            .replace("{url}", &self.url)
            .replace("{public}", "https://YOUR-HOST/mcp?token=YOUR-TOKEN")
    }
}

pub fn find(id: &str) -> Option<&'static Client> {
    let id = id.trim().to_ascii_lowercase().replace([' ', '_'], "-");
    CLIENTS.iter().find(|c| c.id == id)
}

fn reach_words(reach: Reach) -> &'static str {
    match reach {
        Reach::Local => "runs on your machine",
        Reach::Cloud => "runs in the cloud: needs a tunnel",
    }
}

fn sources(list: &[&str]) -> String {
    let links: Vec<String> = list.iter().map(|s| format!("<{s}>")).collect();
    format!("Source, read on {CHECKED}: {}", links.join(", "))
}

/// One client's instructions, as Markdown.
pub fn instructions(client: &Client, setup: &Setup) -> String {
    format!(
        "{} ({}, {}; {})\n\n{}\n\n{}\n",
        client.name,
        client.vendor,
        client.kind,
        reach_words(client.reach),
        setup.fill(client.body),
        sources(client.sources)
    )
}

pub fn tunnel(setup: &Setup) -> String {
    format!(
        "Reaching the server from a client in the cloud\n\n{}\n\n{}\n",
        setup.fill(TUNNEL),
        sources(TUNNEL_SOURCES)
    )
}

/// The list `hardware-mcp setup` prints.
pub fn overview() -> String {
    let mut text = String::from("Clients this server has setup instructions for:\n");
    let mut vendor = "";
    for client in CLIENTS {
        if client.vendor != vendor {
            vendor = client.vendor;
            text.push_str(&format!("\n{vendor}\n"));
        }
        let cloud = if client.reach == Reach::Cloud {
            "  (cloud: needs a tunnel)"
        } else {
            ""
        };
        text.push_str(&format!("  {:<16} {}{cloud}\n", client.id, client.name));
    }
    text.push_str("\n  tunnel           Reaching the server from a client in the cloud\n");
    text.push_str("\nShow one with: hardware-mcp setup <client>\n");
    text
}

/// The whole guide, as `docs/CLIENTS.md`.
pub fn guide() -> String {
    let setup = Setup::generic();
    let mut text = format!(
        "<!-- Generated by `hardware-mcp setup --markdown`. Edit crates/hwmcp-server/src/clients.rs, not this file. -->\n\
         # Connecting AI clients\n\n\
         How to connect each AI client to hardware-mcp. Your own copy, with the real path of your binary filled\n\
         in, comes from `hardware-mcp setup <client>`; the daemon's live view shows the same under \"Connect an AI\n\
         client\".\n\n\
         There are two ways a client can use the server:\n\n\
         - **The client starts it** (`hardware-mcp serve`). Simplest; one client at a time owns the instruments.\n\
         - **A daemon runs and clients connect to it** (`hardware-mcp daemon`, at `{}`).\n  \
           Several clients share the bench, and the live view shows what they do.\n\n\
         Clients that run on your machine can do either. Clients that run in a vendor's cloud can only reach a\n\
         public address: see [the tunnel section](#reaching-the-server-from-a-client-in-the-cloud).\n\n\
         These products change quickly. Every entry names the vendor page it was taken from; all were read on\n\
         {CHECKED}. Where a page did not say something, the entry says so. **None of these clients has been run\n\
         against hardware-mcp by the project yet, except through the protocol tests**, so treat a step that does\n\
         not match what you see as out of date and check the linked page.\n\n\
         | Client | Vendor | Kind | Where it runs | `setup` name |\n|---|---|---|---|---|\n",
        setup.url
    );
    for c in CLIENTS {
        let reach = match c.reach {
            Reach::Local => "your machine",
            Reach::Cloud => "cloud, needs a tunnel",
        };
        text.push_str(&format!(
            "| {} | {} | {} | {reach} | `{}` |\n",
            c.name, c.vendor, c.kind, c.id
        ));
    }
    text.push_str(
        "\nNot listed because they have no MCP support of their own: Ollama (use it through Goose, opencode, Open\n\
         WebUI or LM Studio). Other MCP clients generally accept one of the forms shown here; the most common is\n\n\
         ```json\n",
    );
    text.push_str(&setup.fill(STDIO_JSON));
    text.push_str("\n```\n");
    let mut vendor = "";
    for c in CLIENTS {
        if c.vendor != vendor {
            vendor = c.vendor;
            text.push_str(&format!("\n## {vendor}\n"));
        }
        text.push_str(&format!("\n### {}\n\n", c.name));
        text.push_str(&format!("*{}; {}.*\n\n", c.kind, reach_words(c.reach)));
        text.push_str(&setup.fill(c.body));
        text.push_str(&format!("\n\n{}\n", sources(c.sources)));
    }
    text.push_str("\n## Reaching the server from a client in the cloud\n\n");
    text.push_str(&setup.fill(TUNNEL));
    text.push_str(&format!("\n\n{}\n", sources(TUNNEL_SOURCES)));
    text
}

/// What the live view shows: every client with its instructions for this daemon.
#[derive(Serialize)]
pub struct Card {
    pub id: &'static str,
    pub name: &'static str,
    pub vendor: &'static str,
    pub kind: &'static str,
    pub reach: Reach,
    pub text: String,
}

pub fn cards(setup: &Setup) -> Vec<Card> {
    let mut cards: Vec<Card> = CLIENTS
        .iter()
        .map(|c| Card {
            id: c.id,
            name: c.name,
            vendor: c.vendor,
            kind: c.kind,
            reach: c.reach,
            text: instructions(c, setup),
        })
        .collect();
    cards.push(Card {
        id: "tunnel",
        name: "Any client in the cloud: tunnel",
        vendor: "Cloud clients",
        kind: "How to",
        reach: Reach::Cloud,
        text: tunnel(setup),
    });
    cards
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_client_is_complete_and_named_once() {
        let mut ids: Vec<&str> = CLIENTS.iter().map(|c| c.id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "a client id is used twice");
        for c in CLIENTS {
            assert!(
                c.id.chars().all(|ch| ch.is_ascii_lowercase() || ch == '-'),
                "{}",
                c.id
            );
            assert!(!c.sources.is_empty(), "{} names no source", c.id);
            assert!(c.sources.iter().all(|s| s.starts_with("https://")), "{}", c.id);
            assert!(find(c.id).is_some());
            // A client on this machine is told how to start the server or reach the daemon;
            // one in the cloud is sent to the tunnel instructions.
            match c.reach {
                Reach::Local => assert!(
                    c.body.contains("{bin}") || c.body.contains("{STDIO_JSON}") || c.body.contains("{url}"),
                    "{}",
                    c.id
                ),
                Reach::Cloud => assert!(
                    c.body.contains("setup tunnel") || c.body.contains("tunnel"),
                    "{}",
                    c.id
                ),
            }
        }
        assert_eq!(find(" Claude_Code ").map(|c| c.id), Some("claude-code"));
        assert!(find("nope").is_none());
    }

    #[test]
    fn nothing_is_left_unfilled() {
        let setup = Setup::generic();
        let mut all = guide();
        all.push_str(&tunnel(&setup));
        for c in CLIENTS {
            all.push_str(&instructions(c, &setup));
        }
        for leftover in ["{bin", "{url}", "{public}", "{STDIO_JSON}", "{HTTP_JSON}"] {
            assert!(!all.contains(leftover), "{leftover} was not filled in");
        }
    }

    #[test]
    fn every_json_example_is_valid_json() {
        let setup = Setup {
            bin: r"C:\Program Files\hardware-mcp\hardware-mcp.exe".into(),
            url: "http://127.0.0.1:7878/mcp".into(),
        };
        let mut checked = 0;
        for c in CLIENTS {
            let text = instructions(c, &setup);
            let mut rest = text.as_str();
            while let Some(start) = rest.find("```json\n") {
                let body = &rest[start + 8..];
                let end = body.find("```").expect("an unclosed code block");
                let example: serde_json::Value = serde_json::from_str(&body[..end])
                    .unwrap_or_else(|e| panic!("{}: {e}\n{}", c.id, &body[..end]));
                assert!(example.is_object(), "{}", c.id);
                checked += 1;
                rest = &body[end + 3..];
            }
            // Code blocks open and close in pairs.
            assert_eq!(text.matches("```").count() % 2, 0, "{}", c.id);
        }
        assert!(checked >= 25, "only {checked} JSON examples were found");
    }

    #[test]
    fn every_toml_example_is_valid_toml() {
        let setup = Setup {
            bin: r"C:\Tools\hardware-mcp.exe".into(),
            url: "http://127.0.0.1:7878/mcp".into(),
        };
        let mut checked = 0;
        for c in CLIENTS {
            let text = instructions(c, &setup);
            let mut rest = text.as_str();
            while let Some(start) = rest.find("```toml\n") {
                let body = &rest[start + 8..];
                let end = body.find("```").unwrap();
                let example: toml::Table = toml::from_str(&body[..end])
                    .unwrap_or_else(|e| panic!("{}: {e}\n{}", c.id, &body[..end]));
                let server = &example["mcp_servers"]["hardware"];
                if let Some(command) = server.get("command") {
                    assert_eq!(command.as_str(), Some(r"C:\Tools\hardware-mcp.exe"), "{}", c.id);
                }
                checked += 1;
                rest = &body[end + 3..];
            }
        }
        assert_eq!(checked, 4);
    }

    #[test]
    fn paths_are_written_for_where_they_appear() {
        let setup = Setup {
            bin: r"C:\Program Files\hw\hardware-mcp.exe".into(),
            url: "http://127.0.0.1:9000/mcp".into(),
        };
        let text = instructions(find("claude-code").unwrap(), &setup);
        // Quoted on a command line, escaped inside JSON, and the daemon's real address.
        assert!(
            text.contains(r#"claude mcp add hardware -- "C:\Program Files\hw\hardware-mcp.exe" serve"#),
            "{text}"
        );
        assert!(
            text.contains(r#""command": "C:\\Program Files\\hw\\hardware-mcp.exe""#),
            "{text}"
        );
        assert!(text.contains("hardware http://127.0.0.1:9000/mcp"), "{text}");
        assert!(text.contains(&format!("read on {CHECKED}")), "{text}");

        let plain = instructions(find("claude-code").unwrap(), &Setup::generic());
        assert!(
            plain.contains("claude mcp add hardware -- /path/to/hardware-mcp serve"),
            "{plain}"
        );
        assert!(
            Setup::here(None).bin.contains("hardware"),
            "the running binary's own path"
        );
    }

    #[test]
    fn the_overview_and_cards_cover_every_client() {
        let overview = overview();
        let cards = cards(&Setup::generic());
        assert_eq!(cards.len(), CLIENTS.len() + 1);
        for c in CLIENTS {
            assert!(overview.contains(c.id) && overview.contains(c.name), "{}", c.id);
            assert!(guide().contains(&format!("### {}\n", c.name)), "{}", c.id);
        }
        assert!(overview.contains("tunnel"));
        assert!(cards.last().unwrap().text.contains("--token"));
        // The cloud clients are the ones that are told about the tunnel.
        let cloud: Vec<&str> = CLIENTS
            .iter()
            .filter(|c| c.reach == Reach::Cloud)
            .map(|c| c.id)
            .collect();
        assert_eq!(
            cloud,
            [
                "claude-web",
                "chatgpt",
                "grok",
                "gemini-app",
                "copilot-studio",
                "le-chat",
                "perplexity"
            ]
        );
    }
}
