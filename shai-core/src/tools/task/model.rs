// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Which model a subagent runs on.
//!
//! In order: the model pinned in the agent's file (each selector tried in
//! turn), then the router's suggestion (when the `subagent-router` role is
//! configured), then the parent agent's current model. A pinned list none of
//! whose entries can be used is an error, not a silent fallback, the same
//! rule the model roles follow. The router is only advice: anything it says
//! that is not one of the configured roles falls through to the parent's
//! model.

use super::definition::SubagentDefinition;
use crate::config::config::ShaiConfig;
use openai_dive::v1::resources::chat::{
    ChatCompletionParametersBuilder, ChatMessage, ChatMessageContent,
};
use shai_llm::LlmClient;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The model role asked which model a subagent should run on.
pub const ROUTER_ROLE: &str = "subagent-router";

/// How long the router may take before its suggestion is given up on.
pub const ROUTER_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest part of the task put in the router's request, in characters.
const ROUTER_TASK_CHARS: usize = 500;

/// Turns a model selector (a role name or `<provider>/<model>`) into a
/// client and the model name to send.
pub trait SubagentModels: Send + Sync {
    fn resolve(&self, selector: &str) -> Result<(Arc<LlmClient>, String), String>;

    /// The model of the [`ROUTER_ROLE`] role, when it is configured and
    /// usable.
    fn router(&self) -> Option<(Arc<LlmClient>, String)> {
        None
    }

    /// The names the router may answer with: the configured roles, except
    /// the router's own.
    fn candidates(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Resolves selectors through the user's config, like the model roles do:
/// [`ShaiConfig::resolve_model_target`], then [`crate::config::roles::ResolvedModel::bind`],
/// which builds the client from the config entry only.
pub struct ConfigModels {
    snapshot: Option<ShaiConfig>,
}

impl ConfigModels {
    /// Read the config file at each spawn.
    pub fn from_disk() -> Self {
        Self { snapshot: None }
    }

    /// Use an already loaded config.
    pub fn from_config(config: ShaiConfig) -> Self {
        Self {
            snapshot: Some(config),
        }
    }
}

impl ConfigModels {
    fn with_config<T>(
        &self,
        f: impl FnOnce(&ShaiConfig) -> Result<T, String>,
    ) -> Result<T, String> {
        match &self.snapshot {
            Some(config) => f(config),
            None => f(&ShaiConfig::load_for_roles().map_err(|e| e.to_string())?),
        }
    }
}

impl SubagentModels for ConfigModels {
    fn resolve(&self, selector: &str) -> Result<(Arc<LlmClient>, String), String> {
        self.with_config(|config| {
            let resolved = config
                .resolve_model_target(selector)
                .map_err(|e| e.to_string())?;
            let bound = resolved.bind().map_err(|e| e.to_string())?;
            Ok((bound.llm().clone(), bound.model().to_string()))
        })
    }

    fn router(&self) -> Option<(Arc<LlmClient>, String)> {
        let found = self.with_config(|config| {
            let Some(resolved) = config
                .resolve_role(ROUTER_ROLE)
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            let bound = resolved.bind().map_err(|e| e.to_string())?;
            Ok(Some((bound.llm().clone(), bound.model().to_string())))
        });
        match found {
            Ok(router) => router,
            Err(reason) => {
                tracing::debug!(target: "agent::subagent", reason = %super::catalog::notice_safe_bounded(&reason, 3 * 80), "subagent router not usable");
                None
            }
        }
    }

    fn candidates(&self) -> Vec<String> {
        self.with_config(|config| Ok(config.roles.names()))
            .unwrap_or_default()
            .into_iter()
            .filter(|name| name != ROUTER_ROLE)
            .collect()
    }
}

/// Where the chosen model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// `model:` in the agent file.
    Pinned,
    /// The router's suggestion.
    Router,
    /// The parent agent's current model.
    Parent,
}

impl fmt::Display for ModelSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ModelSource::Pinned => "pinned",
            ModelSource::Router => "router",
            ModelSource::Parent => "parent model",
        })
    }
}

