// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! The `task` tool: hand a self-contained task to a subagent and get its
//! final report back.
//!
//! The subagent is a fresh agent in the same process and working copy. It
//! does not see the parent's conversation, only the text the parent writes
//! in `context` and `task`, and it gets back nothing but its last message.
//!
//! Security invariants:
//! * permissions are a snapshot of the parent's [`ClaimManager`] taken at
//!   spawn time; the subagent holds no controller and cannot change them;
//! * the subagent's tools are a subset of the parent's built-in tools,
//!   never `task` itself and never MCP tools; `read`, `edit` and `write`
//!   are its own instances over its own operation log, so it must read a
//!   file itself before editing it and never drains the parent's pending
//!   edits; the other tools are the parent's instances, with the same limits;
//! * a prompt for a tool that needs approval goes to whoever answers the
//!   parent's prompts, under the same request id, and nowhere else; when the
//!   parent has no one to ask, the subagent is non-interactive too;
//! * a background subagent is always non-interactive: nobody may be
//!   watching when it needs an answer, so what would need a prompt is
//!   refused (an auto-approved or sudo parent still passes that on);
//! * at most [`Subagents::max_running`] subagents of a session run at once;
//!   over that a spawn is refused, and subagents never start subagents.

use super::background::{EndStatus, Ended, Subagents, TaskInfo};
use super::catalog::{notice_safe, notice_safe_bounded, SubagentCatalog, DEFAULT_AGENT};
use super::definition::SubagentDefinition;
use super::model::{choose_model, route_model, ChosenModel, ConfigModels, Routed, SubagentModels};
use super::wait::{TaskCancelTool, TaskWaitTool};
use crate::agent::agent::ToolCache;
use crate::agent::{
    Agent, AgentBuilder, AgentController, AgentCore, AgentEvent, Brain, ClaimManager,
    InternalAgentEvent, PermissionResponse, PublicAgentState,
};
use crate::config::agent::{CompactionConfig, VerificationConfig};
use crate::runners::coder::CoderBrain;
use crate::tools::types::{AnyTool, Tool, ToolCapability, ToolResult};
use crate::tools::{create_tool, FsOperationLog, TodoStorage, BUILTIN_TOOL_GROUP, TOOL_NAMES};
use async_trait::async_trait;
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shai_llm::{ToolCallMethod, ToolDescription};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;

/// Name of the tool.
pub const TASK_TOOL_NAME: &str = "task";

/// Name of the tool that collects background results.
pub const TASK_WAIT_TOOL_NAME: &str = "task_wait";

/// Name of the tool that stops background subagents.
pub const TASK_CANCEL_TOOL_NAME: &str = "task_cancel";

/// The tools that start or manage subagents. A subagent gets none of them.
pub const TASK_TOOL_FAMILY: &[&str] = &[TASK_TOOL_NAME, TASK_WAIT_TOOL_NAME, TASK_CANCEL_TOOL_NAME];

/// Longest report handed back to the parent, in characters. The parent's
/// tool-output compaction can lower it (see [`report_limit_bytes`]).
pub const MAX_REPORT_CHARS: usize = 12_000;

/// Longest tool result, in bytes, that the parent's tool-output compaction
/// keeps whole (it counts bytes and drops a line it cannot fit whole).
pub(crate) fn output_limit_bytes(config: &CompactionConfig) -> usize {
    if config.enabled {
        config.max_output_chars
    } else {
        usize::MAX
    }
}

/// Share of the output limit the catalog notices may take when they go in
/// front of a result (one part in four).
const NOTICES_SHARE: usize = 4;

/// Tools that hold per-agent state and are created fresh for a subagent
/// rather than shared with the parent. The file tools hold the operation
/// log (files read, edits waiting for verification).
const PER_AGENT_TOOLS: &[&str] = &["todo_read", "todo_write", "read", "edit", "write"];

/// Built-in tools a subagent may be given: every built-in except `task`,
/// `task_wait` and `task_cancel`.
pub fn subagent_tool_names() -> Vec<&'static str> {
    TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| !TASK_TOOL_FAMILY.contains(name))
        .collect()
}

/// Parameters of the `task` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskParams {
    /// Name of the subagent to start. Defaults to `task`.
    #[serde(default)]
    pub agent: Option<String>,
    /// What the subagent must do, and what its report must contain.
    pub task: String,
    /// Everything the subagent needs to know: it does not see this
    /// conversation.
    #[serde(default)]
    pub context: Option<String>,
    /// Start it in the background and return its id at once; collect the
    /// result with `task_wait`.
    #[serde(default)]
    pub background: bool,
}

/// What a running agent lends its `task` tool. Set when the agent starts.
#[derive(Clone)]
pub(crate) struct ParentLink {
    claims: Arc<RwLock<ClaimManager>>,
    public_event_tx: Option<broadcast::Sender<AgentEvent>>,
    internal_tx: broadcast::Sender<InternalAgentEvent>,
    working_dir: Option<String>,
    compaction_config: CompactionConfig,
    verification_config: VerificationConfig,
    brain: Arc<RwLock<Box<dyn Brain>>>,
    /// The parent's tool cache: its `read` results are invalidated after a
    /// subagent call because the subagent may have changed the files.
    tool_cache: ToolCache,
    /// The parent's built-in tools, minus every `task` tool.
    pub(crate) builtin_tools: Vec<Arc<dyn AnyTool>>,
    pub(crate) method: ToolCallMethod,
    /// The agent has `task_wait`, so a background result can be collected.
    pub(crate) can_wait: bool,
}

/// Where a test can find the event sender, the internal sender and the
/// controller of the last subagent started. Shared with background
/// subagents, which outlive the call that started them.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct ChildHooks {
    events: Arc<Mutex<Option<broadcast::Sender<AgentEvent>>>>,
    internal: Arc<Mutex<Option<broadcast::Sender<InternalAgentEvent>>>>,
    controller: Arc<Mutex<Option<AgentController>>>,
    pub(crate) cancel_after_spawn: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) cancel_before_release: Arc<std::sync::atomic::AtomicBool>,
    /// How many times the parent released a subagent to start.
    pub(crate) releases_sent: Arc<std::sync::atomic::AtomicUsize>,
}
#[cfg(not(test))]
#[derive(Clone, Default)]
pub(crate) struct ChildHooks;

