# AGENTS.md

## Project Overview

Shai is a terminal-based coding agent written in Rust. It provides an interactive CLI, headless mode, and an HTTP server with OpenAI-compatible APIs. Shai supports multiple LLM providers, MCP integration, skills, and a shell assistant.

## Repository Structure

- **`shai-cli/`** — CLI entry point (TUI, headless mode, shell assistant).
- **`shai-core/`** — Core library: agent loop, state machine, tools, skills, memory.
- **`shai-llm/`** — LLM provider wrappers (OpenAI, Anthropic, Mistral, OVHCloud, Ollama, OpenRouter).
- **`shai-http/`** — HTTP server with OpenAI-compatible endpoints and SSE streaming.
- **`shai-macros/`** — Procedural macros (`#[tool]` attribute).
- **`docs/`** — Additional documentation.
- **`tests/`** — Integration and unit tests.
- **`examples/`** — Small example programs.

## Build Commands

```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run tests
cargo test

# Run clippy
cargo clippy

# Format code
cargo fmt
```

### Package names

The workspace crates have different package names than their directory names:

| Directory       | Package name   |
| --------------- | -------------- |
| `shai-cli/`    | `shai`         |
| `shai-core/`   | `shai-core`    |
| `shai-llm/`    | `shai-llm`     |
| `shai-http/`   | `shai-http`    |
| `shai-macros/` | `shai-macros`  |

When using `-p` with cargo commands, always use the package name (e.g., `cargo build -p shai`), not the directory name.

## Code Style

- Follow Rust idioms: `cargo fmt` and `cargo clippy` must pass.
- Use `#[tool]` macro for defining new tools (see `shai-macros/`).
- Unit tests live in `#[cfg(test)] mod tests` at the bottom of each file.
- Integration tests go in the `tests/` directory.
- New tools must be registered in `shai-core/src/tools/mod.rs` and `shai-core/src/agent/builder.rs`.

## Architecture Notes

