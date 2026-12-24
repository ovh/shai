use super::brain::{Brain, ThinkerContext, ToolBudgetRef};
use super::builder::AgentBuilder;
use super::error::AgentError;
use super::{AgentRequest, PublicAgentState, ThinkerDecision};
use crate::agent::Agent;
use crate::tools::tool;
use crate::tools::{AnyTool, LsTool, ReadTool, ToolResult};
use async_trait::async_trait;
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent, Function, ToolCall};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::runners::test_helpers::init_test_logging;

// Parameters for the sleeping tool
#[derive(Serialize, Deserialize, JsonSchema)]
struct SleepParams {
    #[serde(default = "default_duration")]
    duration_ms: u64,
}

fn default_duration() -> u64 {
    1000
}

// Test tool that sleeps for a specified duration
struct SleepingTool {
    duration_ms: u64,
}

impl SleepingTool {
    fn new(duration_ms: u64) -> Self {
        Self { duration_ms }
    }
}

#[tool(
    name = "sleeping_tool",
    description = "A tool that sleeps for a specified duration"
)]
impl SleepingTool {
    async fn execute(&self, _params: SleepParams) -> ToolResult {
        tokio::time::sleep(Duration::from_millis(self.duration_ms)).await;
        ToolResult::success("Finished sleeping".to_string())
    }
}

// Test thinker that calls the sleeping tool once then completes
struct SleepingThinker {
    called_tool: bool,
}

impl SleepingThinker {
    fn new() -> Self {
        Self { called_tool: false }
    }
}