/// The model a subagent will run on.
#[derive(Clone)]
pub struct ChosenModel {
    pub llm: Arc<LlmClient>,
    pub model: String,
    pub source: ModelSource,
    /// The selector that was used, when pinned or suggested.
    pub selector: Option<String>,
}

impl ChosenModel {
    /// `<provider>/<model>`, safe to show.
    pub fn label(&self) -> String {
        format!("{}/{}", self.llm.provider_name(), self.model)
    }
}

impl fmt::Debug for ChosenModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChosenModel")
            .field("label", &self.label())
            .field("source", &self.source)
            .finish()
    }
}

/// Pick the model for `def`. `parent` is the parent agent's current client
/// and model, if its brain reports one.
pub fn choose_model(
    def: &SubagentDefinition,
    models: &dyn SubagentModels,
    parent: Option<(Arc<LlmClient>, String)>,
) -> Result<ChosenModel, String> {
    let requested = if def.model.is_empty() {
        "(none pinned)".to_string()
    } else {
        def.model.join(", ")
    };

    let chosen = if def.model.is_empty() {
        let (llm, model) = parent.ok_or_else(|| {
            format!(
                "subagent '{}' pins no model and the parent agent's model is not known; set 'model' in its file",
                def.name
            )
        })?;
        ChosenModel {
            llm,
            model,
            source: ModelSource::Parent,
            selector: None,
        }
    } else {
        let mut failures = Vec::new();
        let mut found = None;
        for selector in &def.model {
            match models.resolve(selector) {
                Ok((llm, model)) => {
                    found = Some(ChosenModel {
                        llm,
                        model,
                        source: ModelSource::Pinned,
                        selector: Some(selector.clone()),
                    });
                    break;
                }
                Err(reason) => {
                    tracing::debug!(
                        target: "agent::subagent",
                        agent = %super::catalog::notice_safe(&def.name),
                        selector = %super::catalog::notice_safe(selector),
                        reason = %super::catalog::notice_safe_bounded(&reason, 3 * 80),
                        "pinned model not usable"
                    );
                    failures.push(format!(
                        "{}: {reason}",
                        super::catalog::notice_safe(selector)
                    ));
                }
            }
        }
        found.ok_or_else(|| {
            format!(
                "none of the models pinned for subagent '{}' can be used ({})",
                def.name,
                failures.join("; ")
            )
        })?
    };

    tracing::info!(
        target: "agent::subagent",
        agent = %super::catalog::notice_safe(&def.name),
        requested = %super::catalog::notice_safe(&requested),
        resolved = %chosen.label(),
        source = %chosen.source,
        "subagent model"
    );
    Ok(chosen)
}

/// What the router may be asked: the agent, the start of the task and the
/// names it may answer with. Names and text only: never a key, a URL or a
/// provider setting.
pub(crate) fn router_request(
    def: &SubagentDefinition,
    task: &str,
    candidates: &[String],
) -> Vec<ChatMessage> {
    let system = format!(
        "You choose the model a subagent runs on. Answer with exactly one of these names and nothing else: {}.",
        candidates.join(", ")
    );
    let user = format!(
        "Agent: {}\nDescription: {}\nTask: {}",
        super::catalog::notice_safe(&def.name),
        super::catalog::notice_safe_bounded(&def.description, 300),
        one_line(task, ROUTER_TASK_CHARS)
    );
    vec![
        ChatMessage::System {
            content: ChatMessageContent::Text(system),
            name: None,
        },
        ChatMessage::User {
            content: ChatMessageContent::Text(user),
            name: None,
        },
    ]
}

/// `text` on one line (runs of white space made one space) and at most
/// `max` characters, the `...` that marks a cut included.
fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = super::catalog::notice_safe_bounded(&joined, usize::MAX);
    if clean.chars().count() <= max {
        return clean;
    }
    let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The candidate the router's answer names, if it names exactly one: the
