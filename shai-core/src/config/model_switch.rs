// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! In-session model switching: what the TUI `/model` command asks for.
//!
//! `/model` takes at most one argument:
//!
//! * none: list the current model, the configured roles and the models the
//!   configured providers are set up for, or open a picker over them;
//! * a role name: the model that role names in the `roles` section;
//! * `<provider>/<model>`: that model on that configured provider;
//! * a bare model name: that model on the provider the session runs on now.
//!
//! Roles and `<provider>/<model>` references go through the same resolution
//! as other secondary models ([`ShaiConfig::resolve_model_target`]) and the
//! same isolated client builder ([`ResolvedModel::bind`]), so the new client
//! gets the headers, base URL and credentials of the provider entry it
//! resolved to, and never borrows the primary provider's exported
//! environment. A bare model name keeps the client the session already uses
//! and only changes the model name sent with each request.
//!
//! Nothing here performs network I/O. Everything shown to the user or put in
//! an error goes through [`redact`], which replaces anything that looks like
//! a credential with [`<redacted>`].

use std::fmt;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use shai_llm::LlmClient;

use super::config::{ProviderConfig, ShaiConfig};
use super::roles::{BoundModel, ResolvedModel, RoleError};

/// Longest argument `/model` accepts, in bytes.
const MAX_SPEC_LEN: usize = 256;
/// Longest model name, as for `<provider>/<model>` references.
const MAX_MODEL_LEN: usize = 200;
/// Longest piece of user input quoted in a message.
const MAX_ECHO_LEN: usize = 80;

/// Usage line shown when `/model` gets too many arguments.
pub const MODEL_USAGE: &str = "Usage: /model [<role> | <provider>/<model> | <model>]";

/// What the user typed after `/model`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelCommand {
    /// `/model` with no argument: show or pick a model.
    Show,
    /// `/model <spec>`: switch to `spec`.
    Switch(String),
}

/// Why `/model` could not be understood or carried out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelSwitchError {
    /// More than one argument.
    #[error("{MODEL_USAGE}")]
    TooManyArguments,
    /// The argument is too long, or not something a model can be named with.
    #[error("invalid model {spec:?}: {reason}")]
    InvalidSpec { spec: String, reason: &'static str },
    /// A bare model name, but the session has no model client to keep.
    #[error("{spec:?} names a model on the current provider, but this session has no model to switch from; use \"<provider>/<model>\"")]
    NoCurrentProvider { spec: String },
    /// A bare model name, while a step holds the session's model client.
    #[error("cannot switch model while the agent is busy; wait for the current turn to finish")]
    Busy,
    /// The role or reference could not be resolved or bound.
    #[error("{0}")]
    Role(String),
    /// The config a role or reference needs could not be loaded.
    #[error("{0}")]
    Config(String),
}

/// Parse a full `/model` command line, with or without the leading `/model`.
///
/// `line` is the text the user typed, for example `/model fast` or
/// `openai/gpt-4o`. Surrounding whitespace is ignored.
pub fn parse_model_command(line: &str) -> Result<ModelCommand, ModelSwitchError> {
    let mut parts = line.split_whitespace();
    let first = parts.next();
    let args: Vec<&str> = if first == Some("/model") {
        parts.collect()
    } else {
        first.into_iter().chain(parts).collect()
    };
    match args.as_slice() {
        [] => Ok(ModelCommand::Show),
        [spec] => Ok(ModelCommand::Switch((*spec).to_string())),
        _ => Err(ModelSwitchError::TooManyArguments),
    }
}

/// A model the session can be switched to, resolved and with its client built.
///
/// Holds a client, so `Debug` prints the label and role only.
#[derive(Clone)]
pub struct ModelSwitch {
    bound: BoundModel,
    role: Option<String>,
    /// Credential-like values of the provider entry, for the advisor redactor.
    secrets: Vec<(String, String)>,
    /// Configured provider values that must not be shown, for display only.
    display_secrets: Vec<String>,
}

impl ModelSwitch {
    /// A switch to `model` on `llm`, not through a role.
    pub fn new(llm: Arc<LlmClient>, model: impl Into<String>) -> Self {
        Self {
            bound: BoundModel::new(llm, model),
            role: None,
            secrets: Vec::new(),
            display_secrets: Vec::new(),
        }
    }

    /// Also keep `secrets` out of the label and other text shown for this
    /// switch. The bound model sent with requests is not changed.
    pub fn with_display_secrets(mut self, secrets: Vec<String>) -> Self {
        self.display_secrets = secrets;
        self
    }

    /// Configured provider values kept out of text shown for this switch.
    pub fn display_secrets(&self) -> &[String] {
        &self.display_secrets
    }

    /// `text`, with credential-shaped text and configured provider values
    /// replaced by `<redacted>`.
    pub fn redact_for_display(&self, text: &str) -> String {
        redact_with(text, &self.display_secrets)
    }

    /// This switch shown for display, with configured provider values
    /// replaced by `<redacted>` as well.
    pub fn redacted_for_display(&self) -> SessionModel {
        SessionModel::new(
            self.redact_for_display(self.provider()),
            self.redact_for_display(self.model()),
        )
    }

    /// The role this switch was asked for through, redacted for display.
    pub fn display_role(&self) -> Option<String> {
        self.role
            .as_deref()
            .map(|role| self.redact_for_display(role))
    }

    /// The client to send later requests with.
    pub fn llm(&self) -> &Arc<LlmClient> {
        self.bound.llm()
    }

    /// The model to name in later requests.
    pub fn model(&self) -> &str {
        self.bound.model()
    }

    /// Name of the provider behind the client.
    pub fn provider(&self) -> &str {
        self.bound.provider()
    }

    /// `<provider>/<model>`, safe to show.
    pub fn label(&self) -> String {
        self.redact_for_display(&self.bound.label())
    }

    /// The role this switch was asked for through, if any.
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// Credential-like values of the provider this switch resolved to.
    pub fn secrets(&self) -> &[(String, String)] {
        &self.secrets
    }

    /// The bound model.
    pub fn bound(&self) -> &BoundModel {
        &self.bound
    }
}

impl fmt::Debug for ModelSwitch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelSwitch")
            .field("target", &self.label())
            .field("role", &self.display_role())
            .finish()
    }
}

/// The model a session runs on, as reported by the agent.
///
/// `provider` and `model` are the raw names, as sent with requests. Debug and
/// Display print `label()` redacted: with the configured provider values when
/// they were given through [`SessionModel::redacted_with`], and with the
/// credential patterns alone otherwise. Equality compares the raw names only.
#[derive(Clone)]
pub struct SessionModel {
    /// Provider name.
    pub provider: String,
    /// Model name.
    pub model: String,
    /// The names as they were when `redacted_with` ran, `label()` redacted
    /// with the configured provider values, and those values, when known.
    display: Option<CachedDisplay>,
}