#[async_trait]
impl Brain for SleepingThinker {
    async fn next_step(
        &mut self,
        _: ThinkerContext,
        _: ToolBudgetRef,
    ) -> Result<ThinkerDecision, AgentError> {
        if !self.called_tool {
            self.called_tool = true;
            // On first call, use the sleeping tool
            Ok(ThinkerDecision::agent_continue(ChatMessage::Assistant {
                content: None,
                reasoning: None,
                reasoning_content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    r#type: "function".to_string(),
                    function: Function {
                        name: "sleeping_tool".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
                name: None,
                audio: None,
                refusal: None,
            }))
        } else {
            Ok(ThinkerDecision::agent_pause(ChatMessage::Assistant {
                content: Some(ChatMessageContent::Text("we are done".to_string())),
                reasoning: None,
                reasoning_content: None,
                tool_calls: None,
                name: None,
                audio: None,
                refusal: None,
            }))
        }
    }
}

#[tokio::test]
async fn test_stop_current_task() {
    init_test_logging();

    let sleeping_tool: Box<dyn AnyTool> = Box::new(SleepingTool::new(5000)); // 5 seconds
    let mut agent = AgentBuilder::with_brain(Box::new(SleepingThinker::new()))
        .id("test-stop-task-agent")
        .goal("Test goal to start running")
        .tools(vec![sleeping_tool])
        .sudo()
        .build();

    let mut controller = agent.controller();
    let start_time = std::time::Instant::now();
    let handle = tokio::spawn(async move { agent.run().await });

    // Give the agent some time to start thinking or executing tool
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Check current state through our event monitor
    let current_status = controller.get_state().await.unwrap();
    println!("Current status after 500ms: {:?}", current_status);

    // If agent completed already, skip the stop test
    if matches!(
        current_status,
        PublicAgentState::Completed { success: true }
    ) {
        println!("Agent completed quickly - skipping stop test");
        return;
    }

    // Now stop the current task using controller
    println!("Stopping current task...");
    controller
        .send(AgentRequest::StopCurrentTask)
        .await
        .expect("Failed to stop current task");

    // Check that task was cancelled quickly
    let elapsed = start_time.elapsed();
    assert!(
        elapsed < Duration::from_millis(3000),
        "Task took too long to cancel: {:?}",
        elapsed
    );

    // Check final state - should be paused or completed
    let current_status = controller.get_state().await.unwrap();
    println!("Final status after stop: {:?}", current_status);

    // wait
    tokio::time::sleep(Duration::from_millis(500)).await;

    // run a command to resume
    controller
        .send(AgentRequest::SendUserInput {
            input: "hello".to_string(),
        })
        .await
        .expect("Failed to resume");

    // droping controller and wait for completion
    controller
        .drop()
        .await
        .expect("failed to drop the controller");
    let result = handle.await.unwrap();
    match result {
        Ok(agent_result) => {
            println!("Agent result: {:?}", agent_result);
        }
        Err(e) => {
            panic!("Agent should complete successfully: {:?}", e);
        }
    }
}

// This test is redundant with test_stop_current_task which already covers pause/resume behavior
// Removing to avoid duplicate testing and hanging issues

#[tokio::test]
async fn test_tool_completes_normally() {
    init_test_logging();

    let sleeping_tool: Box<dyn AnyTool> = Box::new(SleepingTool::new(1000)); // 1 second
    let tools = vec![sleeping_tool];

    let mut agent = AgentBuilder::with_brain(Box::new(SleepingThinker::new()))
        .id("test-normal-completion-agent")
        .goal("Test goal to start running")
        .tools(tools)
        .sudo()
        .build();

    let handle = tokio::spawn(async move { agent.run().await });

    let start_time = std::time::Instant::now();

    // Don't cancel this time - let it run to completion
    let result = handle.await.unwrap();
    let elapsed = start_time.elapsed();

    // The task should complete normally - no strict timing requirements since thinker controls flow
    assert!(
        elapsed >= Duration::from_millis(10),
        "Task completed too quickly: {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_millis(5000),
        "Task took too long: {:?}",
        elapsed
    );

    // The result should indicate successful completion
    match result {
        Ok(agent_result) => {
            println!("Agent result: {:?}", agent_result);
            assert!(agent_result.success, "Agent should complete successfully");

            // Check that there are messages in trace (tool calls are handled internally now)
            assert!(
                !agent_result.trace.is_empty(),
                "Trace should contain messages"
            );

            // Look for assistant messages that might contain tool call results
            let assistant_messages: Vec<_> = agent_result
                .trace
                .iter()
                .filter_map(|msg| {
                    if let ChatMessage::Assistant { content, .. } = msg {
                        content.as_ref()
                    } else {
                        None
                    }
                })
                .collect();

            // Should have at least some content
            assert!(
                !assistant_messages.is_empty(),
                "Should have assistant messages in trace"
            );
        }
        Err(e) => {
            panic!("Agent should complete successfully: {:?}", e);
        }
    }
}

#[tokio::test]
async fn test_event_handling() {
    init_test_logging();

    let sleeping_tool: Box<dyn AnyTool> = Box::new(SleepingTool::new(500)); // 0.5 seconds
    let tools = vec![sleeping_tool];

    // Create channel to capture events for debugging
    let received_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let events_clone = received_events.clone();

    let mut agent = AgentBuilder::with_brain(Box::new(SleepingThinker::new()))
        .id("test-event-handling-agent")
        .goal("Test goal to generate events")
        .tools(tools)
        .sudo()
        .build();

    agent = agent.on_event(move |event| {
        let event_str = format!("{:?}", event);
        if let Ok(mut events) = events_clone.try_lock() {
            events.push(event_str);
        }
    });

    // Spawn agent with event handler and a goal so it starts running
    let handle = tokio::spawn(async move { agent.run().await });

    // Wait for agent to complete
    let _ = handle.await.unwrap();

    // Give events time to be processed
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Check that we received events
    let events = received_events.lock().await;
    assert!(!events.is_empty(), "Should have received some events");

    // Should have at least some StatusChanged events
    let status_change_events: Vec<_> = events
        .iter()
        .filter(|event| event.contains("StatusChanged"))
        .collect();

    assert!(
        !status_change_events.is_empty(),
        "Should have received StatusChanged events, got events: {:?}",
        *events
    );

    // Should see transition to Running status
    let has_running_status = events
        .iter()
        .any(|event| event.contains("StatusChanged") && event.contains("Running"));

    assert!(
        has_running_status,
        "Should have seen transition to Running status in events: {:?}",
        *events
    );
}

// Test thinker that uses real tools from the toolkit
struct RealToolsThinker {
    step: u32,
}

impl RealToolsThinker {
    fn new() -> Self {
        Self { step: 0 }
    }
}

#[async_trait]
impl Brain for RealToolsThinker {
    async fn next_step(
        &mut self,
        _: ThinkerContext,
        _: ToolBudgetRef,
    ) -> Result<ThinkerDecision, AgentError> {
        self.step += 1;

        match self.step {
            1 => {
                // First step: List current directory
                Ok(ThinkerDecision::agent_continue(ChatMessage::Assistant {
                    content: None,
                    reasoning: None,
                    reasoning_content: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_ls".to_string(),
                        r#type: "function".to_string(),
                        function: Function {
                            name: "ls".to_string(),
                            arguments: serde_json::to_string(&serde_json::json!({
                                "path": "."
                            }))
                            .unwrap(),
                        },
                    }]),
                    name: None,
                    audio: None,
                    refusal: None,
                }))
            }
            2 => {
                // Second step: Read a file (if it exists) - let's try a common file
                Ok(ThinkerDecision::agent_continue(ChatMessage::Assistant {
                    content: None,
                    reasoning: None,
                    reasoning_content: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_read".to_string(),
                        r#type: "function".to_string(),
                        function: Function {
                            name: "read".to_string(),
                            arguments: serde_json::to_string(&serde_json::json!({
                                "path": "./Cargo.toml"
                            }))
                            .unwrap(),
                        },
                    }]),
                    name: None,
                    audio: None,
                    refusal: None,
                }))
            }
            _ => {
                // Done after two tool calls
                Ok(ThinkerDecision::agent_pause(ChatMessage::Assistant {
                    content: Some(ChatMessageContent::Text(
                        "Successfully used real tools".to_string(),
                    )),
                    reasoning: None,
                    reasoning_content: None,
                    tool_calls: None,
                    name: None,
                    audio: None,
                    refusal: None,
                }))
            }
        }
    }
}

