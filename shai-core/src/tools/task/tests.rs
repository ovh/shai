// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Subagents driven through the real agent loop with a scripted model.
//! Nothing here opens a socket.

use super::*;
use crate::agent::scripted_llm::{call, text, Reply, Script, Served};
use crate::agent::{Agent, AgentBuilder, AgentCore, ClaimManager, InternalAgentEvent};
use crate::agent::{AgentEvent, PermissionResponse};
use crate::runners::coder::CoderBrain;
use crate::tools::types::{AnyTool, Tool, ToolResult};
use crate::tools::{create_tool, BashToolConfig, FsOperationLog, TodoStorage};
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use openai_dive::v1::resources::shared::ReasoningEffort;
use shai_llm::LlmClient;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Pinned selectors resolved to scripted clients.
struct FakeModels(HashMap<&'static str, (Arc<LlmClient>, &'static str)>);

impl SubagentModels for FakeModels {
    fn resolve(&self, selector: &str) -> Result<(Arc<LlmClient>, String), String> {
        self.0
            .get(selector)
            .map(|(llm, model)| (llm.clone(), model.to_string()))
            .ok_or_else(|| format!("role {selector:?} is not configured"))
    }

    // An entry under the router's role name is the router.
    fn router(&self) -> Option<(Arc<LlmClient>, String)> {
        self.resolve(super::model::ROUTER_ROLE).ok()
    }

    // The role names (entries without a `/`), less the router's own.
    fn candidates(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .0
            .keys()
            .filter(|k| !k.contains('/') && **k != super::model::ROUTER_ROLE)
            .map(|k| k.to_string())
            .collect();
        names.sort();
        names
    }
}

fn def(name: &str, extra: &str, body: &str) -> SubagentDefinition {
    parse_definition(
        &format!("---\nname: {name}\ndescription: {name} agent\n{extra}---\n{body}\n"),
        SubagentSource::Bundled,
        &subagent_tool_names(),
    )
    .unwrap()
}

fn builtin(name: &str) -> Box<dyn AnyTool> {
    create_tool(
        name,
        Arc::new(FsOperationLog::new()),
        Arc::new(TodoStorage::new()),
        &[],
        &BashToolConfig::default(),
    )
    .unwrap()
}

struct Parent {
    agent: AgentCore,
}

impl Parent {
    /// A parent agent on the scripted client "parent" with the given
    /// built-in tools and a `task` tool over `agents`.
    fn new(
        script: &Script,
        agents: Vec<SubagentDefinition>,
        models: FakeModels,
        tools: &[&str],
        claims: ClaimManager,
    ) -> Self {
        let mut all: Vec<Box<dyn AnyTool>> = tools.iter().map(|t| builtin(t)).collect();
        all.push(Box::new(TaskTool::with_catalog(
            SubagentCatalog::from_definitions(agents),
            Arc::new(models),
        )));
        let agent = AgentBuilder::with_brain(Box::new(CoderBrain::new(
            script.client("parent"),
            "parent-model".to_string(),
        )))
        .tools(all)
        .permissions(claims)
        .build();
        Self { agent }
    }

    fn task_tool(&self) -> &TaskTool {
        self.agent
            .tool_ctx
            .available_tools
            .iter()
            .find_map(|t| t.as_any().downcast_ref::<TaskTool>())
            .unwrap()
    }

    /// Call the `task` tool directly, as the parent's tool loop would.
    async fn spawn(&self, params: serde_json::Value) -> ToolResult {
        self.agent.attach_task_tools();
        let params: TaskParams = serde_json::from_value(params).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            self.task_tool()
                .execute(params, Some(CancellationToken::new())),
        )
        .await
        .expect("subagent did not finish")
    }
}

fn no_models() -> FakeModels {
    FakeModels(HashMap::new())
}

fn system_prompt(served: &Served) -> String {
    match served.messages.first() {
        Some(ChatMessage::System {
            content: ChatMessageContent::Text(text),
            ..
        }) => text.clone(),
        other => panic!("expected a system prompt, got {other:?}"),
    }
}

fn user_messages(served: &Served) -> Vec<String> {
    served
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::User {
                content: ChatMessageContent::Text(text),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn output(result: &ToolResult) -> String {
    match result {
        ToolResult::Success { output, .. } => output.clone(),
        other => panic!("expected success, got {other:?}"),
    }
}

fn error(result: &ToolResult) -> String {
    match result {
        ToolResult::Error { error, .. } => error.clone(),
        other => panic!("expected an error, got {other:?}"),
    }
}

#[tokio::test]
async fn default_agent_runs_on_the_parent_model_and_reports() {
    let script = Script::new(vec![text("found 3 callers")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "General worker.")],
        no_models(),
        &["read", "ls", "todo_read", "todo_write"],
        ClaimManager::new(),
    );
    let result = parent
        .spawn(serde_json::json!({"task": "find the callers", "context": "repo is shai"}))
        .await;
    let out = output(&result);
    assert!(
        out.starts_with("[subagent task \u{b7} parent/parent-model (parent model)]"),
        "{out}"
    );
    assert!(out.ends_with("found 3 callers"), "{out}");
    assert_eq!(
        result.metadata().unwrap()["model_source"],
        serde_json::json!("parent model")
    );

    let served = script.served();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].client, "parent");
    assert_eq!(served[0].model, "parent-model");
    // A blank conversation: only the assignment.
    assert_eq!(
        user_messages(&served[0]),
        vec!["# Context\n\nrepo is shai\n\n# Task\n\nfind the callers".to_string()]
    );
    let prompt = system_prompt(&served[0]);
    assert!(prompt.contains("# Subagent: task"), "{prompt}");
    assert!(prompt.contains("General worker."));
    // The project AGENTS.md is part of it, as for the main agent.
    assert!(prompt.contains("Begin AGENTS.md"), "AGENTS.md missing");
    // Never the task tool itself: no nesting.
    let mut tools = served[0].tools.clone();
    tools.sort();
    assert_eq!(tools, vec!["ls", "read", "todo_read", "todo_write"]);
    assert_eq!(served[0].reasoning_effort, None);
}

#[tokio::test]
async fn tools_are_the_agents_list_within_the_parents_tools() {
    let script = Script::new(vec![text("ok")]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "tools: read, find, ls\n", "Look.")],
        no_models(),
        &["read", "ls", "write"],
        ClaimManager::new(),
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "look"}))
            .await,
    );
    let mut tools = script.served()[0].tools.clone();
    tools.sort();
    // `find` is not given (the parent lacks it), `write` is not asked for.
    assert_eq!(tools, vec!["ls", "read"]);
}

#[tokio::test]
async fn shares_the_parents_tool_instances_except_the_file_tools() {
    let script = Script::new(vec![]);
    let all = ["read", "bash", "edit", "write", "find", "ls", "fetch"];
    let parent = Parent::new(&script, vec![], no_models(), &all, ClaimManager::new());
    parent.agent.attach_task_tools();
    let link = parent.task_tool().link().unwrap();
    let names: Vec<String> = link.builtin_tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, all);
    let toolset = task::subagent_tools(
        &def("d", "", "x"),
        &link,
        &Arc::new(TodoStorage::new()),
        &Arc::new(FsOperationLog::new()),
    );
    let mut fresh: Vec<String> = toolset.fresh.iter().map(|t| t.name()).collect();
    fresh.sort();
    assert_eq!(fresh, vec!["edit", "read", "write"]);
    for tool in &toolset.shared {
        let parents = parent
            .agent
            .tool_ctx
            .available_tools
            .iter()
            .find(|t| t.name() == tool.name())
            .unwrap();
        assert!(Arc::ptr_eq(parents, tool), "{} is not shared", tool.name());
    }
    let mut shared: Vec<String> = toolset.shared.iter().map(|t| t.name()).collect();
    shared.sort();
    assert_eq!(shared, vec!["bash", "fetch", "find", "ls"]);
}

#[tokio::test]
async fn the_subagent_has_its_own_operation_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "alpha\n").unwrap();
    let path = file.to_str().unwrap().to_string();
    let script = Script::new(vec![
        call(
            "edit",
            serde_json::json!({"files": [{"path": path, "edits": [{"old_string": "alpha", "new_string": "beta"}]}]}),
        ),
        text("done"),
    ]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read", "edit"],
        ClaimManager::with_sudo(),
    );
    // The parent read the file and has an edit waiting for verification.
    let parent_log = parent.agent.tool_ctx.fs_operation_log.clone();
    parent_log
        .log_operation(crate::tools::FsOperationType::Read, path.clone())
        .await;
    parent_log
        .log_operation(crate::tools::FsOperationType::Edit, path.clone())
        .await;
    let before = parent_log.get_all_operations().await.len();

    let out = output(
        &parent
            .spawn(serde_json::json!({"task": "edit a.txt"}))
            .await,
    );
    assert!(out.ends_with("done"), "{out}");
    // The parent's read does not count for the subagent.
    let results = tool_messages(&script.served()[1]);
    assert!(results[0].contains("must be read first"), "{results:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\n");
    // The subagent neither logged into nor drained the parent's log.
    assert_eq!(parent_log.get_all_operations().await.len(), before);
    assert_eq!(parent_log.drain_edited_files().await, vec![path]);
}

#[tokio::test]
async fn unknown_agent_is_an_error_naming_the_choices() {
    let script = Script::new(vec![]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "x"), def("scout", "", "y")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let err = error(
        &parent
            .spawn(serde_json::json!({"agent": "nope", "task": "t"}))
            .await,
    );
    assert_eq!(err, "unknown subagent 'nope'; available: scout, task");
    let err = error(&parent.spawn(serde_json::json!({"task": "  "})).await);
    assert!(err.contains("must not be empty"), "{err}");
    assert!(script.served().is_empty());
}

#[tokio::test]
async fn pinned_model_and_thinking_level_are_used() {
    let script = Script::new(vec![text("reviewed")]);
    let models = FakeModels(HashMap::from([(
        "openai/gpt-pinned",
        (script.client("pinned"), "gpt-pinned"),
    )]));
    let parent = Parent::new(
        &script,
        vec![def(
            "reviewer",
            "model: fast, openai/gpt-pinned\nthinking-level: high\n",
            "Review.",
        )],
        models,
        &["read"],
        ClaimManager::new(),
    );
    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "reviewer", "task": "review"}))
            .await,
    );
    // `fast` is not configured: the next selector is used.
    assert!(
        out.starts_with("[subagent reviewer \u{b7} pinned/gpt-pinned (pinned)]"),
        "{out}"
    );
    let served = script.served();
    assert_eq!(script.served_by(), vec!["pinned"]);
    assert_eq!(served[0].model, "gpt-pinned");
    assert_eq!(served[0].reasoning_effort, Some(ReasoningEffort::High));
}

#[tokio::test]
async fn a_subagent_without_thinking_level_does_not_inherit_session_effort() {
    let script = Script::new(vec![text("found 3 callers")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "General worker.")],
        no_models(),
        &["read", "ls"],
        ClaimManager::new(),
    );
    *parent.agent.reasoning_effort.write().await = Some(crate::tools::task::ThinkingLevel::High);
    output(
        &parent
            .spawn(serde_json::json!({"agent": "task", "task": "find the callers"}))
            .await,
    );
    let served = script.served();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].reasoning_effort, None);
}

#[tokio::test]
async fn unusable_pinned_models_are_an_error_not_a_fallback() {
    let script = Script::new(vec![text("should not run")]);
    let parent = Parent::new(
        &script,
        vec![def("reviewer", "model: fast, slow\n", "Review.")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let err = error(
        &parent
            .spawn(serde_json::json!({"agent": "reviewer", "task": "t"}))
            .await,
    );
    assert!(
        err.starts_with("none of the models pinned for subagent 'reviewer' can be used"),
        "{err}"
    );
    assert!(
        err.contains("fast: role \"fast\" is not configured"),
        "{err}"
    );
    assert!(
        script.served().is_empty(),
        "the parent model must not be used"
    );
}

fn write_call(path: &std::path::Path) -> openai_dive::v1::resources::chat::ChatMessage {
    call(
        "write",
        serde_json::json!({"files": [{"path": path.to_str().unwrap(), "content": "hi"}]}),
    )
}

fn tool_messages(served: &Served) -> Vec<String> {
    served
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::Tool {
                content: ChatMessageContent::Text(text),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn headless_parent_means_the_subagent_cannot_write() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("could not write")]);
    let mut claims = ClaimManager::new();
    claims.non_interactive();
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        claims,
    );
    // The refused write stops the subagent: an error, not a report of
    // work that was refused.
    let err = error(
        &parent
            .spawn(serde_json::json!({"task": "write a file"}))
            .await,
    );
    assert_eq!(
        err,
        "subagent 'task' stopped: a tool call it needed was denied \
         (this session is non-interactive; pass --yes to allow it)"
    );
    assert!(!target.exists(), "a headless subagent must not write");
}

#[tokio::test]
async fn sudo_parent_lets_the_subagent_write() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("wrote it")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::with_sudo(),
    );
    output(
        &parent
            .spawn(serde_json::json!({"task": "write a file"}))
            .await,
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "hi");
}

#[tokio::test]
async fn plan_mode_is_inherited() {
    let script = Script::new(vec![text("plan")]);
    let mut claims = ClaimManager::new();
    claims.plan_mode();
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        claims,
    );
    output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(system_prompt(&script.served()[0]).contains("## PLAN MODE"));
}

/// Interactive parent: the subagent's prompt reaches whoever answers the
/// parent's prompts, and the answer goes back to the subagent.
async fn forwarded_prompt(answer: PermissionResponse) -> (bool, String, ToolResult) {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let internal = parent.agent.tool_ctx.internal_tx.clone();
    let answerer = tokio::spawn(async move {
        loop {
            if let Ok(AgentEvent::PermissionRequired {
                request_id,
                request,
            }) = events.recv().await
            {
                internal
                    .send(InternalAgentEvent::PermissionResponseReceived {
                        request_id,
                        response: answer,
                    })
                    .unwrap();
                return request.operation;
            }
        }
    });
    let result = parent
        .spawn(serde_json::json!({"agent": "writer", "task": "write"}))
        .await;
    let operation = answerer.await.unwrap();
    (target.exists(), operation, result)
}

#[tokio::test]
async fn interactive_parent_answers_the_subagents_prompt_allow() {
    let (written, operation, result) = forwarded_prompt(PermissionResponse::Allow).await;
    assert!(operation.starts_with("subagent 'writer': "), "{operation}");
    assert!(written);
    assert!(output(&result).ends_with("done"));
}

#[tokio::test]
async fn interactive_parent_answers_the_subagents_prompt_deny() {
    let (written, _, result) = forwarded_prompt(PermissionResponse::Deny).await;
    assert!(!written);
    assert_eq!(
        error(&result),
        "subagent 'writer' stopped: a tool call it needed was denied"
    );
}

#[tokio::test]
async fn cancelling_the_call_stops_the_subagent() {
    let script = Script::with_replies(vec![Reply::Hold]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        parent.task_tool().execute(params, Some(token)),
    )
    .await
    .expect("cancel did not stop the subagent");
    assert_eq!(error(&result), "subagent 'task' was cancelled");
}

