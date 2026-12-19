// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Which model a subagent runs on.
//!
//! In order: the model pinned in the agent's file (each selector tried in
//! turn), then the parent agent's current model. A pinned list none of whose
//! entries can be used is an error, not a silent fallback, the same rule the
//! model roles follow.

use super::definition::SubagentDefinition;
use crate::config::config::ShaiConfig;
use shai_llm::LlmClient;
use std::fmt;
use std::sync::Arc;

/// Turns a model selector (a role name or `<provider>/<model>`) into a
/// client and the model name to send.
pub trait SubagentModels: Send + Sync {
    fn resolve(&self, selector: &str) -> Result<(Arc<LlmClient>, String), String>;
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

impl SubagentModels for ConfigModels {
    fn resolve(&self, selector: &str) -> Result<(Arc<LlmClient>, String), String> {
        let loaded;
        let config = match &self.snapshot {
            Some(config) => config,
            None => {
                loaded = ShaiConfig::load_for_roles().map_err(|e| e.to_string())?;
                &loaded
            }
        };
        let resolved = config
            .resolve_model_target(selector)
            .map_err(|e| e.to_string())?;
        let bound = resolved.bind().map_err(|e| e.to_string())?;
        Ok((bound.llm().clone(), bound.model().to_string()))
    }
}

/// Where the chosen model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// `model:` in the agent file.
    Pinned,
    /// The parent agent's current model.
    Parent,
}

impl fmt::Display for ModelSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ModelSource::Pinned => "pinned",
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
    /// The selector that was used, when pinned.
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
