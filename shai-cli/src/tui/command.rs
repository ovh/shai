use shai_llm::ToolCallMethod;
use std::{io, time::Duration};

use super::session_picker::SessionPicker;
use super::theme::Theme;
use crate::tui::App;

#[derive(Clone)]
pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub args: &'static [&'static str],
}

const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "/exit",
        description: "exit from the tui",
        args: &[],
    },
    CommandDef {
        name: "/tc",
        description: "set the tool call method: [auto | fc | fc2 | so]",
        args: &["method"],
    },
    CommandDef {
        name: "/temp",
        description: "set the sampling temperature (e.g. /temp 0.3)",
        args: &["temperature"],
    },
    CommandDef {
        name: "/tokens",
        description: "display token usage (input/output)",
        args: &[],
    },
    CommandDef {
        name: "/theme",
        description: "set theme: [dark | light | toggle]",
        args: &["mode"],
    },
    CommandDef {
        name: "/restore",
        description: "restore a previous session",
        args: &[],
    },
    CommandDef {
        name: "/session",
        description: "open the session picker",
        args: &[],
    },
    CommandDef {
        name: "/pwd",
        description: "show current working directory",
        args: &[],
    },
    CommandDef {
        name: "/latest",
        description: "restore the most recent session",
        args: &[],
    },
    CommandDef {
        name: "/skills",
        description: "list available skills",
        args: &[],
    },
    CommandDef {
        name: "/regenerate",
        description: "regenerate the last response",
        args: &[],
    },
    CommandDef {
        name: "/tools",
        description: "list all registered tools",
        args: &[],
    },
    CommandDef {
        name: "/mcp",
        description: "list MCP servers and connection status",
        args: &[],
    },
    CommandDef {
        name: "/auth",
        description: "configure AI provider",
        args: &[],
    },
    CommandDef {
        name: "/effort",
        description: "set reasoning effort: [auto | off | none | minimal | low | medium | high]",
        args: &["level"],
    },
    CommandDef {
        name: "/agent",
        description: "switch agent",
        args: &[],
    },
];

pub struct CommandRegistry;