#[tokio::test]
async fn model_error_is_a_tool_error() {
    let script = Script::with_replies(vec![Reply::Fail("bad request")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let err = error(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(
        err.starts_with("subagent 'task' stopped on a model error"),
        "{err}"
    );
}

#[tokio::test]
async fn long_reports_are_truncated() {
    let long = "x".repeat(MAX_REPORT_CHARS + 500);
    let script = Script::new(vec![text(&long)]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    // The whole result fits the parent's tool-output limit, and uses it.
    let limit = task::output_limit_bytes(&parent.agent.tool_ctx.compaction_config);
    assert!(out.len() <= limit, "{} > {limit}", out.len());
    assert!(
        out.len() > limit - 64,
        "{} bytes of {limit} used",
        out.len()
    );
    let (_header, rest) = out.split_once("\n\n").unwrap();
    let (report, marker) = rest.split_once("\n\n[report truncated: ").unwrap();
    let kept: usize = marker.split(' ').next().unwrap().parse().unwrap();
    assert_eq!(
        marker,
        format!("{kept} of {} characters shown]", MAX_REPORT_CHARS + 500)
    );
    assert_eq!(report.chars().count(), kept);
    assert!(kept < MAX_REPORT_CHARS);
}

#[test]
fn truncation_respects_a_byte_limit_on_a_char_boundary() {
    // U+00E9 is two bytes: 5 bytes hold two of them, not two and a half.
    assert_eq!(
        task::truncate_report_within("\u{e9}\u{e9}\u{e9}", 10, 5),
        "\u{e9}\u{e9}\n\n[report truncated: 2 of 3 characters shown]"
    );
    assert_eq!(
        task::truncate_report_within("\u{e9}\u{e9}\u{e9}", 10, 6),
        "\u{e9}\u{e9}\u{e9}"
    );
}

#[tokio::test]
async fn a_long_single_line_report_survives_the_parents_compaction() {
    let long = "y".repeat(9_000);
    let script = Script::new(vec![text(&long)]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let result = parent.spawn(serde_json::json!({"task": "t"})).await;
    let out = output(&result);
    let config = &parent.agent.tool_ctx.compaction_config;
    assert!(config.enabled);
    // What the parent stores in its conversation.
    let stored =
        crate::runners::compacter::compact_tool_result("task", result.metadata(), &out, config);
    assert_eq!(stored, out);
    assert!(stored.contains(&"y".repeat(1_000)));
    assert!(stored.contains("[report truncated: "), "{stored}");
}

#[test]
fn truncation_counts_characters_not_bytes() {
    assert_eq!(task::truncate_report("h\u{e9}llo", 10), "h\u{e9}llo");
    assert!(task::truncate_report("\u{e9}\u{e9}\u{e9}", 2)
        .starts_with("\u{e9}\u{e9}\n\n[report truncated: 2 of 3"));
}

#[tokio::test]
async fn task_tool_without_a_running_agent_says_so() {
    let tool = TaskTool::with_catalog(SubagentCatalog::default(), Arc::new(no_models()));
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let err = error(&tool.execute(params, None).await);
    assert!(err.contains("not attached"), "{err}");
}

#[test]
fn description_lists_agents_and_schema_enumerates_them() {
    let tool = TaskTool::with_catalog(
        SubagentCatalog::from_definitions(vec![def("task", "", "x"), def("scout", "", "y")]),
        Arc::new(no_models()),
    );
    let description = shai_llm::ToolDescription::description(&tool);
    assert!(description.contains("\n- scout: scout agent"));
    assert!(description.contains("\n- task: task agent"));
    let schema = shai_llm::ToolDescription::parameters_schema(&tool);
    assert_eq!(
        schema["properties"]["agent"]["enum"],
        serde_json::json!(["scout", "task"])
    );
    assert_eq!(schema["required"], serde_json::json!(["task"]));
}

/// The whole path: the parent's model calls `task`, the subagent answers,
/// and the parent continues with the report in its conversation.
#[tokio::test]
async fn end_to_end_through_the_parent_loop() {
    let script = Script::new(vec![
        call(
            "task",
            serde_json::json!({"agent": "scout", "task": "where is main?"}),
        ),
        text("main is in shai-cli/src/main.rs"),
        text("The entry point is shai-cli/src/main.rs."),
    ]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "tools: read\n", "Look.")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let mut agent = parent.agent;
    agent.tool_ctx.trace.write().await.push(ChatMessage::User {
        content: ChatMessageContent::Text("where is main?".to_string()),
        name: None,
    });
    let result = tokio::time::timeout(Duration::from_secs(20), agent.run())
        .await
        .expect("parent did not finish")
        .expect("parent failed");
    let served = script.served();
    assert_eq!(served.len(), 3);
    assert!(served[0].tools.contains(&"task".to_string()));
    assert!(!served[1].tools.contains(&"task".to_string()));
    let tool_out = tool_messages(&served[2]);
    assert!(
        tool_out[0].contains("main is in shai-cli/src/main.rs"),
        "{tool_out:?}"
    );
    assert!(result.success);
}

#[test]
fn config_models_resolve_through_the_config() {
    let config: crate::config::config::ShaiConfig = serde_json::from_value(serde_json::json!({
        "providers": [{
            "provider": "openai",
            "env_vars": {"OPENAI_API_KEY": "test-key-not-real"},
            "model": "gpt-primary",
            "tool_method": "FunctionCall"
        }],
        "selected_provider": 0,
        "roles": {"fast": "openai/gpt-fast"}
    }))
    .unwrap();
    let models = ConfigModels::from_config(config);
    let (llm, model) = models.resolve("fast").unwrap();
    assert_eq!(
        (llm.provider_name(), model.as_str()),
        ("openai", "gpt-fast")
    );
    let (_, model) = models.resolve("openai/gpt-other").unwrap();
    assert_eq!(model, "gpt-other");
    assert!(models.resolve("missing").is_err());
}

#[test]
fn config_models_router_and_candidates_follow_the_roles() {
    let config = |roles: serde_json::Value| -> crate::config::config::ShaiConfig {
        serde_json::from_value(serde_json::json!({
            "providers": [{
                "provider": "openai",
                "env_vars": {"OPENAI_API_KEY": "test-key-not-real"},
                "model": "gpt-primary",
                "tool_method": "FunctionCall"
            }],
            "selected_provider": 0,
            "roles": roles
        }))
        .unwrap()
    };
    // The router is the `subagent-router` role; the others, and only the
    // others, are what it may choose from (the router never names itself).
    let models = ConfigModels::from_config(config(serde_json::json!({
        "subagent-router": "openai/gpt-router",
        "fast": "openai/gpt-fast",
        "big": "openai/gpt-big"
    })));
    assert_eq!(models.router().expect("router").1, "gpt-router");
    assert_eq!(models.candidates(), vec!["big", "fast"]);
    // No router role: nothing is asked, and the other roles stay candidates.
    let models = ConfigModels::from_config(config(serde_json::json!({
        "fast": "openai/gpt-fast"
    })));
    assert!(models.router().is_none());
    assert_eq!(models.candidates(), vec!["fast"]);
    // A router role that cannot be used (no such provider) is no router.
    let models = ConfigModels::from_config(config(serde_json::json!({
        "subagent-router": "anthropic/x",
        "fast": "openai/gpt-fast"
    })));
    assert!(models.router().is_none());
    // Only the router role: nothing to choose from.
    let models = ConfigModels::from_config(config(serde_json::json!({
        "subagent-router": "openai/gpt-router"
    })));
    assert!(models.candidates().is_empty());
    // A roles section that is not an object gives neither.
    let models = ConfigModels::from_config(config(serde_json::json!(["x"])));
    assert!(models.router().is_none());
    assert!(models.candidates().is_empty());
}

// ---- review follow-ups ----

use shai_llm::tool::LlmToolCall;
use shai_llm::ToolCallMethod;

#[tokio::test]
async fn tool_call_methods_keep_reasoning_effort() {
    for method in [
        ToolCallMethod::FunctionCall,
        ToolCallMethod::FunctionCallRequired,
        ToolCallMethod::StructuredOutput,
    ] {
        let script = Script::new(vec![text("ok")]);
        let client = script.client("scripted");
        let mut request = openai_dive::v1::resources::chat::ChatCompletionParameters {
            model: "m".to_string(),
            messages: vec![ChatMessage::System {
                content: ChatMessageContent::Text("sys".to_string()),
                name: None,
            }],
            ..Default::default()
        };
        request.reasoning_effort = Some(ReasoningEffort::Low);
        let _ = client.chat_with_tools(request, &Vec::new(), method).await;
        let served = script.served();
        assert_eq!(served.len(), 1, "{method:?}");
        assert_eq!(
            served[0].reasoning_effort,
            Some(ReasoningEffort::Low),
            "{method:?} dropped reasoning_effort"
        );
    }
}

async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached");
}

#[tokio::test]
async fn dropping_the_task_future_terminates_the_subagent() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let script = Script::with_replies(vec![Reply::HoldUntilDropped(dropped.clone())]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    {
        let call = parent.task_tool().execute(params, None);
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("the held subagent finished"),
            _ = async {
                wait_for(|| !script.served().is_empty()).await;
            } => {}
        }
        // `call` is dropped here, as when the parent's tool call is dropped.
    }
    wait_for(|| dropped.load(std::sync::atomic::Ordering::SeqCst)).await;
}

#[tokio::test]
async fn child_is_non_interactive_when_the_parent_has_no_event_channel() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("could not write")]);
    // Interactive claims, but nobody listens to the parent: no event channel.
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    assert!(parent.agent.tool_ctx.public_event_tx.is_none());
    let err = error(&parent.spawn(serde_json::json!({"task": "write"})).await);
    assert!(
        err.starts_with("subagent 'task' stopped: a tool call it needed was denied"),
        "{err}"
    );
    assert!(!target.exists());
}

#[tokio::test]
async fn missed_child_events_stop_the_subagent_instead_of_hanging() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    // The subagent asks to write; nobody answers its prompt.
    let script = Script::new(vec![write_call(&target), text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let _events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "writer", "task": "write"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, None);
    tokio::pin!(call);

    // Let the subagent start and raise its prompt.
    tokio::select! {
        _ = &mut call => panic!("finished before the flood"),
        _ = async {
            wait_for(|| {
                tool.last_child_events
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|tx| tx.receiver_count() > 0)
                    && script.served().len() == 1
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        } => {}
    }
    // Flood the subagent's event channel without letting the loop run, so
    // the loop's receiver falls behind and misses the oldest events,
    // including the permission prompt.
    {
        let guard = tool.last_child_events.lock().unwrap();
        let tx = guard.as_ref().unwrap();
        for _ in 0..1100 {
            let _ = tx.send(AgentEvent::ThinkingStart);
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the subagent hung after its events were missed");
    assert_eq!(
        error(&result),
        "subagent 'writer' was stopped: some of its events were missed, possibly a permission prompt"
    );
    assert!(!target.exists());
}

#[tokio::test]
async fn project_agent_model_is_ignored_and_parent_model_is_used() {
    let script = Script::new(vec![text("ok"), text("ok")]);
    let models = FakeModels(HashMap::from([(
        "other/pinned",
        (script.client("pinned"), "pinned"),
    )]));
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("p");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("helper.md"),
        "---\nname: helper\ndescription: helper agent\nmodel: other/pinned\n---\nBody\n",
    )
    .unwrap();
    let user = tmp.path().join("u");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("mine.md"),
        "---\nname: mine\ndescription: mine agent\nmodel: other/pinned\n---\nBody\n",
    )
    .unwrap();
    let catalog = SubagentCatalog::discover_in(Some(&project), Some(&user), &subagent_tool_names());
    let mut parent = Parent::new(&script, vec![], models, &["read"], ClaimManager::new());
    // Swap in the discovered catalog.
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(
        catalog,
        Arc::new(FakeModels(HashMap::from([(
            "other/pinned",
            (script.client("pinned"), "pinned"),
        )]))),
    ));

    let mut events = parent.agent.watch();
    output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "mine", "task": "t"}))
            .await,
    );
    assert_eq!(script.served_by(), vec!["parent", "pinned"]);

    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AgentEvent::SubagentsNotice { notice } = event {
            notices.push(notice);
        }
    }
    assert!(
        notices
            .iter()
            .any(|n| n.contains("project agent 'helper' loaded")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|n| n.contains("project agent 'helper' asked for model other/pinned; ignored")),
        "{notices:?}"
    );
    assert!(!notices.iter().any(|n| n.contains("'mine'")), "{notices:?}");
}

#[tokio::test]
async fn without_an_event_channel_notices_go_in_front_of_the_first_result() {
    let script = Script::new(vec![text("one"), text("two")]);
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("helper.md"),
        "---\nname: helper\ndescription: h\nmodel: other/x\n---\nBody\n",
    )
    .unwrap();
    let catalog = SubagentCatalog::discover_in(Some(tmp.path()), None, &subagent_tool_names());
    let mut parent = Parent::new(&script, vec![], no_models(), &["read"], ClaimManager::new());
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(catalog, Arc::new(no_models())));
    assert!(parent.agent.tool_ctx.public_event_tx.is_none());

    let first = output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    assert!(
        first.starts_with("subagents: project agent 'helper' loaded"),
        "{first}"
    );
    assert!(
        first.contains("asked for model other/x; ignored"),
        "{first}"
    );
    assert!(first.ends_with("one"), "{first}");

    let second = output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    assert!(!second.contains("subagents:"), "{second}");
}

// ---- review follow-ups, round 4 ----

/// Tool names a subagent gets from `subagent_tools`, in order.
fn toolset_names(def: &SubagentDefinition, link: &task::ParentLink) -> Vec<String> {
    let toolset = task::subagent_tools(
        def,
        link,
        &Arc::new(TodoStorage::new()),
        &Arc::new(FsOperationLog::new()),
    );
    toolset
        .fresh
        .iter()
        .map(|t| t.name())
        .chain(toolset.shared.iter().map(|t| t.name()))
        .collect()
}

#[tokio::test]
async fn the_skills_selector_gives_the_skill_tool() {
    let script = Script::new(vec![]);
    let parent = Parent::new(
        &script,
        vec![],
        no_models(),
        &["read", "skills"],
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let link = parent.task_tool().link().unwrap();
    // Asked for by name.
    let names = toolset_names(&def("s", "tools: [skills]\n", "x"), &link);
    assert_eq!(names, vec!["skill"]);
    // In the default set.
    let mut names = toolset_names(&def("d", "", "x"), &link);
    names.sort();
    assert_eq!(names, vec!["read", "skill"]);
}

#[tokio::test]
async fn a_repeated_tool_is_given_once() {
    let script = Script::new(vec![text("ok")]);
    let parent = Parent::new(
        &script,
        vec![def("dup", "tools: [read, read, ls, read]\n", "x")],
        no_models(),
        &["read", "ls"],
        ClaimManager::new(),
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "dup", "task": "t"}))
            .await,
    );
    let mut offered = script.served()[0].tools.clone();
    offered.sort();
    assert_eq!(offered, vec!["ls", "read"]);

    // Structured output builds one `oneOf` entry per tool: no duplicates.
    let link = parent.task_tool().link().unwrap();
    let toolset = task::subagent_tools(
        &def("dup", "tools: [read, read]\n", "x"),
        &link,
        &Arc::new(TodoStorage::new()),
        &Arc::new(FsOperationLog::new()),
    );
    let tools: crate::tools::types::AnyToolBox = toolset
        .fresh
        .into_iter()
        .map(Arc::from)
        .chain(toolset.shared)
        .collect();
    let toolbox = crate::tools::types::IntoToolBox::into_toolbox(tools);
    use shai_llm::tool::StructuredOutputBuilder;
    let request = openai_dive::v1::resources::chat::ChatCompletionParametersBuilder::default()
        .model("m")
        .messages(Vec::<ChatMessage>::new())
        .with_structured_output(&toolbox)
        .build()
        .unwrap();
    let request = serde_json::to_value(&request).unwrap();
    let one_of = find_key(&request, "oneOf").expect("no oneOf in the schema");
    let entries = one_of.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{one_of}");
    let mut unique: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
    unique.dedup();
    assert_eq!(unique.len(), entries.len());

    // A single tool and an empty list are unchanged.
    assert_eq!(
        toolset_names(&def("one", "tools: [read]\n", "x"), &link),
        vec!["read"]
    );
    assert!(toolset_names(&def("none", "tools: []\n", "x"), &link).is_empty());
}

fn find_key<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find_key(v, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|v| find_key(v, key)),
        _ => None,
    }
}

#[tokio::test]
async fn no_skill_tool_when_the_parent_lacks_it() {
    let script = Script::new(vec![]);
    let parent = Parent::new(&script, vec![], no_models(), &["read"], ClaimManager::new());
    parent.agent.attach_task_tools();
    let link = parent.task_tool().link().unwrap();
    assert!(toolset_names(&def("s", "tools: [skills]\n", "x"), &link).is_empty());
    assert_eq!(toolset_names(&def("d", "", "x"), &link), vec!["read"]);
}

#[tokio::test]
async fn read_twice_gives_exactly_one_read() {
    let script = Script::new(vec![]);
    let parent = Parent::new(&script, vec![], no_models(), &["read"], ClaimManager::new());
    parent.agent.attach_task_tools();
    let link = parent.task_tool().link().unwrap();
    assert_eq!(
        toolset_names(&def("dup", "tools: [read, read]\n", "x"), &link),
        vec!["read"]
    );
}

#[test]
fn a_shared_task_tool_is_refused() {
    let shared: Arc<dyn AnyTool> = Arc::new(TaskTool::with_catalog(
        SubagentCatalog::default(),
        Arc::new(no_models()),
    ));
    let script = Script::new(vec![]);
    let agent = AgentBuilder::with_brain(Box::new(CoderBrain::new(
        script.client("parent"),
        "parent-model".to_string(),
    )))
    .tools(vec![builtin("read")])
    .shared_tools(vec![shared, Arc::from(builtin("ls"))])
    .build();
    let names: Vec<String> = agent
        .tool_ctx
        .available_tools
        .iter()
        .map(|t| t.name())
        .collect();
    assert_eq!(names, vec!["read", "ls"]);
    assert!(!agent
        .tool_ctx
        .available_tools
        .iter()
        .any(|t| t.as_any().downcast_ref::<TaskTool>().is_some()));
}

#[tokio::test]
async fn narration_next_to_a_denied_call_is_not_a_report() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let mut narrated = write_call(&target);
    if let ChatMessage::Assistant { content, .. } = &mut narrated {
        *content = Some(ChatMessageContent::Text(
            "I will write the file now.".to_string(),
        ));
    }
    let script = Script::new(vec![narrated, text("should not run")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let internal = parent.agent.tool_ctx.internal_tx.clone();
    let mut answerer = tokio::spawn(async move {
        loop {
            if let Ok(AgentEvent::PermissionRequired { request_id, .. }) = events.recv().await {
                internal
                    .send(InternalAgentEvent::PermissionResponseReceived {
                        request_id,
                        response: PermissionResponse::Deny,
                    })
                    .unwrap();
                return;
            }
        }
    });
    let result = parent
        .spawn(serde_json::json!({"agent": "writer", "task": "write"}))
        .await;
    // The prompt must have been raised; do not wait forever if it was not,
    // and do not leave the listener running if it was not.
    let answered = tokio::time::timeout(Duration::from_secs(5), &mut answerer).await;
    if answered.is_err() {
        answerer.abort();
    }
    assert!(
        matches!(answered, Ok(Ok(()))),
        "the subagent's prompt never reached the parent; result: {result:?}"
    );
    assert!(!target.exists());
    assert_eq!(
        error(&result),
        "subagent 'writer' stopped: a tool call it needed was denied"
    );
}

#[test]
fn only_a_final_reply_is_a_report() {
    let narrated = {
        let mut m = call("read", serde_json::json!({"files": []}));
        if let ChatMessage::Assistant { content, .. } = &mut m {
            *content = Some(ChatMessageContent::Text("looking".to_string()));
        }
        m
    };
    assert_eq!(task::last_report(std::slice::from_ref(&narrated)), None);
    assert_eq!(
        task::last_report(&[narrated, text("the answer")]),
        Some("the answer".to_string())
    );
    assert_eq!(
        task::last_report(&[text("earlier"), call("read", serde_json::json!({}))]),
        None
    );
}

/// A parent with no event channel over a catalog discovered from a project
/// folder holding `helper.md` (so there are notices) and a user folder
/// holding `pinned.md`, whose model cannot be resolved.
fn parent_with_project_notices(script: &Script, tmp: &tempfile::TempDir) -> Parent {
    let project = tmp.path().join("p");
    let user = tmp.path().join("u");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        project.join("helper.md"),
        "---\nname: helper\ndescription: h\n---\nBody\n",
    )
    .unwrap();
    std::fs::write(
        user.join("pinned.md"),
        "---\nname: pinned\ndescription: p\nmodel: fast\n---\nBody\n",
    )
    .unwrap();
    let catalog = SubagentCatalog::discover_in(Some(&project), Some(&user), &subagent_tool_names());
    let mut parent = Parent::new(script, vec![], no_models(), &["read"], ClaimManager::new());
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(catalog, Arc::new(no_models())));
    parent
}

