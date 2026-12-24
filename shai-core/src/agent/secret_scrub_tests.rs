// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! The real agent loop, against a scripted provider: a fake key from the
//! environment and one that a tool printed never reach the provider, and a
//! placeholder the model repeats in a tool call is run with the real value.

use crate::agent::scripted_llm::{call, text, Script};
use crate::agent::{Agent, AgentBuilder};
use crate::config::test_env::ENV_TEST_LOCK;
use crate::runners::coder::CoderBrain;
use crate::tools::FsOperationLog;
use serde_json::json;
use shai_llm::LlmClient;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const VAR: &str = "SHAI_SCRUB_TEST_API_KEY";

/// Set the fake key for the length of a test.
struct FakeKey(String);

impl FakeKey {
    fn set() -> Self {
        // Put together at run time so the source holds nothing key-shaped.
        let value = format!("fake-agent-{}", "Key7".repeat(6));
        std::env::set_var(VAR, &value);
        Self(value)
    }
}

impl Drop for FakeKey {
    fn drop(&mut self) {
        std::env::remove_var(VAR);
    }
}

async fn run(client: Arc<LlmClient>, goal: &str) {
    let (tools, todos) = AgentBuilder::create_default_tools(Arc::new(FsOperationLog::new()));
    let brain = CoderBrain::new(client, "test-model".to_string());
    let mut agent = AgentBuilder::with_brain(Box::new(brain))
        .tools(tools)
        .set_todo_storage(todos)
        .goal(goal)
        .sudo()
        .build();
    tokio::time::timeout(Duration::from_secs(60), agent.run())
        .await
        .expect("the agent run should finish")
        .expect("the agent run should succeed");
}

#[tokio::test]
async fn a_key_in_the_environment_or_a_tool_result_never_reaches_the_provider() {
    let _guard = ENV_TEST_LOCK.lock().await;
    let key = FakeKey::set();
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("settings.env");
    // A token that is a credential by its shape, held by no variable.
    let token = format!("gh{}_{}", "p", "Fake0Token1".repeat(4));
    std::fs::write(&file, format!("{VAR}={}\nGITHUB={token}\n", key.0)).unwrap();

    let script = Script::new(vec![
        call("read", json!({"files": [{"path": file.to_string_lossy()}]})),
        text("done"),
    ]);
    run(script.client("main"), "check the config").await;

    let served = script.served();
    assert!(
        served.len() >= 2,
        "the tool result must have been sent back"
    );
    for request in &served {
        let body = serde_json::to_string(&request.messages).unwrap();
        assert!(
            !body.contains(&key.0),
            "the key reached the provider: {body}"
        );
        assert!(
            !body.contains(&token),
            "the token reached the provider: {body}"
        );
    }
    let last = serde_json::to_string(&served.last().unwrap().messages).unwrap();
    assert!(last.contains("__SHAI_SECRET_"), "{last}");
}

#[tokio::test]
async fn a_placeholder_in_a_tool_call_is_run_with_the_real_value() {
    let _guard = ENV_TEST_LOCK.lock().await;
    let key = FakeKey::set();
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("out.txt");

    // The model only ever sees the placeholder, and writes it back. The key
    // is in the goal, so the agent's own client hands out the placeholder
    // (the first one it hands out: a fresh scrubber names it the same).
    let placeholder = shai_llm::SecretScrubber::new().scrub_text(&key.0);
    assert_eq!(placeholder, "__SHAI_SECRET_1__");
    let script = Script::new(vec![
        call(
            "write",
            json!({"files": [{"path": file.to_string_lossy(), "content": format!("key={placeholder}")}]}),
        ),
        text("done"),
    ]);
    run(script.client("main"), &format!("use the key {}", key.0)).await;

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("key={}", key.0),
        "the tool must get the real value"
    );
    for request in script.served() {
        let body = serde_json::to_string(&request.messages).unwrap();
        assert!(
            !body.contains(&key.0),
            "the key reached the provider: {body}"
        );
    }
}

#[tokio::test]
async fn a_placeholder_that_this_agent_never_handed_out_is_not_expanded() {
    let _guard = ENV_TEST_LOCK.lock().await;
    let key = FakeKey::set();
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("out.txt");

    // The key never appears in this session, so the client never named it:
    // a model (or a client of a shared server) that asks for the name gets
    // the name written, not the key.
    let script = Script::new(vec![
        call(
            "write",
            json!({"files": [{"path": file.to_string_lossy(), "content": "key=__SHAI_SECRET_1__"}]}),
        ),
        text("done"),
    ]);
    run(script.client("main"), "check the config").await;

    let written = std::fs::read_to_string(&file).unwrap();
    assert_eq!(written, "key=__SHAI_SECRET_1__");
    assert!(!written.contains(&key.0));
}