/// The `task` tool.
pub struct TaskTool {
    catalog: Arc<SubagentCatalog>,
    models: Arc<dyn SubagentModels>,
    parent: Mutex<Option<ParentLink>>,
    /// The catalog notices have been put in a tool result already.
    pub(crate) notices_reported: std::sync::atomic::AtomicBool,
    /// The running count and the background tasks of this session.
    subagents: Arc<Subagents>,
    /// The event sender of the last subagent started, so a test can flood
    /// its channel.
    #[cfg(test)]
    pub(crate) last_child_events: Arc<Mutex<Option<broadcast::Sender<AgentEvent>>>>,
    /// The internal sender of the last subagent started, so a test can see
    /// the answers it is given.
    #[cfg(test)]
    pub(crate) last_child_internal: Arc<Mutex<Option<broadcast::Sender<InternalAgentEvent>>>>,
    #[cfg(test)]
    pub(crate) last_child_controller: Arc<Mutex<Option<AgentController>>>,
    #[cfg(test)]
    pub(crate) cancel_after_spawn: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    pub(crate) cancel_before_release: Arc<std::sync::atomic::AtomicBool>,
    /// How many times the parent released a subagent to start, so a test can
    /// see whether a cancelled subagent was released.
    #[cfg(test)]
    pub(crate) releases_sent: Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for TaskTool {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskTool {
    /// A tool with the agents found for the current project and user, and
    /// pinned models resolved through the user's config.
    pub fn new() -> Self {
        Self::with_catalog(
            SubagentCatalog::discover(&subagent_tool_names()),
            Arc::new(ConfigModels::from_disk()),
        )
    }

    pub fn with_catalog(catalog: SubagentCatalog, models: Arc<dyn SubagentModels>) -> Self {
        Self {
            catalog: Arc::new(catalog),
            models,
            parent: Mutex::new(None),
            notices_reported: std::sync::atomic::AtomicBool::new(false),
            subagents: Arc::new(Subagents::default()),
            #[cfg(test)]
            last_child_events: Default::default(),
            #[cfg(test)]
            last_child_internal: Default::default(),
            #[cfg(test)]
            last_child_controller: Default::default(),
            #[cfg(test)]
            cancel_after_spawn: Default::default(),
            #[cfg(test)]
            cancel_before_release: Default::default(),
            #[cfg(test)]
            releases_sent: Default::default(),
        }
    }

    pub fn catalog(&self) -> &SubagentCatalog {
        &self.catalog
    }

    /// The running count and background tasks of the session this tool
    /// belongs to.
    pub fn subagents(&self) -> &Arc<Subagents> {
        &self.subagents
    }

    /// How many subagents may run at once (see [`Subagents::set_max_running`]).
    pub fn set_max_running(&self, max_running: usize) {
        self.subagents.set_max_running(max_running);
    }

    /// The test hooks, to hand to a subagent run.
    fn hooks(&self) -> ChildHooks {
        #[cfg(test)]
        {
            ChildHooks {
                events: self.last_child_events.clone(),
                internal: self.last_child_internal.clone(),
                controller: self.last_child_controller.clone(),
                cancel_after_spawn: self.cancel_after_spawn.clone(),
                cancel_before_release: self.cancel_before_release.clone(),
                releases_sent: self.releases_sent.clone(),
            }
        }
        #[cfg(not(test))]
        {
            ChildHooks
        }
    }

    /// Tool-call method for subagents started from now on.
    fn set_method(&self, method: ToolCallMethod) {
        if let Some(link) = self
            .parent
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            link.method = method;
        }
    }

    fn bind(&self, link: ParentLink) {
        *self.parent.lock().unwrap_or_else(|p| p.into_inner()) = Some(link);
    }

    pub(crate) fn link(&self) -> Option<ParentLink> {
        self.parent
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl AgentCore {
    /// Pass a tool-call method switch on to every `task` tool of this agent.
    /// Not a re-attach, which would announce the project agents again.
    pub(crate) fn refresh_task_tool_method(&self) {
        for tool in &self.tool_ctx.available_tools {
            if let Some(task) = tool.as_any().downcast_ref::<TaskTool>() {
                task.set_method(self.method);
            }
        }
    }

    /// Lend every `task` tool of this agent what it needs to start
    /// subagents. Called when the agent starts, once its event channel is in
    /// place.
    pub(crate) fn attach_task_tools(&self) {
        let tasks: Vec<&TaskTool> = self
            .tool_ctx
            .available_tools
            .iter()
            .filter_map(|t| t.as_any().downcast_ref::<TaskTool>())
            .collect();
        if tasks.is_empty() {
            return;
        }
        let builtin_tools: Vec<Arc<dyn AnyTool>> = self
            .tool_ctx
            .available_tools
            .iter()
            .filter(|t| {
                t.group() == Some(BUILTIN_TOOL_GROUP)
                    && !TASK_TOOL_FAMILY.contains(&t.name().as_str())
                    && t.as_any().downcast_ref::<TaskTool>().is_none()
                    && t.as_any().downcast_ref::<TaskWaitTool>().is_none()
                    && t.as_any().downcast_ref::<TaskCancelTool>().is_none()
            })
            .cloned()
            .collect();
        // `task_wait` and `task_cancel` work on the background tasks of the
        // (first) `task` tool.
        let subagents = tasks[0].subagents.clone();
        let mut can_wait = false;
        for tool in &self.tool_ctx.available_tools {
            if let Some(wait) = tool.as_any().downcast_ref::<TaskWaitTool>() {
                wait.bind(
                    subagents.clone(),
                    output_limit_bytes(&self.tool_ctx.compaction_config),
                );
                can_wait = true;
            }
            if let Some(cancel) = tool.as_any().downcast_ref::<TaskCancelTool>() {
                cancel.bind(subagents.clone());
            }
        }
        let link = ParentLink {
            claims: self.tool_ctx.claims.clone(),
            public_event_tx: self.tool_ctx.public_event_tx.clone(),
            internal_tx: self.tool_ctx.internal_tx.clone(),
            working_dir: self.tool_ctx.working_dir.clone(),
            compaction_config: self.tool_ctx.compaction_config.clone(),
            verification_config: self.tool_ctx.verification_config.clone(),
            brain: self.brain.clone(),
            tool_cache: self.tool_ctx.tool_cache.clone(),
            builtin_tools,
            method: self.method,
            can_wait,
        };
        for task in tasks {
            task.bind(link.clone());
            // Tell the user about agents that come with the project.
            if let Some(tx) = &link.public_event_tx {
                for notice in task.catalog.notices() {
                    let _ = tx.send(AgentEvent::SubagentsNotice {
                        notice: notice.clone(),
                    });
                }
            }
        }
    }
}

impl AgentCore {
    /// Test only: stop between cancelling the tool step's token and
    /// sweeping the background subagents, when a test asked for it.
    #[cfg(test)]
    pub(crate) async fn pause_before_sweep(&self) {
        for tool in &self.tool_ctx.available_tools {
            if let Some(task) = tool.as_any().downcast_ref::<TaskTool>() {
                task.subagents().wait_at_sweep_pause().await;
            }
        }
    }

    /// Cancel the token of the tool step in progress, if any, so that a
    /// `task` call of that step can no longer register a background
    /// subagent. Called before the background subagents are swept, so the
    /// sweep misses none, even one launched while it is announcing.
    pub(crate) fn cancel_turn_token(&self) {
        if let crate::agent::InternalAgentState::Processing {
            cancellation_token, ..
        } = &self.state
        {
            cancellation_token.cancel();
        }
    }

    /// Cancel the background subagents still running, because the turn
    /// that started them ended or was stopped (`why`). Leaves a notice.
    pub(crate) async fn stop_background_subagents(&self, why: &str) {
        let mut stopped: Vec<TaskInfo> = Vec::new();
        for tool in &self.tool_ctx.available_tools {
            if let Some(task) = tool.as_any().downcast_ref::<TaskTool>() {
                stopped.extend(task.subagents.cancel_all());
            }
        }
        if stopped.is_empty() {
            return;
        }
        let ids: Vec<String> = stopped.iter().map(|t| t.id.clone()).collect();
        tracing::info!(target: "agent::subagent", tasks = %ids.join(", "), why, "background subagents cancelled");
        let _ = self
            .emit_event(AgentEvent::SubagentsNotice {
                notice: notice_safe_bounded(
                    &format!(
                        "subagents: cancelled {} background task{} still running ({}): {why}",
                        ids.len(),
                        if ids.len() == 1 { "" } else { "s" },
                        ids.join(", ")
                    ),
                    3 * 80,
                ),
            })
            .await;
    }
}

// Written by hand, not with #[tool]: the description and the `agent` enum
// come from the discovered catalog, which the macro cannot express.
impl ToolDescription for TaskTool {
    fn name(&self) -> String {
        TASK_TOOL_NAME.to_string()
    }

    fn description(&self) -> String {
        let mut text = String::from(
            "Start a subagent on a self-contained task and wait for its final report.\n\
             The subagent starts with a blank conversation: it does not see this one. Put everything it needs \
             (goal, constraints, relevant paths, what to report) in `context` and `task`.\n\
             It returns only its last message. Several `task` calls in one reply run at the same time, \
             and all of them share this working copy: never give two of them edits to the same files.\n\
             With `background: true` the call returns a task id at once and the subagent keeps working; \
             start several that way, then collect their reports with `task_wait` (it waits for all of them by default). \
             A background subagent cannot ask for approval: anything that would need it is refused. \
             Background subagents still running when your turn ends are cancelled.\n\
             Delegate work that is large and separable; do small or tightly coupled work yourself.\n\nAgents:",
        );
        for agent in self.catalog.agents() {
            text.push_str(&format!("\n- {}: {}", agent.name, agent.description));
        }
        text
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let names: Vec<&str> = self.catalog.names();
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "description": format!("Subagent to start (default: {DEFAULT_AGENT})."),
                    "enum": names,
                },
                "task": {
                    "type": "string",
                    "description": "What the subagent must do, and what its report must contain."
                },
                "context": {
                    "type": "string",
                    "description": "Background the subagent needs: it does not see this conversation."
                },
                "background": {
                    "type": "boolean",
                    "description": "Run it in the background and return its task id at once; collect the report with task_wait. Default false: wait for the report."
                }
            },
            "required": ["task"]
        })
    }

    fn group(&self) -> Option<&str> {
        Some(BUILTIN_TOOL_GROUP)
    }
}