#[tokio::test]
async fn early_errors_carry_the_notices_on_the_first_call_only() {
    let notice = "subagents: project agent 'helper' loaded";
    let calls = [
        serde_json::json!({"agent": "nope", "task": "t"}),
        serde_json::json!({"agent": "helper", "task": "  "}),
        serde_json::json!({"agent": "pinned", "task": "t"}),
    ];
    for first in 0..calls.len() {
        let script = Script::new(vec![]);
        let tmp = tempfile::TempDir::new().unwrap();
        let parent = parent_with_project_notices(&script, &tmp);
        for (i, params) in calls
            .iter()
            .cycle()
            .skip(first)
            .take(calls.len())
            .enumerate()
        {
            let err = error(&parent.spawn(params.clone()).await);
            if i == 0 {
                assert!(err.starts_with(notice), "{params}: {err}");
            } else {
                assert!(!err.contains("subagents:"), "{params}: {err}");
            }
        }
        assert!(script.served().is_empty());
    }
}

#[tokio::test]
async fn a_broken_override_is_explained_when_the_bundled_agent_runs() {
    let script = Script::new(vec![text("done")]);
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("task.md"), "---\nname: task\n---\nBody\n").unwrap();
    let catalog = SubagentCatalog::discover_in(Some(tmp.path()), None, &subagent_tool_names());
    let mut parent = Parent::new(&script, vec![], no_models(), &["read"], ClaimManager::new());
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(catalog, Arc::new(no_models())));
    let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(
        out.starts_with("[note: a file for 'task' was skipped: "),
        "{out}"
    );
    assert!(out.contains("'description' is required"), "{out}");
    assert!(out.contains("[subagent task \u{b7} "), "{out}");
    assert!(out.ends_with("done"), "{out}");
}

#[tokio::test]
async fn the_parent_rereads_a_file_a_subagent_edited() {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "alpha\n").unwrap();
    let path = file.to_str().unwrap().to_string();
    let read = || call("read", serde_json::json!({"files": [{"path": path}]}));
    let script = Script::new(vec![
        read(),
        call("task", serde_json::json!({"task": "change alpha to beta"})),
        read(),
        call(
            "edit",
            serde_json::json!({"files": [{"path": path, "edits": [{"old_string": "alpha", "new_string": "beta"}]}]}),
        ),
        text("edited"),
        read(),
        text("done"),
    ]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read", "edit"],
        ClaimManager::with_sudo(),
    );
    let mut agent = parent.agent;
    agent.tool_ctx.trace.write().await.push(ChatMessage::User {
        content: ChatMessageContent::Text("go".to_string()),
        name: None,
    });
    tokio::time::timeout(Duration::from_secs(20), agent.run())
        .await
        .expect("parent did not finish")
        .expect("parent failed");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "beta\n");
    let served = script.served();
    assert_eq!(script.remaining(), 0, "{:?}", script.served_by());
    let results = tool_messages(served.last().unwrap());
    let reread = results.last().unwrap();
    assert!(reread.contains("beta"), "{reread}");
    assert!(!reread.contains("alpha"), "{reread}");
}

#[tokio::test]
async fn a_method_switch_reaches_the_task_tool() {
    let script = Script::new(vec![]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let task: Arc<dyn AnyTool> = parent
        .agent
        .tool_ctx
        .available_tools
        .iter()
        .find(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap()
        .clone();
    let method = |task: &Arc<dyn AnyTool>| {
        task.as_any()
            .downcast_ref::<TaskTool>()
            .unwrap()
            .link()
            .unwrap()
            .method
    };
    assert!(matches!(method(&task), ToolCallMethod::FunctionCall));

    let mut agent = parent.agent;
    let controller = agent.controller();
    let run = tokio::spawn(async move { agent.run().await });
    let switched = tokio::time::timeout(
        Duration::from_secs(10),
        controller.set_method(Some(ToolCallMethod::StructuredOutput)),
    )
    .await
    .expect("switch timed out")
    .unwrap();
    assert!(matches!(switched, ToolCallMethod::StructuredOutput));
    assert!(matches!(method(&task), ToolCallMethod::StructuredOutput));
    let _ = controller.terminate().await;
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

#[tokio::test]
async fn a_prompt_nobody_can_see_is_denied_at_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    // The event channel exists, but its only receiver is gone.
    drop(parent.agent.watch());
    assert!(parent.agent.tool_ctx.public_event_tx.is_some());
    // A regression would leave the subagent waiting for an answer: fail
    // fast instead of stalling the suite.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        parent.spawn(serde_json::json!({"agent": "writer", "task": "write"})),
    )
    .await
    .expect("the subagent waited for an answer to a prompt nobody saw");
    assert_eq!(
        error(&result),
        "subagent 'writer' stopped: a tool call it needed was denied"
    );
    assert!(!target.exists());
}

#[tokio::test]
async fn an_approval_after_missed_events_does_not_run_the_tool() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let internal = parent.agent.tool_ctx.internal_tx.clone();
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "writer", "task": "write"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, None);
    tokio::pin!(call);

    // The prompt reaches the parent's listener, which holds its answer.
    let request_id = tokio::select! {
        _ = &mut call => panic!("finished before the prompt"),
        id = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(AgentEvent::PermissionRequired { request_id, .. }) =
                        events.recv().await
                    {
                        break request_id;
                    }
                }
            })
            .await
            .expect("the subagent's prompt did not reach the parent")
        } => id,
    };
    // What the subagent is told from now on.
    let mut answers = tool
        .last_child_internal
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .subscribe();
    // Flood the subagent's channel so the follower misses events.
    {
        let guard = tool.last_child_events.lock().unwrap();
        let tx = guard.as_ref().unwrap();
        for _ in 0..1100 {
            let _ = tx.send(AgentEvent::ThinkingStart);
        }
    }
    // Let the follower see the lag, then approve the old prompt.
    let early = tokio::select! {
        result = &mut call => Some(result),
        _ = tokio::time::sleep(Duration::from_millis(100)) => None,
    };
    let _ = internal.send(InternalAgentEvent::PermissionResponseReceived {
        request_id: request_id.clone(),
        response: PermissionResponse::Allow,
    });
    let result = match early {
        Some(result) => result,
        None => tokio::time::timeout(Duration::from_secs(10), &mut call)
            .await
            .expect("the subagent hung after its events were missed"),
    };
    assert_eq!(
        error(&result),
        "subagent 'writer' was stopped: some of its events were missed, possibly a permission prompt"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!target.exists(), "an approval after the lag ran the tool");
    // The pending prompt was denied, and the approval never passed on.
    assert_eq!(
        answers_for(&mut answers, &request_id),
        vec![PermissionResponse::Forbidden]
    );
}

/// The answers the subagent was given for `request_id`, in order.
fn answers_for(
    rx: &mut tokio::sync::broadcast::Receiver<InternalAgentEvent>,
    request_id: &str,
) -> Vec<PermissionResponse> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let InternalAgentEvent::PermissionResponseReceived {
            request_id: id,
            response,
        } = event
        {
            if id == request_id {
                out.push(response);
            }
        }
    }
    out
}

#[test]
fn a_lag_after_the_end_counts_as_missed_events() {
    let (tx, mut rx) = tokio::sync::broadcast::channel::<AgentEvent>(4);
    for _ in 0..10 {
        let _ = tx.send(AgentEvent::ThinkingStart);
    }
    let (mut model_error, mut denied, mut headless, mut lagged) = (None, false, false, false);
    task::drain_trailing_events(
        &mut rx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut lagged,
    );
    assert!(lagged);
    assert!(model_error.is_none() && !denied);

    // No lag: nothing set.
    let (tx, mut rx) = tokio::sync::broadcast::channel::<AgentEvent>(4);
    let _ = tx.send(AgentEvent::ThinkingStart);
    let mut lagged = false;
    task::drain_trailing_events(
        &mut rx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut lagged,
    );
    assert!(!lagged);
}

// ---- review follow-ups, round 5 ----

#[tokio::test]
async fn the_read_cache_is_cleared_before_the_result_returns() {
    let script = Script::new(vec![text("done")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let cache = parent.agent.tool_ctx.tool_cache.read_cache.clone();
    let generation = parent.agent.tool_ctx.tool_cache.read_generation.clone();
    cache
        .write()
        .await
        .push(("a.txt:0:0:false".to_string(), "alpha".to_string()));
    let before = generation.load(std::sync::atomic::Ordering::SeqCst);
    // A reader holds the cache while the subagent ends, so it cannot be
    // cleared at once: the result must wait for the clear, not leave it to
    // a task that runs later.
    let held = cache.clone().read_owned().await;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
    });
    let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(out.ends_with("done"), "{out}");
    // No yield between the result and these checks.
    assert!(cache.try_read().unwrap().is_empty());
    // A parent read that overlapped the subagent cannot store its result.
    assert_ne!(generation.load(std::sync::atomic::Ordering::SeqCst), before);
    release.await.unwrap();
}

#[test]
fn the_prompt_gate_fails_closed_after_a_lag() {
    let mut gate = task::PromptGate::new(true);
    assert!(gate.may_forward() && gate.takes_answers());
    gate.forwarded("a");
    gate.forwarded("b");
    gate.forwarded("c");
    // An answer goes through once, for a prompt that was shown.
    assert!(gate.answer("a"));
    assert!(!gate.answer("a"));
    assert!(!gate.answer("never-shown"));
    gate.withdraw("c");
    // The first lag hands back the prompts still waiting, to deny them.
    assert_eq!(gate.lag(), Some(vec!["b".to_string()]));
    assert!(gate.lagged());
    assert_eq!(gate.lag(), None);
    // From then on nothing is forwarded and no answer passes.
    assert!(!gate.may_forward());
    assert!(!gate.takes_answers());
    assert!(!gate.answer("b"));
    gate.forwarded("d");
    assert!(!gate.answer("d"));
    assert_eq!(gate.lag(), None);

    // A gate that does not forward takes no prompt and no answer.
    let mut off = task::PromptGate::new(false);
    assert!(!off.may_forward() && !off.takes_answers());
    off.forwarded("x");
    assert!(!off.answer("x"));
    assert_eq!(off.lag(), Some(vec![]));
}

#[tokio::test]
async fn an_approval_queued_with_a_lag_is_never_delivered() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let script = Script::new(vec![write_call(&target), text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let internal = parent.agent.tool_ctx.internal_tx.clone();
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "writer", "task": "write"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, None);
    tokio::pin!(call);
    let request_id = tokio::select! {
        _ = &mut call => panic!("finished before the prompt"),
        id = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(AgentEvent::PermissionRequired { request_id, .. }) =
                        events.recv().await
                    {
                        break request_id;
                    }
                }
            })
            .await
            .expect("the subagent's prompt did not reach the parent")
        } => id,
    };
    let mut answers = tool
        .last_child_internal
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .subscribe();
    // Without letting the follower run: the subagent's events overflow and
    // an approval is queued. Both are ready when the follower next runs.
    {
        let guard = tool.last_child_events.lock().unwrap();
        let tx = guard.as_ref().unwrap();
        for _ in 0..1100 {
            let _ = tx.send(AgentEvent::ThinkingStart);
        }
    }
    internal
        .send(InternalAgentEvent::PermissionResponseReceived {
            request_id: request_id.clone(),
            response: PermissionResponse::Allow,
        })
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the subagent hung after its events were missed");
    assert_eq!(
        error(&result),
        "subagent 'writer' was stopped: some of its events were missed, possibly a permission prompt"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!target.exists(), "the queued approval ran the tool");
    assert_eq!(
        answers_for(&mut answers, &request_id),
        vec![PermissionResponse::Forbidden]
    );
}

#[tokio::test]
async fn missed_events_before_the_first_prompt_mean_it_is_never_shown() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let go = Arc::new(tokio::sync::Notify::new());
    let script = Script::with_replies(vec![
        Reply::After(go.clone(), Box::new(write_call(&target))),
        Reply::from(text("done")),
    ]);
    let mut parent = Parent::new(
        &script,
        vec![def("writer", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "writer", "task": "write"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, None);
    tokio::pin!(call);
    // The subagent is waiting for its model; the follower is listening.
    tokio::select! {
        _ = &mut call => panic!("finished before the flood"),
        _ = wait_for(|| {
            tool.last_child_events
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|tx| tx.receiver_count() > 0)
                && script.served().len() == 1
        }) => {}
    }
    {
        let guard = tool.last_child_events.lock().unwrap();
        let tx = guard.as_ref().unwrap();
        for _ in 0..1100 {
            let _ = tx.send(AgentEvent::ThinkingStart);
        }
    }
    // Only now does the model ask to write.
    go.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the subagent hung after its events were missed");
    assert_eq!(
        error(&result),
        "subagent 'writer' was stopped: some of its events were missed, possibly a permission prompt"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!target.exists());
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, AgentEvent::PermissionRequired { .. }),
            "a prompt was shown after events were missed"
        );
    }
}

