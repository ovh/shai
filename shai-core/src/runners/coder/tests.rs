use super::coder::CoderBrain;
use crate::agent::brain::ToolBudgetRef;
use crate::agent::{Agent, Brain, StdoutEventManager, ThinkerContext};
use crate::tools::AnyTool;
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use shai_llm::client::LlmClient;
use shai_llm::ToolCallMethod;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::RwLock;

use crate::runners::test_helpers::{get_llm, init_test_logging, DIR_TEST_MUTEX};

// Helper function to create a coder agent with full toolbox
async fn create_coder_agent_with_goal(goal: &str) -> impl Agent {
    let (llm_client, model) = get_llm().await.expect("No LLM provider available");
    println!("using model: {:?}", model);

    // Create shared storage for todo tools
    let todo_storage = Arc::new(crate::tools::TodoStorage::new());

    // Create shared operation log for file system tools
    let fs_log = Arc::new(crate::tools::FsOperationLog::new());

    let bash = Box::new(crate::tools::BashTool::new());
    let edit = Box::new(crate::tools::EditTool::new(fs_log.clone()));
    let fetch = Box::new(crate::tools::FetchTool::new());
    let find = Box::new(crate::tools::FindTool::new());
    let ls = Box::new(crate::tools::LsTool::new());
    let read = Box::new(crate::tools::ReadTool::new(fs_log.clone()));
    let todoread = Box::new(crate::tools::TodoReadTool::new(todo_storage.clone()));
    let todowrite = Box::new(crate::tools::TodoWriteTool::new(todo_storage.clone()));
    let write = Box::new(crate::tools::WriteTool::new(fs_log.clone()));
    let toolbox: Vec<Box<dyn AnyTool>> = vec![
        bash, edit, fetch, find, ls, read, todoread, todowrite, write,
    ];

    crate::agent::AgentBuilder::with_brain(Box::new(CoderBrain::new(llm_client, model)))
        .goal(goal)
        .tools(toolbox)
        .sudo()
        .build()
}

#[tokio::test]
async fn test_coder_brain_creation() {
    let (_llm_client, _model) = get_llm().await.expect("No LLM provider available");
    let llm_client = Arc::new(LlmClient::first_from_env().expect("No LLM provider available"));
    let model = llm_client.default_model().await.expect("default model");

    let brain = CoderBrain::new(llm_client, model.clone());

    assert_eq!(brain.model, model);
}

#[tokio::test]
async fn test_coder_brain_think_simple() {
    let (llm_client, model) = get_llm().await.expect("No LLM provider available");
    let mut brain = CoderBrain::new(llm_client, model);

    // Create test context with a simple message
    let context = ThinkerContext {
        trace: vec![ChatMessage::User {
            content: ChatMessageContent::Text("Say hello".to_string()),
            name: None,
        }],
        available_tools: vec![],
        method: ToolCallMethod::FunctionCall,
        max_trace_chars: 50000,
        temperature: 0.0,
        reasoning_effort: None,
        is_plan_mode: false,
        active_prompts: vec![],
        tool_call_metadata: Arc::new(RwLock::new(std::collections::HashMap::new())),
        advisor_note: None,
    };

    let result = brain
        .next_step(
            context,
            crate::agent::brain::ToolBudgetRef {
                count: 0,
                max_calls: None,
                soft_limit: None,
            },
        )
        .await;
    assert!(
        result.is_ok(),
        "Brain should successfully process simple message {:?}",
        result
    );
    let response = result.unwrap().unwrap();
    match response {
        ChatMessage::Assistant { content, .. } => {
            assert!(content.is_some(), "Assistant should provide content");
        }
        _ => panic!("Expected Assistant message"),
    }
}

// Integration tests with real coding tasks and temporary files

#[tokio::test]
async fn test_coder_integration_simple_file_creation() {
    init_test_logging();
    let _guard = DIR_TEST_MUTEX.lock().await;
    // Create a temporary directory for this test
    let temp_dir = TempDir::new().expect("Failed to create temp directory");
    let temp_path = temp_dir.path();

    // Change to the temporary directory
    std::env::set_current_dir(temp_path).expect("Failed to change directory");

    // Create a coder agent with full toolbox and goal
    let agent = create_coder_agent_with_goal(
        "Create a Python file called 'hello.py' that prints 'Hello, World!' when executed. The file should contain a proper function and a main guard."
    ).await;

    println!(
        "🧪 Test: Creating hello.py in temp directory: {:?}",
        temp_path
    );

    // Run the agent with stdout event streaming
    let result = agent
        .with_event_handler(StdoutEventManager::new())
        .run()
        .await;

    // Verify the agent completed successfully
    assert!(result.is_ok(), "Coder agent should complete successfully");
    let agent_result = result.unwrap();
    assert!(agent_result.success, "Agent should report success");

    println!(
        "📝 Agent completed with {} messages",
        agent_result.trace.len()
    );

    // Verify the file was created
    let hello_py_path = temp_path.join("hello.py");
    assert!(
        hello_py_path.exists(),
        "hello.py should be created in temp directory"
    );

    // Read and verify the file content
    let content = std::fs::read_to_string(&hello_py_path).expect("Should be able to read hello.py");

    println!("📄 Created file content:\n{}", content);

    // Basic checks for expected content
    assert!(
        content.contains("Hello, World!"),
        "File should contain 'Hello, World!'"
    );
    assert!(
        content.contains("def ") || content.contains("print"),
        "File should contain function or print statement"
    );

    // Cleanup is automatic when TempDir is dropped
}