- The agent loop is in `shai-core/src/agent/` — it manages conversation state, tool execution, and LLM calls.
- Tools are defined as structs implementing the `Tool` trait (`shai-core/src/tools/types.rs`).
- Skills are discovered from three tiers, in descending priority: `.shai/skills/` (project-local), `~/.config/shai/skills/` (global), and built-in skills embedded in the binary (registered in `shai-core/src/tools/skills/builtin.rs`, source in `shai-core/skills/` — currently only the generic `memory` skill). Shai/Rust-specific sample skills live in `shai-core/examples/skills/` and are not embedded. A skill name in a higher tier shadows the same name in lower tiers. Each skill is a directory with a `SKILL.md` file.
- Project context is loaded from `AGENTS.md` (canonical) and `SHAI.md` (legacy override) at the git root.
- **Model roles** (`shai-core/src/config/roles.rs`) are optional named secondary models in the auth config: `roles: { "<name>": "<provider>/<model>" }`. A role reuses the credentials of the `providers` entry it names. Resolution is synchronous and offline: `ShaiConfig::resolve_role` returns `Ok(None)` for a role that is not configured (feature off), `resolve_model_target` treats that as an error because the user asked for the model by name, and anything unresolvable is an error with no fallback to the primary model or the built-in default. `ResolvedModel::bind` yields a `BoundModel` (client plus model name); the client comes from `LlmClient::create_provider_isolated`, which never reads provider settings from the process environment. Never call `LlmClient::default_model` on it: that returns the primary model.
- **Prewalk** (`shai-core/src/agent/prewalk.rs`) is a one-shot, mid-session handoff to another model, armed with `--prewalk-into <role-or-provider/model>` or `prewalk.into` in the auth config. Once a `todo_write` has left a non-empty list and a built-in `write`/`edit` call has succeeded (`PrewalkSignals`, recorded in `agent/actions/tools.rs`), `AgentCore::prewalk_if_due` swaps the brain's client and model through `Brain::switch_model` right before the next LLM call, and emits `AgentEvent::ModelSwitched`. The trace, todos and tool state are untouched. The handoff is a `Prewalk`: a target plus a latch shared by its clones, so that agents armed with the same one switch once between them. `AgentCore::arm_prewalk` refuses an agent that could never hand off (no built-in `todo_write`, neither `write` nor `edit`, or a brain whose `can_switch_model` is false); front-ends arm through `SessionOptions::arm` (`shai-cli/src/session_options.rs`) and show the line it returns. A target that cannot be resolved at startup, or a config file that exists and cannot be read, is an error (exit 2); the target is resolved again for every agent the TUI starts (`SessionOptions::refresh`), and an agent started after the handoff is told apart with a `prewalk is over` line. Optional config sections such as `prewalk` are wrapped in `config::lenient::Lenient`, on top of `config::section::RawSection`, so that a wrong value in them, or a section written twice, cannot fail the whole config load; `ShaiConfig` is (de)serialized by hand for that reason, so a new optional section needs a line in both impls.
- **Advisor** (`shai-core/src/advisor/`) is an optional second model, on the role `advisor`, turned on with `--advisor` or `advisor.enabled`. At a step boundary (`ToolsCompleted`, no denial) the agent may spend a `Processing { "advisor" }` phase on a review (`agent/actions/advisor.rs`); the review gets a redacted text digest of the recent steps and returns at most one `AdvisorNote` (`nit`/`concern`/`blocker`), which `CoderBrain` appends to the last tool result of the next request only. Security invariants to keep: the advisor's tools are the closed enum `AdvisorTool` (`read`, `ls`, `find`, `grep`), never the session toolbox; all file access goes through `ConfinedFs` (canonical path inside the working directory, sensitive names refused); everything sent to it goes through `Redactor`, whole and before it is cut to size (the digest piece by piece, which only `build_digest` can vouch for with a `RedactedDigest`, the one thing `Reviewer::review` accepts and sends as built; a file before lines are picked from it); the environment is secret by default (`environment_value_is_secret`); `Reviewer::review` receives owned data only and holds no handle to the trace, claims, controller or event bus; the note is one sanitized line (`sanitize_line`) and never enters the stored trace. Reviews are capped per session (`max_calls`) with a cooldown (`cooldown_turns`); the cap, the cooldown and the switch-off after two failed reviews live in the `Advisor` handle, which every agent of a session shares. `AgentCore::set_advisor` is the one way to attach it and refuses a brain whose `takes_advisor_notes` is false; front-ends go through `SessionOptions::arm`, and the advisor is set up again from the current config for every agent the TUI starts (`SessionOptions::refresh`; `Advisor::renewed` keeps the review counter and the switch-off).
- **Subagents** (`shai-core/src/tools/task/`, user docs `docs/configurations/subagents.md`) are started by the built-in `task` tool (`TaskTool`). Definitions are Markdown files with frontmatter (`name`, `description`, optional `tools`, `model`, `thinking-level`) and the system prompt as body, read from `.shai/agents/*.md`, then `~/.config/shai/agents/*.md`, then the bundled `shai-core/agents/*.md`; first name wins. `AgentCore::start` lends every `TaskTool` a `ParentLink` (`attach_task_tools`). A call builds a child `AgentCore` in the same process and working copy, waits for it, and returns its last assistant message. Invariants to keep: the child's claims are a snapshot of the parent's (`ClaimManager` clone; non-interactive when the parent has no event channel) and it holds no controller; its tools are the parent's built-in tool instances it asks for, never `task` (no nesting) and never MCP tools, with fresh `todo_*` tools; a prompt it raises goes to the parent's event channel under the same request id and only the matching answer is routed back. Model, in order: the file's `model` selectors through `ShaiConfig::resolve_model_target` + `ResolvedModel::bind` (error if none resolves); else, when the file pins none, the agent is not a project agent and the `subagent-router` role is configured, the role name that role's model answers with (`tools/task/model.rs`: `route_model`, asked once per call before the running slot is taken, stopped with the call's token, 10 s limit; the answer must equal one of the other configured role names exactly, and anything else, an error or a timeout falls through, never into an error; it gets the agent's name and description, the start of the task as written (one line, 500 characters) and role names, never keys, URLs or settings); else `Brain::current_model` of the parent. A project file's `model:` is dropped by the catalog, and a project agent is never routed (`SubagentSource::Project` check in `route_model_within`): it runs on the parent's model. Model names are sent as written, so OVHcloud virtual models (`ovhcloud/code_chat@latest`) need no code. `thinking-level` becomes `reasoning_effort` (`CoderBrain::with_reasoning_effort`; the `shai-llm` tool-call paths carry it over). Background spawns (`background: true`) run under `Subagents` (`tools/task/background.rs`), shared with `task_wait` / `task_cancel` (`tools/task/wait.rs`) through `attach_task_tools`: a background child is always non-interactive; `Subagents` counts running children (blocking and background, refused over `max_running`, default 4) and holds only weak references from spawned tasks; `AgentCore::set_state` to Paused/Completed/Failed and `cancel_task` call `stop_background_subagents`, and dropping `Subagents` cancels whatever is left.
- Memory uses an index + topic-file layout. Each scope has a `MEMORY.md` index (one timestamped line per fact) plus detail topic files: global at `~/.config/shai/memory/`, project-local at `.shai/memory/`. The `memory_write`/`memory_remove` tools manage the index only; the `memory` built-in skill defines the protocol for topic files. Indexes are capped at 200 lines / 25KB and injected into the system prompt via the `{{MEMORY}}` placeholder.
- **Plan mode** denies all tool execution (read-only). It is enforced both by a dedicated system prompt (`PLAN_MODE_PROMPT` in `shai-core/src/runners/coder/prompt.rs`) that instructs the LLM to only plan, and by `ClaimManager` which blocks all write tools when `is_plan_mode` is set. Managed via `AgentRequest::PlanMode` / `AgentResponse::PlanModeStatus`.
- Configs can be imported from external tools (Claude `CLAUDE.md`, Cursor `.cursorrules`/`.cursor/rules`) into `AGENTS.md` via the `import` module (`shai-cli/src/import.rs`).
- The TUI includes a **session picker** (`shai-cli/src/tui/session_picker.rs`) for browsing and restoring saved sessions.
- The TUI **status bar** (`shai-cli/src/tui/statusbar.rs`) displays model, provider, working directory location, git branch, agent mode, and token counts. It is updated via `StatusBar` setters (`set_location`, `set_git_branch`, `set_agent_mode`, `set_tokens`).

## Testing

- Run all tests: `cargo test`
- Run tests for a specific crate: `cargo test -p shai-core`
- Run a single test: `cargo test -p shai-core <test_name>`
- Use `tempfile::TempDir` for filesystem tests.
- Use `mockito` for HTTP mocking.

## Release Process

1. Update the version in all `Cargo.toml` files (`shai-cli`, `shai-core`, `shai-llm`, `shai-http`, `shai-macros`).
2. Run `cargo check` and `cargo test` to verify.
3. Commit with `chore: release vX.Y.Z`.
4. Tag with `vX.Y.Z` and push.
5. Verify the CI/CD pipeline picks up the tag.

## Contributing

- Submit changes via GitHub Pull Requests.
- Follow DCO sign-off (`Signed-off-by: Name <email>`).
- New files must include the Apache 2.0 license header.
- Code must be unit-tested and documented.