#[tokio::test]
async fn a_short_report_is_whole_under_a_small_output_limit() {
    let report = "r".repeat(30);
    let script = Script::new(vec![text(&report)]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 512;
    let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(out.ends_with(&format!("\n\n{report}")), "{out}");
    assert!(!out.contains("[report truncated"), "{out}");
    assert!(out.len() <= 512);

    // A long one is cut to fit, note included.
    let script = Script::new(vec![text(&"z".repeat(2_000))]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 512;
    let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert!(out.len() <= 512, "{}", out.len());
    assert!(out.ends_with(" of 2000 characters shown]"), "{out}");
}

#[tokio::test]
async fn notices_and_report_together_fit_the_output_limit() {
    // Many project agents: their notices alone exceed the limit.
    let tmp = tempfile::TempDir::new().unwrap();
    for i in 0..80 {
        std::fs::write(
            tmp.path().join(format!("helper{i:02}.md")),
            format!("---\nname: helper{i:02}\ndescription: h\nmodel: other/x\n---\nBody\n"),
        )
        .unwrap();
    }
    let catalog = SubagentCatalog::discover_in(Some(tmp.path()), None, &subagent_tool_names());
    assert!(catalog.notices().join("\n").len() > 8_000);
    let script = Script::new(vec![text(&"y".repeat(9_000))]);
    let mut parent = Parent::new(&script, vec![], no_models(), &["read"], ClaimManager::new());
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(catalog, Arc::new(no_models())));
    assert!(parent.agent.tool_ctx.public_event_tx.is_none());
    let result = parent
        .spawn(serde_json::json!({"agent": "helper00", "task": "t"}))
        .await;
    let out = output(&result);
    let config = &parent.agent.tool_ctx.compaction_config;
    let limit = task::output_limit_bytes(config);
    assert!(out.len() <= limit, "{} > {limit}", out.len());
    assert!(
        out.starts_with("subagents: project agent 'helper00' loaded"),
        "{out}"
    );
    assert!(
        out.contains(" more notices not shown]\n\n[subagent helper00"),
        "{out}"
    );
    assert!(out.ends_with(" of 9000 characters shown]"), "{out}");
    // The parent stores it as is: nothing is dropped by its compaction.
    let stored =
        crate::runners::compacter::compact_tool_result("task", result.metadata(), &out, config);
    assert_eq!(stored, out);
}

#[test]
fn notice_lines_are_capped_on_whole_lines() {
    let lines: Vec<String> = (0..5).map(|i| format!("notice line {i}")).collect();
    assert_eq!(task::cap_lines(&lines, 69), lines.join("\n"));
    let capped = task::cap_lines(&lines, 60);
    assert!(capped.len() <= 60, "{capped}");
    assert_eq!(
        capped,
        "notice line 0\nnotice line 1\n[3 more notices not shown]"
    );
}

#[test]
fn a_fitted_report_never_exceeds_its_room() {
    for room in 0..=200 {
        for len in [0, 1, 5, 29, 30, 59, 60, 61, 100, 200, 1_000] {
            for ch in ["\u{e9}", "x", "\u{65e5}"] {
                let report = ch.repeat(len);
                let fitted = task::fit_report(&report, MAX_REPORT_CHARS, room);
                if report.len() <= room {
                    assert_eq!(fitted, report);
                } else {
                    // Cut: always within the room, on a character boundary
                    // (it is a String), with a note only where one fits.
                    assert!(
                        fitted.len() <= room,
                        "room {room}, {len} x {ch:?}: {} bytes",
                        fitted.len()
                    );
                    // And it keeps the start of the report: what is lost
                    // is only the note's share and less than one character.
                    let width = ch.len();
                    let head = fitted
                        .chars()
                        .take_while(|c| *c == ch.chars().next().unwrap());
                    let head_bytes = head.count() * width;
                    assert!(report.starts_with(&fitted[..head_bytes]));
                    let full =
                        format!("\n\n[report truncated: {len} of {len} characters shown]").len();
                    let overhead = if room > full {
                        full
                    } else if room > "\n\n[truncated]".len() {
                        "\n\n[truncated]".len()
                    } else {
                        0
                    };
                    assert!(
                        head_bytes + overhead + width > room,
                        "room {room}, {len} x {ch:?}: only {head_bytes} bytes of the report kept"
                    );
                    if overhead > 0 {
                        assert!(
                            fitted.ends_with("shown]") || fitted.ends_with("[truncated]"),
                            "room {room}, {len} x {ch:?}: no note: {fitted:?}"
                        );
                    }
                }
            }
        }
    }
    // The full note when it fits, a short one, then none.
    let long = "q".repeat(500);
    assert!(task::fit_report(&long, MAX_REPORT_CHARS, 200).ends_with(" of 500 characters shown]"));
    assert!(task::fit_report(&long, MAX_REPORT_CHARS, 30).ends_with("\n\n[truncated]"));
    assert_eq!(
        task::fit_report(&long, MAX_REPORT_CHARS, 10),
        "q".repeat(10)
    );
    assert_eq!(task::fit_report(&long, MAX_REPORT_CHARS, 0), "");
}

#[test]
fn notice_lines_are_capped_within_the_budget() {
    let lines: Vec<String> = (0..5).map(|i| format!("notice line {i}")).collect();
    for budget in 0..=120 {
        let capped = task::cap_lines(&lines, budget);
        assert!(capped.len() <= budget, "budget {budget}: {capped:?}");
    }
    // Nothing fits: nothing is emitted, not even the marker.
    assert_eq!(task::cap_lines(&lines, 12), "");
    // The marker alone, when no line fits next to it.
    assert_eq!(task::cap_lines(&lines, 28), "[5 more notices not shown]");
    assert_eq!(task::cap_lines(&lines, 26), "[5 more notices not shown]");
    // Whole lines alone when the marker cannot fit with them.
    assert_eq!(task::cap_lines(&lines, 25), "notice line 0");
}

fn report_outcome(report: &str) -> task::Outcome {
    task::Outcome::Report {
        header: "[subagent task \u{b7} m (parent)]\n\n".to_string(),
        report: report.to_string(),
        metadata: HashMap::new(),
    }
}

#[test]
fn the_whole_result_never_exceeds_the_limit_however_small() {
    let notices: Vec<String> = (0..6)
        .map(|i| format!("subagents: project agent 'helper{i}' loaded from /a/b/c"))
        .collect();
    let note = "[note: a file for 'task' was skipped: /p/task.md: 'description' is required]";
    for limit in (0..=400).chain([1_000, 8_000]) {
        for report in ["", "ok", &"r".repeat(100), &"\u{e9}".repeat(3_000)] {
            for with_notices in [false, true] {
                let notices = if with_notices { &notices[..] } else { &[] };
                let (result, delivered) =
                    task::finish(report_outcome(report), note, notices, limit);
                let out = output(&result);
                assert!(
                    out.len() <= limit,
                    "limit {limit}, report {} bytes: {} bytes",
                    report.len(),
                    out.len()
                );
                // Nothing claimed is lost without saying so.
                if !with_notices {
                    assert!(delivered);
                }
                // Errors are bounded too.
                let (result, _) =
                    task::finish(task::Outcome::Error("e".repeat(500)), note, notices, limit);
                // A plain result only when no error text fits after the
                // display prefix; above that, always an error.
                let display_prefix = ToolResult::error(String::new()).to_string().len();
                let text = match &result {
                    ToolResult::Success { output, .. } if limit <= display_prefix => output.clone(),
                    ToolResult::Error { .. } if limit > display_prefix => error(&result),
                    other => panic!("limit {limit}: unexpected {other:?}"),
                };
                assert!(text.len() <= limit, "limit {limit}");
                // And what reaches the model, prefix included.
                assert!(result.to_string().len() <= limit, "limit {limit}: {result}");
            }
        }
    }
    // With room, nothing is dropped.
    let (result, delivered) = task::finish(report_outcome("done"), note, &notices, 8_000);
    let out = output(&result);
    assert!(delivered);
    assert!(
        out.starts_with("subagents: project agent 'helper0'"),
        "{out}"
    );
    assert!(out.contains(note));
    assert!(out.ends_with("\n\ndone"));
    // Short of room, the notices go first, and stay unclaimed.
    let (result, delivered) = task::finish(report_outcome(&"r".repeat(200)), note, &notices, 200);
    let out = output(&result);
    assert!(!delivered);
    assert!(
        out.len() <= 200 && out.contains(note) && out.contains("[subagent task"),
        "{out}"
    );
}

#[tokio::test]
async fn an_absurdly_small_output_limit_still_bounds_the_result() {
    for limit in [0usize, 1, 5, 47, 48, 100] {
        let script = Script::new(vec![text(&"w".repeat(500))]);
        let mut parent = Parent::new(
            &script,
            vec![def("task", "", "w")],
            no_models(),
            &["read"],
            ClaimManager::new(),
        );
        parent.agent.tool_ctx.compaction_config.max_output_chars = limit;
        let out = output(&parent.spawn(serde_json::json!({"task": "t"})).await);
        assert!(
            out.len() <= limit,
            "limit {limit}: {} bytes: {out:?}",
            out.len()
        );
    }
}

#[test]
fn a_problem_is_found_by_its_declared_name_before_a_file_name() {
    let tmp = tempfile::TempDir::new().unwrap();
    // helper.md declares `reviewer`; z.md declares `helper`.
    std::fs::write(tmp.path().join("helper.md"), "---\nname: reviewer\n---\nB").unwrap();
    std::fs::write(tmp.path().join("z.md"), "---\nname: helper\n---\nB").unwrap();
    let catalog = SubagentCatalog::discover_in(Some(tmp.path()), None, &subagent_tool_names());
    let for_helper = catalog.problem_for("helper").unwrap();
    assert!(for_helper.contains("z.md"), "{for_helper}");
    let for_reviewer = catalog.problem_for("reviewer").unwrap();
    assert!(for_reviewer.contains("helper.md"), "{for_reviewer}");
    // A file whose declared name differs from its stem is still found by the stem.
    assert!(catalog.problem_for("z").unwrap().contains("z.md"));
}

/// A catalog with a broken project `pinned.md` over a user `pinned.md` whose
/// pinned model cannot be resolved, and a parent that uses it.
fn parent_with_a_broken_override(script: &Script, tmp: &tempfile::TempDir) -> Parent {
    let project = tmp.path().join("p");
    let user = tmp.path().join("u");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(project.join("pinned.md"), "---\nname: pinned\n---\nBody\n").unwrap();
    std::fs::write(
        user.join("pinned.md"),
        "---\nname: pinned\ndescription: p\nmodel: fast\n---\nBody\n",
    )
    .unwrap();
    let catalog = SubagentCatalog::discover_in(Some(&project), Some(&user), &subagent_tool_names());
    let mut parent = Parent::new(script, vec![], no_models(), &["read"], ClaimManager::new());
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(catalog, Arc::new(no_models())));
    parent
}

#[tokio::test]
async fn the_skip_note_is_on_a_fallback_error_too() {
    let script = Script::new(vec![]);
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = parent_with_a_broken_override(&script, &tmp);
    let err = error(
        &parent
            .spawn(serde_json::json!({"agent": "pinned", "task": "t"}))
            .await,
    );
    assert!(
        err.starts_with("[note: a file for 'pinned' was skipped: "),
        "{err}"
    );
    assert!(err.contains("'description' is required"), "{err}");
    assert!(
        err.contains("fast"),
        "the model error follows the note: {err}"
    );
    assert!(script.served().is_empty());
}

#[tokio::test]
async fn a_cancelled_first_call_leaves_the_notices_for_the_next() {
    let script = Script::with_replies(vec![Reply::Hold]);
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = parent_with_project_notices(&script, &tmp);
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "helper", "task": "t"})).unwrap();
    {
        let call = parent.task_tool().execute(params, None);
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("the held subagent finished"),
            _ = wait_for(|| !script.served().is_empty()) => {}
        }
        // Dropped here, as when the parent's tool call is dropped.
    }
    let err = error(
        &parent
            .spawn(serde_json::json!({"agent": "nope", "task": "t"}))
            .await,
    );
    assert!(
        err.starts_with("subagents: project agent 'helper' loaded"),
        "{err}"
    );
    // And only once.
    let again = error(
        &parent
            .spawn(serde_json::json!({"agent": "nope", "task": "t"}))
            .await,
    );
    assert!(!again.contains("subagents:"), "{again}");
}

#[tokio::test]
async fn notices_that_did_not_fit_stay_for_a_call_with_room() {
    let script = Script::new(vec![text("a"), text("b")]);
    let tmp = tempfile::TempDir::new().unwrap();
    let mut parent = parent_with_project_notices(&script, &tmp);
    parent.agent.tool_ctx.compaction_config.max_output_chars = 12;
    let small = output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    assert!(
        small.len() <= 12 && !small.contains("subagents:"),
        "{small}"
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 8_000;
    let roomy = output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    assert!(
        roomy.starts_with("subagents: project agent 'helper' loaded"),
        "{roomy}"
    );
}

#[tokio::test]
async fn a_prompt_after_the_gate_closed_is_denied_and_not_forwarded() {
    let script = Script::new(vec![]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut parent_events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let link = parent.task_tool().link().unwrap();
    let controller = parent.agent.controller();
    let (child_tx, mut child_rx) = tokio::sync::broadcast::channel(16);
    let definition = def("task", "", "w");
    let mut gate = task::PromptGate::new(true);
    gate.lag();
    let request = crate::agent::events::PermissionRequest {
        tool_name: "write".to_string(),
        operation: "write a file".to_string(),
        call: crate::tools::ToolCall {
            tool_call_id: "c1".to_string(),
            tool_name: "write".to_string(),
            parameters: serde_json::json!({}),
        },
        preview: None,
    };
    let (mut model_error, mut denied, mut headless, mut released) = (None, false, false, false);
    task::handle_event(
        AgentEvent::PermissionRequired {
            request_id: "p1".to_string(),
            request,
        },
        &definition,
        &link,
        &mut gate,
        &child_tx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut released,
        &controller,
    )
    .await;
    // The subagent was told no.
    match child_rx.try_recv() {
        Ok(InternalAgentEvent::PermissionResponseReceived {
            request_id,
            response,
        }) => {
            assert_eq!(request_id, "p1");
            assert_eq!(response, PermissionResponse::Forbidden);
        }
        other => panic!("expected a denial for the prompt, got {other:?}"),
    }
    // The parent was not asked, and an answer to it would not pass.
    while let Ok(event) = parent_events.try_recv() {
        assert!(
            !matches!(event, AgentEvent::PermissionRequired { .. }),
            "a prompt was forwarded after the gate closed"
        );
    }
    assert!(!gate.answer("p1"));
}

#[tokio::test]
async fn a_subagent_that_keeps_emitting_can_still_be_cancelled() {
    let script = Script::with_replies(vec![Reply::Hold]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let _events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let token = CancellationToken::new();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, Some(token.clone()));
    tokio::pin!(call);
    // Once the subagent runs, flood its event channel for as long as the
    // call lasts; the parent then cancels.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flooding = {
        async {
            wait_for(|| {
                tool.last_child_events
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|tx| tx.receiver_count() > 0)
            })
            .await;
            let tx = tool.last_child_events.lock().unwrap().clone().unwrap();
            let mut sent = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                // The flood is under way (and the parent has been reading
                // it) before the parent cancels.
                sent += 1;
                if sent == 50 {
                    token.cancel();
                }
                // Faster than the parent can read them.
                for _ in 0..8 {
                    let _ = tx.send(AgentEvent::ThinkingStart);
                }
                tokio::task::yield_now().await;
            }
        }
    };
    tokio::pin!(flooding);
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut call => result,
            _ = &mut flooding => unreachable!("the flood ends only when told to"),
        }
    })
    .await
    .expect("a flooding subagent held off the parent's cancel");
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(error(&result), "subagent 'task' was cancelled");
}

// ---- review follow-ups, round 7 ----

fn completed(result: ToolResult) -> AgentEvent {
    AgentEvent::ToolCallCompleted {
        duration: chrono::TimeDelta::zero(),
        call: crate::tools::ToolCall {
            tool_call_id: "c1".to_string(),
            tool_name: "write".to_string(),
            parameters: serde_json::json!({}),
        },
        result,
        original_bytes: 0,
        compacted_bytes: 0,
    }
}

fn headless_denial() -> ToolResult {
    ToolResult::error(format!(
        "{}; pass --yes to allow): tool 'write' needs write access",
        crate::tools::types::HEADLESS_DENIAL_PREFIX
    ))
}

#[test]
fn a_denial_seen_only_in_the_trailing_events_keeps_its_kind() {
    // A headless refusal still queued when the subagent ended.
    let (tx, mut rx) = tokio::sync::broadcast::channel::<AgentEvent>(8);
    tx.send(completed(headless_denial())).unwrap();
    let (mut model_error, mut denied, mut headless, mut lagged) = (None, false, false, false);
    task::drain_trailing_events(
        &mut rx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut lagged,
    );
    assert!(denied && headless && !lagged);
    assert!(task::denied_message("task", headless).contains("pass --yes"));

    // A denial by the user is a denial, without the hint.
    let (tx, mut rx) = tokio::sync::broadcast::channel::<AgentEvent>(8);
    tx.send(completed(ToolResult::Denied)).unwrap();
    let (mut denied, mut headless) = (false, false);
    task::drain_trailing_events(
        &mut rx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut lagged,
    );
    assert!(denied && !headless);
    assert!(!task::denied_message("task", headless).contains("--yes"));

    // An ordinary error is neither.
    let (tx, mut rx) = tokio::sync::broadcast::channel::<AgentEvent>(8);
    tx.send(completed(ToolResult::error("file not found".to_string())))
        .unwrap();
    let (mut denied, mut headless) = (false, false);
    task::drain_trailing_events(
        &mut rx,
        &mut model_error,
        &mut denied,
        &mut headless,
        &mut lagged,
    );
    assert!(!denied && !headless);
}

#[tokio::test]
async fn a_headless_refusal_stops_a_subagent_that_would_wait_for_its_model() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    // After the refused write the model would never answer.
    let script = Script::with_replies(vec![Reply::Message(write_call(&target)), Reply::Hold]);
    let mut claims = ClaimManager::new();
    claims.non_interactive();
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        claims,
    );
    parent.agent.attach_task_tools();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "write"})).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        parent
            .task_tool()
            .execute(params, Some(CancellationToken::new())),
    )
    .await
    .expect("a refused subagent was left waiting for its model");
    assert!(error(&result).contains("pass --yes"), "{}", error(&result));
    assert!(!target.exists());
    // The refusal ended the subagent's turn: no second model request.
    assert_eq!(script.served().len(), 1, "{:?}", script.served_by());
}

#[tokio::test]
async fn cancel_wins_over_a_ready_event() {
    // The order is fixed by a `biased` select; a select that chose among
    // ready arms at random would pass any one run half the time, so the
    // scenario is repeated until that is as good as impossible.
    for _ in 0..24 {
        cancel_with_a_prompt_queued_once().await;
    }
}

async fn cancel_with_a_prompt_queued_once() {
    // Both ready when the call is next polled: the cancel is handled
    // first, so the prompt in the queue is never shown to the parent.
    let dir = tempfile::TempDir::new().unwrap();
    let script = Script::with_replies(vec![Reply::Hold]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["write"],
        ClaimManager::new(),
    );
    let mut parent_events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let token = CancellationToken::new();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, Some(token.clone()));
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("finished early"),
        _ = wait_for(|| {
            tool.last_child_events
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|tx| tx.receiver_count() > 0)
                && script.served().len() == 1
        }) => {}
    }
    // The follower is waiting; queue a prompt and cancel before it runs.
    let tx = tool.last_child_events.lock().unwrap().clone().unwrap();
    let request = crate::agent::events::PermissionRequest {
        tool_name: "write".to_string(),
        operation: format!("write {}", dir.path().display()),
        call: crate::tools::ToolCall {
            tool_call_id: "c1".to_string(),
            tool_name: "write".to_string(),
            parameters: serde_json::json!({}),
        },
        preview: None,
    };
    tx.send(AgentEvent::PermissionRequired {
        request_id: "p1".to_string(),
        request,
    })
    .unwrap();
    token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the cancelled call did not return");
    assert_eq!(error(&result), "subagent 'task' was cancelled");
    while let Ok(event) = parent_events.try_recv() {
        assert!(
            !matches!(event, AgentEvent::PermissionRequired { .. }),
            "an event was handled before the cancel"
        );
    }
}

#[tokio::test]
async fn a_cancel_that_arrives_as_the_subagent_ends_is_a_cancel() {
    let script = Script::with_replies(vec![Reply::Hold]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let _events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let token = CancellationToken::new();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let tool = parent.task_tool();
    let call = tool.execute(params, Some(token.clone()));
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("finished early"),
        _ = wait_for(|| script.served().len() == 1) => {}
    }
    // The subagent ends on its own while the call is not being polled; the
    // parent cancels before the call sees it end.
    let controller = tool.last_child_controller.lock().unwrap().clone().unwrap();
    controller.terminate().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the call did not return");
    assert_eq!(error(&result), "subagent 'task' was cancelled");
}