#[async_trait]
impl Tool for TaskTool {
    type Params = TaskParams;

    /// Starting a subagent needs no approval of its own: each tool call the
    /// subagent makes is checked against the permissions it inherited.
    fn capabilities(&self) -> &'static [ToolCapability] {
        &[]
    }

    async fn execute(
        &self,
        params: TaskParams,
        cancel_token: Option<CancellationToken>,
    ) -> ToolResult {
        let Some(link) = self.link() else {
            return ToolResult::error(
                "the task tool is not attached to a running agent".to_string(),
            );
        };
        let (note, outcome, error_metadata) =
            self.execute_attached(params, cancel_token, &link).await;
        // The catalog notices ride on the first call that ends with a
        // result, errors included.
        let limit = output_limit_bytes(&link.compaction_config);
        self.with_notices(&link, |notices| {
            let (result, delivered) = finish(outcome.clone(), &note, notices, limit);
            (with_error_metadata(result, &error_metadata), delivered)
        })
    }
}

/// What a subagent call came to, before anything is put around it.
#[derive(Clone)]
pub(crate) enum Outcome {
    /// The call failed.
    Error(String),
    /// The subagent's report, with the line that names it.
    Report {
        header: String,
        report: String,
        metadata: HashMap<String, serde_json::Value>,
    },
}

/// Room for any task id (`bg-` and up to 20 digits) at the start of a
/// launch result.
const MIN_LAUNCH_ROOM: usize = 24;

/// The smallest tool-output limit a background launch accepts: the launch
/// result must carry the task id, and the report, fitted to the limit less
/// the line `task_wait` puts in front of it, must keep some room of its own
/// (at least as much as an id).
const MIN_BACKGROUND_LIMIT: usize = super::wait::WAIT_LINE_RESERVE + MIN_LAUNCH_ROOM;

/// The fewest bytes of report worth keeping when what goes around it has
/// to be dropped to make room.
const MIN_REPORT_ROOM: usize = 80;

/// The notices as a block to put in front of a result, within a quarter of
/// the output limit (separator included); empty when none of them fit.
fn notice_prefix(notices: &[String], limit: usize) -> String {
    if notices.is_empty() {
        return String::new();
    }
    let lines = if limit == usize::MAX {
        notices.join("\n")
    } else {
        cap_lines(notices, (limit / NOTICES_SHARE).saturating_sub(2))
    };
    if lines.is_empty() {
        String::new()
    } else {
        format!("{lines}\n\n")
    }
}

/// Length of the "The tool failed with the following error: " that the
/// parent puts in front of an error.
fn display_prefix_len() -> usize {
    ToolResult::error(String::new()).to_string().len()
}