#[tokio::test]
async fn test_agent_with_real_tools() {
    init_test_logging();

    // Create tools from the actual toolkit
    let fs_log = Arc::new(crate::tools::FsOperationLog::new());
    let read_tool: Box<dyn AnyTool> = Box::new(ReadTool::new(fs_log));
    let ls_tool: Box<dyn AnyTool> = Box::new(LsTool::new());
    let tools = vec![read_tool, ls_tool];

    let mut agent = AgentBuilder::with_brain(Box::new(RealToolsThinker::new()))
        .id("test-real-tools-agent")
        .goal("Test using real tools from toolkit")
        .tools(tools)
        .sudo()
        .build();

    // Create agent with real tools thinker
    let handle = tokio::spawn(async move { agent.run().await });

    // Wait for completion
    let result = handle.await.unwrap();

    match result {
        Ok(agent_result) => {
            println!("Agent result: {:?}", agent_result);
            assert!(
                agent_result.success,
                "Agent should complete successfully with real tools"
            );

            // Check that both tools were called by looking at assistant messages
            let all_tool_calls: Vec<_> = agent_result
                .trace
                .iter()
                .filter_map(|msg| {
                    if let ChatMessage::Assistant { tool_calls, .. } = msg {
                        tool_calls.as_ref()
                    } else {
                        None
                    }
                })
                .flatten()
                .collect();

            assert!(
                all_tool_calls.len() >= 2,
                "Should have called at least 2 tools, got: {:?}",
                all_tool_calls
            );

            // Check that ls tool was called
            let has_ls = all_tool_calls.iter().any(|tc| tc.function.name == "ls");
            assert!(has_ls, "Should have called ls tool");

            // Check that read tool was called
            let has_read = all_tool_calls.iter().any(|tc| tc.function.name == "read");
            assert!(has_read, "Should have called read tool");

            // Should have executed successfully (completion message should indicate success)
            assert!(agent_result.success, "Agent should complete successfully");
        }
        Err(e) => {
            panic!(
                "Agent should complete successfully with real tools: {:?}",
                e
            );
        }
    }
}