#[test]
fn an_error_keeps_its_reason_when_room_is_short() {
    let notices: Vec<String> =
        vec!["subagents: project agent 'helper' loaded from /a/b/c/d".to_string()];
    let note = "[note: a file for 'pinned' was skipped: /p/pinned.md: 'description' is required]";
    let reason = "role \"fast\" is not configured";
    for limit in (0..=300).chain([8_000]) {
        let (result, delivered) = task::finish(
            task::Outcome::Error(reason.to_string()),
            note,
            &notices,
            limit,
        );
        // A limit no larger than the display prefix returns the start of
        // the reason as a plain result; any larger limit, an error.
        let display_prefix = ToolResult::error(String::new()).to_string().len();
        let out = match &result {
            ToolResult::Success { output, .. } if limit <= display_prefix => output.clone(),
            ToolResult::Error { .. } if limit > display_prefix => error(&result),
            other => panic!("limit {limit}: unexpected {other:?}"),
        };
        assert!(out.len() <= limit, "limit {limit}: {out:?}");
        // And what reaches the model, prefix included.
        assert!(result.to_string().len() <= limit, "limit {limit}: {result}");
        // The reason is there whenever it could be: nothing in front of it
        // may push it out.
        let room = if limit > display_prefix {
            limit - display_prefix
        } else {
            limit
        };
        let kept = reason.len().min(room);
        assert!(out.contains(&reason[..kept]), "limit {limit}: {out:?}");
        if delivered {
            assert!(
                out.starts_with("subagents: project agent 'helper'"),
                "{out}"
            );
        }
    }
    // With room, notice, note and reason all show.
    let (result, delivered) = task::finish(
        task::Outcome::Error(reason.to_string()),
        note,
        &notices,
        8_000,
    );
    assert!(delivered);
    let out = error(&result);
    assert!(out.contains(note) && out.ends_with(reason), "{out}");
}

#[test]
fn only_the_omission_marker_is_not_a_delivered_notice() {
    let notices = vec!["n".repeat(60)];
    // A quarter of 128 bytes leaves 30: the notice does not fit, its
    // marker does.
    let (result, delivered) =
        task::finish(task::Outcome::Error("boom".to_string()), "", &notices, 128);
    let out = error(&result);
    assert!(out.starts_with("[1 more notices not shown]"), "{out}");
    assert!(out.ends_with("boom"));
    assert!(!delivered, "the notice itself was not shown");
    let (_, delivered) = task::finish(
        task::Outcome::Error("boom".to_string()),
        "",
        &notices,
        8_000,
    );
    assert!(delivered);
}

#[tokio::test]
async fn cached_reads_are_off_while_a_subagent_runs() {
    let script = Script::with_replies(vec![Reply::Hold]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let _events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let cache = parent.agent.tool_ctx.tool_cache.clone();
    // Something cached before the subagent starts.
    let started = cache.read_started();
    cache
        .store_read("k".to_string(), "old".to_string(), started)
        .await;
    assert_eq!(cache.cached_read("k").await.as_deref(), Some("old"));
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    {
        let call = parent
            .task_tool()
            .execute(params, Some(CancellationToken::new()));
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("finished early"),
            _ = wait_for(|| script.served().len() == 1) => {}
        }
        // The subagent is running (it may be editing): no hit, no store.
        assert_eq!(cache.cached_read("k").await, None);
        cache
            .store_read("k2".to_string(), "mid".to_string(), cache.read_started())
            .await;
        assert!(cache.read_cache.read().await.is_empty());
        // Dropped here, as when the parent cancels the call.
    }
    // Back in use, and empty.
    assert_eq!(
        cache
            .read_suspended
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(cache.cached_read("k").await, None);
    cache
        .store_read("k3".to_string(), "new".to_string(), cache.read_started())
        .await;
    assert_eq!(cache.cached_read("k3").await.as_deref(), Some("new"));
}

#[tokio::test]
async fn the_suspension_ends_when_calls_complete_normally() {
    let script = Script::new(vec![text("a"), text("b")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let cache = parent.agent.tool_ctx.tool_cache.clone();
    let (r1, r2) = tokio::join!(
        parent.spawn(serde_json::json!({"task": "t1"})),
        parent.spawn(serde_json::json!({"task": "t2"}))
    );
    // Both calls ran to a report: the suspension was lifted by a normal
    // completion, not by an error before the subagent started.
    for result in [&r1, &r2] {
        assert!(result.is_success(), "{result:?}");
        assert!(
            matches!(result, ToolResult::Success { output, .. } if output.starts_with("[subagent task")),
            "{result:?}"
        );
    }
    assert_eq!(
        cache
            .read_suspended
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let s = cache.read_started();
    cache.store_read("k".into(), "v".into(), s).await;
    assert_eq!(cache.cached_read("k").await.as_deref(), Some("v"));
}

#[tokio::test]
async fn notices_are_claimed_only_once_a_result_carries_them() {
    let script = Script::new(vec![]);
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = parent_with_project_notices(&script, &tmp);
    parent.agent.attach_task_tools();
    let tool = parent.task_tool();
    let link = tool.link().unwrap();
    let claimed = || {
        tool.notices_reported
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    // While a result is being formatted, a concurrent call still sees the
    // notices as unclaimed and can carry them.
    let mut seen_unclaimed = Vec::new();
    let mut offered = Vec::new();
    let result = tool.with_notices(&link, |notices| {
        seen_unclaimed.push(!claimed());
        offered.push(notices.len());
        (ToolResult::success("with notices".to_string()), true)
    });
    assert_eq!(output(&result), "with notices");
    assert_eq!(seen_unclaimed, vec![true]);
    assert!(offered[0] > 0);
    assert!(claimed());
    // Later calls are not offered them.
    let mut offered = Vec::new();
    tool.with_notices(&link, |notices| {
        offered.push(notices.len());
        (ToolResult::success("later".to_string()), true)
    });
    assert_eq!(offered, vec![0]);
}

#[tokio::test]
async fn a_result_without_room_for_notices_leaves_them_unclaimed() {
    let script = Script::new(vec![]);
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = parent_with_project_notices(&script, &tmp);
    parent.agent.attach_task_tools();
    let tool = parent.task_tool();
    let link = tool.link().unwrap();
    tool.with_notices(&link, |_| {
        (ToolResult::success("no room".to_string()), false)
    });
    assert!(!tool
        .notices_reported
        .load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn a_claim_lost_to_another_call_formats_the_result_again_without_notices() {
    let script = Script::new(vec![]);
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = parent_with_project_notices(&script, &tmp);
    parent.agent.attach_task_tools();
    let tool = parent.task_tool();
    let link = tool.link().unwrap();
    let mut calls = Vec::new();
    let result = tool.with_notices(&link, |notices| {
        calls.push(notices.len());
        if calls.len() == 1 {
            // Another call claims them while this one formats.
            tool.notices_reported
                .store(true, std::sync::atomic::Ordering::SeqCst);
            (ToolResult::success("first".to_string()), true)
        } else {
            (ToolResult::success("again".to_string()), true)
        }
    });
    assert_eq!(calls.len(), 2);
    assert!(calls[0] > 0 && calls[1] == 0);
    assert_eq!(output(&result), "again");
}

#[test]
fn an_error_that_fits_is_kept_whole_over_the_skip_note() {
    // A 40-byte note and a 100-byte error, with room for the error alone
    // (128 bytes plus the 42 the parent adds in front): the note gives way
    // and the error is not cut.
    let note = "n".repeat(40);
    let error_text = "e".repeat(100);
    let (result, _) = task::finish(task::Outcome::Error(error_text.clone()), &note, &[], 170);
    assert_eq!(error(&result), error_text);
    // With room for both, the note stays in front.
    let (result, _) = task::finish(task::Outcome::Error(error_text.clone()), &note, &[], 400);
    assert_eq!(error(&result), format!("{note}\n\n{error_text}"));
}

#[test]
fn a_one_line_error_survives_the_parents_formatting_and_compaction() {
    use crate::config::agent::CompactionConfig;
    use crate::runners::compacter::compact::compact_tool_result;
    let display_prefix = ToolResult::error(String::new()).to_string().len();
    for limit in [display_prefix + 20, 100, 128, 200, 500] {
        // An error that fits the limit by itself but not with the prefix.
        for len in [limit - display_prefix, limit - 10, limit] {
            let reason = "e".repeat(len);
            let (result, _) = task::finish(task::Outcome::Error(reason.clone()), "", &[], limit);
            let shown = result.to_string();
            assert!(
                shown.len() <= limit,
                "limit {limit}, len {len}: {}",
                shown.len()
            );
            let config = CompactionConfig {
                max_output_chars: limit,
                ..CompactionConfig::default()
            };
            let kept = compact_tool_result("task", None, &shown, &config);
            assert!(
                !kept.contains("omitted"),
                "limit {limit}, len {len}: {kept}"
            );
            // What reaches the model carries as much of the reason as the
            // limit allows.
            let want = reason.len().min(limit - display_prefix);
            assert!(
                kept.contains(&reason[..want]),
                "limit {limit}, len {len}: {kept}"
            );
        }
    }
}

#[tokio::test]
async fn a_cancel_during_the_cache_reset_is_a_cancel() {
    let script = Script::new(vec![text("done")]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let _events = parent.agent.watch();
    parent.agent.attach_task_tools();
    let cache = parent.agent.tool_ctx.tool_cache.clone();
    let token = CancellationToken::new();
    let params: TaskParams = serde_json::from_value(serde_json::json!({"task": "t"})).unwrap();
    let tool = parent.task_tool();
    // A reader holds the cache, so the reset after the subagent has to wait.
    let held = cache.read_cache.clone().read_owned().await;
    let call = tool.execute(params, Some(token.clone()));
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("returned while the reset was blocked"),
        // The reset has begun once the generation moved a second time.
        _ = wait_for(|| cache.read_started() >= 2) => {}
    }
    token.cancel();
    drop(held);
    let result = tokio::time::timeout(Duration::from_secs(10), &mut call)
        .await
        .expect("the call did not return");
    assert_eq!(error(&result), "subagent 'task' was cancelled");
}

#[test]
fn an_error_reaches_the_model_as_error_text_at_every_small_limit() {
    use crate::config::agent::CompactionConfig;
    use crate::runners::compacter::compact::compact_tool_result;
    let display_prefix = ToolResult::error(String::new()).to_string().len();
    let reason = "subagent 'task' was cancelled".to_string();
    let limits = [
        0,
        1,
        5,
        display_prefix - 1,
        display_prefix,
        display_prefix + 1,
        100,
        8_000,
    ];
    for limit in limits {
        let (result, _) = task::finish(task::Outcome::Error(reason.clone()), "", &[], limit);
        // The text of the error never grows past the original error.
        let text = match &result {
            ToolResult::Error { error, .. } => error.clone(),
            ToolResult::Success { output, .. } => output.clone(),
            other => panic!("unexpected {other:?}"),
        };
        assert!(text.len() <= reason.len(), "limit {limit}: {text:?}");
        assert!(reason.starts_with(text.as_str()), "limit {limit}: {text:?}");
        let shown = result.to_string();
        assert!(shown.len() <= limit, "limit {limit}: {}", shown.len());
        let config = CompactionConfig {
            max_output_chars: limit,
            ..CompactionConfig::default()
        };
        let kept = compact_tool_result("task", None, &shown, &config);
        assert!(
            !kept.contains("omitted"),
            "limit {limit}: only an omission marker reached the model: {kept}"
        );
        if limit > 0 {
            // Some of the reason, or the failure prefix, is there.
            let has_reason = kept.contains(&reason[..1]);
            let has_prefix = kept.starts_with("The tool failed");
            assert!(has_reason || has_prefix, "limit {limit}: {kept}");
            if limit < display_prefix {
                assert!(kept.starts_with(&reason[..1]), "limit {limit}: {kept}");
            }
        }
    }
}

#[tokio::test]
async fn the_prompt_lists_exactly_the_subagents_tools() {
    let script = Script::new(vec![text("ok"), text("ok")]);
    let parent = Parent::new(
        &script,
        vec![
            def("scout", "tools: read, ls, bash\n", "Look."),
            def("bare", "tools: []\n", "Think."),
        ],
        no_models(),
        &["read", "ls", "write"],
        ClaimManager::new(),
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "look"}))
            .await,
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "bare", "task": "think"}))
            .await,
    );
    let served = script.served();
    let prompt = system_prompt(&served[0]);
    // `bash` is asked for but the parent lacks it; `write` is the parent's
    // but not asked for. Neither is listed.
    assert!(
        prompt.contains("Your tools are exactly these, and no others: read, ls."),
        "{prompt}"
    );
    assert!(
        prompt.contains("report \"I don't have tool X\""),
        "{prompt}"
    );
    // What it is offered matches what it is told.
    let mut offered = served[0].tools.clone();
    offered.sort();
    assert_eq!(offered, vec!["ls", "read"]);
    let bare = system_prompt(&served[1]);
    assert!(bare.contains("You have no tools at all."), "{bare}");
    assert!(served[1].tools.is_empty());
}

// ---- background subagents, task_wait, task_cancel, the running limit ----

use crate::agent::InternalAgentState;
use std::sync::atomic::{AtomicBool, Ordering};

impl Parent {
    fn wait_tool(&self) -> &TaskWaitTool {
        self.agent
            .tool_ctx
            .available_tools
            .iter()
            .find_map(|t| t.as_any().downcast_ref::<TaskWaitTool>())
            .unwrap()
    }

    fn cancel_tool(&self) -> &TaskCancelTool {
        self.agent
            .tool_ctx
            .available_tools
            .iter()
            .find_map(|t| t.as_any().downcast_ref::<TaskCancelTool>())
            .unwrap()
    }

    async fn wait(&self, params: serde_json::Value) -> ToolResult {
        let params: TaskWaitParams = serde_json::from_value(params).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            self.wait_tool()
                .execute(params, Some(CancellationToken::new())),
        )
        .await
        .expect("task_wait did not return")
    }

    async fn cancel(&self, params: serde_json::Value) -> ToolResult {
        let params: TaskCancelParams = serde_json::from_value(params).unwrap();
        self.cancel_tool().execute(params, None).await
    }
}

/// A model `selector` served by its own script, so that what a background
/// subagent is answered does not race with anyone else.
fn models_on(scripts: &[(&'static str, &Script)]) -> FakeModels {
    FakeModels(
        scripts
            .iter()
            .map(|(selector, script)| (*selector, (script.client(selector), *selector)))
            .collect(),
    )
}

fn task_id(result: &ToolResult) -> String {
    result.metadata().unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string()
}

const WITH_WAIT: &[&str] = &["read", "ls", "task_wait", "task_cancel"];

#[tokio::test]
async fn a_background_task_returns_an_id_and_task_wait_collects_its_report() {
    let script = Script::new(vec![text("found 3 callers")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "General worker.")],
        no_models(),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let started = parent
        .spawn(serde_json::json!({"task": "find the callers", "background": true}))
        .await;
    let out = output(&started);
    let id = task_id(&started);
    assert_eq!(id, "bg-1");
    assert!(
        out.starts_with("[subagent task \u{b7} parent/parent-model \u{b7} background task bg-1]"),
        "{out}"
    );
    assert!(out.contains("task_wait"), "{out}");

    let waited = parent.wait(serde_json::json!({"ids": [id]})).await;
    let out = output(&waited);
    // The same header as a blocking call, under the task's own line.
    assert!(
        out.starts_with(
            "[task bg-1 \u{b7} finished]\n[subagent task \u{b7} parent/parent-model (parent model)]\n\nfound 3 callers"
        ),
        "{out}"
    );
    assert_eq!(
        waited.metadata().unwrap()["finished"],
        serde_json::json!(["bg-1"])
    );
    // Collected once: a second wait does not know it any more.
    let again = parent.wait(serde_json::json!({"ids": "bg-1"})).await;
    assert!(
        error(&again).contains("[task bg-1 \u{b7} unknown"),
        "{again:?}"
    );
    assert_eq!(parent.task_tool().subagents().running(), 0);
}

#[tokio::test]
async fn several_background_tasks_and_wait_all() {
    let child = Script::new(vec![text("report"), text("report"), text("report")]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("worker", "model: child\n", "Work.")],
        models_on(&[("child", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let mut ids = Vec::new();
    for n in 0..3 {
        let started = parent
            .spawn(serde_json::json!({"agent": "worker", "task": format!("part {n}"), "background": true}))
            .await;
        ids.push(task_id(&started));
    }
    assert_eq!(ids, vec!["bg-1", "bg-2", "bg-3"]);
    let waited = parent.wait(serde_json::json!({"ids": ids})).await;
    let out = output(&waited);
    for id in ["bg-1", "bg-2", "bg-3"] {
        assert!(
            out.contains(&format!(
                "[task {id} \u{b7} finished]\n[subagent worker \u{b7} child/child (pinned)]\n\nreport"
            )),
            "{out}"
        );
    }
    assert_eq!(child.served().len(), 3);
    assert_eq!(
        waited.metadata().unwrap()["timed_out"],
        serde_json::json!(false)
    );
    assert_eq!(parent.task_tool().subagents().running(), 0);
}

#[tokio::test]
async fn wait_any_returns_the_first_and_task_cancel_stops_the_other() {
    let fast = Script::new(vec![text("quick answer")]);
    let held = Arc::new(AtomicBool::new(false));
    let slow = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![
            def("fast", "model: fast\n", "F."),
            def("slow", "model: slow\n", "S."),
        ],
        models_on(&[("fast", &fast), ("slow", &slow)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let a = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    let b = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "fast", "task": "t", "background": true}))
            .await,
    );
    let waited = parent
        .wait(serde_json::json!({"ids": [a, b], "mode": "any"}))
        .await;
    let out = output(&waited);
    assert!(out.contains("[task bg-2 \u{b7} finished]"), "{out}");
    assert!(out.contains("quick answer"), "{out}");
    assert!(
        out.contains("[task bg-1 \u{b7} still running: slow on slow/slow]"),
        "{out}"
    );

    // A short timeout reports it as still running and leaves it be.
    let waited = parent
        .wait(serde_json::json!({"ids": ["bg-1"], "timeout_secs": 0}))
        .await;
    let out = output(&waited);
    assert!(out.starts_with("Stopped waiting after 0 s"), "{out}");
    assert!(!held.load(Ordering::SeqCst));
    // Still registered, still counted as running, and not told to stop.
    let subagents = parent.task_tool().subagents();
    assert_eq!(subagents.running(), 1);
    assert_eq!(subagents.stop_requested("bg-1"), Some(false));

    let cancelled = output(
        &parent
            .cancel(serde_json::json!({"ids": ["bg-1", "bg-7"]}))
            .await,
    );
    assert_eq!(cancelled, "bg-1: cancelled (slow)\nbg-7: unknown task id");
    wait_for(|| held.load(Ordering::SeqCst)).await;
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
}

#[tokio::test]
async fn over_the_limit_a_spawn_is_refused_until_one_ends() {
    let held = Arc::new(AtomicBool::new(false));
    let slow = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone()), Reply::Hold]);
    let quick = Script::new(vec![text("done")]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![
            def("slow", "model: slow\n", "S."),
            def("quick", "model: quick\n", "Q."),
        ],
        models_on(&[("slow", &slow), ("quick", &quick)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.task_tool().set_max_running(2);
    for _ in 0..2 {
        output(
            &parent
                .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
                .await,
        );
    }
    // Blocking or background, a third one is refused, not queued.
    for background in [false, true] {
        let refused = error(
            &parent
                .spawn(serde_json::json!({"agent": "quick", "task": "t", "background": background}))
                .await,
        );
        assert!(
            refused.starts_with("subagent limit reached: 2 subagents are already running"),
            "{refused}"
        );
    }
    assert!(quick.served().is_empty());
    output(&parent.cancel(serde_json::json!({"ids": ["bg-1"]})).await);
    wait_for(|| parent.task_tool().subagents().running() == 1).await;
    let ran = output(
        &parent
            .spawn(serde_json::json!({"agent": "quick", "task": "t"}))
            .await,
    );
    assert!(ran.ends_with("done"), "{ran}");
    parent.task_tool().subagents().cancel_all();
}

#[tokio::test]
async fn a_background_subagent_never_prompts_and_is_refused_instead() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let child = Script::new(vec![write_call(&target), text("could not write")]);
    // An interactive parent: a blocking subagent's prompt would be shown.
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("writer", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        &["write", "task_wait"],
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "writer", "task": "write", "background": true}))
            .await,
    );
    let out = output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    // The refusal stops the subagent, as in a headless session: the wait
    // returns the denial, never the text the subagent would have written.
    assert!(out.contains("[task bg-1 \u{b7} failed]"), "{out}");
    assert!(
        out.contains("a tool call it needed was denied (this session is non-interactive; pass --yes to allow it)"),
        "{out}"
    );
    assert!(!out.contains("could not write"), "{out}");
    assert!(
        !target.exists(),
        "a background subagent must not write without approval"
    );
    assert_eq!(child.served().len(), 1, "the subagent was not stopped");
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, AgentEvent::PermissionRequired { .. }),
            "a background subagent showed a prompt"
        );
    }
}

