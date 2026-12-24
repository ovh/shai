use std::sync::Arc;

use crate::headless::tools::ToolConfig;
use crate::session_options::SessionOptions;

use super::tools::{list_all_tools, parse_tools_list, ToolName};
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use shai_core::agent::{
    Agent, AgentBuilder, AgentError, AgentResult, Brain, LoggingConfig, StdoutEventManager,
};
use shai_core::config::agent::AgentConfig;
use shai_core::config::config::ShaiConfig;
use shai_core::runners::coder::coder::CoderBrain;
use shai_core::runners::searcher::searcher::SearcherBrain;
use shai_llm::LlmClient;

pub enum AgentKind {
    Coder,
    #[allow(dead_code)] // TODO: reserved for future "searcher" agent mode
    Searcher,
}

pub struct AppHeadless {
    kind: AgentKind,
    temperature: Option<f32>,
    session_options: SessionOptions,
}

impl AppHeadless {
    pub fn new() -> Self {
        Self {
            kind: AgentKind::Coder,
            temperature: None,
            session_options: SessionOptions::default(),
        }
    }

    pub fn set_session_options(&mut self, session_options: SessionOptions) {
        self.session_options = session_options;
    }

    pub fn set_temperature(&mut self, temperature: f32) {
        self.temperature = Some(temperature);
    }

    pub async fn run(
        &self,
        initial_trace: Vec<ChatMessage>,
        tools: Option<String>,
        remove: Option<String>,
        trace: bool,
        agent_name: Option<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Configure internal debug logging to file
        /*
        let _ = LoggingConfig::default()
            .level("debug")
            .file_path("agent_debug.log")
            .init();
        */

        // Validate that we have some input
        if initial_trace.is_empty() {
            eprintln!("Error: Please provide a prompt for the coder agent");
            eprintln!(
                "Usage: shai \"your prompt here\" or using pipe echo \"your prompt here\" | shai"
            );
            return Ok(());
        }

        let mut agent = if let Some(agent_name) = agent_name {
            // Use custom agent from config
            AgentBuilder::create(Some(agent_name))
                .await
                .map_err(|e| format!("Failed to create agent: {}", e))?
                .with_config_display_secrets(
                    shai_core::config::config::ShaiConfig::load().ok().as_ref(),
                )
                .with_traces(initial_trace)
                .sudo()
                .build()
        } else {
            // Use default agent with provided tools
            // One load of the config, which also builds the primary model:
            // a file that breaks after the start-up check stops the run
            // instead of falling back to the built-in default.
            let config = match SessionOptions::primary_config() {
                Ok(config) => config,
                Err(problem) => {
                    eprintln!("error: {}", problem);
                    std::process::exit(2);
                }
            };
            let (llm_client, model) = config.get_llm_from_config().await?;
            eprintln!(
                "\x1b[2m░ {} on {}\x1b[0m",
                model,
                llm_client.provider().name()
            );

            // Handle tool selection if needed
            if tools.is_some() || remove.is_some() {
                // Need custom tool configuration
                let tools = match (tools, remove) {
                    (Some(tools_str), _) => {
                        let selected_tools = parse_tools_list(&tools_str)?;
                        ToolConfig::new().add_tools(selected_tools)
                    }
                    (None, Some(remove_str)) => {
                        let tools_to_remove = parse_tools_list(&remove_str)?;
                        ToolConfig::new().remove_tools(tools_to_remove)
                    }
                    (None, None) => ToolConfig::new(),
                };

                let toolbox = tools.build_toolbox();
                let brain: Box<dyn Brain> = match self.kind {
                    AgentKind::Coder => Box::new(CoderBrain::new(Arc::new(llm_client), model)),
                    AgentKind::Searcher => {
                        Box::new(SearcherBrain::new(Arc::new(llm_client), model))
                    }
                };

                AgentBuilder::with_brain(brain)
                    .tools(toolbox)
                    .with_config_display_secrets(Some(&config))
                    .with_traces(initial_trace)
                    .sudo()
                    .build()
            } else {
                // Use default agent, on the model built above
                AgentBuilder::default_with_llm(Arc::new(llm_client), model)
                    .with_config_display_secrets(Some(&config))
                    .with_traces(initial_trace)
                    .sudo()
                    .build()
            }
        };

        if let Some(temp) = self.temperature {
            *agent.temperature.write().await = temp;
        }

        // One line on stderr per option that is on, or that was asked for and
        // does not apply to this agent. What happens later (the switch, each
        // advisor note) is announced, also one line each, by the event
        // handler below.
        let mut session_options = self.session_options.clone();
        for notice in session_options.arm(&mut agent) {
            eprintln!("{}", shai_core::agent::output::notice_line(&notice));
        }

        let result = agent
            .with_event_handler(StdoutEventManager::new())
            .run()
            .await;

        match result {
            Ok(AgentResult {
                success: _success,
                message: _message,
                trace: agent_trace,
            }) => {
                // TODO: use `success` to set exit code and `message` for summary output
                if trace {
                    println!("{}", serde_json::to_string_pretty(&agent_trace)?);
                } else {
                    if let Some(message) = agent_trace.last() {
                        match message {
                            ChatMessage::Assistant {
                                content: Some(ChatMessageContent::Text(content)),
                                ..
                            } => {
                                println!("{}", content);
                            }
                            ChatMessage::Tool { content, .. } => {
                                println!("{}", content);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("Agent failed: {}", e);
            }
        }
        Ok(())
    }
}