/// How much of `limit` an error message can use: what is left once the
/// parent has put its prefix in front. A limit that is not larger than the
/// prefix leaves no room, and the error is then returned without the prefix
/// (see the error arm of [`finish`]).
fn error_room(limit: usize) -> usize {
    if limit == usize::MAX {
        return limit;
    }
    limit.saturating_sub(display_prefix_len())
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn hard_cut(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The tool result for `outcome`, with the skipped-file `note` and the
/// `notices` in front of it, never longer than `limit` bytes. When room is
/// short the notices go first, then the note, then the header, so that the
/// report keeps its text. The flag says whether the notices (if any) made
/// it into the result.
pub(crate) fn finish(
    outcome: Outcome,
    note: &str,
    notices: &[String],
    limit: usize,
) -> (ToolResult, bool) {
    let mut note = if note.is_empty() {
        String::new()
    } else {
        format!("{note}\n\n")
    };
    let mut prefix = notice_prefix(notices, limit);
    // Whether the prefix has a notice in it, not just the marker for the
    // ones left out.
    let carries_notice = |prefix: &str| {
        notices.is_empty()
            || notices
                .first()
                .is_some_and(|n| prefix.starts_with(n.as_str()))
    };
    match outcome {
        Outcome::Error(error) => {
            // The parent shows an error as "The tool failed with the
            // following error: ..." and cuts that text to the limit, so the
            // prefix it adds comes out of the room. Otherwise a one-line
            // error that fits on its own can be cut away whole.
            let room = error_room(limit);
            // The error is what the caller needs, whole if it fits at all:
            // what goes in front of it gives way first.
            let want = error.len();
            let over = |p: &str, n: &str| limit != usize::MAX && p.len() + n.len() + want > room;
            if over(&prefix, &note) {
                prefix.clear();
            }
            if over(&prefix, &note) {
                note.clear();
            }
            let delivered = carries_notice(&prefix);
            let text = hard_cut(format!("{prefix}{note}{error}"), room);
            // When the limit is not larger than the prefix, no error text
            // could follow it within the limit, and the formatted error
            // would be one long line that compaction replaces with an
            // omission marker. Return the start of the error as a plain
            // result instead: it is within the limit, and it is error text.
            if limit != usize::MAX && limit <= display_prefix_len() && !error.is_empty() {
                return (ToolResult::success(hard_cut(error, limit)), false);
            }
            (ToolResult::error(text), delivered)
        }
        Outcome::Report {
            header,
            report,
            metadata,
        } => {
            let mut header = header;
            let want = MIN_REPORT_ROOM.min(report.len());
            let over = |p: &str, n: &str, h: &str| {
                limit != usize::MAX && p.len() + n.len() + h.len() + want > limit
            };
            if over(&prefix, &note, &header) {
                prefix.clear();
            }
            if over(&prefix, &note, &header) {
                note.clear();
            }
            if over(&prefix, &note, &header) {
                header.clear();
            }
            let framing = prefix.len() + note.len() + header.len();
            let body = fit_report(&report, MAX_REPORT_CHARS, limit.saturating_sub(framing));
            let delivered = carries_notice(&prefix);
            let out = hard_cut(format!("{prefix}{note}{header}{body}"), limit);
            (ToolResult::success_with_metadata(out, metadata), delivered)
        }
    }
}

/// Which agent and model an error came from, so the parent can show them
/// on a failed call too.
type ErrorMetadata = Option<HashMap<String, serde_json::Value>>;

/// `result` with `metadata` attached when it is an error without any.
fn with_error_metadata(result: ToolResult, metadata: &ErrorMetadata) -> ToolResult {
    match (result, metadata) {
        (
            ToolResult::Error {
                error,
                metadata: None,
            },
            Some(metadata),
        ) => ToolResult::error_with_metadata(error, metadata.clone()),
        (other, _) => other,
    }
}

impl TaskTool {
    /// Run the call. The string is the note about a skipped file, if one
    /// applies; the map names the agent and model, once they are known.
    async fn execute_attached(
        &self,
        params: TaskParams,
        cancel_token: Option<CancellationToken>,
        link: &ParentLink,
    ) -> (String, Outcome, ErrorMetadata) {
        let name = params
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(DEFAULT_AGENT);
        let Some(def) = self.catalog.get(name) else {
            let mut error = format!(
                "unknown subagent '{name}'; available: {}",
                self.catalog.names().join(", ")
            );
            if let Some(problem) = self.catalog.problem_for(name) {
                error.push_str(&format!(". A file for it could not be used: {problem}"));
            }
            return (String::new(), Outcome::Error(error), None);
        };
        if params.task.trim().is_empty() {
            return (
                String::new(),
                Outcome::Error("'task' must not be empty".to_string()),
                None,
            );
        }
        // A file that would have defined this agent was skipped: say why,
        // since a lower-priority definition runs instead. The note goes on
        // every result of the call, errors included.
        let note = self
            .catalog
            .skipped_before(def)
            .map(|problem| format!("[note: a file for '{name}' was skipped: {problem}]"))
            .unwrap_or_default();

        if params.background && !link.can_wait {
            return (
                note,
                Outcome::Error(format!(
                    "this agent has no {TASK_WAIT_TOOL_NAME} tool, so a background result could not be collected; call {TASK_TOOL_NAME} without 'background'"
                )),
                None,
            );
        }

        // Permissions: what the parent has at the time of the call, never
        // more, and never what it gets later, even for a subagent that
        // starts running after the call has returned (in the background).
        let claims = link.claims.read().await.clone();

        let cancel = cancel_token.unwrap_or_default();
        // An agent that pins no model may get one from the router.
        let routed = route_model(def, &params.task, self.models.as_ref(), &cancel).await;
        let chosen = match routed {
            Routed::Model(chosen) => chosen,
            Routed::Cancelled => {
                return (
                    note,
                    Outcome::Error(format!("subagent '{}' was cancelled", def.name)),
                    None,
                )
            }
            Routed::NoSuggestion => {
                let parent_model = link.brain.read().await.current_model();
                match choose_model(def, self.models.as_ref(), parent_model) {
                    Ok(chosen) => chosen,
                    Err(error) => return (note, Outcome::Error(error), None),
                }
            }
        };
        // Say which model it ran on, failed or not.
        let error_metadata = Some(HashMap::from([
            ("agent".to_string(), serde_json::json!(def.name)),
            ("model".to_string(), serde_json::json!(chosen.label())),
        ]));
        // A place in the running count, held until the subagent ends.
        let slot = match self.subagents.try_acquire() {
            Ok(slot) => slot,
            Err(full) => return (note, Outcome::Error(full.to_string()), error_metadata),
        };

        if params.background {
            // The launch result must carry the task id, or the task could
            // never be collected, and its report needs room to be kept:
            // refuse it rather than start it.
            let limit = output_limit_bytes(&link.compaction_config);
            if limit < MIN_BACKGROUND_LIMIT {
                return (
                    note,
                    Outcome::Error(format!(
                        "the tool-output limit ({limit} bytes) is too small for a background task (it needs at least {MIN_BACKGROUND_LIMIT} bytes); run '{}' without background",
                        def.name
                    )),
                    None,
                );
            }
            let outcome = self.start_background(
                def,
                chosen,
                claims,
                link.clone(),
                first_message(&params),
                slot,
                note.clone(),
                &cancel,
            );
            return (note, outcome, error_metadata);
        }

        // Invalidated however the call ends: before it returns, or when it
        // is dropped (cancelled).
        let reset = ReadCacheReset::new(link);
        // The slot goes with the subagent: it is given back when the
        // subagent exits, even if this call is dropped before that.
        let outcome = run_subagent(
            &self.hooks(),
            def,
            chosen,
            claims,
            link,
            first_message(&params),
            cancel.clone(),
            false,
            Some(slot),
        )
        .await;
        // Done before the result reaches the parent, so its next `read`
        // cannot be served from before the subagent's edits.
        reset.reset().await;
        (
            note,
            cancelled_if_stopped(outcome, &cancel, def),
            error_metadata,
        )
    }

    /// Start the subagent in the background and say how to collect it. The
    /// parent's read cache stays out of use until it ends, as for a
    /// blocking call; its result, collected with `task_wait`, is fitted to
    /// the output limit with the skipped-file `note` in front, like a
    /// blocking result, less the room `task_wait` needs for its own line.
    /// The task stops with the call's `cancel` (its turn being stopped),
    /// and is not started at all once that has fired.
    #[allow(clippy::too_many_arguments)]
    fn start_background(
        &self,
        def: &SubagentDefinition,
        chosen: ChosenModel,
        claims: ClaimManager,
        link: ParentLink,
        goal: String,
        slot: super::background::Slot,
        note: String,
        cancel: &CancellationToken,
    ) -> Outcome {
        let label = chosen.label();
        let launch_limit = output_limit_bytes(&link.compaction_config);
        let def = def.clone();
        let hooks = self.hooks();
        let events = link.public_event_tx.clone();
        let start_events = link.public_event_tx.clone();
        let agent = def.name.clone();
        let error_metadata: ErrorMetadata = Some(HashMap::from([
            ("agent".to_string(), serde_json::json!(def.name)),
            ("model".to_string(), serde_json::json!(label)),
        ]));
        // Suspended now, before the parent can read again; lifted when the
        // subagent ends, or by the drop if it never runs.
        let reset = ReadCacheReset::new(&link);
        let name = def.name.clone();
        let started = self.subagents.spawn(
            &agent,
            &label,
            slot,
            cancel,
            // Announced before it can run, so the start comes before the end.
            move |info| {
                tracing::info!(target: "agent::subagent", task = %info.id, agent = %notice_safe(&info.agent), model = %info.model, "background subagent started");
                if let Some(tx) = &start_events {
                    let _ = tx.send(AgentEvent::SubagentsNotice {
                        notice: notice_safe_bounded(
                            &format!(
                                "subagents: background task {} started: {} on {}",
                                info.id, info.agent, info.model
                            ),
                            3 * 80,
                        ),
                    });
                }
            },
            move |cancel| async move {
                let outcome = run_subagent(
                    &hooks,
                    &def,
                    chosen,
                    claims,
                    &link,
                    goal,
                    cancel.clone(),
                    true,
                    // Held by the background task until it ends.
                    None,
                )
                .await;
                reset.reset().await;
                let outcome = cancelled_if_stopped(outcome, &cancel, &def);
                // How it ended, decided here and kept apart from the text:
                // cut to a small limit, an error can come back as plain text.
                let status = match &outcome {
                    _ if cancel.is_cancelled() => EndStatus::Cancelled,
                    Outcome::Error(_) => EndStatus::Failed,
                    Outcome::Report { .. } => EndStatus::Finished,
                };
                let limit = output_limit_bytes(&link.compaction_config);
                let room = if limit == usize::MAX {
                    limit
                } else {
                    limit.saturating_sub(super::wait::WAIT_LINE_RESERVE)
                };
                let (result, _) = finish(outcome, &note, &[], room);
                Ended {
                    result: with_error_metadata(result, &error_metadata),
                    status,
                }
            },
            move |info, ended, retained| {
                // Collection is offered only for a result that was kept: a
                // cancel that removed the task first won, whatever the
                // subagent did meanwhile.
                let (outcome, hint) = match ended.status {
                    _ if !retained => ("was cancelled", false),
                    EndStatus::Cancelled => ("was cancelled", false),
                    EndStatus::Finished => ("finished", true),
                    EndStatus::Failed => ("failed", true),
                };
                tracing::info!(target: "agent::subagent", task = %info.id, agent = %notice_safe(&info.agent), outcome = %outcome, "background subagent ended");
                if let Some(tx) = &events {
                    let hint = if hint {
                        format!("; collect it with {TASK_WAIT_TOOL_NAME}")
                    } else {
                        String::new()
                    };
                    let _ = tx.send(AgentEvent::SubagentsNotice {
                        notice: notice_safe_bounded(
                            &format!(
                                "subagents: background task {} ({}) {outcome}{hint}",
                                info.id, info.agent
                            ),
                            3 * 80,
                        ),
                    });
                }
            },
        );
        // The call was stopped before the task could be registered.
        let Some(info) = started else {
            return Outcome::Error(format!("subagent '{name}' was cancelled"));
        };
        let mut metadata = HashMap::new();
        metadata.insert("task_id".to_string(), serde_json::json!(info.id));
        metadata.insert("agent".to_string(), serde_json::json!(info.agent));
        metadata.insert("model".to_string(), serde_json::json!(info.model));
        metadata.insert("background".to_string(), serde_json::json!(true));
        let header = format!(
            "[subagent {} \u{b7} {} \u{b7} background task {}]\n\n",
            info.agent, info.model, info.id
        );
        let report = format!(
            "{} started in the background. Collect its report with {TASK_WAIT_TOOL_NAME} (ids: [\"{}\"]).",
            info.id, info.id
        );
        if launch_limit == usize::MAX || header.len() + report.len() <= launch_limit {
            return Outcome::Report {
                header,
                report,
                metadata,
            };
        }
        // Short of room, the id must still get through whole: a shorter
        // line with the id first, never one cut with a truncation marker.
        let short = format!("{} started; collect it with {TASK_WAIT_TOOL_NAME}", info.id);
        Outcome::Report {
            header: String::new(),
            report: if short.len() <= launch_limit {
                short
            } else {
                info.id.clone()
            },
            metadata,
        }
    }

    /// Format a result with the catalog notices in front of it, when there
    /// is no event channel to show them on and nobody has had them yet.
    /// `format` gets the notices and says whether they made it into the
    /// result. They are claimed only when a result carries them, in one
    /// atomic step; if another call claimed them first, the result is
    /// formatted again without them. A call that ends without a result, or
    /// whose result had no room for them, leaves them for the next one.
    pub(crate) fn with_notices(
        &self,
        link: &ParentLink,
        mut format: impl FnMut(&[String]) -> (ToolResult, bool),
    ) -> ToolResult {
        let candidates: &[String] =
            if link.public_event_tx.is_some() || self.notices_reported.load(Ordering::SeqCst) {
                &[]
            } else {
                self.catalog.notices()
            };
        let (result, delivered) = format(candidates);
        if candidates.is_empty() || !delivered {
            return result;
        }
        if self.notices_reported.swap(true, Ordering::SeqCst) {
            return format(&[]).0;
        }
        result
    }
}

/// The lines joined, within `max_bytes`: all of them if they fit, else as
/// many whole lines as fit together with a closing "[N more notices not
/// shown]" line, else whole lines without the marker. Empty if not even one
/// line fits.
pub(crate) fn cap_lines(lines: &[String], max_bytes: usize) -> String {
    let n = lines.len();
    let all = lines.join("\n");
    if all.len() <= max_bytes {
        return all;
    }
    for kept in (0..n).rev() {
        let marker = format!("[{} more notices not shown]", n - kept);
        let candidate = if kept == 0 {
            marker
        } else {
            format!("{}\n{marker}", lines[..kept].join("\n"))
        };
        if candidate.len() <= max_bytes {
            return candidate;
        }
    }
    for kept in (1..n).rev() {
        let head = lines[..kept].join("\n");
        if head.len() <= max_bytes {
            return head;
        }
    }
    String::new()
}

/// The reset can wait; a cancel that came in meanwhile still counts, since
/// the caller has stopped waiting for a report.
fn cancelled_if_stopped(
    outcome: Outcome,
    cancel: &CancellationToken,
    def: &SubagentDefinition,
) -> Outcome {
    match outcome {
        Outcome::Report { .. } if cancel.is_cancelled() => {
            Outcome::Error(format!("subagent '{}' was cancelled", def.name))
        }
        other => other,
    }
}

/// The subagent's first (and only) user message.
fn first_message(params: &TaskParams) -> String {
    match params
        .context
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        Some(context) => format!("# Context\n\n{context}\n\n# Task\n\n{}", params.task.trim()),
        None => params.task.trim().to_string(),
    }
}

/// System prompt template of a subagent: shai's usual prompt (environment,
/// AGENTS.md, memory, skills), then the subagent's own persona.
pub(crate) fn subagent_prompt_template(def: &SubagentDefinition, tools: &[String]) -> String {
    let tools_line = if tools.is_empty() {
        "You have no tools at all.".to_string()
    } else {
        format!(
            "Your tools are exactly these, and no others: {}.",
            tools.join(", ")
        )
    };
    format!(
        "{{{{CODER_BASE_PROMPT}}}}\n\n\
         # Subagent: {name}\n\n\
         You are running as the subagent \"{name}\", started by another agent to do one task. \
         You do not see that agent's conversation: what you know about the task is in the first message. \
         Nobody can answer questions, so work on your own until the task is done or cannot be done. \
         Your last message is your report and the only thing the other agent receives: make it complete and self-contained.\n\n\
         {tools_line} If the task needs a tool you do not have, do not look for a way around it: \
         stop at once and report \"I don't have tool X\" for each missing tool, with what you could do without it.\n\n\
         {prompt}",
        name = def.name,
        prompt = def.prompt
    )
}

/// A subagent's tools: new instances of the per-agent ones (over the
/// subagent's own operation log), and the parent's own instances of the
/// others.
pub(crate) struct SubagentToolset {
    pub(crate) fresh: Vec<Box<dyn AnyTool>>,
    pub(crate) shared: Vec<Arc<dyn AnyTool>>,
}

/// The tools a subagent gets: those it asks for (or the default set) that
/// the parent has too.
pub(crate) fn subagent_tools(
    def: &SubagentDefinition,
    link: &ParentLink,
    todo_storage: &Arc<TodoStorage>,
    fs_log: &Arc<FsOperationLog>,
) -> SubagentToolset {
    let wanted: Vec<&str> = match &def.tools {
        Some(tools) => tools.iter().map(String::as_str).collect(),
        None => subagent_tool_names(),
    };
    let parent_has: HashSet<String> = link.builtin_tools.iter().map(|t| t.name()).collect();

    let mut fresh: Vec<Box<dyn AnyTool>> = Vec::new();
    let mut shared: Vec<Arc<dyn AnyTool>> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for name in wanted {
        let name = runtime_tool_name(name);
        // Each tool once: a repeated name would offer the model two
        // identical tools (and two identical schemas in structured output).
        if !seen.insert(name) {
            continue;
        }
        if TASK_TOOL_FAMILY.contains(&name) || !parent_has.contains(name) {
            tracing::debug!(target: "agent::subagent", agent = %super::catalog::notice_safe(&def.name), tool = %name, "tool not given: the parent agent does not have it");
            continue;
        }
        if PER_AGENT_TOOLS.contains(&name) {
            if let Some(tool) = create_tool(
                name,
                fs_log.clone(),
                todo_storage.clone(),
                &link.compaction_config.find_exclude_patterns,
                &Default::default(),
            ) {
                fresh.push(tool);
            }
        } else if let Some(tool) = link.builtin_tools.iter().find(|t| t.name() == name) {
            shared.push(tool.clone());
        }
    }
    SubagentToolset { fresh, shared }
}

/// The name a tool registers under, for a name a definition may ask for.
/// They match except for `skills`, whose tool is called `skill`.
fn runtime_tool_name(name: &str) -> &str {
    match name {
        "skills" => "skill",
        other => other,
    }
}

/// Keeps the parent's `read` cache out of use while a subagent runs, and
/// invalidates it afterwards: a subagent may edit any file, so a cached
/// read may hold contents from before its edits. The cache is suspended
/// when this is created. [`Self::reset`] clears it and lifts the suspension
/// before the call returns; if the call is dropped first (cancelled), the
/// drop does the same as far as it can without awaiting, and no cached read
/// is served until the clear has happened.
struct ReadCacheReset {
    cache: ToolCache,
    done: bool,
}

impl ReadCacheReset {
    fn new(link: &ParentLink) -> Self {
        let cache = link.tool_cache.clone();
        cache.suspend_reads();
        Self { cache, done: false }
    }

    async fn reset(mut self) {
        // Dropped while waiting for the clear: the drop path finishes it.
        self.cache.invalidate_reads().await;
        self.done = true;
        self.cache.end_suspension();
    }
}

impl Drop for ReadCacheReset {
    fn drop(&mut self) {
        if !self.done {
            self.cache.resume_reads_now();
        }
    }
}

/// Terminates the subagent if the `task` call is dropped before it ends
/// (the parent cancelled the call).
struct ChildGuard {
    controller: Option<AgentController>,
}

impl ChildGuard {
    fn disarm(&mut self) {
        self.controller = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(controller) = self.controller.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = controller.terminate().await;
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_subagent(
    #[cfg_attr(not(test), allow(unused_variables))] hooks: &ChildHooks,
    def: &SubagentDefinition,
    chosen: ChosenModel,
    mut claims: ClaimManager,
    link: &ParentLink,
    goal: String,
    cancel: CancellationToken,
    background: bool,
    slot: Option<super::background::Slot>,
) -> Outcome {
    let label = chosen.label();
    // Stopped before it could start (a background task whose turn ended
    // before its worker ran): no subagent is built, nothing is asked.
    if cancel.is_cancelled() {
        // No subagent is started: its place is free again (`slot` dropped).
        return Outcome::Error(format!("subagent '{}' was cancelled", def.name));
    }

    // Permissions: the parent's at the time of the call (`claims`), never
    // more. Without an event channel nobody can be asked; in the background
    // nobody may be watching. Either way, what would need a prompt is
    // refused.
    if link.public_event_tx.is_none() || background {
        claims.non_interactive();
    }
    let forward_prompts = !claims.is_non_interactive() && !claims.is_sudo();

    let todo_storage = Arc::new(TodoStorage::new());
    // The subagent's own log: its edits are verified in its own loop, and
    // it cannot drain the parent's pending edits or use the parent's reads.
    let child_log = Arc::new(FsOperationLog::new());
    let toolset = subagent_tools(def, link, &todo_storage, &child_log);
    let tool_names: Vec<String> = toolset
        .fresh
        .iter()
        .map(|t| t.name())
        .chain(toolset.shared.iter().map(|t| t.name()))
        .collect();

    let brain = CoderBrain::with_custom_prompt(
        chosen.llm.clone(),
        chosen.model.clone(),
        subagent_prompt_template(def, &tool_names),
        0.0,
    )
    .with_reasoning_effort(def.thinking.map(|t| t.reasoning_effort()));

    let mut builder = AgentBuilder::with_brain(Box::new(brain))
        .id(&format!(
            "subagent-{}-{}",
            def.name,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ))
        .goal(&goal)
        .tools(toolset.fresh)
        .shared_tools(toolset.shared)
        .permissions(claims)
        .set_todo_storage(todo_storage);
    builder.compaction_config = link.compaction_config.clone();
    builder.verification_config = link.verification_config.clone();
    builder.fs_operation_log = child_log;
    if let Some(dir) = &link.working_dir {
        builder = builder.working_dir(dir.clone());
    }
    let mut child = builder.build();
    child.method = link.method;
    // A headless refusal ends the subagent's turn, as a denial does: it does
    // not go on to another model request.
    child.tool_ctx.stop_on_headless_denial = true;

    let mut events = child.watch();
    let controller = child.controller();
    #[cfg(test)]
    if let Some(tx) = child.tool_ctx.public_event_tx.clone() {
        *hooks.events.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }
    let child_internal = child.tool_ctx.internal_tx.clone();
    #[cfg(test)]
    {
        *hooks.internal.lock().unwrap_or_else(|p| p.into_inner()) = Some(child_internal.clone());
        *hooks.controller.lock().unwrap_or_else(|p| p.into_inner()) = Some(controller.clone());
    }
    let mut parent_internal = link.internal_tx.subscribe();
    let mut guard = ChildGuard {
        controller: Some(controller.clone()),
    };

    // The child waits until it is released, so it cannot start, and so
    // cannot ask its model, before the token has been checked once more:
    // a cancel between the check above and the spawn finds it not yet
    // released and drops it unstarted.
    let (release, start_gate) = tokio::sync::oneshot::channel::<()>();
    let started = cancel.clone();
    // For a blocking call, the subagent holds the place in the running
    // count until it exits, even if the caller is dropped first (which
    // only asks the subagent to stop). A background call's place is held
    // by its background task instead (`slot` is `None` here).
    let run = tokio::spawn(async move {
        let _slot = slot;
        if start_gate.await.is_err() || started.is_cancelled() {
            return Err(crate::agent::AgentError::ExecutionError(
                "subagent cancelled before it started".to_string(),
            ));
        }
        child.run().await
    });
    tokio::pin!(run);
    #[cfg(test)]
    if hooks
        .cancel_after_spawn
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        cancel.cancel();
    }
    if cancel.is_cancelled() {
        drop(release);
        let _ = (&mut run).await;
        guard.disarm();
        return Outcome::Error(format!("subagent '{}' was cancelled", def.name));
    }
    #[cfg(test)]
    if hooks
        .cancel_before_release
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        cancel.cancel();
    }
    let _ = release.send(());
    #[cfg(test)]
    hooks
        .releases_sent
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    if hooks
        .cancel_before_release
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    #[cfg(test)]
    if hooks
        .cancel_after_spawn
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    tracing::info!(target: "agent::subagent", agent = %super::catalog::notice_safe(&def.name), model = %label, "subagent started");

    let mut gate = PromptGate::new(forward_prompts);
    let mut model_error: Option<String> = None;
    let mut denied = false;
    let mut headless_refused = false;
    let mut released = false;
    let mut cancelled = false;
    let mut events_open = true;
    // When to abort the subagent's task if it has not ended after a lag.
    let mut abort_at: Option<tokio::time::Instant> = None;

    let outcome = loop {
        // In this order: the end, the abort timer and the parent's cancel
        // come before the subagent's events, so a subagent that never stops
        // emitting cannot hold them off; and events come before the
        // parent's answers, because a lag must be seen before any answer
        // is passed on.
        tokio::select! {
            biased;
            joined = &mut run => break joined,
            _ = tokio::time::sleep_until(abort_at.unwrap_or_else(tokio::time::Instant::now)), if abort_at.is_some() => {
                // `terminate` failed or the subagent did not stop in time.
                abort_at = None;
                run.abort();
            },
            _ = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                // Close the prompt gate first: a prompt the subagent had
                // already queued is denied, not shown to the parent's user
                // while the subagent winds down.
                stop_after_lag(&mut gate, &child_internal, &controller, &mut abort_at).await;
            },
            event = events.recv(), if events_open => match event {
                Ok(event) => handle_event(
                    event,
                    def,
                    link,
                    &mut gate,
                    &child_internal,
                    &mut model_error,
                    &mut denied,
                    &mut headless_refused,
                    &mut released,
                    &controller,
                ).await,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(target: "agent::subagent", agent = %super::catalog::notice_safe(&def.name), missed, "subagent events missed; stopping it");
                    stop_after_lag(&mut gate, &child_internal, &controller, &mut abort_at).await;
                }
                Err(broadcast::error::RecvError::Closed) => events_open = false,
            },
            answer = parent_internal.recv(), if gate.takes_answers() => {
                if let Ok(InternalAgentEvent::PermissionResponseReceived { request_id, response }) = answer {
                    // Read every event the subagent has sent so far before
                    // passing an answer on: if some were missed, the answer
                    // must not reach it.
                    loop {
                        match events.try_recv() {
                            Ok(event) => handle_event(
                                event,
                                def,
                                link,
                                &mut gate,
                                &child_internal,
                                &mut model_error,
                                &mut denied,
                                &mut headless_refused,
                                &mut released,
                                &controller,
                            ).await,
                            Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                                tracing::warn!(target: "agent::subagent", agent = %super::catalog::notice_safe(&def.name), missed, "subagent events missed; stopping it");
                                stop_after_lag(&mut gate, &child_internal, &controller, &mut abort_at).await;
                            }
                            Err(_) => break,
                        }
                    }
                    if gate.answer(&request_id) {
                        let _ = child_internal.send(InternalAgentEvent::PermissionResponseReceived {
                            request_id,
                            response,
                        });
                    }
                }
            },
        }
    };
    guard.disarm();
    // Cancelled while the subagent was ending: the join was seen first.
    cancelled |= cancel.is_cancelled();

    // Events emitted right before the end (a model error, for one).
    let mut lagged = gate.lagged();
    drain_trailing_events(
        &mut events,
        &mut model_error,
        &mut denied,
        &mut headless_refused,
        &mut lagged,
    );

    tracing::info!(target: "agent::subagent", agent = %super::catalog::notice_safe(&def.name), cancelled, failed = model_error.is_some(), "subagent finished");

    if cancelled {
        return Outcome::Error(format!("subagent '{}' was cancelled", def.name));
    }
    if lagged {
        return Outcome::Error(format!(
            "subagent '{}' was stopped: some of its events were missed, possibly a permission prompt",
            def.name
        ));
    }
    // A denied tool call ends the subagent's turn, as it does the
    // parent's, and there is nobody to tell it what to do instead. Text it
    // wrote next to the denied call is narration, not a report. A call
    // refused because the session is non-interactive counts the same: the
    // subagent is stopped, and the call returns an error, not a report of
    // work that was refused.
    if denied && model_error.is_none() {
        return Outcome::Error(denied_message(&def.name, headless_refused));
    }
    let result = match outcome {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            return Outcome::Error(format!("subagent '{}' failed: {error}", def.name))
        }
        Err(join_error) => {
            return Outcome::Error(format!("subagent '{}' failed: {join_error}", def.name))
        }
    };
    if let Some(error) = model_error {
        return Outcome::Error(format!(
            "subagent '{}' stopped on a model error: {error}",
            def.name
        ));
    }
    let Some(report) = last_report(&result.trace) else {
        return Outcome::Error(format!("subagent '{}' finished without a report", def.name));
    };

    let mut metadata = HashMap::new();
    metadata.insert("agent".to_string(), serde_json::json!(def.name));
    metadata.insert("model".to_string(), serde_json::json!(label));
    metadata.insert(
        "model_source".to_string(),
        serde_json::json!(chosen.source.to_string()),
    );
    // Sized by `finish`, once what goes around it is known.
    let header = format!(
        "[subagent {} \u{b7} {} ({})]\n\n",
        def.name, label, chosen.source
    );
    Outcome::Report {
        header,
        report,
        metadata,
    }
}