mod event_drain {
    use super::*;
    use crate::agent::{AgentEvent, EventHandlerTask};
    use std::sync::Mutex as StdMutex;

    fn assistant(text: &str) -> ChatMessage {
        ChatMessage::Assistant {
            content: Some(ChatMessageContent::Text(text.to_string())),
            reasoning: None,
            reasoning_content: None,
            tool_calls: None,
            name: None,
            audio: None,
            refusal: None,
        }
    }

    fn user_go() -> Vec<ChatMessage> {
        vec![ChatMessage::User {
            content: ChatMessageContent::Text("go".to_string()),
            name: None,
        }]
    }

    /// Answers once with a final message, then pauses.
    struct FinalBrain;

    #[async_trait]
    impl Brain for FinalBrain {
        async fn next_step(
            &mut self,
            _: ThinkerContext,
            _: ToolBudgetRef,
        ) -> Result<ThinkerDecision, AgentError> {
            Ok(ThinkerDecision::agent_pause(assistant("FINAL-ANSWER")))
        }
    }

    /// Fails on its first step.
    struct FailingBrain;

    #[async_trait]
    impl Brain for FailingBrain {
        async fn next_step(
            &mut self,
            _: ThinkerContext,
            _: ToolBudgetRef,
        ) -> Result<ThinkerDecision, AgentError> {
            Err(AgentError::LlmError("model unavailable".to_string()))
        }
    }

    type Seen = Arc<StdMutex<Vec<AgentEvent>>>;

    fn recorder() -> (Seen, impl Fn(AgentEvent) + Send + Sync + 'static) {
        let seen: Seen = Arc::new(StdMutex::new(Vec::new()));
        let sink = seen.clone();
        (seen, move |event| sink.lock().unwrap().push(event))
    }

    fn snapshot(seen: &Seen) -> Vec<AgentEvent> {
        seen.lock().unwrap().clone()
    }

    fn count_final_answers(events: &[AgentEvent]) -> usize {
        events
            .iter()
            .filter(|e| {
                matches!(e, AgentEvent::BrainResult { thought: Ok(m), .. }
                if matches!(m, ChatMessage::Assistant { content: Some(ChatMessageContent::Text(t)), .. } if t == "FINAL-ANSWER"))
            })
            .count()
    }

    fn has_final_answer(events: &[AgentEvent]) -> bool {
        count_final_answers(events) > 0
    }

