// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! `task_wait` and `task_cancel`: collect and stop background subagents.

use super::background::{
    wait_timeout, Cancelled, EndStatus, Ended, Subagents, WaitEnd, Waited, DEFAULT_WAIT_SECS,
    MAX_WAIT_SECS,
};
use super::task::{TASK_CANCEL_TOOL_NAME, TASK_TOOL_NAME, TASK_WAIT_TOOL_NAME};
use crate::tools::types::{Tool, ToolCapability, ToolResult};
use crate::tools::BUILTIN_TOOL_GROUP;
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use shai_llm::ToolDescription;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Most ids one call may name.
const MAX_IDS: usize = 32;

/// One id or a list of ids.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ids {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Ids::deserialize(deserializer)? {
        Ids::One(id) => vec![id],
        Ids::Many(ids) => ids,
    })
}

/// Whether to wait for every task or for the first one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    #[default]
    All,
    Any,
}

/// Parameters of `task_wait`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskWaitParams {
    /// Ids returned by background `task` calls.
    #[serde(deserialize_with = "one_or_many")]
    pub ids: Vec<String>,
    /// `all` (default) or `any`.
    #[serde(default)]
    pub mode: WaitMode,
    /// Seconds to wait at most.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Parameters of `task_cancel`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskCancelParams {
    #[serde(deserialize_with = "one_or_many")]
    pub ids: Vec<String>,
}

fn check_ids(ids: &[String]) -> Result<(), String> {
    if ids.is_empty() {
        return Err("'ids' must name at least one task id".to_string());
    }
    if ids.len() > MAX_IDS {
        return Err(format!("'ids' may name at most {MAX_IDS} tasks"));
    }
    Ok(())
}

/// An id as it may be shown back: what the model wrote, cleaned and short.
fn shown(id: &str) -> String {
    super::catalog::notice_safe_bounded(id, 24)
}

/// Room kept for the line that names a task in a `task_wait` result
/// (`[task bg-<n> - finished]` and the line break), in bytes. A background
/// result is fitted to the output limit less this, so that a wait for that
/// task alone always has room for it.
pub(crate) const WAIT_LINE_RESERVE: usize = 48;

/// The `task_wait` tool.
#[derive(Default)]
pub struct TaskWaitTool {
    /// The session's background tasks, and the parent's tool-output limit
    /// in bytes.
    subagents: Mutex<Option<(Arc<Subagents>, usize)>>,
}

impl TaskWaitTool {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn bind(&self, subagents: Arc<Subagents>, limit: usize) {
        *self.subagents.lock().unwrap_or_else(|p| p.into_inner()) = Some((subagents, limit));
    }

    fn subagents(&self) -> Option<(Arc<Subagents>, usize)> {
        self.subagents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl ToolDescription for TaskWaitTool {
    fn name(&self) -> String {
        TASK_WAIT_TOOL_NAME.to_string()
    }

    fn description(&self) -> String {
        format!(
            "Wait for background subagents started with `{TASK_TOOL_NAME}` (`background: true`) and return their reports.\n\
             By default it waits until every id given has finished; with `mode: \"any\"` it returns as soon as one has. \
             Each finished report is returned once, with the same header as a blocking `{TASK_TOOL_NAME}` call; \
             tasks that are still running when it returns keep running and can be waited for again. \
             It waits {DEFAULT_WAIT_SECS} seconds at most unless `timeout_secs` says otherwise (up to {MAX_WAIT_SECS})."
        )
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Task ids returned by background task calls, e.g. [\"bg-1\", \"bg-2\"]."
                },
                "mode": {
                    "type": "string",
                    "enum": ["all", "any"],
                    "description": "all (default): wait for every task. any: return when the first one finishes."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_WAIT_SECS,
                    "description": format!("Seconds to wait at most (default {DEFAULT_WAIT_SECS}).")
                }
            },
            "required": ["ids"]
        })
    }

    fn group(&self) -> Option<&str> {
        Some(BUILTIN_TOOL_GROUP)
    }
}

#[async_trait]
impl Tool for TaskWaitTool {
    type Params = TaskWaitParams;