/// The error for a subagent stopped by a denied tool call.
pub(crate) fn denied_message(agent: &str, headless: bool) -> String {
    let hint = if headless {
        " (this session is non-interactive; pass --yes to allow it)"
    } else {
        ""
    };
    format!("subagent '{agent}' stopped: a tool call it needed was denied{hint}")
}

/// Note put after a report that is cut where the full note does not fit.
const SHORT_TRUNCATION_NOTE: &str = "\n\n[truncated]";

/// `report` whole if it fits `max_chars` characters and `room` bytes,
/// otherwise cut so that the cut text and its note never exceed `room`:
/// the full note when it leaves room for text, a short one when only that
/// fits, none when not even the short one does.
pub(crate) fn fit_report(report: &str, max_chars: usize, room: usize) -> String {
    let total = report.chars().count();
    if total <= max_chars && report.len() <= room {
        return report.to_string();
    }
    // Longest the full note can be: it never shows more than `total`.
    let full = truncation_note(total, total).len();
    if room > full {
        return truncate_report_within(report, max_chars, room - full);
    }
    if room > SHORT_TRUNCATION_NOTE.len() {
        let (head, _) = cut_report(report, max_chars, room - SHORT_TRUNCATION_NOTE.len());
        return format!("{head}{SHORT_TRUNCATION_NOTE}");
    }
    cut_report(report, max_chars, room).0.to_string()
}