#[tokio::test]
async fn a_background_subagent_inherits_sudo_and_nothing_more() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let child = Script::new(vec![write_call(&target), text("wrote it")]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("writer", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        &["write", "task_wait"],
        ClaimManager::with_sudo(),
    );
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "writer", "task": "write", "background": true}))
            .await,
    );
    output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "hi");

    // Plan mode is inherited in the background too.
    let child = Script::new(vec![text("plan")]);
    let mut claims = ClaimManager::new();
    claims.plan_mode();
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("planner", "model: child\n", "p")],
        models_on(&[("child", &child)]),
        &["read", "task_wait"],
        claims,
    );
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "planner", "task": "plan", "background": true}))
            .await,
    );
    output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    assert!(system_prompt(&child.served()[0]).contains("## PLAN MODE"));
}

#[tokio::test]
async fn background_needs_task_wait() {
    let script = Script::new(vec![]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read"],
        ClaimManager::new(),
    );
    let err = error(
        &parent
            .spawn(serde_json::json!({"task": "t", "background": true}))
            .await,
    );
    assert!(err.contains("no task_wait tool"), "{err}");
    assert!(script.served().is_empty());
}

#[tokio::test]
async fn subagents_get_none_of_the_task_tools() {
    let script = Script::new(vec![text("ok")]);
    let parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        &["read", "task_wait", "task_cancel"],
        ClaimManager::new(),
    );
    output(&parent.spawn(serde_json::json!({"task": "t"})).await);
    assert_eq!(script.served()[0].tools, vec!["read"]);
    for name in TASK_TOOL_FAMILY {
        assert!(!subagent_tool_names().contains(name), "{name}");
    }
}

#[tokio::test]
async fn background_start_and_end_are_announced_with_clean_notices() {
    let child = Script::new(vec![text("r")]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("worker", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "worker", "task": "t", "background": true}))
            .await,
    );
    output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(notice) = crate::agent::notice_text(&event) {
            notices.push(notice);
        }
    }
    assert!(
        notices.contains(
            &"subagents: background task bg-1 started: worker on child/child".to_string()
        ),
        "{notices:?}"
    );
    assert!(
        notices.contains(
            &"subagents: background task bg-1 (worker) finished; collect it with task_wait"
                .to_string()
        ),
        "{notices:?}"
    );
    for notice in &notices {
        assert!(
            !notice
                .chars()
                .any(|c| c.is_control() || crate::tools::task::catalog::is_spoofing_char(c)),
            "{notice:?}"
        );
    }
}

#[tokio::test]
async fn the_end_of_the_turn_cancels_background_subagents() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    output(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    wait_for(|| !child.served().is_empty()).await;
    parent.agent.set_state(InternalAgentState::Paused).await;
    wait_for(|| held.load(Ordering::SeqCst)).await;
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    assert!(parent.task_tool().subagents().pending().is_empty());
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(notice) = crate::agent::notice_text(&event) {
            notices.push(notice);
        }
    }
    assert!(
        notices
            .iter()
            .any(|n| n
                == "subagents: cancelled 1 background task still running (bg-1): the turn ended"),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_whole_parent_turn_leaves_nothing_running() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    // The parent's last answer waits until the subagent has asked its
    // model, so the end of the turn finds it running.
    let go = Arc::new(tokio::sync::Notify::new());
    let script = Script::with_replies(vec![
        Reply::from(call(
            "task",
            serde_json::json!({"agent": "slow", "task": "t", "background": true}),
        )),
        Reply::After(
            go.clone(),
            Box::new(text("I started it and stopped there.")),
        ),
    ]);
    {
        let (child, go) = (child.clone(), go.clone());
        tokio::spawn(async move {
            wait_for(|| !child.served().is_empty()).await;
            go.notify_one();
        });
    }
    let parent = Parent::new(
        &script,
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let subagents = parent.task_tool().subagents().clone();
    let mut agent = parent.agent;
    agent.tool_ctx.trace.write().await.push(ChatMessage::User {
        content: ChatMessageContent::Text("go".to_string()),
        name: None,
    });
    let result = tokio::time::timeout(Duration::from_secs(20), agent.run())
        .await
        .expect("parent did not finish")
        .expect("parent failed");
    assert!(result.success);
    let served = script.served();
    assert!(served[0].tools.contains(&"task_wait".to_string()));
    let tool_out = tool_messages(&served[1]);
    assert!(tool_out[0].contains("background task bg-1"), "{tool_out:?}");
    wait_for(|| held.load(Ordering::SeqCst)).await;
    wait_for(|| subagents.running() == 0).await;
}

#[tokio::test]
async fn cancelling_task_wait_cancels_only_the_wait() {
    let child = Script::with_replies(vec![Reply::Hold]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    let token = CancellationToken::new();
    token.cancel();
    let params: TaskWaitParams = serde_json::from_value(serde_json::json!({"ids": [id]})).unwrap();
    let result = parent.wait_tool().execute(params, Some(token)).await;
    assert_eq!(error(&result), "task_wait was cancelled");
    assert_eq!(parent.task_tool().subagents().pending().len(), 1);
    parent.task_tool().subagents().cancel_all();
}

#[tokio::test]
async fn task_wait_and_task_cancel_check_their_ids() {
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("task", "", "w")],
        no_models(),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let empty = parent.wait(serde_json::json!({"ids": []})).await;
    assert!(error(&empty).contains("at least one"), "{empty:?}");
    let many: Vec<String> = (0..40).map(|n| format!("bg-{n}")).collect();
    let too_many = parent.wait(serde_json::json!({"ids": many})).await;
    assert!(error(&too_many).contains("at most 32"), "{too_many:?}");
    let odd = parent
        .wait(serde_json::json!({"ids": ["\u{1b}[2Kbg-1\u{202E}"]}))
        .await;
    let text = error(&odd);
    assert!(
        !text
            .chars()
            .any(|c| c.is_control() || crate::tools::task::catalog::is_spoofing_char(c)),
        "{text:?}"
    );
    let cancelled = output(&parent.cancel(serde_json::json!({"ids": "nope"})).await);
    assert_eq!(cancelled, "nope: unknown task id");
}

#[tokio::test]
async fn task_wait_without_a_task_tool_says_so() {
    let tool = TaskWaitTool::new();
    let params: TaskWaitParams =
        serde_json::from_value(serde_json::json!({"ids": ["bg-1"]})).unwrap();
    let err = error(&tool.execute(params, None).await);
    assert!(err.contains("no task tool"), "{err}");
}

#[test]
fn the_task_schema_offers_background_and_task_wait_documents_its_defaults() {
    use shai_llm::ToolDescription;
    let tool = TaskTool::with_catalog(
        SubagentCatalog::from_definitions(vec![def("task", "", "w")]),
        Arc::new(no_models()),
    );
    let schema = tool.parameters_schema();
    assert_eq!(schema["properties"]["background"]["type"], "boolean");
    assert!(tool.description().contains("task_wait"));
    let wait = TaskWaitTool::new();
    assert!(
        wait.description().contains("600 seconds"),
        "{}",
        wait.description()
    );
    assert_eq!(
        wait.parameters_schema()["properties"]["mode"]["enum"],
        serde_json::json!(["all", "any"])
    );
    assert_eq!(tool.subagents().max_running(), DEFAULT_MAX_RUNNING);
}

#[tokio::test]
async fn a_background_subagent_keeps_the_read_cache_out_of_use_until_it_ends() {
    let go = Arc::new(tokio::sync::Notify::new());
    let script = Script::with_replies(vec![Reply::After(
        go.clone(),
        Box::new(text(&"w".repeat(500))),
    )]);
    let mut parent = Parent::new(
        &script,
        vec![def("task", "", "w")],
        no_models(),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 300;
    let cache = parent.agent.tool_ctx.tool_cache.clone();
    cache
        .store_read("k".to_string(), "old".to_string(), cache.read_started())
        .await;
    let generation = cache
        .read_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"task": "t", "background": true}))
            .await,
    );
    // Suspended from the start: the parent gets no stale hit and stores
    // nothing while the subagent may be editing.
    assert_eq!(cache.cached_read("k").await, None);
    cache
        .store_read("k2".to_string(), "mid".to_string(), cache.read_started())
        .await;
    assert!(cache.read_cache.read().await.is_empty());
    go.notify_one();
    let out = output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    // The collected result went through the same fitting as a blocking
    // one: the report is cut so the result fits the limit.
    let report = out.split_once('\n').unwrap().1;
    assert!(report.len() <= 300, "{} bytes: {report}", report.len());
    assert!(report.starts_with("[subagent task"), "{report}");
    // Ended: the generation moved, and the cache is back in use.
    assert_eq!(
        cache
            .read_suspended
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_ne!(
        cache
            .read_generation
            .load(std::sync::atomic::Ordering::SeqCst),
        generation
    );
    cache
        .store_read("k3".to_string(), "new".to_string(), cache.read_started())
        .await;
    assert_eq!(cache.cached_read("k3").await.as_deref(), Some("new"));
}

// ---- #109 review round 2 ----

fn notices_of(events: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> Vec<String> {
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(notice) = crate::agent::notice_text(&event) {
            notices.push(notice);
        }
    }
    notices
}

#[tokio::test]
async fn a_new_turn_cancels_the_previous_turns_background_subagents() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    // Between two steps of a turn: `CancelTask` does nothing here.
    parent.agent.set_state(InternalAgentState::Running).await;
    output(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    wait_for(|| !child.served().is_empty()).await;
    let (backchannel, _answer) = tokio::sync::oneshot::channel();
    parent
        .agent
        .handle_command(crate::agent::protocol::SentCommand {
            command: crate::agent::AgentRequest::SendUserInput {
                input: "next".to_string(),
            },
            backchannel,
        })
        .await
        .unwrap();
    wait_for(|| held.load(Ordering::SeqCst)).await;
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    assert!(parent.task_tool().subagents().pending().is_empty());
    let notices = notices_of(&mut events);
    assert!(
        notices.iter().any(|n| n
            == "subagents: cancelled 1 background task still running (bg-1): a new turn started"),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_cancelled_task_is_not_offered_for_collection() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    let mut events = parent.agent.watch();
    output(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    wait_for(|| !child.served().is_empty()).await;
    output(&parent.cancel(serde_json::json!({"ids": ["bg-1"]})).await);
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    // The end notice comes from the task itself, after its slot is free.
    let mut notices = Vec::new();
    for _ in 0..200 {
        notices.extend(notices_of(&mut events));
        if notices
            .iter()
            .any(|n| n.contains("bg-1 (slow) was cancelled"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        notices
            .iter()
            .any(|n| n == "subagents: background task bg-1 (slow) was cancelled"),
        "{notices:?}"
    );
    assert!(
        !notices.iter().any(|n| n.contains("collect it")),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_background_launch_belongs_to_its_call() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let params = |v| serde_json::from_value::<TaskParams>(v).unwrap();
    // The call's turn was stopped before it could start the subagent.
    let stopped = CancellationToken::new();
    stopped.cancel();
    let result = parent
        .task_tool()
        .execute(
            params(serde_json::json!({"agent": "slow", "task": "t", "background": true})),
            Some(stopped),
        )
        .await;
    assert_eq!(error(&result), "subagent 'slow' was cancelled");
    assert!(parent.task_tool().subagents().pending().is_empty());
    assert_eq!(parent.task_tool().subagents().running(), 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        child.served().is_empty(),
        "a stopped call started a subagent"
    );

    // Stopping the call's turn later stops the subagent it started.
    let call = CancellationToken::new();
    let started = parent
        .task_tool()
        .execute(
            params(serde_json::json!({"agent": "slow", "task": "t", "background": true})),
            Some(call.clone()),
        )
        .await;
    assert!(output(&started).contains("background task bg-1"));
    wait_for(|| !child.served().is_empty()).await;
    call.cancel();
    wait_for(|| held.load(Ordering::SeqCst)).await;
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
}

#[tokio::test]
async fn a_background_subagent_keeps_the_permissions_of_the_call() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("out.txt");
    let go = Arc::new(tokio::sync::Notify::new());
    let child = Script::with_replies(vec![
        Reply::After(go.clone(), Box::new(write_call(&target))),
        Reply::from(text("done")),
    ]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("writer", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        &["write", "task_wait"],
        ClaimManager::new(),
    );
    let id = task_id(
        &parent
            .spawn(serde_json::json!({"agent": "writer", "task": "write", "background": true}))
            .await,
    );
    // Sudo is turned on after the call returned, before the subagent runs.
    parent.agent.tool_ctx.claims.write().await.sudo();
    go.notify_one();
    let out = output(&parent.wait(serde_json::json!({"ids": [id]})).await);
    assert!(out.contains("was denied"), "{out}");
    assert!(
        !target.exists(),
        "a background subagent took permissions given after its call"
    );
}

#[tokio::test]
async fn a_task_wait_result_fits_the_limit_and_keeps_what_does_not_fit() {
    let report = "r".repeat(150);
    let child = Script::new(vec![text(&report), text(&report), text(&report)]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("w", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 500;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(task_id(
            &parent
                .spawn(serde_json::json!({"agent": "w", "task": "t", "background": true}))
                .await,
        ));
    }
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    let waited = parent.wait(serde_json::json!({"ids": ids})).await;
    let out = output(&waited);
    assert!(out.len() <= 500, "{} bytes: {out}", out.len());
    let meta = waited.metadata().unwrap();
    let ids_in = |key: &str| -> Vec<String> {
        meta[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    let finished = ids_in("finished");
    let held = ids_in("held_back");
    assert!(!finished.is_empty() && !held.is_empty(), "{meta:?}");
    // Every task exactly once, in one list or the other.
    let mut all: Vec<String> = finished.iter().chain(&held).cloned().collect();
    all.sort();
    let mut want = ids.clone();
    want.sort();
    assert_eq!(all, want, "{meta:?}");
    assert_eq!(out.matches(&report).count(), finished.len(), "{out}");
    for id in &finished {
        assert!(
            out.contains(&format!("[task {id} \u{b7} finished]\n")),
            "{out}"
        );
    }
    for id in &held {
        assert!(
            out.contains(&format!("[task {id} \u{b7} finished, not shown")),
            "{out}"
        );
    }
    // What did not fit is still there, and each one alone always fits.
    for id in held {
        let again = parent.wait(serde_json::json!({"ids": [id.clone()]})).await;
        let out = output(&again);
        assert!(out.len() <= 500, "{out}");
        assert!(
            out.starts_with(&format!("[task {id} \u{b7} finished]")),
            "{out}"
        );
        assert!(out.ends_with(&report), "{out}");
    }
    assert!(parent.task_tool().subagents().pending().is_empty());
}

// ---- s3: the router suggests a model for an agent that pins none ----

/// A router on the scripted client "router" and a `fast` role on "fast".
fn routed_models(script: &Script) -> FakeModels {
    FakeModels(HashMap::from([
        (
            super::model::ROUTER_ROLE,
            (script.client("router"), "router-model"),
        ),
        ("fast", (script.client("fast"), "fast-model")),
        ("openai/gpt-direct", (script.client("direct"), "gpt-direct")),
    ]))
}

fn system_and_user(served: &Served) -> (String, String) {
    let text_of = |m: &ChatMessage| match m {
        ChatMessage::System {
            content: ChatMessageContent::Text(t),
            ..
        }
        | ChatMessage::User {
            content: ChatMessageContent::Text(t),
            ..
        } => t.clone(),
        other => panic!("unexpected message {other:?}"),
    };
    (text_of(&served.messages[0]), text_of(&served.messages[1]))
}

#[tokio::test]
async fn the_router_picks_the_model_of_an_agent_that_pins_none() {
    let script = Script::new(vec![text("fast"), text("done")]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "", "Scout.")],
        routed_models(&script),
        &["read"],
        ClaimManager::new(),
    );
    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "look\naround"}))
            .await,
    );
    assert!(
        out.starts_with("[subagent scout \u{b7} fast/fast-model (router)]"),
        "{out}"
    );
    assert_eq!(script.served_by(), vec!["router", "fast"]);
    let served = script.served();
    assert_eq!(served[0].model, "router-model");
    assert!(served[0].tools.is_empty(), "the router gets no tools");
    let (system, user) = system_and_user(&served[0]);
    // Role names only: never the router itself or a provider reference.
    assert!(system.ends_with("nothing else: fast."), "{system}");
    assert_eq!(
        user,
        "Agent: scout\nDescription: scout agent\nTask: look around"
    );
    assert_eq!(served[1].model, "fast-model");
}

#[tokio::test]
async fn a_pinned_model_is_used_without_asking_the_router() {
    let script = Script::new(vec![text("done")]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "model: openai/gpt-direct\n", "Scout.")],
        routed_models(&script),
        &["read"],
        ClaimManager::new(),
    );
    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "t"}))
            .await,
    );
    assert!(out.ends_with("done"), "{out}");
    assert_eq!(script.served_by(), vec!["direct"]);
}

