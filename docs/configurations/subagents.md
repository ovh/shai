<!-- SPDX-License-Identifier: Apache-2.0 -->
<!-- SPDX-FileCopyrightText: OVH SAS -->

# Subagents

A subagent is a second agent that the main agent starts to do one self-contained task. The main agent calls the built-in `task` tool, the subagent works on its own with a fresh conversation, and only its final message comes back to the main agent as the tool result.

Subagents are useful for large, separable work: a read-only search across the codebase, a review, or an edit in one area that does not need the whole conversation. They are not useful for small or tightly coupled steps.

## Defining a subagent

Each subagent is a Markdown file. The frontmatter holds its settings and the body is its system prompt. The format follows [oh-my-pi](https://omp.sh/docs/subagent-authoring)'s agent files.

```markdown
---
name: reviewer
description: Reviews a change for bugs and missing tests. Read-only.
tools: read, find, ls
model: reviewer, openai/gpt-4.1
thinking-level: high
---
You review code changes. Report each problem with its file, line and a one-line fix.
```

| Key | Required | Description |
|-----|----------|-------------|
| `name` | yes | Letters, digits, `-` and `_`, at most 64 characters. `main` and `sub` are reserved. |
| `description` | yes | What the agent is for. The main agent reads it to decide when to delegate. Line breaks become spaces, control and invisible formatting characters are removed, and it is cut to 300 characters, the `...` that marks the cut included. |
| `tools` | no | Built-in tools it may use, as a comma-separated list, `[a, b]`, or a YAML list. Omitted: every built-in tool except `task`, `task_wait` and `task_cancel`. `[]`: no tools. |
| `model` | no | Model to run on: a [role](auth.md) name (`reviewer`, or `@reviewer`), or `<provider>/<model>`. Several values are tried in order. |
| `thinking-level` | no | `off`, `minimal`, `low`, `medium`, `high` or `auto` (the default: nothing is sent). Sent as `reasoning_effort` on the subagent's requests. `reasoning` is accepted as another name for it. |

Other keys are ignored. Multi-line values can use `>` (folded) or `|` (literal).

The subagent's system prompt is shai's usual prompt (environment, git status, the project's `AGENTS.md`, memory and skills), followed by a short note that it is a subagent, followed by the body of the file. The note names exactly the tools the subagent was given, and tells it to report "I don't have tool X" at once when the task needs a tool it lacks.

### Where files are read from

| Location | Scope |
|----------|-------|
| `<git root>/.shai/agents/*.md` | Project |
| `~/.config/shai/agents/*.md` (or `$XDG_CONFIG_HOME/shai/agents/*.md`) | User |
| Bundled with shai | `task` (general worker, the default) and `scout` (read-only research) |

The first definition of a name wins: project, then user, then bundled. A project file can replace a bundled agent. A file that cannot be parsed is skipped with a warning. If a lower-priority definition of the same name exists, that one is used and each `task` result for that name, an error included, starts with a note giving the reason, when the output limit leaves room for it; the note comes after any notices and, when room is short, the notices are dropped first and the note after them, and an error about the call itself, such as an empty `task`, is returned without the note; if none exists, asking for the name returns the reason. A file counts for the `name:` it declares when that line can be read (even if another line of the file is broken), and for its file name otherwise. Within one folder, files are read in name order and the first definition of a name wins, so the note is given only for a broken file that would have won. Asking for a name that no definition has also finds a broken file by its file name (`z` for `z.md`) even when the file declares another name, and reports its error; the skipped-file note is given for the name a file counts for (the `name:` it declares, or its file name when that cannot be read), not for the file-name lookup.

Limits: a file larger than 64 KiB is not read. A symbolic link is read only if its target is a regular file inside the same agents folder; any other link is skipped. If the project's `.shai/agents` folder is itself a symbolic link, or is reached through one (a linked `.shai`), no project agents are loaded from it, and a notice says so.

### Project agents

> **Trust note.** Files in a project's `.shai/agents/` come with the repository, which may not be your own: cloning a repository brings its agent files with it. Treat them like code. A project agent runs with the permissions of the session that starts it, so its instructions can ask it to do anything that session is allowed to do.

Because of this:

- When the agent starts, a notice is shown for each project agent it loaded, and when a project agent replaces a user or bundled agent of the same name. The notice appears in TUI and headless output. If the agent has no event channel, the notices are put in front of the first `task` result that has room for them instead, up to a quarter of the tool-output limit, with a line saying how many more were not shown. They are taken only when that result is returned: a call that is cancelled before it returns, or whose result has no room for them, leaves them for the next one. Notices are not shown over the HTTP server. Text taken from a project file or its path has control characters, invisible formatting characters (such as right-to-left overrides and zero-width spaces) and line separators removed, and is shortened before it goes into a notice.
- A `model:` in a project file is ignored, with a notice, even when it has no usable value (such as `"@"`). The subagent runs on the model chosen for it otherwise (the session's model). `model:` in user files and bundled agents works as described below.

The user folder is the same one that holds named agent configs (`<name>.config.json`); only `.md` files are read as subagents.

## How the main agent uses them

The `task` tool takes:

| Parameter | Description |
|-----------|-------------|
| `agent` | Name of the subagent (default: `task`). |
| `task` | What to do and what to report. |
| `context` | Background the subagent needs. It does not see the main conversation. |
| `background` | `true` to run it in the background (default `false`). See [Background subagents](#background-subagents). |

The tool description lists every available agent with its description.

By default the call waits until the subagent is done. When the main agent calls `task` several times in one reply, those subagents run at the same time and the main agent continues once all of them have reported.

The report is the subagent's last message, prefixed with the agent name and the model it ran on, and cut to 12,000 characters, or shorter so that the whole result fits the main agent's tool-output limit (`compaction.max_output_chars`, 8,000 bytes by default) together with everything in front of the report (the header, a skipped-file note, and any notices); a cut report ends with a note saying how much was shown. The limit is exact: the whole result never exceeds it, however small it is set. When it is very small, the notices go first, then the skipped-file note, then the header, and the report is cut to what is left. A model error is returned as a tool error, and so is any denied tool call. At an output limit of 42 bytes or less (the length of the "The tool failed with the following error: " prefix), the error is returned as a plain result holding the start of the error text, cut to the limit, so that compaction keeps it. Once a tool call of the subagent is denied, the subagent is stopped and the call returns an error, never the subagent's text, even if the subagent wrote a report. In a non-interactive session the error says to pass `--yes`.

Subagents cannot start subagents: they never get `task`, `task_wait` or `task_cancel`.

To turn the tools off for an agent config, add `task` to `tools.builtin_excluded` (this excludes `task_wait` and `task_cancel` too):

```json
"tools": { "builtin": ["*"], "builtin_excluded": ["task"] }
```

If an MCP server you use provides a tool named `task`, the built-in `task` tool takes precedence over it. To keep the MCP tool reachable, add `task` to `tools.builtin_excluded` (`"builtin_excluded": ["task"]`); this also turns off delegation for that agent config.

### Background subagents

With `background: true`, `task` starts the subagent and returns at once with a task id (`bg-1`, `bg-2`, ...). The main agent can keep working, start more of them, and collect their reports later. The usual pattern is to start several in the background and then wait for all of them.

`task_wait` collects reports:

| Parameter | Description |
|-----------|-------------|
| `ids` | One task id or a list of ids (at most 32). |
| `mode` | `all` (default): wait until every task given has finished. `any`: return as soon as one has. |
| `timeout_secs` | Seconds to wait at most. Default 600, at most 3600. |

It returns every task given: each finished one with the same report and header as a blocking call, each one still running as a line saying so, and each unknown id as a line saying so. Ids are written exactly as `task` returned them (`bg-1`, not `bg-01` or ` bg-1`); an id given twice is reported once. Each report is labelled `finished`, `failed` or `cancelled` by how the subagent ended, whatever the output limit did to its text. A finished report is returned once; after that its id is unknown. The whole `task_wait` result fits the tool-output limit: finished reports go in whole while they fit, and one that does not is left uncollected (never cut), with a line saying to collect it on its own; another wait running at the same time never finds such a report missing; a wait for a single task always returns it (a background report is fitted to the limit less the room of its `[task bg-N - finished]` line). A background `task` call returns its task id first; if the tool-output limit is too small to hold an id and keep room for the report (under 72 bytes), the call is refused instead of starting a task whose report could not be kept. Tasks still running when the wait returns (any-mode, or the timeout) keep running and can be waited for again. A wait that times out does not cancel anything; when nothing it waited for is still running, it adds no timeout line, so a report collected at the deadline keeps the room. When every id is unknown the result is an error, and like the errors for bad ids or a cancelled wait it is kept within the tool-output limit together with the prefix the error is shown with; at a limit no larger than that prefix, its start is returned as plain text.

`task_cancel` takes `ids` the same way and stops the tasks that are still running. A task whose report is already stored is left for `task_wait`. When the cancel comes first, it wins, even if the subagent was just about to return: the report is dropped. A `task_wait` waiting on a cancelled task returns at once, reporting it unknown. A cancelled `task_wait` collects nothing, not even reports that are ready.

A background subagent's start and end are shown as one-line notices in the TUI and in headless output, for example `subagents: background task bg-1 started: scout on openai/gpt-4.1-mini` and `subagents: background task bg-1 (scout) finished; collect it with task_wait`; the start is always shown before the end. A cancelled task's notice says only that it was cancelled, since there is nothing left to collect; only a report that is kept is offered for collection.

`task_wait` and `task_cancel` come with `task`. In headless mode, `--tools` with `task` keeps them and `--remove task` removes them; in an agent config, listing `task` in `tools.builtin` adds them. Without `task_wait`, `task` refuses `background: true`.

### How many run at once

At most 4 subagents run at the same time in one session, counting blocking and background ones. Over that, a `task` call is refused with an error that says so; it is not queued. The main agent can wait for one, cancel one, or do the work itself. An agent config can change the limit (1 to 16):

```json
"tools": { "builtin": ["*"], "task": { "max_running": 2 } }
```

## Model

1. The `model` in the agent's file (user files and bundled agents only; ignored in project files), each value tried in order. Values are resolved like model roles: against the `providers` and `roles` of your config, with the credentials of the matching provider entry. If none of the values can be used, the call fails; it does not fall back to another model.
2. Otherwise, when the `subagent-router` model role is configured and the agent is not a project agent, the model it suggests. Project agents are not routed: they run on the main agent's model. It is asked once per call, with the agent's name and description, the start of the task (500 characters, on one line) and the names of your other configured roles, and must answer with exactly one of those names. Shai adds nothing else of its own: no key, URL, environment value or provider setting, and no tools. The start of the task is sent as the main agent wrote it, to the provider of the router role. Any other answer, an error, or no answer within 10 seconds means no suggestion. Stopping the call while it is asked stops the call. When the role is not configured, nothing is asked.
3. Otherwise, the main agent's current model.

A value in `model` or a role can be a virtual model of OVHcloud AI Endpoints, such as `ovhcloud/code_chat@latest` or `ovhcloud/qwen@biggest?context_size>100000` (no spaces); it is sent as written, and OVHcloud picks the model (see [roles](auth.md#roles)). Give the router role such a model too if you like: it only needs to answer with a role name.

The source (`pinned`, `router` or `parent model`) is shown with the model at the top of the report. The requested and resolved model, and the router's suggestion, are logged under the `agent::subagent` target. The resolved `<provider>/<model>` is shown at the top of the report and on the `Task <agent> - <provider>/<model>` line of the TUI and headless output.

A pinned model is resolved from the `providers` entries the same way a model role is, so the entry it names must hold its own credentials: a missing key is not taken from the shell environment. See [model roles](auth.md) for the exact rule.

## Permissions

A subagent never has more permissions than the agent that started it:

- It starts with a copy of the main agent's permission state at the time of the call: auto-approve (sudo) mode, plan mode, and whether anyone can answer prompts.
- When the main agent is interactive, a subagent tool call that needs approval is shown as a normal permission prompt, labelled `subagent '<name>'`, and the answer goes back to the subagent.
- In headless mode or over HTTP, a subagent is non-interactive too: tools that need approval are refused unless `--yes` was given, and the refusal stops the subagent.
- A background subagent is always non-interactive, even when the main agent is not: nobody may be watching when it needs an answer, so a tool call that would need approval is refused, never shown as a prompt. Auto-approve (sudo) and plan mode are inherited as for a blocking call.
- Its tools are the ones its file asks for that the main agent also has, using the same tool instances (and so the same limits, such as the bash timeouts), except `read`, `edit` and `write`, which are its own (see below). MCP tools are not given to subagents.
- It cannot change its own permissions.

Changes to the main agent's permissions after the `task` call (for example "allow always", which turns auto-approve on) apply to later subagents, not to one that is already running, nor to a background one the call started that has not begun to run yet: the permissions are taken when `task` is called.

## Shared working copy

Subagents run in the same process and the same directory as the main agent. Several subagents running at once can read the same files safely, but **must not edit the same files**: nothing isolates their changes from each other. The `task` tool description tells the model this, but keep it in mind when you ask for parallel work.

Each subagent has its own conversation, todo list, tool-call budget (`compaction.max_tool_calls_per_turn` of the main agent) and tool result cache. It also has its own `read`, `edit` and `write` tools and file operation log: it must read a file itself before it can edit it (a file the main agent read does not count), and its edits are verified in its own loop, never mixed with the main agent's or another subagent's. The other tools are the main agent's own instances, with the same limits. While a subagent runs, the main agent's cached `read` results are not used and new ones are not kept, since the subagent may edit any file; the cache is cleared when the call ends or is cancelled.

## Cancelling

Stopping the main agent's current task also stops every subagent it is waiting for.

Background subagents belong to the turn that started them. When that turn ends (the main agent stops to wait for you, completes or fails), is stopped, or a new turn starts (new input, including input sent while the main agent is still working, or a regenerate), the background subagents still running are cancelled, with a notice such as `subagents: cancelled 2 background tasks still running (bg-1, bg-3): the turn ended`. Reports not collected with `task_wait` by then are dropped. When the session itself goes away, its background subagents are cancelled too. Cancelling a `task_wait` call stops only the wait, but stopping the turn it belongs to stops the tasks as above, including one whose `task` call was still starting it when the turn was stopped (it is not started at all if the stop came first).