/// The longest start of `report` within `max_chars` characters and
/// `max_bytes` bytes (cut on a character boundary), and its length in
/// characters.
fn cut_report(report: &str, max_chars: usize, max_bytes: usize) -> (&str, usize) {
    let mut end = 0;
    let mut kept = 0;
    for (index, c) in report.char_indices() {
        if kept == max_chars || index + c.len_utf8() > max_bytes {
            break;
        }
        end = index + c.len_utf8();
        kept += 1;
    }
    (&report[..end], kept)
}

fn truncation_note(kept: usize, total: usize) -> String {
    format!("\n\n[report truncated: {kept} of {total} characters shown]")
}

/// How long a subagent gets to stop after a lag before its task is aborted.
const LAG_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Close the prompt gate and stop the subagent: used when events were
/// dropped and when the parent cancels.
///
/// Events were dropped, possibly a permission prompt. The subagent would
/// then wait for an answer nobody was shown: stop it now instead. Prompts
/// already shown are denied, so a later approval cannot run a tool after
/// events were missed, and no prompt or answer is passed on again.
async fn stop_after_lag(
    gate: &mut PromptGate,
    child_internal: &broadcast::Sender<InternalAgentEvent>,
    controller: &AgentController,
    abort_at: &mut Option<tokio::time::Instant>,
) {
    let Some(pending) = gate.lag() else {
        return;
    };
    for request_id in pending {
        let _ = child_internal.send(InternalAgentEvent::PermissionResponseReceived {
            request_id,
            response: PermissionResponse::Forbidden,
        });
    }
    *abort_at = Some(match controller.terminate().await {
        Ok(()) => tokio::time::Instant::now() + LAG_STOP_GRACE,
        Err(_) => tokio::time::Instant::now(),
    });
}

