// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! `CoderBrain` can be built with a struct literal from outside the crate,
//! which needs every field to stay public.

use std::sync::Arc;

use shai_core::runners::coder::CoderBrain;
use shai_llm::client::LlmClient;

#[test]
fn coder_brain_struct_literal_compiles_outside_the_crate() {
    let brain = CoderBrain {
        llm: Arc::new(LlmClient::ollama("http://127.0.0.1:9/v1".to_string())),
        model: "m".to_string(),
        system_prompt_template: "{{CODER_BASE_PROMPT}}".to_string(),
        temperature: 0.0,
        cached_prompt: None,
        reasoning_effort: None,
    };
    assert_eq!(brain.model, "m");
    assert_eq!(brain.reasoning_effort, None);
}