    fn capabilities(&self) -> &'static [ToolCapability] {
        &[]
    }

    async fn execute(
        &self,
        params: TaskWaitParams,
        cancel_token: Option<CancellationToken>,
    ) -> ToolResult {
        let Some((subagents, limit)) = self.subagents() else {
            return ToolResult::error(format!(
                "{TASK_WAIT_TOOL_NAME} has no background tasks to wait for: this agent has no {TASK_TOOL_NAME} tool"
            ));
        };
        if let Err(error) = check_ids(&params.ids) {
            return bounded_error(error, None, limit);
        }
        let timeout = wait_timeout(params.timeout_secs);
        let cancel = cancel_token.unwrap_or_default();
        // Rendered while the registry is locked: a report put back for lack
        // of room is never missing for another wait.
        subagents
            .wait_with(
                &params.ids,
                params.mode == WaitMode::Any,
                timeout,
                &cancel,
                |items, timed_out, put_back| {
                    render_wait(items, timed_out, timeout.as_secs(), limit, put_back)
                },
            )
            .await
            .unwrap_or_else(|| {
                bounded_error(format!("{TASK_WAIT_TOOL_NAME} was cancelled"), None, limit)
            })
    }
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn cut(text: &mut String, max: usize) {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// The text `task_wait` returns, never longer than `limit` bytes as a
/// whole. Short lines (running, unknown, held back) always go in; finished
/// reports go in, in order, while they fit. A report that does not fit is
/// handed to `restore`, so it stays uncollected, and a line says to collect
/// it on its own. A wait for one task always returns it, cut to the limit if
/// it has to be.
pub(super) fn render_wait(
    items: Vec<Waited>,
    timed_out: bool,
    timeout_secs: u64,
    limit: usize,
    mut restore: impl FnMut(super::background::TaskInfo, Ended),
) -> ToolResult {
    let single = items.len() == 1;
    let mut finished = Vec::new();
    let mut held_back = Vec::new();
    let mut running = Vec::new();
    let mut unknown = Vec::new();
    // Short sections first, to know the room left for reports.
    let mut sections: Vec<Option<String>> = Vec::new();
    let mut reports = Vec::new();
    for item in items {
        match item {
            Waited::Finished(info, ended) => {
                // The label comes from how the task ended, never from its
                // (possibly cut) text.
                let status = match ended.status {
                    EndStatus::Finished => "finished",
                    EndStatus::Failed => "failed",
                    EndStatus::Cancelled => "cancelled",
                };
                let body = match &ended.result {
                    ToolResult::Success { output, .. } => output.clone(),
                    ToolResult::Error { error, .. } => error.clone(),
                    ToolResult::Denied => "the subagent was denied".to_string(),
                };
                let held = format!(
                    "[task {} \u{b7} {status}, not shown: no room in this result; collect it with {TASK_WAIT_TOOL_NAME} on its own]",
                    info.id
                );
                reports.push((
                    sections.len(),
                    format!("[task {} \u{b7} {status}]\n{body}", info.id),
                    held,
                    info,
                    ended,
                ));
                sections.push(None);
            }
            Waited::Running(info) => {
                running.push(info.id.clone());
                sections.push(Some(format!(
                    "[task {} \u{b7} still running: {} on {}]",
                    info.id, info.agent, info.model
                )));
            }
            Waited::Unknown(id) => {
                unknown.push(shown(&id));
                sections.push(Some(format!(
                    "[task {} \u{b7} unknown: never started, already collected, or cancelled]",
                    shown(&id)
                )));
            }
        }
    }
    let mut head = String::new();
    // A timeout with nothing still running has nothing to announce, and
    // the header would only take room from a report collected at the
    // deadline.
    if timed_out && !running.is_empty() {
        head.push_str(&format!(
            "Stopped waiting after {timeout_secs} s; {} task(s) still running. Wait again or cancel them with {TASK_CANCEL_TOOL_NAME}.\n\n",
            running.len()
        ));
    }
    // What the result takes without the reports.
    let separators = 2 * sections.len().saturating_sub(1);
    let mut used =
        head.len() + separators + sections.iter().flatten().map(String::len).sum::<usize>();
    // Each report takes at least the shorter of itself and its held-back
    // line; that much is kept for the reports not yet placed.
    let least = |section: &String, held: &String| section.len().min(held.len());
    let mut rest: usize = reports.iter().map(|(_, s, h, _, _)| least(s, h)).sum();
    // Reports to show, by section, until the layout is checked below.
    let mut shown_reports = Vec::new();
    for (index, mut section, held, info, ended) in reports {
        rest -= least(&section, &held);
        // A report no longer than its held-back line goes in when it is
        // its turn: holding it back would only take more room. Whether it
        // really fits is checked once everything is placed.
        if limit == usize::MAX
            || section.len() <= held.len()
            || used + section.len() + rest <= limit
        {
            used += section.len();
            sections[index] = Some(section);
            shown_reports.push((index, held, info, ended));
        } else if single {
            cut(&mut section, limit.saturating_sub(head.len()));
            used += section.len();
            finished.push(info.id.clone());
            sections[index] = Some(section);
        } else {
            used += held.len();
            held_back.push((index, info.id.clone()));
            sections[index] = Some(held);
            restore(info, ended);
        }
    }
    // A report shown must be shown whole: one that would end past the
    // limit (and be cut with the rest of the text) is held back instead,
    // and the layout checked again, since its line can be longer.
    if limit != usize::MAX && !single {
        loop {
            let ends = section_ends(head.len(), &sections);
            let Some(pos) = shown_reports
                .iter()
                .position(|(index, _, _, _)| ends[*index] > limit)
            else {
                break;
            };
            let (index, held, info, ended) = shown_reports.remove(pos);
            held_back.push((index, info.id.clone()));
            sections[index] = Some(held);
            restore(info, ended);
        }
    }
    let mut shown_ids: Vec<(usize, String)> = shown_reports
        .into_iter()
        .map(|(index, _, info, _)| (index, info.id))
        .collect();
    shown_ids.sort();
    finished.extend(shown_ids.into_iter().map(|(_, id)| id));
    held_back.sort();
    let held_back: Vec<String> = held_back.into_iter().map(|(_, id)| id).collect();
    let mut text = head;
    text.push_str(
        &sections
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    if limit != usize::MAX {
        cut(&mut text, limit);
    }
    let mut metadata = HashMap::new();
    metadata.insert("finished".to_string(), serde_json::json!(finished));
    metadata.insert("held_back".to_string(), serde_json::json!(held_back));
    metadata.insert("running".to_string(), serde_json::json!(running));
    metadata.insert("unknown".to_string(), serde_json::json!(unknown));
    metadata.insert("timed_out".to_string(), serde_json::json!(timed_out));
    if finished.is_empty() && running.is_empty() && held_back.is_empty() {
        bounded_error(text, Some(metadata), limit)
    } else {
        ToolResult::success_with_metadata(text, metadata)
    }
}

/// The length of the prefix the parent puts in front of an error
/// ("The tool failed with the following error: ").
fn display_prefix_len() -> usize {
    ToolResult::error(String::new()).to_string().len()
}

/// An error whose displayed text, prefix included, fits `limit`, as for a
/// blocking `task` error: the text is cut to what is left after the
/// prefix. A limit not larger than the prefix leaves no room for that, so
/// the start of the text is returned as a plain result, within the limit.
/// Successful reports do not go through here.
fn bounded_error(
    mut text: String,
    metadata: Option<HashMap<String, serde_json::Value>>,
    limit: usize,
) -> ToolResult {
    if limit != usize::MAX && limit <= display_prefix_len() {
        cut(&mut text, limit);
        return ToolResult::Success {
            output: text,
            metadata,
        };
    }
    if limit != usize::MAX {
        cut(&mut text, limit - display_prefix_len());
    }
    match metadata {
        Some(metadata) => ToolResult::error_with_metadata(text, metadata),
        None => ToolResult::error(text),
    }
}

/// Where each section ends in the joined text (`head`, then the sections
/// separated by a blank line); 0 for an empty one.
fn section_ends(head: usize, sections: &[Option<String>]) -> Vec<usize> {
    let mut ends = vec![0; sections.len()];
    let mut at = head;
    let mut first = true;
    for (index, section) in sections.iter().enumerate() {
        if let Some(section) = section {
            if !first {
                at += 2;
            }
            first = false;
            at += section.len();
            ends[index] = at;
        }
    }
    ends
}

/// The `task_cancel` tool.
#[derive(Default)]
pub struct TaskCancelTool {
    subagents: Mutex<Option<Arc<Subagents>>>,
}

impl TaskCancelTool {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn bind(&self, subagents: Arc<Subagents>) {
        *self.subagents.lock().unwrap_or_else(|p| p.into_inner()) = Some(subagents);
    }
}

impl ToolDescription for TaskCancelTool {
    fn name(&self) -> String {
        TASK_CANCEL_TOOL_NAME.to_string()
    }

    fn description(&self) -> String {
        format!(
            "Stop background subagents started with `{TASK_TOOL_NAME}` (`background: true`). \
             A stopped task's work so far is lost and it cannot be waited for. \
             A task that has already finished is left alone: collect it with `{TASK_WAIT_TOOL_NAME}`."
        )
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Task ids to stop, e.g. [\"bg-1\"]."
                }
            },
            "required": ["ids"]
        })
    }

    fn group(&self) -> Option<&str> {
        Some(BUILTIN_TOOL_GROUP)
    }
}

#[async_trait]
impl Tool for TaskCancelTool {
    type Params = TaskCancelParams;

    fn capabilities(&self) -> &'static [ToolCapability] {
        &[]
    }

    async fn execute(
        &self,
        params: TaskCancelParams,
        _cancel_token: Option<CancellationToken>,
    ) -> ToolResult {
        let subagents = self
            .subagents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(subagents) = subagents else {
            return ToolResult::error(format!(
                "{TASK_CANCEL_TOOL_NAME} has no background tasks to stop: this agent has no {TASK_TOOL_NAME} tool"
            ));
        };
        if let Err(error) = check_ids(&params.ids) {
            return ToolResult::error(error);
        }
        let lines: Vec<String> = subagents
            .cancel(&params.ids)
            .into_iter()
            .map(|outcome| match outcome {
                Cancelled::Stopped(info) => format!("{}: cancelled ({})", info.id, info.agent),
                Cancelled::AlreadyFinished(info) => format!(
                    "{}: already finished; collect it with {TASK_WAIT_TOOL_NAME}",
                    info.id
                ),
                Cancelled::Unknown(id) => format!("{}: unknown task id", shown(&id)),
            })
            .collect();
        ToolResult::success(lines.join("\n"))
    }
}