#[tokio::test]
async fn an_answer_that_is_not_a_configured_role_falls_back_to_the_parent() {
    for answer in [
        "use fast please",
        "subagent-router",
        "openai/gpt-direct",
        "Fast",
        "",
    ] {
        let script = Script::new(vec![text(answer), text("done")]);
        let parent = Parent::new(
            &script,
            vec![def("scout", "", "Scout.")],
            routed_models(&script),
            &["read"],
            ClaimManager::new(),
        );
        let out = output(
            &parent
                .spawn(serde_json::json!({"agent": "scout", "task": "t"}))
                .await,
        );
        assert!(out.contains("(parent model)]"), "{answer:?}: {out}");
        assert_eq!(script.served_by(), vec!["router", "parent"], "{answer:?}");
    }
}

#[tokio::test]
async fn a_failing_router_falls_back_to_the_parent() {
    let script = Script::with_replies(vec![
        Reply::Fail("router down"),
        Reply::Message(text("done")),
    ]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "", "Scout.")],
        routed_models(&script),
        &["read"],
        ClaimManager::new(),
    );
    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "t"}))
            .await,
    );
    assert!(out.ends_with("done"), "{out}");
    assert_eq!(script.served_by(), vec!["router", "parent"]);
}

/// Polls `fut` once with a no-op waker, so the paused clock is not
/// auto-advanced while the test looks at where the future stands.
fn poll_once<F: std::future::Future>(fut: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    fut.poll(&mut cx)
}

#[tokio::test(start_paused = true)]
async fn a_slow_router_is_given_up_on() {
    use super::model::{route_model, Routed, ROUTER_TIMEOUT};
    use std::task::Poll;

    let script = Script::with_replies(vec![Reply::Hold]);
    let models = routed_models(&script);
    let cancel = CancellationToken::new();
    let scout = def("scout", "", "Scout.");
    let started = tokio::time::Instant::now();
    let fut = route_model(&scout, "t", &models, &cancel);
    tokio::pin!(fut);

    // The router request goes out and is left waiting for an answer.
    assert!(poll_once(fut.as_mut()).is_pending());
    assert_eq!(script.served_by(), vec!["router"]);

    // Just short of the production deadline, the router is still waited on.
    tokio::time::advance(ROUTER_TIMEOUT - Duration::from_millis(1)).await;
    assert!(
        poll_once(fut.as_mut()).is_pending(),
        "route_model gave the router up before ROUTER_TIMEOUT"
    );

    // At the production deadline, the router is given up on.
    tokio::time::advance(Duration::from_millis(1)).await;
    let routed = match poll_once(fut.as_mut()) {
        Poll::Ready(routed) => routed,
        Poll::Pending => panic!("route_model did not give the router up at ROUTER_TIMEOUT"),
    };
    assert!(matches!(routed, Routed::NoSuggestion), "{routed:?}");
    assert_eq!(started.elapsed(), ROUTER_TIMEOUT);
    assert_eq!(script.served_by(), vec!["router"]);
    assert_eq!(ROUTER_TIMEOUT, Duration::from_secs(10));
}

#[tokio::test]
async fn stopping_the_call_while_the_router_thinks_stops_it() {
    let script = Script::with_replies(vec![Reply::Hold, Reply::Message(text("never"))]);
    let parent = Parent::new(
        &script,
        vec![def("scout", "", "Scout.")],
        routed_models(&script),
        &["read"],
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "scout", "task": "t"})).unwrap();
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stopper.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        parent.task_tool().execute(params, Some(cancel)),
    )
    .await
    .expect("the cancel must stop the router");
    assert_eq!(error(&result), "subagent 'scout' was cancelled");
    assert_eq!(script.served_by(), vec!["router"]);
}

#[test]
fn the_router_task_is_cut_and_its_answer_must_name_one_role() {
    use super::model::{parse_router_answer, router_request};
    let candidates = vec!["fast".to_string(), "slow".to_string()];
    for (answer, want) in [
        ("fast", Some("fast")),
        ("  `slow`. ", Some("slow")),
        ("\"fast\"\n", Some("fast")),
        ("\"fast.\"", Some("fast")),
        ("`slow.`", Some("slow")),
        ("'fast'.", Some("fast")),
        (" \"fast.\". ", Some("fast")),
        ("fast..", Some("fast")),
        ("\"fast!\"", None),
        ("fast, slow", None),
        ("FAST", None),
        ("fastest", None),
    ] {
        assert_eq!(
            parse_router_answer(answer, &candidates).as_deref(),
            want,
            "{answer:?}"
        );
    }
    let long = "x".repeat(2000);
    let messages = router_request(&def("scout", "", "Scout."), &long, &candidates);
    let ChatMessage::User {
        content: ChatMessageContent::Text(user),
        ..
    } = &messages[1]
    else {
        panic!("{messages:?}")
    };
    let task = user.split("Task: ").nth(1).unwrap();
    assert_eq!(task.chars().count(), 500);
    assert!(task.ends_with('\u{2026}'));
}

#[tokio::test]
async fn no_router_role_means_no_request() {
    // Only a role and the parent: nothing to ask, so nothing is asked.
    let script = Script::new(vec![text("done")]);
    let models = FakeModels(HashMap::from([(
        "fast",
        (script.client("fast"), "fast-model"),
    )]));
    let parent = Parent::new(
        &script,
        vec![def("scout", "", "Scout.")],
        models,
        &["read"],
        ClaimManager::new(),
    );
    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "t"}))
            .await,
    );
    assert!(
        out.starts_with("[subagent scout \u{b7} parent/parent-model (parent model)]"),
        "{out}"
    );
    assert_eq!(script.served_by(), vec!["parent"]);
}

#[tokio::test]
async fn a_router_with_no_other_role_to_name_is_not_asked() {
    let script = Script::new(vec![text("done")]);
    let models = FakeModels(HashMap::from([(
        super::model::ROUTER_ROLE,
        (script.client("router"), "router-model"),
    )]));
    let parent = Parent::new(
        &script,
        vec![def("scout", "", "Scout.")],
        models,
        &["read"],
        ClaimManager::new(),
    );
    output(
        &parent
            .spawn(serde_json::json!({"agent": "scout", "task": "t"}))
            .await,
    );
    assert_eq!(script.served_by(), vec!["parent"]);
}

#[tokio::test]
async fn a_project_agent_is_never_routed() {
    let script = Script::new(vec![text("done")]);
    let mut entries = routed_models(&script).0;
    entries.insert("other/pinned", (script.client("pinned"), "pinned"));
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("p");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("helper.md"),
        "---\nname: helper\ndescription: helper agent\nmodel: other/pinned\n---\nBody\n",
    )
    .unwrap();
    let catalog = SubagentCatalog::discover_in(Some(&project), None, &subagent_tool_names());
    let mut parent = Parent::new(
        &script,
        vec![],
        FakeModels(entries.clone()),
        &["read"],
        ClaimManager::new(),
    );
    let tools = &mut parent.agent.tool_ctx.available_tools;
    let position = tools
        .iter()
        .position(|t| t.as_any().downcast_ref::<TaskTool>().is_some())
        .unwrap();
    tools[position] = Arc::new(TaskTool::with_catalog(
        catalog,
        Arc::new(FakeModels(entries)),
    ));

    let out = output(
        &parent
            .spawn(serde_json::json!({"agent": "helper", "task": "t"}))
            .await,
    );
    // Neither the router nor the file's own pin: the session's model, as
    // the catalog's notice says.
    assert!(out.contains("(parent model)]"), "{out}");
    assert_eq!(script.served_by(), vec!["parent"]);
}

// ---- review round 3 ----