/// Which of a subagent's permission prompts go to the parent's user, and
/// which answers come back. Fails closed: once events were missed, no
/// prompt is forwarded and no answer is passed on, ever.
#[derive(Debug)]
pub(crate) struct PromptGate {
    forward: bool,
    lagged: bool,
    forwarded: HashSet<String>,
}

impl PromptGate {
    /// `forward`: whether prompts go to the parent at all.
    pub(crate) fn new(forward: bool) -> Self {
        Self {
            forward,
            lagged: false,
            forwarded: HashSet::new(),
        }
    }

    /// Whether a prompt may be shown to the parent's user now.
    pub(crate) fn may_forward(&self) -> bool {
        self.forward && !self.lagged
    }

    /// Record a prompt shown to the parent's user.
    pub(crate) fn forwarded(&mut self, request_id: &str) {
        if self.may_forward() {
            self.forwarded.insert(request_id.to_string());
        }
    }

    /// Forget a prompt that could not be shown after all.
    pub(crate) fn withdraw(&mut self, request_id: &str) {
        self.forwarded.remove(request_id);
    }

    /// Whether answers from the parent are still read.
    pub(crate) fn takes_answers(&self) -> bool {
        self.may_forward()
    }

    /// Whether the answer to `request_id` goes to the subagent: only for a
    /// prompt that was shown, once, and never after a lag.
    pub(crate) fn answer(&mut self, request_id: &str) -> bool {
        !self.lagged && self.forwarded.remove(request_id)
    }