/// answer, trimmed of spaces, quotes, backticks and a final period, must be
/// one of `candidates`.
pub(crate) fn parse_router_answer(answer: &str, candidates: &[String]) -> Option<String> {
    // Spaces, quotes, backticks and final periods, in any order around the
    // name: `"fast."` and `"fast".` both name `fast`.
    let mut cleaned = answer;
    loop {
        let next = cleaned
            .trim_matches(|c: char| c == '"' || c == '\'' || c == '`' || c.is_whitespace())
            .trim_end_matches('.');
        if next == cleaned {
            break;
        }
        cleaned = next;
    }
    candidates.iter().find(|c| c.as_str() == cleaned).cloned()
}

/// How asking the router went.
#[derive(Debug)]
pub enum Routed {
    /// It suggested a model that can be used.
    Model(ChosenModel),
    /// No suggestion (off, unusable, or an answer that is not a candidate):
    /// the parent's model is used.
    NoSuggestion,
    /// The call was cancelled while the router was being asked.
    Cancelled,
}

/// Ask the router for `def`'s model. Only for an agent that pins none and
/// is not a project agent.
/// Whatever goes wrong, short of a cancel, means no suggestion.
pub async fn route_model(
    def: &SubagentDefinition,
    task: &str,
    models: &dyn SubagentModels,
    cancel: &CancellationToken,
) -> Routed {
    route_model_within(def, task, models, cancel, ROUTER_TIMEOUT).await
}

/// [`route_model`] with the time the router is given.
pub(crate) async fn route_model_within(
    def: &SubagentDefinition,
    task: &str,
    models: &dyn SubagentModels,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Routed {
    // A pinned model wins. A project agent is never routed: its file
    // comes with the repository, which does not get to choose where the
    // conversation is sent (its `model:` is ignored for the same reason),
    // and the router would be sent its task.
    if !def.model.is_empty() || matches!(def.source, super::definition::SubagentSource::Project(_))
    {
        return Routed::NoSuggestion;
    }
    let Some((llm, model)) = models.router() else {
        return Routed::NoSuggestion;
    };
    let candidates = models.candidates();
    if candidates.is_empty() {
        return Routed::NoSuggestion;
    }
    let agent = super::catalog::notice_safe(&def.name);
    let request = match ChatCompletionParametersBuilder::default()
        .model(model)
        .messages(router_request(def, task, &candidates))
        .temperature(0.0f32)
        .build()
    {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!(target: "agent::subagent", agent = %agent, error = %error, "router request not built");
            return Routed::NoSuggestion;
        }
    };
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Routed::Cancelled,
        response = tokio::time::timeout(timeout, llm.chat(request)) => response,
    };
    let answer = match response {
        Ok(Ok(response)) => response
            .choices
            .first()
            .and_then(|choice| match &choice.message {
                ChatMessage::Assistant {
                    content: Some(ChatMessageContent::Text(text)),
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default(),
        Ok(Err(error)) => {
            tracing::debug!(target: "agent::subagent", agent = %agent, error = %super::catalog::notice_safe_bounded(&error.to_string(), 3 * 80), "router failed");
            return Routed::NoSuggestion;
        }
        Err(_) => {
            tracing::debug!(target: "agent::subagent", agent = %agent, "router timed out");
            return Routed::NoSuggestion;
        }
    };
    let Some(choice) = parse_router_answer(&answer, &candidates) else {
        tracing::debug!(target: "agent::subagent", agent = %agent, answer = %super::catalog::notice_safe_bounded(&answer, 3 * 80), "router answer is not a configured role");
        return Routed::NoSuggestion;
    };
    match models.resolve(&choice) {
        Ok((llm, model)) => {
            let chosen = ChosenModel {
                llm,
                model,
                source: ModelSource::Router,
                selector: Some(choice.clone()),
            };
            tracing::info!(target: "agent::subagent", agent = %agent, suggestion = %super::catalog::notice_safe(&choice), resolved = %chosen.label(), source = %chosen.source, "subagent model");
            Routed::Model(chosen)
        }
        Err(reason) => {
            tracing::debug!(target: "agent::subagent", agent = %agent, suggestion = %super::catalog::notice_safe(&choice), reason = %super::catalog::notice_safe_bounded(&reason, 3 * 80), "router suggestion not usable");
            Routed::NoSuggestion
        }
    }
}
