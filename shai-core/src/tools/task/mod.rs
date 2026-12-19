// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Subagents: persona files and the `task` tool that starts them.

pub mod background;
pub mod catalog;
pub mod definition;
pub mod model;
#[allow(clippy::module_inception)]
pub mod task;
pub mod wait;

#[cfg(test)]
mod tests;

pub use background::{
    Subagents, DEFAULT_MAX_RUNNING, DEFAULT_WAIT_SECS, MAX_MAX_RUNNING, MAX_WAIT_SECS,
};
pub use catalog::{user_agents_dir, SubagentCatalog, DEFAULT_AGENT};
pub use definition::{parse_definition, SubagentDefinition, SubagentSource, ThinkingLevel};
pub use model::{choose_model, ChosenModel, ConfigModels, ModelSource, SubagentModels};
pub use task::{
    subagent_tool_names, TaskParams, TaskTool, MAX_REPORT_CHARS, TASK_CANCEL_TOOL_NAME,
    TASK_TOOL_FAMILY, TASK_TOOL_NAME, TASK_WAIT_TOOL_NAME,
};
pub use wait::{TaskCancelParams, TaskCancelTool, TaskWaitParams, TaskWaitTool, WaitMode};