#[tokio::test]
async fn test_multi_turn_conversation() {
    init_test_logging();
    let _guard = DIR_TEST_MUTEX.lock().await;
    // Create a temporary directory for this test
    let temp_dir = TempDir::new().expect("Failed to create temp directory");
    let temp_path = temp_dir.path();
    std::env::set_current_dir(temp_path).expect("Failed to change directory");

    // Create a coder agent with full toolbox and goal
    let goal = "Create a Python file called 'hello.py' that prints 'Hello, World!' when executed.";
    let mut agent = create_coder_agent_with_goal(goal).await;

    // get a controller
    let controller = agent.controller();

    ////////////// TURN 1
    // Run the agent with stdout event streaming
    println!("> {}", goal);
    let _result = tokio::spawn(async move {
        agent
            .with_event_handler(StdoutEventManager::new())
            .run()
            .await
    });
    let _ = controller.wait_turn(None).await;

    // Verify the file was created
    let hello_py_path = temp_path.join("hello.py");
    assert!(
        hello_py_path.exists(),
        "hello.py should be created in temp directory"
    );

    // Read and verify the file content
    let content = std::fs::read_to_string(&hello_py_path).expect("Should be able to read hello.py");

    // Basic checks for expected content
    assert!(
        content.contains("Hello, World!"),
        "File should contain 'Hello, World!'"
    );
    assert!(
        content.contains("def ") || content.contains("print"),
        "File should contain function or print statement"
    );

    ////////////// TURN 2
    println!("> modify the file so that the text output in green");
    let _ = controller
        .send_user_input("I want the text to be output in green".to_string())
        .await;
    let _ = controller.wait_turn(None).await;
}

#[tokio::test]
async fn test_coder_integration_bug_fix_task() {
    init_test_logging();
    let _guard = DIR_TEST_MUTEX.lock().await;
    // Create a temporary directory for this test
    let temp_dir = TempDir::new().expect("Failed to create temp directory");
    let temp_path = temp_dir.path();

    // Change to the temporary directory
    std::env::set_current_dir(temp_path).expect("Failed to change directory");

    // Create a buggy Python file
    let buggy_code = r#"def calculate_average(numbers):
    total = 0
    for num in numbers:
        total += num
    return total / 0  # Bug: division by zero instead of len(numbers)

def main():
    data = [1, 2, 3, 4, 5]
    avg = calculate_average(data)
    print(f"Average: {avg}")

if __name__ == "__main__":
    main()
"#;

    let buggy_file_path = temp_path.join("calculator.py");
    std::fs::write(&buggy_file_path, buggy_code).expect("Failed to write buggy file");

    println!("🐛 Created buggy file: {:?}", buggy_file_path);

    // Create a coder agent with full toolbox and goal
    let agent = create_coder_agent_with_goal(
        "There's a bug in calculator.py. Please read the file, identify the bug, and fix it so the code calculates the average correctly."
    ).await;

    println!("🧪 Test: Fixing bug in calculator.py");

    // Run the agent with stdout event streaming
    let result = agent
        .with_event_handler(StdoutEventManager::new())
        .run()
        .await;

    // Verify the agent completed successfully
    assert!(result.is_ok(), "Coder agent should complete successfully");
    let agent_result = result.unwrap();
    assert!(agent_result.success, "Agent should report success");

    println!(
        "🔧 Agent completed bug fix with {} messages",
        agent_result.trace.len()
    );
    println!("{:#?}", agent_result.trace);

    // Verify the file still exists
    assert!(buggy_file_path.exists(), "calculator.py should still exist");

    // Read the fixed content
    let fixed_content = std::fs::read_to_string(&buggy_file_path)
        .expect("Should be able to read fixed calculator.py");

    // Verify the bug was fixed
    assert!(
        !fixed_content.contains("/ 0"),
        "Division by zero should be fixed"
    );
    assert!(
        fixed_content.contains("len(numbers)") || fixed_content.contains("count"),
        "Should use proper length calculation"
    );
    assert!(
        fixed_content.contains("calculate_average"),
        "Function should still exist"
    );
    assert!(
        fixed_content.contains("def main"),
        "Main function should still exist"
    );

    // Cleanup is automatic when TempDir is dropped
}