#[derive(Clone)]
struct CachedDisplay {
    provider: String,
    model: String,
    shown: String,
    known: Vec<String>,
}

impl PartialEq for SessionModel {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider && self.model == other.model
    }
}

impl Eq for SessionModel {}

impl SessionModel {
    /// The model `model` on `provider`, with no configured values known:
    /// Debug and Display redact credential-shaped text only.
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            display: None,
        }
    }

    /// The same model, with Debug and Display also hiding the configured
    /// provider values in `known`.
    pub fn redacted_with(mut self, known: &[String]) -> Self {
        self.display = Some(CachedDisplay {
            provider: self.provider.clone(),
            model: self.model.clone(),
            shown: redact_with(&self.label(), known),
            known: known.to_vec(),
        });
        self
    }

    /// `<provider>/<model>`, as sent with requests.
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// `label()`, safe to show. If the public names were changed after
    /// `redacted_with`, the cached label is not used: the current label is
    /// redacted again with the same configured values.
    fn shown(&self) -> String {
        match &self.display {
            Some(display) if display.provider == self.provider && display.model == self.model => {
                display.shown.clone()
            }
            Some(display) => redact_with(&self.label(), &display.known),
            None => redact(&self.label()),
        }
    }
}

impl fmt::Debug for SessionModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SessionModel({})", self.shown())
    }
}

impl fmt::Display for SessionModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown())
    }
}

/// Outcome of applying a [`ModelSwitch`] to the running agent.
#[derive(Clone, PartialEq, Eq)]
pub enum ModelSwitchOutcome {
    /// The session now runs on this model. `prewalk_cancelled` is true when
    /// a prewalk handoff that had not happened yet was given up.
    Switched {
        current: SessionModel,
        role: Option<String>,
        prewalk_cancelled: bool,
    },
    /// Nothing changed; `reason` says why, safe to show.
    Rejected { reason: String },
}

impl fmt::Debug for ModelSwitchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Switched {
                current,
                role,
                prewalk_cancelled,
            } => f
                .debug_struct("Switched")
                .field("current", current)
                .field("role", &role.as_deref().map(redact))
                .field("prewalk_cancelled", prewalk_cancelled)
                .finish(),
            Self::Rejected { reason } => f
                .debug_struct("Rejected")
                .field("reason", &redact(reason))
                .finish(),
        }
    }
}

/// One entry of the `/model` list or picker.
#[derive(Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// What to pass to `/model` to pick this entry: a role name or
    /// `<provider>/<model>`, exactly as configured.
    pub spec: String,
    /// `spec` as shown to the user, with credential-shaped text and
    /// configured provider values replaced by `<redacted>`.
    pub display: String,
    /// Short description shown next to `spec`.
    pub detail: String,
    /// True when the session runs on this entry now.
    pub current: bool,
}

impl fmt::Debug for ModelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelChoice")
            .field("display", &self.display)
            .field("detail", &self.detail)
            .field("current", &self.current)
            .finish()
    }
}

/// Load the config that roles and provider references resolve against.
pub fn load_switch_config() -> Result<ShaiConfig, ModelSwitchError> {
    ShaiConfig::load_for_roles()
        .map_err(|error| ModelSwitchError::Config(redact(&error.to_string())))
}

/// Resolve `spec` for a session that currently runs on `current`.
///
/// * a configured role name resolves to the role's model;
/// * `<provider>/<model>` whose provider is configured resolves there;
/// * anything else is a bare model name on the current provider, sent with
///   the client the session already uses.
///
/// A role that is configured but cannot be resolved, or a reference to a
/// configured provider that cannot be used, is an error; it never falls back
/// to a bare model name.
pub fn resolve_model_switch(
    config: Option<&ShaiConfig>,
    spec: &str,
    current: Option<&(Arc<LlmClient>, String)>,
) -> Result<ModelSwitch, ModelSwitchError> {
    let known = provider_secret_values(config);
    check_spec(spec, &known)?;

    if let Some(config) = config {
        if !spec.contains('/') && is_role_like(spec) {
            match config.resolve_role(spec) {
                Ok(Some(resolved)) => {
                    return bind(resolved, Some(spec.to_string()), &known).map(|switch| {
                        switch.with_display_secrets(provider_secret_values(Some(config)))
                    });
                }
                Ok(None) => {}
                Err(error) => return Err(role_error(error, spec, &known)),
            }
        } else if let Some((provider, _)) = spec.split_once('/') {
            if config.providers.iter().any(|p| p.provider == provider) {
                let resolved = config
                    .resolve_model_ref(spec)
                    .map_err(|error| role_error(error, spec, &known))?;
                return bind(resolved, None, &known).map(|switch| {
                    switch.with_display_secrets(provider_secret_values(Some(config)))
                });
            }
        }
    } else if spec.contains('/') {
        // Without a config, a `<provider>/...` reference cannot be resolved,
        // and guessing it is a bare model name would send a wrong name.
        let provider = spec.split_once('/').map(|(p, _)| p).unwrap_or(spec);
        if is_known_provider_name(provider) {
            return Err(ModelSwitchError::Config(
                "no config file found: switching to another provider needs configured providers, run /auth first"
                    .to_string(),
            ));
        }
    }

    bare_model(spec, current, &known).map(|switch| switch.with_display_secrets(known))
}

fn bind(
    resolved: ResolvedModel,
    role: Option<String>,
    known: &[String],
) -> Result<ModelSwitch, ModelSwitchError> {
    let secrets = resolved.credential_values();
    let label = resolved.label();
    let bound = resolved
        .bind()
        .map_err(|error| role_error(error, &label, known))?;
    Ok(ModelSwitch {
        bound,
        role,
        display_secrets: secrets.iter().map(|(_, value)| value.clone()).collect(),
        secrets,
    })
}

/// 'quoted' as the role and reference errors quote a piece of input: cut to
/// ROLES_ECHO_LEN characters and ended with an ellipsis when longer.
fn roles_echo(quoted: &str) -> String {
    if quoted.chars().count() <= ROLES_ECHO_LEN {
        quoted.to_string()
    } else {
        let cut: String = quoted.chars().take(ROLES_ECHO_LEN).collect();
        format!("{cut}\u{2026}")
    }
}

/// Longest piece of input the role and reference errors quote.
const ROLES_ECHO_LEN: usize = 80;