impl CommandRegistry {
    pub fn commands() -> &'static [CommandDef] {
        COMMANDS
    }

    pub async fn dispatch(command: &str, app: &mut App<'_>) -> io::Result<()> {
        let mut parts = command.split_whitespace();
        let cmd = parts.next().unwrap();
        let args: Vec<&str> = parts.collect();

        match cmd {
            "/exit" => {
                app.ui_state.exit = true;
            }
            "/tc" => {
                if let Some(ref agent) = app.agent {
                    match args.into_iter().next() {
                        Some("auto") => {
                            if let Ok(method) = agent
                                .controller
                                .set_method(Some(ToolCallMethod::Auto))
                                .await
                            {
                                app.notify(
                                    "llm will now try all method for tool calls",
                                    Duration::from_secs(3),
                                );
                                app.input.set_tool_call_method(method);
                                app.status_bar
                                    .set_tool_call_method(app.input.tool_call_method_str());
                            }
                        }
                        Some("fc") => {
                            if let Ok(method) = agent
                                .controller
                                .set_method(Some(ToolCallMethod::FunctionCall))
                                .await
                            {
                                app.notify(
                                    "llm will now use function calling api for tool calls",
                                    Duration::from_secs(3),
                                );
                                app.input.set_tool_call_method(method);
                                app.status_bar
                                    .set_tool_call_method(app.input.tool_call_method_str());
                            }
                        }
                        Some("fc2") => {
                            if let Ok(method) = agent
                                .controller
                                .set_method(Some(ToolCallMethod::FunctionCallRequired))
                                .await
                            {
                                app.notify("llm will now use function calling in required mode for tool calls", Duration::from_secs(3));
                                app.input.set_tool_call_method(method);
                                app.status_bar
                                    .set_tool_call_method(app.input.tool_call_method_str());
                            }
                        }
                        Some("so") => {
                            if let Ok(method) = agent
                                .controller
                                .set_method(Some(ToolCallMethod::StructuredOutput))
                                .await
                            {
                                app.notify(
                                    "llm will now use structured output for tool calls",
                                    Duration::from_secs(3),
                                );
                                app.input.set_tool_call_method(method);
                                app.status_bar
                                    .set_tool_call_method(app.input.tool_call_method_str());
                            }
                        }
                        _ => {}
                    }
                }
            }
            "/regenerate" => {
                if let Some(ref agent) = app.agent {
                    let _ = agent.controller.regenerate().await;
                    app.notify("Regenerating last response...", Duration::from_secs(2));
                }
            }
            "/temp" => {
                if let Some(ref agent) = app.agent {
                    match args.into_iter().next() {
                        Some(temp_str) => match temp_str.parse::<f32>() {
                            Ok(temp) => match agent.controller.set_temperature(temp).await {
                                Ok(temp) => {
                                    app.notify(
                                        &format!("Temperature set to {:.1}", temp),
                                        Duration::from_secs(2),
                                    );
                                }
                                Err(e) => {
                                    app.notify(
                                        &format!("Failed to set temperature: {}", e),
                                        Duration::from_secs(3),
                                    );
                                }
                            },
                            Err(_) => {
                                app.notify("Usage: /temp <float>", Duration::from_secs(3));
                            }
                        },
                        None => {
                            app.notify("Usage: /temp <float>", Duration::from_secs(3));
                        }
                    }
                }
            }
            "/tokens" => {
                let tc = app.agent_state.token_counter();
                let msg = format!(
                    "\x1b[1mToken Usage:\x1b[0m\n  \x1b[36m\u{2022}\x1b[0m Input:    {}\n  \x1b[36m\u{2022}\x1b[0m Output:   {}\n  \x1b[36m\u{2022}\x1b[0m Cached:   {}\n  \x1b[36m\u{2022}\x1b[0m Total:    {}",
                    tc.input_tokens(),
                    tc.output_tokens(),
                    tc.cached_tokens(),
                    tc.total()
                );
                app.renderer.history_mut().add_system_text(&msg);
            }
            "/theme" => match args.into_iter().next() {
                Some("dark") => {
                    *app.status_bar.theme_mut() = Theme::Dark;
                    let new_palette = app.status_bar.palette();
                    app.input.set_palette(new_palette);
                    app.notify("Theme set to dark", Duration::from_secs(2));
                }
                Some("light") => {
                    *app.status_bar.theme_mut() = Theme::Light;
                    let new_palette = app.status_bar.palette();
                    app.input.set_palette(new_palette);
                    app.notify("Theme set to light", Duration::from_secs(2));
                }
                Some("toggle") => {
                    app.status_bar.theme_mut().toggle();
                    let new_palette = app.status_bar.palette();
                    app.input.set_palette(new_palette);
                    let theme_name = match app.status_bar.theme() {
                        Theme::Dark => "dark",
                        Theme::Light => "light",
                    };
                    app.notify(
                        &format!("Theme toggled to {}", theme_name),
                        Duration::from_secs(2),
                    );
                }
                _ => {
                    app.notify("Usage: /theme [dark|light|toggle]", Duration::from_secs(3));
                }
            },
            "/restore" => {
                let sessions = shai_core::session::SessionPersist::list_sessions();
                match sessions {
                    Ok(sessions) if !sessions.is_empty() => {
                        if let Some(arg) = args.into_iter().next() {
                            let selected = arg
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| {
                                    if idx > 0 && idx <= sessions.len() {
                                        Some(&sessions[idx - 1])
                                    } else {
                                        None
                                    }
                                })
                                .or_else(|| {
                                    sessions.iter().find(|s| s.session_id.starts_with(arg))
                                });

                            if let Some(session) = selected {
                                let agent_name = app.agent_meta.name().map(|s| s.to_string());
                                if !app.may_replace_agent(agent_name.as_deref()) {
                                    return Ok(());
                                }
                                app.notify(
                                    &format!("Restoring session {}...", &session.session_id[..8]),
                                    Duration::from_secs(2),
                                );

                                if let Some(agent) = app.agent.take() {
                                    let _ = agent.controller.terminate().await;
                                }

                                app.session_options.reset_prewalk_signals();
                                app.start_agent(agent_name.as_deref()).await.map_err(|e| {
                                    io::Error::other(format!("Failed to start agent: {}", e))
                                })?;

                                if let Some(ref agent) = app.agent {
                                    let _ =
                                        agent.controller.load_trace(session.trace.clone()).await;
                                }

                                app.agent_state
                                    .session_manager_mut()
                                    .set_session_id(&session.session_id);
                                app.render_restored_trace(&session.trace);

                                app.notify(
                                    &format!("Session {} restored", &session.session_id[..8]),
                                    Duration::from_secs(2),
                                );
                            } else {
                                app.notify("Invalid session number", Duration::from_secs(2));
                            }
                        } else {
                            let palette = app.status_bar.palette();
                            app.ui_state.session_picker =
                                Some(SessionPicker::new(sessions.clone(), palette));
                        }
                    }
                    Ok(_) => {
                        app.notify("No saved sessions found", Duration::from_secs(2));
                    }
                    Err(e) => {
                        app.notify(
                            &format!("Failed to list sessions: {}", e),
                            Duration::from_secs(3),
                        );
                    }
                }
            }
            "/session" => {
                let sessions = shai_core::session::SessionPersist::list_sessions();
                match sessions {
                    Ok(sessions) if !sessions.is_empty() => {
                        let palette = app.status_bar.palette();
                        app.ui_state.session_picker = Some(SessionPicker::new(sessions, palette));
                    }
                    Ok(_) => {
                        app.notify("No saved sessions found", Duration::from_secs(2));
                    }
                    Err(e) => {
                        app.notify(
                            &format!("Failed to list sessions: {}", e),
                            Duration::from_secs(3),
                        );
                    }
                }
            }
            "/pwd" => match std::env::current_dir() {
                Ok(cwd) => {
                    app.renderer
                        .history_mut()
                        .add_system_text(&cwd.display().to_string());
                }
                Err(_) => {
                    app.notify("Failed to get current directory", Duration::from_secs(3));
                }
            },
            "/latest" => match shai_core::session::SessionPersist::list_sessions() {
                Ok(sessions) if !sessions.is_empty() => {
                    let session = &sessions[0];
                    let agent_name = app.agent_meta.name().map(|s| s.to_string());
                    if !app.may_replace_agent(agent_name.as_deref()) {
                        return Ok(());
                    }
                    app.notify(
                        &format!("Restoring session {}...", &session.session_id[..8]),
                        Duration::from_secs(2),
                    );

                    if let Some(agent) = app.agent.take() {
                        let _ = agent.controller.terminate().await;
                    }

                    app.session_options.reset_prewalk_signals();
                    app.start_agent(agent_name.as_deref())
                        .await
                        .map_err(|e| io::Error::other(format!("Failed to start agent: {}", e)))?;

                    if let Some(ref agent) = app.agent {
                        let _ = agent.controller.load_trace(session.trace.clone()).await;
                    }

                    app.agent_state
                        .session_manager_mut()
                        .set_session_id(&session.session_id);
                    app.render_restored_trace(&session.trace);

                    app.notify(
                        &format!("Session {} restored", &session.session_id[..8]),
                        Duration::from_secs(2),
                    );
                }
                Ok(_) => {
                    app.notify("No saved sessions found", Duration::from_secs(2));
                }
                Err(e) => {
                    app.notify(
                        &format!("Failed to list sessions: {}", e),
                        Duration::from_secs(3),
                    );
                }
            },
            "/skills" => {
                let skills = shai_core::tools::skills::discovery::discover_skills();
                if skills.is_empty() {
                    app.notify("No skills found.", Duration::from_secs(3));
                } else {
                    let mut msg = String::from("\x1b[1mAvailable skills:\x1b[0m\n");
                    for skill in &skills {
                        if skill.description.is_empty() {
                            msg.push_str(&format!(
                                "  \x1b[36m\u{2022}\x1b[0m {} \x1b[90m({})\x1b[0m\n",
                                skill.name,
                                skill.source()
                            ));
                        } else {
                            msg.push_str(&format!(
                                "  \x1b[36m\u{2022}\x1b[0m \x1b[1m{}\x1b[0m \u{2014} {} \x1b[90m({})\x1b[0m\n",
                                skill.name,
                                skill.description,
                                skill.source()
                            ));
                        }
                    }
                    app.renderer.history_mut().add_system_text(&msg);
                }
            }
            "/tools" => {
                let tools = app
                    .agent
                    .as_ref()
                    .map(|a| a.tools.clone())
                    .unwrap_or_default();
                if tools.is_empty() {
                    app.notify("No tools available.", Duration::from_secs(2));
                } else {
                    let mut msg = String::from("\x1b[1mAvailable tools:\x1b[0m\n");
                    for (name, desc) in &tools {
                        msg.push_str(&format!(
                            "  \x1b[36m\u{2022}\x1b[0m \x1b[1m{}\x1b[0m \u{2014} {}\n",
                            name, desc
                        ));
                    }
                    app.renderer.history_mut().add_system_text(&msg);
                }
            }
            "/mcp" => {
                let mcp = app.agent_state.mcp_manager();
                if mcp.is_empty() {
                    app.notify("No MCP servers configured.", Duration::from_secs(3));
                } else {
                    let msg = format!("{}", mcp);
                    app.renderer.history_mut().add_system_text(&msg);
                }
            }
            "/auth" => {
                // Save agent name and trace before reconfiguring
                let agent_name = app.agent_meta.name().map(|s| s.to_string());
                let trace = if let Some(ref agent) = app.agent {
                    agent.controller.get_trace().await.ok()
                } else {
                    None
                };

                // Terminate current agent
                if let Some(agent) = app.agent.take() {
                    let _ = agent.controller.terminate().await;
                    let _ = agent.handle.await;
                }

                // Run auth TUI. Suspend the main event reader first: crossterm
                // only supports one event reader at a time, and the idle main
                // reader would keep its lock held, deadlocking the auth view's
                // own EventStream (black screen until a key press).
                app.suspend_event_reader();
                let mut auth = crate::tui::auth::auth::AppAuth::new();
                auth.run().await;
                app.resume_event_reader();

                // Recreate agent. `start_agent` resolves what the session was
                // asked for against the config as it is now.
                match app.start_agent(agent_name.as_deref()).await {
                    Ok(_) => {
                        if let Some(trace) = trace {
                            if let Some(ref agent) = app.agent {
                                let _ = agent.controller.load_trace(trace).await;
                            }
                        }
                        app.notify("Provider configuration updated", Duration::from_secs(2));
                    }
                    // Say why there is no agent, instead of reporting an
                    // update that started nothing.
                    Err(error) => app
                        .session_notices
                        .push(format!("no agent was started: {error}")),
                }
            }
            "/agent" => {
                app.ui_state.agent_picker = Some(super::agent_picker::AgentPicker::new(
                    app.status_bar.palette(),
                ));
            }
            "/effort" => {
                if let Some(ref agent) = app.agent {
                    match args.as_slice() {
                        [] => match agent.controller.reasoning_effort().await {
                            Ok(None) => {
                                app.notify(
                                    "Reasoning effort: auto (default)",
                                    Duration::from_secs(3),
                                );
                            }
                            Ok(Some(level)) => {
                                app.notify(
                                    &format!("Reasoning effort: {}", level.as_str()),
                                    Duration::from_secs(3),
                                );
                            }
                            Err(e) => {
                                app.notify(
                                    &format!("Failed to read reasoning effort: {}", e),
                                    Duration::from_secs(3),
                                );
                            }
                        },
                        [level_str] => {
                            match shai_core::tools::task::ThinkingLevel::parse(level_str) {
                                Ok(effort) => {
                                    match agent.controller.set_reasoning_effort(effort).await {
                                        Ok(set) => {
                                            app.session_effort = set;
                                            let shown = match set {
                                                None => "auto (default)".to_string(),
                                                Some(level) => level.as_str().to_string(),
                                            };
                                            app.notify(
                                                &format!("Reasoning effort set to {}", shown),
                                                Duration::from_secs(2),
                                            );
                                        }
                                        Err(e) => {
                                            app.notify(
                                                &format!("Failed to set reasoning effort: {}", e),
                                                Duration::from_secs(3),
                                            );
                                        }
                                    }
                                }
                                Err(_) => {
                                    app.notify(
                                        "Usage: /effort [auto|off|none|minimal|low|medium|high]",
                                        Duration::from_secs(3),
                                    );
                                }
                            }
                        }
                        _ => {
                            app.notify(
                                "Usage: /effort [auto|off|none|minimal|low|medium|high]",
                                Duration::from_secs(3),
                            );
                        }
                    }
                }
            }
            _ => {
                app.notify("command unknown", Duration::from_secs(1));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::AppRunningAgent;
    use shai_core::agent::{
        Agent, AgentBuilder, AgentError, Brain, ThinkerContext, ThinkerDecision, ToolBudgetRef,
    };
    use shai_core::tools::task::ThinkingLevel;

    struct PauseBrain;

    #[async_trait::async_trait]
    impl Brain for PauseBrain {
        async fn next_step(
            &mut self,
            _: ThinkerContext,
            _: ToolBudgetRef,
        ) -> Result<ThinkerDecision, AgentError> {
            Ok(ThinkerDecision::agent_pause(
                openai_dive::v1::resources::chat::ChatMessage::Assistant {
                    content: None,
                    reasoning: None,
                    reasoning_content: None,
                    tool_calls: None,
                    name: None,
                    audio: None,
                    refusal: None,
                },
            ))
        }
    }

    async fn app_with_agent() -> App<'static> {
        let mut app = App::new();
        let mut agent = AgentBuilder::with_brain(Box::new(PauseBrain)).build();
        let controller = agent.controller();
        let events = agent.watch();
        let handle = tokio::spawn(async move {
            let _ = agent.run().await;
        });
        app.agent = Some(AppRunningAgent {
            handle,
            controller,
            events,
            tools: Vec::new(),
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        app
    }

    #[tokio::test]
    async fn effort_command_shows_sets_clears_and_rejects() {
        let mut app = app_with_agent().await;

        CommandRegistry::dispatch("/effort", &mut app)
            .await
            .unwrap();

        CommandRegistry::dispatch("/effort high", &mut app)
            .await
            .unwrap();
        assert_eq!(app.session_effort, Some(ThinkingLevel::High));
        assert_eq!(
            app.agent
                .as_ref()
                .unwrap()
                .controller
                .reasoning_effort()
                .await
                .unwrap(),
            Some(ThinkingLevel::High)
        );

        CommandRegistry::dispatch("/effort", &mut app)
            .await
            .unwrap();

        CommandRegistry::dispatch("/effort auto", &mut app)
            .await
            .unwrap();
        assert_eq!(app.session_effort, None);
        assert_eq!(
            app.agent
                .as_ref()
                .unwrap()
                .controller
                .reasoning_effort()
                .await
                .unwrap(),
            None
        );

        CommandRegistry::dispatch("/effort nope", &mut app)
            .await
            .unwrap();

        if let Some(agent) = app.agent.take() {
            let _ = agent.controller.terminate().await;
            let _ = agent.handle.await;
        }
    }

    #[tokio::test]
    async fn effort_command_rejects_extra_arguments() {
        let mut app = app_with_agent().await;

        CommandRegistry::dispatch("/effort high", &mut app)
            .await
            .unwrap();
        assert_eq!(app.session_effort, Some(ThinkingLevel::High));

        CommandRegistry::dispatch("/effort high low", &mut app)
            .await
            .unwrap();
        assert_eq!(app.session_effort, Some(ThinkingLevel::High));
        assert_eq!(
            app.agent
                .as_ref()
                .unwrap()
                .controller
                .reasoning_effort()
                .await
                .unwrap(),
            Some(ThinkingLevel::High)
        );

        if let Some(agent) = app.agent.take() {
            let _ = agent.controller.terminate().await;
            let _ = agent.handle.await;
        }
    }
}
