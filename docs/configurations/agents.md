# Agent Configuration

Agent configuration files define per-agent settings including LLM provider, tools, system prompt, and more.

## Location

```
~/.config/shai/agents/{name}.config.json
```

Or via `XDG_CONFIG_HOME`:

```
$XDG_CONFIG_HOME/shai/agents/{name}.config.json
```

## Migration

Previous versions of Shai used `{name}.config` (without `.json` extension). If `{name}.config.json` does not exist, Shai will fall back to reading the legacy `{name}.config` file automatically. No manual migration is needed.

## Schema

```jsonc
{
  "name": "my-agent",
  "description": "A custom agent",
  "llm_provider": {
    "provider": "ovhcloud",
    "env_vars": {
      "OVH_API_KEY": "your-api-key"
    },
    "model": "qwen3-32b-instruct",
    "tool_method": "FunctionCall"
  },
  "tools": {
    "builtin": ["read", "write", "bash"],
    "builtin_excluded": [],
    "mcp": {}
  },
  "system_prompt": "You are a helpful assistant.",
  "max_tokens": 4096,
  "temperature": 0.7,
  "compaction": {
    "enabled": true,
    "max_output_chars": 50000,
    "max_tool_calls_per_turn": 50,
    "max_cached_commands": 20,
    "max_trace_chars": 100000,
    "max_cached_reads": 20,
    "find_exclude_pattern": []
  },
  "verification": {
    "enabled": false,
    "timeout_secs": 30,
    "commands": {}
  }
}
```

### Fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | — | Agent name |
| `description` | string | `""` | Human-readable description |
| `llm_provider` | object | — | LLM provider configuration (see [below](#agentproviderconfig)) |
| `tools` | object | — | Tool configuration (see [below](#agenttools)) |
| `system_prompt` | string | `""` | System prompt for the agent |
| `max_tokens` | integer | `4096` | Maximum tokens in response |
| `temperature` | number | `0.7` | Sampling temperature |
| `compaction` | object | — | Context compaction settings |
| `verification` | object | — | Tool verification settings |

### AgentProviderConfig

| Field | Type | Description |
|-------|------|-------------|
| `provider` | string | Provider identifier |
| `env_vars` | object&lt;string, string&gt; | Environment variables for the provider |
| `model` | string | Model identifier |
| `tool_method` | string | Tool call method (`"Auto"`, `"FunctionCall"`, `"FunctionCallRequired"`, `"StructuredOutput"`, or `"Parsing"`); `"Parsing"` is accepted by the config parser but not implemented, so if it is ever the active method, tool calls fail with `method not supported` |

**Note:** The configured `tool_method` is currently ignored when an agent starts; the runtime defaults to `"FunctionCall"`. You can switch the active method in the TUI with `/tc auto`, `/tc fc`, `/tc fc2`, or `/tc so`.

### AgentTools

| Field | Type | Description |
|-------|------|-------------|
| `builtin` | string[] | List of built-in tools to enable |
| `builtin_excluded` | string[] | List of built-in tools to exclude |
| `mcp` | object&lt;string, object&gt; | MCP server tool configurations |

### AgentVerification

Post-edit verification runs a command after each tool batch that edited files, and feeds any diagnostics back to the agent.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | boolean | `false` | Enable post-edit verification |
| `timeout_secs` | integer | `30` | Per-command timeout in seconds |
| `commands` | object&lt;string, string[]&gt; | per-language defaults | Verification command per language (`rust`, `go`, `python`, `typescript`, `javascript`, `perl`, `ruby`, `bash`, `php`, `lua`) |

Commands are keyed by language, detected from the edited files' extensions. A command containing the `{files}` placeholder runs once per edited file of that language (recommended for file-scoped checkers like `bash -n` or `ruby -c`, which only check their first file argument). Commands without the placeholder run once as-is, suited to project-scoped verifiers like `cargo check`. A nonzero exit status is always reported as diagnostics, even without output. Missing verifier binaries are skipped with a warning.

The stdlib-friendly defaults are: `cargo check` (rust), `go build ./...` (go), a syntax-only `compile()` check (python, no `__pycache__` artifacts), `tsc --noEmit {files}` (typescript), `node --check` (javascript), `perl -c`, `ruby -c`, `bash -n`, `php -l` and `luac -p`.

Note: with file arguments, `tsc` ignores `tsconfig.json`. For a project-scoped TypeScript check that honors your tsconfig, override the default:

Example:

```json
"commands": {
  "rust": ["cargo", "check"],
  "python": ["ruff", "check", "{files}"],
  "typescript": ["tsc", "-p", ".", "--noEmit"]
}
```

## Management

Agents are managed via the CLI:

```bash
shai agent              # Open agent picker in TUI
shai agent myagent     # Launch TUI with a specific agent
shai agent list         # List available agents
shai list agent         # Same as above (canonical form)
```

You can also run an agent in headless mode:

```bash
shai -a myagent -p "your prompt here"
```

Or switch agents from within the TUI using the `/agent` slash command (keeps conversation context).