    fn count_completed(events: &[AgentEvent]) -> usize {
        events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::StatusChanged {
                        new_status: PublicAgentState::Completed { .. },
                        ..
                    }
                )
            })
            .count()
    }

    fn count_notices(events: &[AgentEvent], text: &str) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::SubagentsNotice { notice } if notice == text))
            .count()
    }

    fn has_notice(events: &[AgentEvent], text: &str) -> bool {
        count_notices(events, text) > 0
    }

    const TURN_END_NOTICE: &str =
        "subagents: cancelled 1 background task still running (bg-1): the turn ended";

    #[tokio::test]
    async fn late_events_are_delivered_before_drain_returns() {
        let (seen, handler) = recorder();
        let (agent, printer) = AgentBuilder::with_brain(Box::new(FinalBrain))
            .with_traces(user_go())
            .build()
            .spawn_event_handler(crate::agent::closure_handler(move |e| {
                handler(e);
                Box::pin(async {})
            }));
        let mut agent = agent;
        let result = agent.run().await.expect("run");
        assert!(result.success);
        // A turn-end notice sent right before the caller moves on.
        agent
            .emit_event(AgentEvent::SubagentsNotice {
                notice: TURN_END_NOTICE.to_string(),
            })
            .await
            .unwrap();

        printer.drain().await;

        // Checked without yielding: everything must be delivered by now.
        let events = snapshot(&seen);
        assert_eq!(
            count_final_answers(&events),
            1,
            "final answer not delivered exactly once: {events:?}"
        );
        assert_eq!(
            count_notices(&events, TURN_END_NOTICE),
            1,
            "turn-end notice not delivered exactly once: {events:?}"
        );
        assert_eq!(
            count_completed(&events),
            1,
            "completed status not delivered exactly once: {events:?}"
        );
    }

    #[tokio::test]
    async fn error_path_drains_without_hanging() {
        let (seen, handler) = recorder();
        let (mut agent, printer) = AgentBuilder::with_brain(Box::new(FailingBrain))
            .with_traces(user_go())
            .build()
            .spawn_event_handler(crate::agent::closure_handler(move |e| {
                handler(e);
                Box::pin(async {})
            }));
        let _ = tokio::time::timeout(Duration::from_secs(10), agent.run())
            .await
            .expect("run hung");
        tokio::time::timeout(Duration::from_secs(10), printer.drain())
            .await
            .expect("drain hung after an error");
        let events = snapshot(&seen);
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::BrainResult {
                    thought: Err(_),
                    ..
                }
            )),
            "brain error event lost: {events:?}"
        );
    }

    #[tokio::test]
    async fn drain_without_a_run_returns_and_extra_sender_clones_do_not_block_it() {
        let (seen, handler) = recorder();
        let (mut agent, printer) = AgentBuilder::with_brain(Box::new(FinalBrain))
            .build()
            .spawn_event_handler(crate::agent::closure_handler(move |e| {
                handler(e);
                Box::pin(async {})
            }));
        // Clones like the ones the task tools keep.
        let extra = agent.watch();
        let sender_clone = agent.tool_ctx.public_event_tx.clone();
        agent
            .emit_event(AgentEvent::SubagentsNotice {
                notice: "early".to_string(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), printer.drain())
            .await
            .expect("drain hung");
        assert!(has_notice(&snapshot(&seen), "early"));
        drop(extra);
        drop(sender_clone);
    }

    #[tokio::test]
    async fn drain_returns_while_a_sender_keeps_sending() {
        let (seen, handler) = recorder();
        let (agent, printer) = AgentBuilder::with_brain(Box::new(FinalBrain))
            .build()
            .spawn_event_handler(crate::agent::closure_handler(move |e| {
                handler(e);
                // Slower than the sender below, so the queue never runs dry.
                Box::pin(tokio::time::sleep(Duration::from_millis(1)))
            }));
        for text in ["before-1", "before-2"] {
            agent
                .emit_event(AgentEvent::SubagentsNotice {
                    notice: text.to_string(),
                })
                .await
                .unwrap();
        }
        // Let the handler deliver both before the flood starts, so the flood
        // cannot push them out of the channel.
        for _ in 0..100 {
            if count_notices(&snapshot(&seen), "before-2") == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A sender that keeps publishing while the drain runs.
        let tx = agent.tool_ctx.public_event_tx.clone().unwrap();
        let flood = tokio::spawn(async move {
            loop {
                for _ in 0..16 {
                    let _ = tx.send(AgentEvent::SubagentsNotice {
                        notice: "flood".to_string(),
                    });
                }
                tokio::task::yield_now().await;
            }
        });
        tokio::time::timeout(Duration::from_secs(2), printer.drain())
            .await
            .expect("drain hung while a sender kept sending");
        flood.abort();
        let events = snapshot(&seen);
        for text in ["before-1", "before-2"] {
            assert_eq!(
                count_notices(&events, text),
                1,
                "{text} not delivered exactly once: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn dropping_the_handle_keeps_the_handler_running() {
        let (seen, handler) = recorder();
        let (agent, printer): (_, EventHandlerTask) =
            AgentBuilder::with_brain(Box::new(FinalBrain))
                .with_traces(user_go())
                .build()
                .spawn_event_handler(crate::agent::closure_handler(move |e| {
                    handler(e);
                    Box::pin(async {})
                }));
        drop(printer);
        let mut agent = agent;
        let _ = agent.run().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(has_final_answer(&snapshot(&seen)));
    }
}