/// A role, reference or bind error, safe to show.
///
/// These errors quote 'quoted' (the input, or the resolved model) cut to a
/// fixed length. When it was cut, the quoted text is replaced by 'quoted'
/// redacted in full and only then cut, so no start of a configured value is
/// left. The whole message is then redacted with the configured values.
fn role_error(error: RoleError, quoted: &str, known: &[String]) -> ModelSwitchError {
    let mut message = error.to_string();
    let cut = roles_echo(quoted);
    if cut != quoted {
        let safe = roles_echo(&redact_with(quoted, known));
        if safe != cut {
            message = message.replace(&format!("{cut:?}"), &format!("{safe:?}"));
        }
    }
    // Bind errors quote the full label, however long.
    let safe = redact_with(quoted, known);
    if safe != quoted {
        message = message.replace(&format!("{quoted:?}"), &format!("{safe:?}"));
    }
    ModelSwitchError::Role(redact_with(&message, known))
}

fn bare_model(
    spec: &str,
    current: Option<&(Arc<LlmClient>, String)>,
    known: &[String],
) -> Result<ModelSwitch, ModelSwitchError> {
    let Some((llm, _)) = current else {
        return Err(ModelSwitchError::NoCurrentProvider {
            spec: echo_redacted(spec, known),
        });
    };
    if spec.len() > MAX_MODEL_LEN {
        return Err(ModelSwitchError::InvalidSpec {
            spec: echo_redacted(spec, known),
            reason: "the model name is too long",
        });
    }
    Ok(ModelSwitch::new(llm.clone(), spec))
}

fn check_spec(spec: &str, known: &[String]) -> Result<(), ModelSwitchError> {
    if spec.is_empty() {
        return Err(ModelSwitchError::InvalidSpec {
            spec: String::new(),
            reason: "the model name is empty",
        });
    }
    if spec.len() > MAX_SPEC_LEN {
        return Err(ModelSwitchError::InvalidSpec {
            spec: "<redacted>".to_string(),
            reason: "too long",
        });
    }
    if !spec.chars().all(|c| c.is_ascii_graphic()) {
        return Err(ModelSwitchError::InvalidSpec {
            spec: echo_redacted(spec, known),
            reason: "use visible ASCII characters, without spaces",
        });
    }
    if spec.starts_with('/') || spec.split('/').any(|segment| segment == "..") {
        return Err(ModelSwitchError::InvalidSpec {
            spec: echo_redacted(spec, known),
            reason: "must not start with '/' or contain a '..' segment",
        });
    }
    Ok(())
}

fn is_role_like(spec: &str) -> bool {
    spec.len() <= 64
        && spec
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn is_known_provider_name(provider: &str) -> bool {
    matches!(
        provider,
        "openai"
            | "anthropic"
            | "mistral"
            | "openrouter"
            | "ollama"
            | "ovhcloud"
            | "openai_compatible"
            | "openai-compatible"
    )
}

/// The entries `/model` offers: configured roles first, then each distinct
/// `<provider>/<model>` the configured providers are set up for.
///
/// `current` marks the entries the session runs on now. `config` may be
/// `None` when there is no readable config; the list is then empty.
pub fn model_choices(
    config: Option<&ShaiConfig>,
    current: Option<&SessionModel>,
) -> Vec<ModelChoice> {
    let Some(config) = config else {
        return Vec::new();
    };
    let secrets = provider_secret_values(Some(config));
    let mut choices = Vec::new();
    for role in config.roles.names() {
        let target = config.resolve_role(&role).ok().flatten();
        let (detail, current_here) = match &target {
            Some(resolved) => {
                let label = format!("{}/{}", resolved.provider_name(), resolved.model());
                let is_current = current.is_some_and(|c| {
                    c.provider == resolved.provider_name() && c.model == resolved.model()
                });
                (format!("role -> {label}"), is_current)
            }
            None => ("role (cannot be resolved)".to_string(), false),
        };
        choices.push(ModelChoice {
            display: redact_with(&role, &secrets),
            spec: role,
            detail: redact_with(&detail, &secrets),
            current: current_here,
        });
    }
    let mut seen: Vec<(String, String)> = Vec::new();
    for provider in &config.providers {
        let key = (provider.provider.clone(), provider.model.clone());
        if provider.model.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let spec = format!("{}/{}", provider.provider, provider.model);
        // Two entries for the same provider and model with different
        // settings cannot be told apart by this reference: leave it out.
        if matches!(
            config.resolve_model_ref(&spec),
            Err(crate::config::roles::RoleError::AmbiguousProvider { .. })
        ) {
            continue;
        }
        let is_current =
            current.is_some_and(|c| c.provider == provider.provider && c.model == provider.model);
        choices.push(ModelChoice {
            display: redact_with(&spec, &secrets),
            spec,
            detail: "configured provider".to_string(),
            current: is_current,
        });
    }
    choices
}

/// Text shown by `/model` without an argument, when no picker is opened.
pub fn format_model_listing(
    current: Option<&SessionModel>,
    choices: &[ModelChoice],
    secrets: &[String],
) -> String {
    let mut lines = Vec::new();
    match current {
        Some(current) => {
            let role = choices
                .iter()
                .find(|choice| choice.current && !choice.spec.contains('/'))
                .map(|choice| format!(" (role {})", choice.display));
            lines.push(format!(
                "Current model: {}{}",
                redact_with(&current.label(), secrets),
                role.unwrap_or_default()
            ));
        }
        None => lines.push("Current model: unknown".to_string()),
    }
    if choices.is_empty() {
        lines.push("No configured roles or provider models to switch to.".to_string());
    } else {
        lines.push("Available:".to_string());
        for choice in choices {
            let marker = if choice.current { "*" } else { " " };
            lines.push(format!(
                "  {marker} {:<40} {}",
                choice.display, choice.detail
            ));
        }
    }
    lines.push(format!(
        "{MODEL_USAGE}. A bare model name stays on the current provider."
    ));
    lines.join("\n")
}

/// The configured provider entries, for finding credentials to redact.
pub fn provider_secret_values(config: Option<&ShaiConfig>) -> Vec<String> {
    let Some(config) = config else {
        return Vec::new();
    };
    config
        .providers
        .iter()
        .flat_map(credential_values)
        .map(|(_, value)| value)
        .collect()
}

/// Settings of a provider entry that must stay out of advisor requests.
///
/// Same rule as at startup: every non-empty value of the entry, whatever
/// the variable is named, plus the provider's standard API key when the
/// entry leaves it out and the client takes it from the user's environment.
pub(crate) fn credential_values(provider: &ProviderConfig) -> Vec<(String, String)> {
    let mut values: Vec<(String, String)> = provider
        .env_vars
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    values
}

static SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Well-known key prefixes.
        r"(?i)\b(?:sk|pk|rk|ghp|gho|ghu|ghs|ghr|glpat|xox[abprs])[-_][A-Za-z0-9_\-]{4,}",
        r"\b(?:AKIA|ASIA)[A-Z0-9]{12,}",
        // OpenRouter-style keys, which carry digits (not words like "or-tools").
        r"(?i)\bor[-_](?:[A-Za-z_-]*[0-9])[A-Za-z0-9_\-]{3,}",
        r"\bAIza[A-Za-z0-9_\-]{20,}",
        // Authorization headers and bearer tokens.
        r"(?i)\b(?:bearer|basic)\s+[A-Za-z0-9._~+/=\-]{4,}",
        // key=value, token: value and similar.
        r#"(?i)\b[A-Za-z0-9_\-]*(?:api[_\-]?key|token|secret|password|passwd|authorization)[\"']?\s*[=:]\s*[\"']?[^\s\"',]+"#,
        // Credentials in a URL.
        r"://[^/\s:@]+:[^/\s@]+@",
        // JWTs.
        r"\beyJ[A-Za-z0-9_\-]{6,}\.[A-Za-z0-9_\-]{6,}\.[A-Za-z0-9_\-]{6,}",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("secret pattern compiles"))
    .collect()
});