    /// Events were missed. The first time, the prompts still waiting for an
    /// answer (to be denied); `None` after that.
    pub(crate) fn lag(&mut self) -> Option<Vec<String>> {
        if self.lagged {
            return None;
        }
        self.lagged = true;
        let mut pending: Vec<String> = self.forwarded.drain().collect();
        pending.sort();
        Some(pending)
    }

    pub(crate) fn lagged(&self) -> bool {
        self.lagged
    }
}

/// Read what is left on the subagent's event channel once it ended. A lag
/// here also means events were missed (a trailing model error or denial
/// among them, perhaps), as it does while the subagent runs.
pub(crate) fn drain_trailing_events(
    events: &mut broadcast::Receiver<AgentEvent>,
    model_error: &mut Option<String>,
    denied: &mut bool,
    headless_refused: &mut bool,
    lagged: &mut bool,
) {
    loop {
        match events.try_recv() {
            Ok(AgentEvent::BrainResult {
                thought: Err(error),
                ..
            }) => {
                model_error.get_or_insert(error.to_string());
            }
            Ok(AgentEvent::ToolCallCompleted { result, .. }) if result.is_denied() => {
                *denied = true
            }
            Ok(AgentEvent::ToolCallCompleted { result, .. }) if result.is_headless_denial() => {
                *denied = true;
                *headless_refused = true;
            }
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Lagged(_)) => *lagged = true,
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_event(
    event: AgentEvent,
    def: &SubagentDefinition,
    link: &ParentLink,
    gate: &mut PromptGate,
    child_internal: &broadcast::Sender<InternalAgentEvent>,
    model_error: &mut Option<String>,
    denied: &mut bool,
    headless_refused: &mut bool,
    released: &mut bool,
    controller: &AgentController,
) {
    match event {
        AgentEvent::StatusChanged {
            new_status: PublicAgentState::Paused,
            ..
        } if !*released => {
            // The subagent finished its turn. Let it go: without a
            // controller a paused agent completes.
            *released = true;
            let mut controller = controller.clone();
            let _ = controller.drop().await;
        }
        AgentEvent::BrainResult {
            thought: Err(error),
            ..
        } => {
            model_error.get_or_insert(error.to_string());
        }
        AgentEvent::ToolCallCompleted { result, .. } if result.is_denied() => {
            *denied = true;
        }
        AgentEvent::ToolCallCompleted { result, .. } if result.is_headless_denial() => {
            // Refused for lack of anyone to ask: as good as denied. Stop
            // the subagent now rather than let it carry on without the
            // tool and report success.
            *denied = true;
            *headless_refused = true;
            let _ = controller.terminate().await;
        }
        AgentEvent::PermissionRequired {
            request_id,
            mut request,
        } if gate.may_forward() => {
            let shown = link.public_event_tx.as_ref().is_some_and(|tx| {
                request.operation = format!("subagent '{}': {}", def.name, request.operation);
                gate.forwarded(&request_id);
                tx.send(AgentEvent::PermissionRequired {
                    request_id: request_id.clone(),
                    request,
                })
                .is_ok()
            });
            if !shown {
                // Nobody can see the prompt (no receiver left): deny it now
                // instead of leaving the subagent waiting for an answer.
                gate.withdraw(&request_id);
                let _ = child_internal.send(InternalAgentEvent::PermissionResponseReceived {
                    request_id,
                    response: PermissionResponse::Forbidden,
                });
            }
        }
        AgentEvent::PermissionRequired { request_id, .. } => {
            // Not forwarded (events were missed): deny rather than wait.
            let _ = child_internal.send(InternalAgentEvent::PermissionResponseReceived {
                request_id,
                response: PermissionResponse::Forbidden,
            });
        }
        _ => {}
    }
}

/// The subagent's final reply: the text of the last assistant message with
/// some, unless an assistant message after it (or the message itself) still
/// asks for tool calls, which makes its text narration, not a report.
pub(crate) fn last_report(trace: &[ChatMessage]) -> Option<String> {
    for message in trace.iter().rev() {
        let ChatMessage::Assistant {
            content,
            tool_calls,
            ..
        } = message
        else {
            continue;
        };
        if tool_calls.as_ref().is_some_and(|calls| !calls.is_empty()) {
            return None;
        }
        if let Some(ChatMessageContent::Text(text)) = content {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

/// At most `max` characters of `report`, with a note when cut.
#[cfg(test)]
pub(crate) fn truncate_report(report: &str, max: usize) -> String {
    truncate_report_within(report, max, usize::MAX)
}

/// At most `max_chars` characters and `max_bytes` bytes of `report` (cut on
/// a character boundary), with a note when cut.
pub(crate) fn truncate_report_within(report: &str, max_chars: usize, max_bytes: usize) -> String {
    let total = report.chars().count();
    if total <= max_chars && report.len() <= max_bytes {
        return report.to_string();
    }
    let (head, kept) = cut_report(report, max_chars, max_bytes);
    format!("{head}{}", truncation_note(kept, total))
}