#[test]
fn session_effort_applies_unless_the_brain_sets_one() {
    use crate::tools::task::ThinkingLevel;
    use openai_dive::v1::resources::shared::ReasoningEffort;

    let llm = Arc::new(LlmClient::ollama("http://127.0.0.1:9/v1".to_string()));
    let brain = CoderBrain::new(llm.clone(), "m".to_string());
    assert_eq!(brain.effective_reasoning_effort(None), None);
    assert_eq!(
        brain.effective_reasoning_effort(Some(ThinkingLevel::High)),
        Some(ReasoningEffort::High)
    );
    assert_eq!(
        brain.effective_reasoning_effort(Some(ThinkingLevel::Off)),
        Some(ReasoningEffort::None)
    );

    let set = CoderBrain::new(llm.clone(), "m".to_string())
        .with_reasoning_effort(Some(ReasoningEffort::Low));
    assert_eq!(
        set.effective_reasoning_effort(Some(ThinkingLevel::High)),
        Some(ReasoningEffort::Low)
    );

    // `with_reasoning_effort(None)` leaves the field unset, so the session
    // level applies.
    let unset = CoderBrain::new(llm, "m".to_string()).with_reasoning_effort(None);
    assert_eq!(
        unset.effective_reasoning_effort(Some(ThinkingLevel::High)),
        Some(ReasoningEffort::High)
    );
}

#[test]
fn directly_set_reasoning_effort_wins_and_is_sent_without_session_effort() {
    use crate::tools::task::ThinkingLevel;
    use openai_dive::v1::resources::shared::ReasoningEffort;

    let llm = Arc::new(LlmClient::ollama("http://127.0.0.1:9/v1".to_string()));
    let mut brain = CoderBrain::new(llm, "m".to_string());
    brain.reasoning_effort = Some(ReasoningEffort::Low);

    assert_eq!(
        brain.effective_reasoning_effort(Some(ThinkingLevel::High)),
        Some(ReasoningEffort::Low)
    );
    assert_eq!(
        brain.effective_reasoning_effort(None),
        Some(ReasoningEffort::Low)
    );
}

#[test]
fn coder_brain_can_be_built_with_a_struct_literal() {
    let llm = Arc::new(LlmClient::ollama("http://127.0.0.1:9/v1".to_string()));
    // Every field is public, so callers outside the crate can still build a
    // `CoderBrain` with a struct literal.
    let brain = CoderBrain {
        llm,
        model: "m".to_string(),
        system_prompt_template: "{{CODER_BASE_PROMPT}}".to_string(),
        temperature: 0.0,
        cached_prompt: None,
        reasoning_effort: None,
    };
    assert_eq!(brain.model, "m");
    assert_eq!(brain.reasoning_effort, None);
}

#[tokio::test]
async fn session_effort_is_sent_and_auto_clears_it() {
    use crate::agent::scripted_llm::{text, Script};
    use crate::agent::{Agent, AgentBuilder};
    use crate::tools::task::ThinkingLevel;
    use openai_dive::v1::resources::shared::ReasoningEffort;

    let script = Script::new(vec![text("one"), text("two"), text("three")]);
    let mut agent = AgentBuilder::with_brain(Box::new(CoderBrain::new(
        script.client("main"),
        "main-model".to_string(),
    )))
    .goal("first")
    .sudo()
    .build();
    *agent.reasoning_effort.write().await = Some(ThinkingLevel::High);

    let mut controller = agent.controller();
    let handle = tokio::spawn(async move { agent.run().await });
    controller.wait_turn(Some(5000)).await.unwrap();
    assert_eq!(
        script.served()[0].reasoning_effort,
        Some(ReasoningEffort::High)
    );

    controller
        .set_reasoning_effort(Some(ThinkingLevel::Low))
        .await
        .unwrap();
    controller
        .send_user_input("second".to_string())
        .await
        .unwrap();
    controller.wait_turn(Some(5000)).await.unwrap();
    assert_eq!(
        script.served()[1].reasoning_effort,
        Some(ReasoningEffort::Low)
    );

    controller.set_reasoning_effort(None).await.unwrap();
    assert_eq!(controller.reasoning_effort().await.unwrap(), None);
    controller
        .send_user_input("third".to_string())
        .await
        .unwrap();
    controller.wait_turn(Some(5000)).await.unwrap();
    assert_eq!(script.served()[2].reasoning_effort, None);

    controller.drop().await.ok();
    let _ = handle.await;
}