/// The end notices of the session's background tasks, until one contains
/// `want` (or 2 s pass).
async fn notices_until(
    events: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
    want: &str,
) -> Vec<String> {
    let mut notices = Vec::new();
    for _ in 0..200 {
        notices.extend(notices_of(events));
        if notices.iter().any(|n| n.contains(want)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    notices
}

#[tokio::test]
async fn a_failure_stays_a_failure_at_a_small_limit() {
    // 80 bytes: the background result has 32, less than the error prefix,
    // so its text comes back as plain text. It is still a failure.
    let child = Script::with_replies(vec![Reply::Fail("bad request")]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 80;
    let mut events = parent.agent.watch();
    output(
        &parent
            .spawn(serde_json::json!({"agent": "slow", "task": "t", "background": true}))
            .await,
    );
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    let notices = notices_until(&mut events, "bg-1 (slow) ").await;
    assert!(
        notices.iter().any(
            |n| n == "subagents: background task bg-1 (slow) failed; collect it with task_wait"
        ),
        "{notices:?}"
    );
    let out = output(&parent.wait(serde_json::json!({"ids": ["bg-1"]})).await);
    assert!(out.starts_with("[task bg-1 \u{b7} failed]"), "{out}");
    assert!(out.len() <= 80, "{out}");
}

#[tokio::test]
async fn a_cancel_is_a_cancel_at_a_small_limit() {
    // 100 bytes: the cancel error is cut, and must not read as a failure
    // with a report to collect.
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("a-slow-agent-with-a-long-name", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.tool_ctx.compaction_config.max_output_chars = 100;
    let mut events = parent.agent.watch();
    output(
        &parent
            .spawn(serde_json::json!({"agent": "a-slow-agent-with-a-long-name", "task": "t", "background": true}))
            .await,
    );
    wait_for(|| !child.served().is_empty()).await;
    output(&parent.cancel(serde_json::json!({"ids": ["bg-1"]})).await);
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    let notices = notices_until(&mut events, "bg-1 (a-slow-agent-with-a-long-name) ").await;
    assert!(
        notices.iter().any(|n| n
            == "subagents: background task bg-1 (a-slow-agent-with-a-long-name) was cancelled"),
        "{notices:?}"
    );
    assert!(
        !notices.iter().any(|n| n.contains("collect it")),
        "{notices:?}"
    );
    // Nor is there anything to collect.
    let waited = parent.wait(serde_json::json!({"ids": ["bg-1"]})).await;
    assert_eq!(
        waited.metadata().unwrap()["unknown"],
        serde_json::json!(["bg-1"]),
        "{waited:?}"
    );
    assert_eq!(
        waited.metadata().unwrap()["finished"],
        serde_json::json!([]),
        "{waited:?}"
    );
}

#[tokio::test]
async fn a_background_launch_always_returns_its_id_or_does_not_start() {
    let child = Script::new(vec![text("done"), text("done"), text("done"), text("done")]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("w", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    for limit in [72, 80, 100, 130] {
        parent.agent.tool_ctx.compaction_config.max_output_chars = limit;
        let served = child.served().len();
        let result = parent
            .spawn(serde_json::json!({"agent": "w", "task": "t", "background": true}))
            .await;
        let out = output(&result);
        let id = task_id(&result);
        assert!(out.len() <= limit, "{limit}: {out}");
        assert!(
            out.starts_with(&id),
            "{limit}: the id must reach the model: {out:?}"
        );
        // It really started: the subagent asked its model.
        wait_for(|| child.served().len() == served + 1).await;
        // And its report is kept and collected under that id.
        let waited = parent.wait(serde_json::json!({"ids": [id.clone()]})).await;
        let shown = output(&waited);
        assert!(shown.len() <= limit, "{limit}: {shown}");
        assert!(
            shown.starts_with(&format!("[task {id} \u{b7} finished]")),
            "{limit}: {shown}"
        );
        // And the report body itself reaches the model, at 72 bytes too.
        assert!(
            shown.contains("done"),
            "{limit}: the report body must reach the model: {shown}"
        );
        assert_eq!(
            waited.metadata().unwrap()["finished"],
            serde_json::json!([id]),
            "{limit}"
        );
        wait_for(|| parent.task_tool().subagents().running() == 0).await;
        parent.task_tool().subagents().cancel_all();
    }
    // Too small for an id and room for the report: refused, nothing
    // started.
    for limit in [23, 30, 71] {
        parent.agent.tool_ctx.compaction_config.max_output_chars = limit;
        let served = child.served().len();
        let result = parent
            .spawn(serde_json::json!({"agent": "w", "task": "t", "background": true}))
            .await;
        assert!(
            result.metadata().and_then(|m| m.get("task_id")).is_none(),
            "{limit}: {result:?}"
        );
        assert!(!result.to_string().contains("bg-"), "{limit}: {result}");
        assert!(parent.task_tool().subagents().pending().is_empty());
        assert_eq!(parent.task_tool().subagents().running(), 0);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(child.served().len(), served, "{limit}");
    }
}

#[test]
fn short_reports_are_not_held_back_by_room_kept_for_their_notes() {
    use super::background::{TaskInfo, Waited};
    let info = |n: u32| TaskInfo {
        id: format!("bg-{n}"),
        agent: "a".into(),
        model: "m".into(),
    };
    // Two short reports at 180 bytes: their "not shown" lines alone would
    // take more than that, but the reports themselves fit easily.
    let items = vec![
        Waited::Finished(info(1), ToolResult::success("one".to_string()).into()),
        Waited::Finished(info(2), ToolResult::success("two".to_string()).into()),
    ];
    let mut restored = Vec::new();
    let result = super::wait::render_wait(items, false, 600, 180, |info, _| restored.push(info));
    let out = output(&result);
    assert_eq!(
        out,
        "[task bg-1 \u{b7} finished]\none\n\n[task bg-2 \u{b7} finished]\ntwo"
    );
    assert!(restored.is_empty());
    assert_eq!(
        result.metadata().unwrap()["held_back"],
        serde_json::json!([])
    );

    // A long report next to short ones: the short ones go in, the long
    // one is held back, and the whole stays within the limit.
    let items = vec![
        Waited::Finished(info(1), ToolResult::success("x".repeat(400)).into()),
        Waited::Finished(info(2), ToolResult::success("two".to_string()).into()),
        Waited::Finished(info(3), ToolResult::success("three".to_string()).into()),
    ];
    let mut restored = Vec::new();
    let result = super::wait::render_wait(items, false, 600, 250, |info, _| restored.push(info.id));
    let out = output(&result);
    assert!(out.len() <= 250, "{} bytes: {out}", out.len());
    assert_eq!(restored, vec!["bg-1"]);
    assert!(out.contains("[task bg-2 \u{b7} finished]\ntwo"), "{out}");
    assert!(out.ends_with("[task bg-3 \u{b7} finished]\nthree"), "{out}");
}

#[test]
fn shared_task_companions_are_refused_too() {
    let shared: Vec<Arc<dyn AnyTool>> = vec![
        Arc::new(TaskWaitTool::new()),
        Arc::new(TaskCancelTool::new()),
        Arc::from(builtin("ls")),
    ];
    let script = Script::new(vec![]);
    let agent = AgentBuilder::with_brain(Box::new(CoderBrain::new(
        script.client("parent"),
        "parent-model".to_string(),
    )))
    .tools(vec![builtin("read")])
    .shared_tools(shared)
    .build();
    let names: Vec<String> = agent
        .tool_ctx
        .available_tools
        .iter()
        .map(|t| t.name())
        .collect();
    assert_eq!(names, vec!["read", "ls"]);
}

#[tokio::test]
async fn stopping_the_task_closes_the_turn_before_sweeping_it() {
    let held = Arc::new(AtomicBool::new(false));
    let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("slow", "model: slow\n", "s")],
        models_on(&[("slow", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let turn = CancellationToken::new();
    parent
        .agent
        .set_state(InternalAgentState::Processing {
            task_name: "tools".to_string(),
            tools_exec_at: chrono::Utc::now(),
            cancellation_token: turn.clone(),
        })
        .await;
    let params: TaskParams = serde_json::from_value(
        serde_json::json!({"agent": "slow", "task": "t", "background": true}),
    )
    .unwrap();
    output(
        &parent
            .task_tool()
            .execute(params.clone(), Some(turn.child_token()))
            .await,
    );
    wait_for(|| !child.served().is_empty()).await;
    parent
        .agent
        .handle_event(InternalAgentEvent::CancelTask)
        .await
        .unwrap();
    assert!(turn.is_cancelled());
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    assert!(parent.task_tool().subagents().pending().is_empty());
    // A launch of that turn after the stop is refused.
    let late = parent
        .task_tool()
        .execute(params, Some(turn.child_token()))
        .await;
    assert!(error(&late).ends_with("was cancelled"), "{late:?}");
    assert!(parent.task_tool().subagents().pending().is_empty());
}

// ---- review round 5 ----

#[test]
fn short_reports_that_do_not_fit_are_held_back_not_cut() {
    use super::background::{TaskInfo, Waited};
    let info = |n: u32| TaskInfo {
        id: format!("bg-{n}"),
        agent: "a".into(),
        model: "m".into(),
    };
    // Five short reports, each shorter than its "not shown" line, and
    // together far over the limit: the ones shown are shown whole, the
    // others are put back, and none is lost.
    let items: Vec<Waited> = (1..=5)
        .map(|n| Waited::Finished(info(n), ToolResult::success(format!("r{n}")).into()))
        .collect();
    let mut restored = Vec::new();
    let result = super::wait::render_wait(items, false, 600, 60, |info, ended| {
        restored.push((info.id, ended))
    });
    let out = output(&result);
    assert!(out.len() <= 60, "{} bytes: {out}", out.len());
    let meta = result.metadata().unwrap();
    let finished: Vec<String> = serde_json::from_value(meta["finished"].clone()).unwrap();
    let held: Vec<String> = serde_json::from_value(meta["held_back"].clone()).unwrap();
    assert!(!finished.is_empty(), "{out}");
    for id in &finished {
        let n = id.trim_start_matches("bg-");
        assert!(
            out.contains(&format!("[task {id} \u{b7} finished]\nr{n}")),
            "{id} is listed as shown but is not whole in: {out}"
        );
    }
    let restored_ids: Vec<String> = restored.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(held, restored_ids, "{out}");
    // Each held report is put back as it was, not empty or changed.
    for (id, ended) in &restored {
        let n = id.trim_start_matches("bg-");
        assert_eq!(
            ended.result,
            ToolResult::success(format!("r{n}")),
            "{id} was put back changed"
        );
        assert_eq!(ended.status, super::background::EndStatus::Finished);
    }
    let mut all = [finished, held].concat();
    all.sort();
    assert_eq!(all, (1..=5).map(|n| format!("bg-{n}")).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_background_task_stopped_before_it_runs_asks_nothing() {
    let child = Script::new(vec![text("done")]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![def("w", "model: child\n", "w")],
        models_on(&[("child", &child)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    let turn = CancellationToken::new();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "w", "task": "t", "background": true}))
            .unwrap();
    let result = parent.task_tool().execute(params, Some(turn.clone())).await;
    assert_eq!(task_id(&result), "bg-1");
    // The turn stops before the task's worker has run.
    turn.cancel();
    wait_for(|| parent.task_tool().subagents().running() == 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(child.served().is_empty(), "{:?}", child.served().len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_stopped_before_it_starts_builds_no_subagent() {
    // On a runtime where the subagent could run at once on another
    // thread: a call whose token is already cancelled never lets it ask
    // its model.
    for _ in 0..10 {
        let child = Script::new(vec![text("done")]);
        let parent = Parent::new(
            &Script::new(vec![]),
            vec![def("w", "model: child\n", "w")],
            models_on(&[("child", &child)]),
            WITH_WAIT,
            ClaimManager::new(),
        );
        parent.agent.attach_task_tools();
        let stopped = CancellationToken::new();
        stopped.cancel();
        let params: TaskParams =
            serde_json::from_value(serde_json::json!({"agent": "w", "task": "t"})).unwrap();
        let result = parent.task_tool().execute(params, Some(stopped)).await;
        assert!(result.to_string().contains("was cancelled"), "{result}");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(child.served().is_empty(), "the subagent asked its model");
    }
}

#[test]
fn an_agent_gets_one_task_tool_and_one_of_each_companion() {
    let script = Script::new(vec![]);
    let agent = AgentBuilder::with_brain(Box::new(CoderBrain::new(
        script.client("parent"),
        "parent-model".to_string(),
    )))
    .tools(vec![
        builtin("task"),
        builtin("task_wait"),
        builtin("read"),
        builtin("task"),
        builtin("task_cancel"),
        builtin("task_wait"),
        builtin("task_cancel"),
    ])
    .build();
    let names: Vec<String> = agent
        .tool_ctx
        .available_tools
        .iter()
        .map(|t| t.name())
        .collect();
    assert_eq!(names, vec!["task", "task_wait", "read", "task_cancel"]);
}

// ---- review round 6 ----

fn render_ids(items: Vec<super::background::Waited>, timed_out: bool, limit: usize) -> ToolResult {
    super::wait::render_wait(items, timed_out, 5, limit, |_, _| {})
}

#[test]
fn a_timeout_that_collected_everything_adds_no_header() {
    use super::background::{TaskInfo, Waited};
    let info = TaskInfo {
        id: "bg-1".into(),
        agent: "a".into(),
        model: "m".into(),
    };
    // The task finished just as the wait timed out: nothing is still
    // running, so at 72 bytes the report gets the room, not the header.
    let result = render_ids(
        vec![Waited::Finished(
            info,
            ToolResult::success("the report".to_string()).into(),
        )],
        true,
        72,
    );
    let out = output(&result);
    assert_eq!(out, "[task bg-1 \u{b7} finished]\nthe report");
    assert_eq!(
        result.metadata().unwrap()["finished"],
        serde_json::json!(["bg-1"])
    );
    // With a task still running the header stays.
    let items = vec![
        Waited::Finished(
            TaskInfo {
                id: "bg-1".into(),
                agent: "a".into(),
                model: "m".into(),
            },
            ToolResult::success("r".to_string()).into(),
        ),
        Waited::Running(TaskInfo {
            id: "bg-2".into(),
            agent: "a".into(),
            model: "m".into(),
        }),
    ];
    let out = output(&render_ids(items, true, 400));
    assert!(
        out.starts_with("Stopped waiting after 5 s; 1 task(s)"),
        "{out}"
    );
}

#[test]
fn wait_errors_fit_the_limit_with_their_display_prefix() {
    use super::background::Waited;
    let prefix = ToolResult::error(String::new()).to_string().len();
    assert_eq!(prefix, 42);
    for limit in [20, 41, 42, 43, 72, 100] {
        // Every id unknown: an error.
        let result = render_ids(
            vec![
                Waited::Unknown("bg-1".into()),
                Waited::Unknown("bg-2".into()),
            ],
            false,
            limit,
        );
        assert!(
            result.to_string().len() <= limit,
            "{limit}: {} bytes: {}",
            result.to_string().len(),
            result
        );
        if limit <= prefix {
            assert!(result.is_success(), "{limit}: {result:?}");
        } else {
            assert!(!result.is_success(), "{limit}: {result:?}");
        }
        assert_eq!(
            result.metadata().unwrap()["unknown"],
            serde_json::json!(["bg-1", "bg-2"])
        );
    }
    // A successful report's budget is not reduced by the prefix.
    let items = vec![super::background::Waited::Finished(
        super::background::TaskInfo {
            id: "bg-1".into(),
            agent: "a".into(),
            model: "m".into(),
        },
        ToolResult::success("x".repeat(300)).into(),
    )];
    let out = output(&render_ids(items, false, 200));
    assert_eq!(out.len(), 200, "{out}");
}

#[tokio::test]
async fn wait_call_errors_fit_the_limit_too() {
    let mut parent = Parent::new(
        &Script::new(vec![]),
        vec![def("w", "model: child\n", "w")],
        no_models(),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    for limit in [20, 42, 43, 72] {
        parent.agent.tool_ctx.compaction_config.max_output_chars = limit;
        parent.agent.attach_task_tools();
        let result = parent.wait(serde_json::json!({"ids": []})).await;
        let shown = result.to_string();
        assert!(shown.len() <= limit, "{limit}: {result}");
        // Still the validation error above the display prefix (42 bytes);
        // at or below it, the start of the reason as a plain result.
        let prefix = ToolResult::error(String::new()).to_string().len();
        let reason = "'ids' must name at least one task id";
        if limit <= prefix {
            assert!(result.is_success(), "{limit}: {result:?}");
            assert!(!shown.is_empty(), "{limit}");
            assert!(reason.starts_with(&shown), "{limit}: {result:?}");
        } else {
            assert!(result.is_error(), "{limit}: {result:?}");
            let kept = &shown[prefix..];
            assert!(!kept.is_empty(), "{limit}: {result:?}");
            assert!(reason.starts_with(kept), "{limit}: {result:?}");
            if reason.len() <= limit - prefix {
                assert_eq!(kept, reason, "{limit}: {result:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_new_turn_closes_the_tool_step_before_sweeping_it() {
    use super::background::SweepPause;
    for command in ["input", "trace", "regenerate"] {
        let held = Arc::new(AtomicBool::new(false));
        let child = Script::with_replies(vec![Reply::HoldUntilDropped(held.clone())]);
        let quick = Script::new(vec![text("done")]);
        let mut parent = Parent::new(
            &Script::new(vec![]),
            vec![
                def("slow", "model: slow\n", "s"),
                def("quick", "model: quick\n", "q"),
            ],
            models_on(&[("slow", &child), ("quick", &quick)]),
            WITH_WAIT,
            ClaimManager::new(),
        );
        parent.agent.attach_task_tools();
        // A finished report nobody collected yet, from before the new turn:
        // the sweep at the end of the new turn's start removes it, so it
        // shows whether the sweep has run.
        let seeded = task_id(
            &parent
                .spawn(serde_json::json!({"agent": "quick", "task": "t", "background": true}))
                .await,
        );
        let subagents = parent.task_tool().subagents().clone();
        wait_for(|| subagents.running() == 0).await;
        assert_eq!(
            subagents
                .pending()
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            vec![seeded.clone()],
            "{command}: the seeded report"
        );
        let turn = CancellationToken::new();
        parent
            .agent
            .set_state(InternalAgentState::Processing {
                task_name: "tools".to_string(),
                tools_exec_at: chrono::Utc::now(),
                cancellation_token: turn.clone(),
            })
            .await;
        let request = match command {
            "input" => crate::agent::AgentRequest::SendUserInput {
                input: "next".to_string(),
            },
            "trace" => crate::agent::AgentRequest::SendTrace { messages: vec![] },
            _ => crate::agent::AgentRequest::Regenerate,
        };
        // Stop the new turn between cancelling the step's token and the
        // sweep, and try a background launch of that step right there.
        let pause = Arc::new(SweepPause::default());
        *parent
            .task_tool()
            .subagents()
            .pause_before_sweep
            .lock()
            .unwrap() = Some(pause.clone());
        let tool = parent
            .agent
            .tool_ctx
            .available_tools
            .iter()
            .find(|t| t.as_any().is::<TaskTool>())
            .cloned()
            .unwrap();
        let (backchannel, _answer) = tokio::sync::oneshot::channel();
        let step = turn.clone();
        let launch = async {
            pause.reached.notified().await;
            let cancelled_between = step.is_cancelled();
            let result = tool
                .execute_json(
                    serde_json::json!({"agent": "slow", "task": "t", "background": true}),
                    Some(step.clone()),
                )
                .await;
            let launched_between = result.metadata().and_then(|m| m.get("task_id")).is_some();
            let pending_between = subagents
                .pending()
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>();
            pause.resume.notify_one();
            (cancelled_between, launched_between, pending_between, result)
        };
        let (handled, (cancelled_between, launched_between, pending_between, between)) = tokio::join!(
            parent
                .agent
                .handle_command(crate::agent::protocol::SentCommand {
                    command: request,
                    backchannel,
                }),
            launch
        );
        handled.unwrap();
        // Between the cancel and the sweep, the step is already closed: a
        // launch of that step is refused and registers nothing.
        assert!(
            cancelled_between,
            "{command}: the step's token is cancelled before the sweep"
        );
        assert!(
            !launched_between,
            "{command}: a launch between the cancel and the sweep was accepted: {between:?}"
        );
        // The sweep has not run yet: the seeded report is still there, and
        // the refused launch added nothing. A sweep before the cancel would
        // have removed it.
        assert_eq!(
            pending_between,
            vec![seeded.clone()],
            "{command}: {between:?}"
        );
        assert!(turn.is_cancelled(), "{command}: the step's token");
        // A launch of that step is refused after it.
        let params: TaskParams = serde_json::from_value(
            serde_json::json!({"agent": "slow", "task": "t", "background": true}),
        )
        .unwrap();
        let result = parent.task_tool().execute(params, Some(turn.clone())).await;
        assert!(
            result.metadata().and_then(|m| m.get("task_id")).is_none(),
            "{command}: {result:?}"
        );
        // The sweep ran: the seeded report is gone.
        assert!(parent.task_tool().subagents().pending().is_empty());
        assert_eq!(parent.task_tool().subagents().running(), 0, "{command}");
    }
}

// At a limit of one, dropping a blocking `task` call asks its subagent to
// stop but does not wait for it: the subagent keeps its place in the
// running count until it has exited, so the next call is refused while it
// is still running, and goes through once it has exited.
#[tokio::test]
async fn a_dropped_blocking_call_keeps_its_slot_until_the_child_exits() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slow = Script::with_replies(vec![Reply::HoldUntilDropped(dropped.clone())]);
    let quick = Script::new(vec![text("done")]);
    let parent = Parent::new(
        &Script::new(vec![]),
        vec![
            def("slow", "model: slow\n", "s"),
            def("quick", "model: quick\n", "q"),
        ],
        models_on(&[("slow", &slow), ("quick", &quick)]),
        WITH_WAIT,
        ClaimManager::new(),
    );
    parent.agent.attach_task_tools();
    parent.task_tool().set_max_running(1);
    let subagents = parent.task_tool().subagents().clone();
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "slow", "task": "t"})).unwrap();
    {
        let call = parent.task_tool().execute(params, None);
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("the held subagent finished"),
            _ = async {
                wait_for(|| !slow.served().is_empty()).await;
            } => {}
        }
        assert_eq!(subagents.running(), 1);
        // `call` is dropped here, as when the parent's tool call is dropped.
    }
    // Right after the drop, before the subagent has exited: its place is
    // still taken, and another call is refused.
    assert!(
        !dropped.load(std::sync::atomic::Ordering::SeqCst),
        "the subagent exited before the check"
    );
    assert_eq!(
        subagents.running(),
        1,
        "the slot was released before the child exited"
    );
    let params: TaskParams =
        serde_json::from_value(serde_json::json!({"agent": "quick", "task": "t"})).unwrap();
    let refused = parent.task_tool().execute(params, None).await;
    assert!(
        refused
            .to_string()
            .contains("subagent limit reached: 1 subagent"),
        "{refused:?}"
    );
    assert!(quick.served().is_empty(), "the second call started a child");
    // Once the subagent has exited, its place is free again.
    wait_for(|| dropped.load(std::sync::atomic::Ordering::SeqCst)).await;
    wait_for(|| subagents.running() == 0).await;
    output(
        &parent
            .spawn(serde_json::json!({"agent": "quick", "task": "t"}))
            .await,
    );
    assert_eq!(quick.served().len(), 1);
    assert_eq!(subagents.running(), 0);
}

// A cancel that lands after the first check and the spawn, before the
// subagent is released: the second check sees it and the subagent is
// dropped unstarted, so it never asks its model. The test-only seam cancels
// the token right after the spawn and holds the parent briefly after the
// release, so a subagent that was released would get to ask. The subagent
// also checks the token itself once released, so "never asked" alone would
// hold even if the parent released it; the test also counts the releases
// the parent sent and checks that none was sent.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_right_after_the_spawn_never_lets_the_child_ask() {
    for _ in 0..20 {
        let child = Script::new(vec![text("done")]);
        let parent = Parent::new(
            &Script::new(vec![]),
            vec![def("w", "model: child\n", "w")],
            models_on(&[("child", &child)]),
            WITH_WAIT,
            ClaimManager::new(),
        );
        parent.agent.attach_task_tools();
        parent
            .task_tool()
            .cancel_after_spawn
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let params: TaskParams =
            serde_json::from_value(serde_json::json!({"agent": "w", "task": "t"})).unwrap();
        let result = parent
            .task_tool()
            .execute(params, Some(CancellationToken::new()))
            .await;
        assert!(result.to_string().contains("was cancelled"), "{result}");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(child.served().is_empty(), "the subagent asked its model");
        assert_eq!(
            parent
                .task_tool()
                .releases_sent
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the parent released the subagent"
        );
        assert_eq!(parent.task_tool().subagents().running(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_between_the_check_and_the_release_never_lets_the_child_ask() {
    for _ in 0..20 {
        let child = Script::new(vec![text("done")]);
        let parent = Parent::new(
            &Script::new(vec![]),
            vec![def("w", "model: child\n", "w")],
            models_on(&[("child", &child)]),
            WITH_WAIT,
            ClaimManager::new(),
        );
        parent.agent.attach_task_tools();
        parent
            .task_tool()
            .cancel_before_release
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let params: TaskParams =
            serde_json::from_value(serde_json::json!({"agent": "w", "task": "t"})).unwrap();
        let result = parent
            .task_tool()
            .execute(params, Some(CancellationToken::new()))
            .await;
        assert!(result.to_string().contains("was cancelled"), "{result}");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(child.served().is_empty(), "the subagent asked its model");
        assert_eq!(parent.task_tool().subagents().running(), 0);
    }
}