/// Replace anything that looks like a credential with `<redacted>`.
///
/// Model names and role names never look like this; a pasted key does.
pub fn redact(text: &str) -> String {
    redact_with(text, &[])
}

/// [`redact`], and also replace every occurrence of each value in `known`.
///
/// The credential patterns run first, on the text as given, and the known
/// values are then matched longest first, so a shorter known value inside a
/// longer secret never splits that secret and leaves a fragment. Known values
/// of at least six bytes are replaced wherever they occur. Shorter ones are
/// replaced only where they stand as a whole name: the whole text, a
/// `/`-separated part of it, or a quoted name in a message, so that a
/// short configured value does not mangle ordinary words in prose.
pub fn redact_with(text: &str, known: &[String]) -> String {
    let mut known: Vec<&str> = known
        .iter()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .collect();
    known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    known.dedup();

    let mut hidden = vec![false; text.len()];
    let hide = |start: usize, end: usize, hidden: &mut [bool]| {
        hidden[start..end].iter_mut().for_each(|byte| *byte = true);
    };
    for pattern in SECRET_PATTERNS.iter() {
        for found in pattern.find_iter(text) {
            hide(found.start(), found.end(), &mut hidden);
        }
    }
    // Each configured value, and its Debug-escaped form, which is how a
    // value holding a quote or a backslash appears inside a Debug-quoted
    // error. The whole-name rule follows the length of the value itself.
    let mut forms: Vec<(String, bool)> = Vec::new();
    for value in &known {
        let whole_name_only = value.len() < MIN_SUBSTRING_LEN;
        forms.push((value.to_string(), whole_name_only));
        let escaped = value.escape_debug().to_string();
        if escaped != *value {
            forms.push((escaped, whole_name_only));
        }
    }
    forms.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    forms.dedup();
    for (form, whole_name_only) in &forms {
        for (start, _) in text.match_indices(form.as_str()) {
            let end = start + form.len();
            if *whole_name_only && !is_whole_name(text, start, end) {
                continue;
            }
            hide(start, end, &mut hidden);
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if hidden[index] {
            out.push_str("<redacted>");
            while index < text.len() && hidden[index] {
                index += 1;
            }
            continue;
        }
        let ch = text[index..]
            .chars()
            .next()
            .expect("index on a char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Known values shorter than this (in bytes) are only replaced where they
/// stand as a whole name.
const MIN_SUBSTRING_LEN: usize = 6;

/// True when `text[start..end]` is a whole name in `text`: the whole text, a
/// part between `/`, or a name quoted with `"` or `` ` ``.
fn is_whole_name(text: &str, start: usize, end: usize) -> bool {
    let separator = |c: char| c == '/';
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    let opens = before.is_none_or(|c| separator(c) || c == '"' || c == '`');
    let closes = after.is_none_or(|c| separator(c) || c == '"' || c == '`');
    opens && closes
}

/// 'text' as quoted in a message: configured values and credential-shaped
/// text are replaced first, on the whole of 'text', and only then is it cut
/// to MAX_ECHO_LEN, so a cut never leaves the start of a configured value.
fn echo_redacted(text: &str, known: &[String]) -> String {
    echo(&redact_with(text, known))
}

fn echo(text: &str) -> String {
    if text.chars().count() <= MAX_ECHO_LEN {
        text.to_string()
    } else {
        let cut: String = text.chars().take(MAX_ECHO_LEN).collect();
        format!("{cut}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::roles::RolesConfig;
    use shai_llm::ToolCallMethod;
    use std::collections::HashMap;

    const SECRET: &str = "sk-test-do-not-print-0123456789";

    fn provider(name: &str, model: &str, env: &[(&str, &str)]) -> ProviderConfig {
        ProviderConfig {
            provider: name.to_string(),
            env_vars: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            model: model.to_string(),
            tool_method: ToolCallMethod::FunctionCall,
        }
    }

    fn config(providers: Vec<ProviderConfig>, roles: &[(&str, &str)]) -> ShaiConfig {
        ShaiConfig {
            providers,
            selected_provider: 0,
            mcp_configs: HashMap::new(),
            roles: RolesConfig::from_pairs(roles.iter().copied()),
            prewalk: Default::default(),
            advisor: Default::default(),
            secrets: Default::default(),
        }
    }

    fn sample() -> ShaiConfig {
        config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider(
                    "ollama",
                    "qwen3:8b",
                    &[("OLLAMA_BASE_URL", "http://127.0.0.1:11434")],
                ),
            ],
            &[("fast", "openai/gpt-4o-mini"), ("local", "ollama/qwen3:8b")],
        )
    }

    fn current(provider: &'static str, model: &str) -> (Arc<LlmClient>, String) {
        let _ = provider;
        (
            crate::agent::scripted_llm::Script::default().client("openai"),
            model.to_string(),
        )
    }

    #[test]
    fn parses_no_argument_one_argument_and_rejects_more() {
        assert_eq!(parse_model_command("/model").unwrap(), ModelCommand::Show);
        assert_eq!(
            parse_model_command("  /model  ").unwrap(),
            ModelCommand::Show
        );
        assert_eq!(parse_model_command("").unwrap(), ModelCommand::Show);
        assert_eq!(
            parse_model_command("/model fast").unwrap(),
            ModelCommand::Switch("fast".to_string())
        );
        assert_eq!(
            parse_model_command("/model   openai/gpt-4o ").unwrap(),
            ModelCommand::Switch("openai/gpt-4o".to_string())
        );
        assert_eq!(
            parse_model_command("ollama/qwen3:8b").unwrap(),
            ModelCommand::Switch("ollama/qwen3:8b".to_string())
        );
        assert_eq!(
            parse_model_command("/model a b"),
            Err(ModelSwitchError::TooManyArguments)
        );
        assert_eq!(
            parse_model_command("/model openai/gpt-4o extra"),
            Err(ModelSwitchError::TooManyArguments)
        );
        assert_eq!(ModelSwitchError::TooManyArguments.to_string(), MODEL_USAGE);
    }

    #[test]
    fn resolves_a_configured_role() {
        let cfg = sample();
        let cur = current("openai", "gpt-4o");
        let switch = resolve_model_switch(Some(&cfg), "local", Some(&cur)).unwrap();
        assert_eq!(switch.provider(), "ollama");
        assert_eq!(switch.model(), "qwen3:8b");
        assert_eq!(switch.role(), Some("local"));
        assert_eq!(switch.label(), "ollama/qwen3:8b");

        let switch = resolve_model_switch(Some(&cfg), "fast", Some(&cur)).unwrap();
        assert_eq!(switch.label(), "openai/gpt-4o-mini");
        assert_eq!(switch.role(), Some("fast"));
    }

    #[test]
    fn resolves_provider_slash_model_on_a_configured_provider() {
        let cfg = sample();
        let cur = current("openai", "gpt-4o");
        let switch = resolve_model_switch(Some(&cfg), "ollama/llama3.2", Some(&cur)).unwrap();
        assert_eq!(switch.provider(), "ollama");
        assert_eq!(switch.model(), "llama3.2");
        assert_eq!(switch.role(), None);
        // Model ids with slashes keep everything after the provider.
        let switch = resolve_model_switch(Some(&cfg), "openai/gpt-4o-mini", Some(&cur)).unwrap();
        assert_eq!(switch.model(), "gpt-4o-mini");
    }

    #[test]
    fn a_bare_model_name_stays_on_the_current_provider_and_client() {
        let cfg = sample();
        let cur = current("openai", "gpt-4o");
        let switch = resolve_model_switch(Some(&cfg), "gpt-4.1", Some(&cur)).unwrap();
        assert_eq!(switch.provider(), "openai");
        assert_eq!(switch.model(), "gpt-4.1");
        assert!(Arc::ptr_eq(switch.llm(), &cur.0));

        // A model id whose first segment is not a configured provider is a
        // bare model name on the current provider.
        let switch =
            resolve_model_switch(Some(&cfg), "anthropic/claude-sonnet-4", Some(&cur)).unwrap();
        assert_eq!(switch.provider(), "openai");
        assert_eq!(switch.model(), "anthropic/claude-sonnet-4");
        assert!(Arc::ptr_eq(switch.llm(), &cur.0));

        // Uppercase names are never roles.
        let switch = resolve_model_switch(Some(&cfg), "Meta-Llama", Some(&cur)).unwrap();
        assert_eq!(switch.model(), "Meta-Llama");
    }

    #[test]
    fn a_bare_model_without_a_current_client_is_an_error() {
        let cfg = sample();
        let err = resolve_model_switch(Some(&cfg), "gpt-4.1", None).unwrap_err();
        assert!(matches!(err, ModelSwitchError::NoCurrentProvider { .. }));
    }

    #[test]
    fn unknown_providers_roles_and_missing_credentials_fail_without_fallback() {
        // A key exported by the user would otherwise fill the missing
        // credential from the user-environment snapshot.
        let _lock = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let cfg = sample();
        let cur = current("openai", "gpt-4o");

        // Configured provider that cannot be used: no credentials.
        let keyless = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("anthropic", "claude", &[]),
            ],
            &[],
        );
        let err = resolve_model_switch(Some(&keyless), "anthropic/claude", Some(&cur)).unwrap_err();
        assert!(matches!(err, ModelSwitchError::Role(_)), "{err:?}");
        assert!(!err.to_string().contains(SECRET));

        // Role configured to an unknown provider.
        let bad_role = config(
            vec![provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)])],
            &[("broken", "nosuch/model")],
        );
        let err = resolve_model_switch(Some(&bad_role), "broken", Some(&cur)).unwrap_err();
        assert!(matches!(err, ModelSwitchError::Role(_)), "{err:?}");

        // Malformed reference to a configured provider.
        let err = resolve_model_switch(Some(&cfg), "openai/", Some(&cur)).unwrap_err();
        assert!(matches!(err, ModelSwitchError::Role(_)), "{err:?}");

        // Invalid characters.
        assert!(matches!(
            resolve_model_switch(Some(&cfg), "bad\u{0}name", Some(&cur)),
            Err(ModelSwitchError::InvalidSpec { .. })
        ));
        assert!(matches!(
            resolve_model_switch(Some(&cfg), "", Some(&cur)),
            Err(ModelSwitchError::InvalidSpec { .. })
        ));
    }

    #[test]
    fn choices_list_roles_then_provider_models_and_mark_the_current_one() {
        let cfg = sample();
        let now = SessionModel::new("openai".to_string(), "gpt-4o-mini".to_string());
        let choices = model_choices(Some(&cfg), Some(&now));
        let specs: Vec<&str> = choices.iter().map(|c| c.spec.as_str()).collect();
        assert_eq!(
            specs,
            vec!["fast", "local", "openai/gpt-4o", "ollama/qwen3:8b"]
        );
        assert!(choices[0].current, "role fast is openai/gpt-4o-mini");
        assert!(!choices[2].current);

        let text = format_model_listing(Some(&now), &choices, &[]);
        assert!(
            text.contains("Current model: openai/gpt-4o-mini (role fast)"),
            "{text}"
        );
        assert!(text.contains("/model"), "{text}");
        assert!(text.is_ascii());

        let now = SessionModel::new("ollama".to_string(), "qwen3:8b".to_string());
        let choices = model_choices(Some(&cfg), Some(&now));
        let text = format_model_listing(Some(&now), &choices, &[]);
        assert!(
            text.contains("Current model: ollama/qwen3:8b (role local)"),
            "{text}"
        );

        assert!(model_choices(None, None).is_empty());
        let text = format_model_listing(None, &[], &[]);
        assert!(text.contains("Current model: unknown"), "{text}");
    }

    #[test]
    fn secret_like_text_is_redacted() {
        for secret in [
            "sk-proj-abcdefghijklmnop",
            "sk-or-v1-0123456789abcdef",
            "or-0123456789abcdef",
            "ghp_abcdefghijklmnop",
            "Bearer abcdef123456",
            "OPENAI_API_KEY=abcdef123456",
            "https://user:hunter2pass@example.com/v1",
        ] {
            let redacted = redact(&format!("bad {secret} here"));
            assert!(!redacted.contains(secret), "{secret} leaked in {redacted}");
            assert!(redacted.contains("<redacted>"), "{redacted}");
        }
        for plain in [
            "gpt-4o",
            "openai/gpt-4o-mini",
            "ollama/qwen3:8b",
            "fast",
            "or-tools",
            "openrouter/x",
        ] {
            assert_eq!(redact(plain), plain);
        }
        assert_eq!(
            redact_with(
                "value my-configured-secret",
                &["my-configured-secret".to_string()]
            ),
            "value <redacted>"
        );
    }

    #[test]
    fn errors_and_debug_never_show_secrets() {
        let cfg = sample();
        let cur = current("openai", "gpt-4o");
        // A pasted key as the argument.
        for spec in [SECRET, "openai/sk-abcdef123456", "sk-abcdef123456/x"] {
            if let Err(err) = resolve_model_switch(Some(&cfg), spec, Some(&cur)) {
                let shown = format!("{err} {err:?}");
                assert!(!shown.contains("0123456789"), "{shown}");
                assert!(!shown.contains("abcdef123456"), "{shown}");
            }
        }
        let long = "sk-".to_string() + &"a".repeat(400);
        let err = resolve_model_switch(Some(&cfg), &long, Some(&cur)).unwrap_err();
        assert!(!err.to_string().contains("aaaa"), "{err}");

        let switch = resolve_model_switch(Some(&cfg), "fast", Some(&cur)).unwrap();
        let debug = format!("{switch:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        assert!(debug.contains("openai/gpt-4o-mini"), "{debug}");
        assert_eq!(switch.secrets().len(), 1, "openai key kept for redaction");
        let bare = resolve_model_switch(Some(&cfg), "gpt-4.1", Some(&cur)).unwrap();
        let debug = format!("{bare:?}");
        assert!(!debug.contains(SECRET), "{debug}");

        let values = provider_secret_values(Some(&cfg));
        assert!(values.contains(&SECRET.to_string()), "{values:?}");
        // Every non-empty provider setting is kept, whatever its name.
        assert!(
            values.contains(&"http://127.0.0.1:11434".to_string()),
            "{values:?}"
        );
    }

    #[test]
    fn choices_keep_the_real_target_apart_from_the_redacted_label() {
        let cfg = config(
            vec![provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)])],
            &[
                ("sk-prod", "openai/gpt-4o-mini"),
                ("ghp_fast", "openai/gpt-4.1"),
            ],
        );
        let choices = model_choices(Some(&cfg), None);
        let specs: Vec<&str> = choices.iter().map(|c| c.spec.as_str()).collect();
        assert_eq!(specs, vec!["ghp_fast", "sk-prod", "openai/gpt-4o"]);
        for choice in &choices[..2] {
            assert_eq!(choice.display, "<redacted>", "{choice:?}");
            let debug = format!("{choice:?}");
            assert!(!debug.contains(&choice.spec), "{debug}");
        }
        let text = format_model_listing(None, &choices, &[]);
        assert!(!text.contains("sk-prod"), "{text}");
        assert!(!text.contains("ghp_fast"), "{text}");

        // The real target still resolves to the role.
        let cur = current("openai", "gpt-4o");
        let switch = resolve_model_switch(Some(&cfg), &choices[1].spec, Some(&cur)).unwrap();
        assert_eq!(switch.role(), Some("sk-prod"));
        assert_eq!(switch.model(), "gpt-4o-mini");
    }

    #[test]
    fn ambiguous_provider_models_are_left_out_of_the_choices() {
        let cfg = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider(
                    "openai",
                    "gpt-4o",
                    &[("OPENAI_API_KEY", "sk-other-key-0123456789")],
                ),
                provider("ollama", "qwen3:8b", &[]),
            ],
            &[],
        );
        let specs: Vec<String> = model_choices(Some(&cfg), None)
            .into_iter()
            .map(|c| c.spec)
            .collect();
        assert!(!specs.contains(&"openai/gpt-4o".to_string()), "{specs:?}");
        assert!(specs.contains(&"ollama/qwen3:8b".to_string()), "{specs:?}");

        // Two entries that agree are still offered.
        let same = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
            ],
            &[],
        );
        let specs: Vec<String> = model_choices(Some(&same), None)
            .into_iter()
            .map(|c| c.spec)
            .collect();
        assert_eq!(specs, vec!["openai/gpt-4o"]);
    }

    #[test]
    fn short_configured_values_are_redacted_where_they_stand_as_a_name() {
        let cfg = config(
            vec![provider(
                "openai",
                "gpt-4o",
                &[("OPENAI_API_KEY", SECRET), ("X_TAG", "abc")],
            )],
            &[("abc", "openai/gpt-4o-mini")],
        );
        let secrets = provider_secret_values(Some(&cfg));
        assert!(secrets.contains(&"abc".to_string()), "{secrets:?}");

        // The role list and picker show the role name and the detail.
        let choices = model_choices(Some(&cfg), None);
        let role = choices.iter().find(|c| c.spec == "abc").expect("role abc");
        assert_eq!(role.display, "<redacted>", "{role:?}");
        let listing = format_model_listing(None, &choices, &secrets);
        assert!(!listing.contains("abc"), "{listing}");

        // A model or provider that is the short value, and a '/'-separated part.
        assert_eq!(redact_with("abc", &secrets), "<redacted>");
        assert_eq!(redact_with("openai/abc", &secrets), "openai/<redacted>");
        assert_eq!(redact_with("abc/gpt-4o", &secrets), "<redacted>/gpt-4o");
        // A quoted name in a role or reference error.
        assert_eq!(
            redact_with("role \"abc\" is not configured", &secrets),
            "role \"<redacted>\" is not configured"
        );
        // Inside a longer word in prose, a short value is left alone.
        assert_eq!(
            redact_with("the abcdef model is unchanged", &secrets),
            "the abcdef model is unchanged"
        );
        // An empty known value hides nothing.
        assert_eq!(redact_with("gpt-4o", &[String::new()]), "gpt-4o");
    }

    #[test]
    fn a_shorter_configured_value_does_not_split_a_longer_secret() {
        // A configured value inside a key-shaped secret.
        let shown = redact_with("model sk-ant-api03-ABCDEFghijkl", &["ant-api".to_string()]);
        assert_eq!(shown, "model <redacted>", "{shown}");

        // A shorter configured value inside a longer configured value, in
        // either order.
        let long = "plain-long-secret-value";
        let short = "long-secret";
        for known in [
            vec![short.to_string(), long.to_string()],
            vec![long.to_string(), short.to_string()],
        ] {
            let shown = redact_with(&format!("x {long} y"), &known);
            assert_eq!(shown, "x <redacted> y", "{shown}");
        }

        // A key-shaped secret that contains a configured value is hidden whole
        // in the label of a switch too.
        let shown = redact_with("sk-abcdef123456", &["bcdef".to_string()]);
        assert!(!shown.contains("123456"), "{shown}");
    }

    #[test]
    fn a_long_configured_value_echoed_in_an_error_is_redacted_before_it_is_cut() {
        let key: String = "Q".to_string() + &"w7Zk".repeat(25); // 101 chars, no known prefix
        assert!(key.len() > 80 && key.len() < 200);
        let cfg = config(
            vec![provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &key)])],
            &[],
        );
        let cur = current("openai", "gpt-4o");
        let leaks = |shown: &str| shown.contains("Qw7") || shown.contains("w7Zk");

        // Leading slash: check_spec.
        let spec = format!("/{key}");
        let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur)).unwrap_err();
        assert!(
            matches!(err, ModelSwitchError::InvalidSpec { .. }),
            "{err:?}"
        );
        assert!(!leaks(&err.to_string()), "{err}");

        // Non-visible ASCII: check_spec.
        let spec = format!("{key}\u{7}");
        let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur)).unwrap_err();
        assert!(
            matches!(err, ModelSwitchError::InvalidSpec { .. }),
            "{err:?}"
        );
        assert!(!leaks(&err.to_string()), "{err}");

        // No current client: NoCurrentProvider.
        let err = resolve_model_switch(Some(&cfg), &key, None).unwrap_err();
        assert!(
            matches!(err, ModelSwitchError::NoCurrentProvider { .. }),
            "{err:?}"
        );
        assert!(!leaks(&err.to_string()), "{err}");

        // Over-length bare model name.
        let longer: String = "Q".to_string() + &"w7Zk".repeat(55); // 221 chars
        let cfg2 = config(
            vec![provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &longer)])],
            &[],
        );
        let err = resolve_model_switch(Some(&cfg2), &longer, Some(&cur)).unwrap_err();
        assert!(
            matches!(err, ModelSwitchError::InvalidSpec { .. }),
            "{err:?}"
        );
        assert!(!leaks(&err.to_string()), "{err}");

        // Ordinary invalid input keeps its reason and its echo.
        let err = resolve_model_switch(Some(&cfg), "/gpt-4o", Some(&cur)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid model \"/gpt-4o\": must not start with '/' or contain a '..' segment"
        );
    }

    #[test]
    fn a_long_configured_value_cut_in_a_reference_error_leaves_no_prefix() {
        let key: String = "openai/".to_string() + "Q" + &"w7Zk".repeat(30);
        let cfg = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &key)]),
            ],
            &[],
        );
        // Malformed reference to a configured provider: the role resolver
        // quotes it cut to 80 characters.
        // The model part is over 200 bytes, so the reference is malformed.
        let spec = format!("{}{}", key, "z9".repeat(60));
        assert!(spec.len() <= 256);
        let cur = current("openai", "gpt-4o");
        let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur)).unwrap_err();
        assert!(matches!(err, ModelSwitchError::Role(_)), "{err:?}");
        let shown = err.to_string();
        assert!(
            shown.contains("<redacted>"),
            "the cut reference is redacted: {shown}"
        );
        assert!(!shown.contains("Qw7"), "{shown}");
    }

    #[test]
    fn a_configured_secret_cut_after_one_to_six_bytes_leaves_no_prefix_in_reference_errors() {
        // A 121-character configured value with no known key prefix.
        let secret: String = "Q".to_string() + &"w7Zk".repeat(30);
        assert_eq!(secret.len(), 121);
        let cfg = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &secret)]),
            ],
            &[],
        );
        let cur = current("openai", "gpt-4o");
        // "openai/" is 7 bytes, so 80 - 7 - padding bytes of the secret are
        // left before the 80-character cut. Padding 66..=72 leaves 7..=1
        // bytes; the reference error cuts at 80 and ends with an ellipsis.
        for padding in 66..=72 {
            let spec = format!(
                "openai/{}{}{}",
                "a".repeat(padding),
                secret,
                "z9".repeat(20)
            );
            assert!(spec.len() <= 256, "{}", spec.len());
            let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur)).unwrap_err();
            assert!(
                matches!(err, ModelSwitchError::Role(_)),
                "{padding}: {err:?}"
            );
            let shown = err.to_string();
            // The cut can fall inside the marker itself, so only require that
            // something was hidden and that the reference was cut.
            assert!(
                shown.contains('<') && shown.contains('\u{2026}'),
                "padding {padding}: not redacted: {shown}"
            );
            for len in 1..=secret.len() {
                assert!(
                    !shown.contains(&secret[..len]),
                    "padding {padding}: {len} bytes of the secret leaked: {shown}"
                );
            }
            assert!(!shown.contains("w7Z"), "padding {padding}: {shown}");
        }

        // Ordinary malformed references keep their echo and reason.
        let err = resolve_model_switch(Some(&cfg), "openai/", Some(&cur)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid model reference \"openai/\": the model name is empty"
        );
    }

    #[test]
    fn an_invalid_roles_key_holding_a_long_configured_secret_leaks_no_prefix() {
        // A 121-character configured value with no known key prefix.
        let secret: String = "Q".to_string() + &"w7Zk".repeat(30);
        assert_eq!(secret.len(), 121);
        let cur = current("openai", "gpt-4o");
        let providers = || {
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &secret)]),
            ]
        };
        // The cut falls before, inside and after the secret, and the key
        // holds quotes and backslashes, which its Debug quote escapes.
        for padding in 0..=85 {
            for (head, tail) in [("", ""), ("\"", "\\"), ("\\", "\"x")] {
                let key = format!("{}{head}{secret}{tail}", "A".repeat(padding));
                let mut cfg = config(providers(), &[]);
                cfg.roles = RolesConfig::from_pairs([(key.as_str(), "openai/gpt-4o")]);
                for spec in ["fast"] {
                    let err = resolve_model_switch(Some(&cfg), spec, Some(&cur)).unwrap_err();
                    assert!(
                        matches!(err, ModelSwitchError::Role(_)),
                        "{padding} {spec}: {err:?}"
                    );
                    let shown = format!("{err} {err:?}");
                    assert!(
                        shown.contains("invalid role name"),
                        "{padding} {spec}: {shown}"
                    );
                    for len in 1..=secret.len() {
                        assert!(
                            !shown.contains(&secret[..len]),
                            "padding {padding} {spec} {head:?}: {len} bytes leaked: {shown}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_invalid_roles_key_holding_a_long_configured_secret_leaks_no_prefix_to_any_role_lookup() {
        use crate::config::advisor::resolve_advisor;
        use crate::config::prewalk::resolve_prewalk;

        // A 121-character configured value with no known key prefix.
        let secret: String = "Q".to_string() + &"w7Zk".repeat(30);
        assert_eq!(secret.len(), 121);
        let providers = || {
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", &secret)]),
            ]
        };
        for padding in 0..=85 {
            for (head, tail) in [("", ""), ("\"", "\\"), ("\\", "\"x")] {
                let key = format!("{}{head}{secret}{tail}", "A".repeat(padding));
                let mut cfg = config(providers(), &[]);
                cfg.roles = RolesConfig::from_pairs([(key.as_str(), "openai/gpt-4o")]);
                let mut shown = Vec::new();
                for role in ["advisor", "prewalk", "fast"] {
                    let err = cfg.resolve_role(role).unwrap_err();
                    shown.push(format!("{role}: {err} {err:?}"));
                }
                let err = resolve_advisor(true, Ok(&cfg)).unwrap_err();
                shown.push(format!("resolve_advisor: {err} {err:?}"));
                let err = resolve_prewalk(Some("prewalk"), Ok(&cfg)).unwrap_err();
                shown.push(format!("resolve_prewalk: {err} {err:?}"));
                for text in &shown {
                    assert!(
                        text.contains("invalid role name"),
                        "padding {padding}: {text}"
                    );
                    for len in 1..=secret.len() {
                        assert!(
                            !text.contains(&secret[..len]),
                            "padding {padding} {head:?}: {len} bytes leaked: {text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn changing_a_session_model_after_redacted_with_does_not_show_the_stale_label() {
        const UNUSUAL: &str = "unusual-credential-value-98765";
        let known = vec![UNUSUAL.to_string()];
        let mut sm = SessionModel::new("openai", "gpt-4o").redacted_with(&known);
        assert_eq!(sm.to_string(), "openai/gpt-4o");

        sm.model = "gpt-4.1".to_string();
        assert_eq!(sm.to_string(), "openai/gpt-4.1");
        assert_eq!(format!("{sm:?}"), "SessionModel(openai/gpt-4.1)");

        // The new names are redacted with the same configured values.
        sm.model = UNUSUAL.to_string();
        assert!(!sm.to_string().contains(UNUSUAL), "{sm}");
        assert!(!format!("{sm:?}").contains(UNUSUAL), "{sm:?}");
        sm.provider = UNUSUAL.to_string();
        sm.model = "gpt-4o".to_string();
        assert!(!sm.to_string().contains(UNUSUAL), "{sm}");
        assert_eq!(sm.model, "gpt-4o", "the raw model is kept");
    }

    #[test]
    fn redaction_leaves_ordinary_prose_alone_when_short_values_are_configured() {
        let known = vec![
            "abc".to_string(),
            "the".to_string(),
            "model".to_string(),
            "Qw7Zk-long-value".to_string(),
        ];
        for prose in [
            "the model is unchanged",
            "invalid model reference \"openai/\": the model name is empty",
            "cannot switch model while the agent is busy",
            "abcdef and abcdefg and modelling",
        ] {
            assert_eq!(redact_with(prose, &known), prose);
        }
    }

    /// Pieces of a secret that holds a quote and a backslash, raw or escaped.
    fn assert_no_quoted_secret(shown: &str, secret: &str) {
        for piece in ["plain\"conf", "conf\\igured", "configured-secret"] {
            assert!(!shown.contains(piece), "{piece:?} leaked in {shown}");
        }
        assert!(!shown.contains(secret), "secret leaked in {shown}");
        let escaped = secret.escape_debug().to_string();
        assert!(
            !shown.contains(&escaped),
            "escaped secret leaked in {shown}"
        );
    }

    #[test]
    fn failed_bind_with_long_label_holding_quote_and_backslash_leaks_nothing() {
        let _lock = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let secret = r#"plain"configured\secret-value-0123456789"#;
        // anthropic without a key fails to bind.
        let cfg = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", secret)]),
                provider("anthropic", "claude", &[]),
            ],
            &[],
        );
        let cur = current("openai", "gpt-4o");
        for pad in [0usize, 10, 60, 90] {
            let model = format!("{}{}", "m".repeat(pad), secret);
            let spec = format!("anthropic/{model}");
            let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur))
                .err()
                .unwrap_or_else(|| panic!("bind should fail for pad {pad}"));
            let shown = format!("{err} {err:?}");
            assert_no_quoted_secret(&shown, secret);
        }
    }

    #[test]
    fn debug_quoted_secret_with_quote_and_backslash_is_redacted() {
        let secret = r#"plain"configured\secret-value-0123456789"#;
        let cfg = config(
            vec![
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", SECRET)]),
                provider("openai", "gpt-4o", &[("OPENAI_API_KEY", secret)]),
            ],
            &[],
        );
        let known = provider_secret_values(Some(&cfg));
        // Debug-quoted text, as errors quote a reference.
        let quoted = format!("{:?}", format!("openai/{secret}"));
        let shown = redact_with(&quoted, &known);
        assert_no_quoted_secret(&shown, secret);
        assert!(shown.contains("<redacted>"), "{shown}");
        // Raw text still redacted.
        let shown = redact_with(&format!("openai/{secret}"), &known);
        assert_no_quoted_secret(&shown, secret);
        // A short configured value with a quote: redacted when it stands as a
        // whole name, left alone inside a word.
        let short = vec![r#"a"b"#.to_string()];
        assert_eq!(redact_with(r#""a\"b""#, &short), r#""<redacted>""#);

        // Ambiguous reference error quotes the reference with Debug.
        let cur = current("openai", "gpt-4o");
        let spec = format!("openai/{secret}");
        let err = resolve_model_switch(Some(&cfg), &spec, Some(&cur))
            .expect_err("ambiguous reference should fail");
        let shown = format!("{err} {err:?}");
        assert_no_quoted_secret(&shown, secret);
    }
}
