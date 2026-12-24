use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use shai_llm::LlmClient;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use super::claims::ClaimManager;
use super::AgentCore;
use super::AgentError;
use super::Brain;
use crate::agent::agent::ToolContext;
use crate::config::agent::{AgentConfig, CompactionConfig, VerificationConfig};
use crate::config::config::ShaiConfig;
use crate::runners::coder::CoderBrain;
use crate::tools::mcp::mcp_oauth::signin_oauth;
use crate::tools::skills::SkillTool;
use crate::tools::{
    create_mcp_client, create_tool, get_mcp_tools, AnyTool, FsOperationLog, McpConfig,
    McpServerStatus, TodoStorage, TOOL_NAMES,
};

use tracing::{debug, warn};

/// Builder for AgentCore
pub struct AgentBuilder {
    pub session_id: String,
    pub brain: Box<dyn Brain>,
    pub goal: Option<String>,
    pub trace: Vec<ChatMessage>,
    pub available_tools: Vec<Box<dyn AnyTool>>,
    pub permissions: ClaimManager,
    pub compaction_config: CompactionConfig,
    pub verification_config: VerificationConfig,
    pub fs_operation_log: Arc<FsOperationLog>,
    pub working_dir: Option<String>,
    pub todo_storage: Option<Arc<TodoStorage>>,
    pub mcp_status: Vec<McpServerStatus>,
    redaction_secrets: Vec<(String, String)>,
    /// Configured provider values that the agent keeps out of the model it
    /// reports, from every configured provider.
    display_secrets: Vec<String>,
}

impl AgentBuilder {
    /// Create a new AgentBuilder with an optional config name
    /// If None, creates a default agent with LLM from ShaiConfig
    /// If Some(name), loads agent from config file
    pub async fn create(config_name: Option<String>) -> Result<Self, AgentError> {
        match config_name {
            Some(name) => {
                let config = AgentConfig::load(&name).map_err(|e| {
                    AgentError::ConfigurationError(format!(
                        "Failed to load agent '{}': {}",
                        name, e
                    ))
                })?;
                Self::from_config(config).await
            }
            None => Self::default().await,
        }
    }

    /// Create a default AgentBuilder using ShaiConfig LLM and default tools
    pub async fn default() -> Result<Self, AgentError> {
        // Get LLM from ShaiConfig
        let (llm_client, model) = ShaiConfig::get_llm().await.map_err(|e| {
            AgentError::ConfigurationError(format!("Failed to get LLM from config: {}", e))
        })?;

        Ok(Self::default_with_llm(Arc::new(llm_client), model)
            .with_config_display_secrets(ShaiConfig::load().ok().as_ref()))
    }

    /// Like [`AgentBuilder::default`], on an LLM client the caller already
    /// built, so that the config is not loaded again.
    pub fn default_with_llm(llm_client: Arc<LlmClient>, model: String) -> Self {
        // Create default brain
        let brain = Box::new(CoderBrain::new(llm_client, model));

        // Create default toolbox (using ToolConfig from shai-cli)
        // For now, create basic tools - we can expand this later
        let fs_log = Arc::new(FsOperationLog::new());
        let (tools, todo_storage) = Self::create_default_tools(fs_log.clone());

        Self::with_brain(brain)
            .tools(tools)
            .set_todo_storage(todo_storage)
    }

    /// Create AgentBuilder with a specific brain
    pub fn with_brain(brain: Box<dyn Brain>) -> Self {
        Self {
            session_id: Uuid::new_v4().to_string(),
            brain,
            goal: None,
            trace: vec![],
            available_tools: vec![],
            permissions: ClaimManager::new(),
            compaction_config: CompactionConfig::default(),
            verification_config: VerificationConfig::default(),
            fs_operation_log: Arc::new(FsOperationLog::new()),
            working_dir: None,
            todo_storage: None,
            mcp_status: Vec::new(),
            redaction_secrets: Vec::new(),
            display_secrets: Vec::new(),
        }
    }

    /// Create a builder for a sub-agent that inherits shared state from a parent `ToolContext`.
    ///
    /// Sub-agents get their own `trace`, `tool_cache`, and `tool_budget` (fresh copies),
    /// but share `claims`, `todo_storage`, and `fs_operation_log` with the parent.
    pub async fn for_sub_agent(parent: &ToolContext, brain: Box<dyn Brain>) -> Self {
        let permissions = parent.claims.read().await.clone();
        Self {
            session_id: Uuid::new_v4().to_string(),
            brain,
            goal: None,
            trace: vec![],
            available_tools: vec![],
            permissions,
            compaction_config: parent.compaction_config.clone(),
            verification_config: parent.verification_config.clone(),
            fs_operation_log: parent.fs_operation_log.clone(),
            working_dir: parent.working_dir.clone(),
            todo_storage: Some(parent.todo_storage.clone()),
            mcp_status: Vec::new(),
            redaction_secrets: Vec::new(),
            display_secrets: Vec::new(),
        }
    }

    /// Set the todo_storage
    pub fn set_todo_storage(mut self, todo_storage: Arc<TodoStorage>) -> Self {
        self.todo_storage = Some(todo_storage);
        self
    }

    /// Create default set of tools
    pub fn create_default_tools(
        fs_log: Arc<FsOperationLog>,
    ) -> (Vec<Box<dyn AnyTool>>, Arc<TodoStorage>) {
        let todo_storage = Arc::new(TodoStorage::new());
        let exclude_patterns = CompactionConfig::default().find_exclude_patterns.clone();

        let tools: Vec<Box<dyn AnyTool>> = TOOL_NAMES
            .iter()
            .filter_map(|name| {
                create_tool(
                    name,
                    fs_log.clone(),
                    todo_storage.clone(),
                    &exclude_patterns,
                    &crate::tools::BashToolConfig::default(),
                )
            })
            .collect();

        (tools, todo_storage)
    }
}

impl AgentBuilder {
    pub fn id(mut self, session_id: &str) -> Self {
        self.session_id = session_id.to_string();
        self
    }

    pub fn brain(mut self, brain: Box<dyn Brain>) -> Self {
        self.brain = brain;
        self
    }

    pub fn goal(mut self, goal: &str) -> Self {
        self.goal = Some(goal.to_string());
        self
    }

    pub fn with_traces(mut self, trace: Vec<ChatMessage>) -> Self {
        self.trace = trace;
        self
    }

    pub fn tools(mut self, available_tools: Vec<Box<dyn AnyTool>>) -> Self {
        self.available_tools = available_tools;
        self
    }

    pub fn permissions(mut self, permissions: ClaimManager) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn working_dir(mut self, working_dir: impl Into<String>) -> Self {
        self.working_dir = Some(working_dir.into());
        self
    }

    /// Enable sudo mode - bypasses all permission checks
    pub fn sudo(mut self) -> Self {
        self.permissions.sudo();
        self
    }

    /// Build the AgentCore with required runtime fields
    pub fn build(mut self) -> AgentCore {
        if let Some(goal) = self.goal {
            self.trace.push(ChatMessage::User {
                content: ChatMessageContent::Text(goal.clone()),
                name: None,
            });
        }

        let todo_storage = self
            .todo_storage
            .unwrap_or_else(|| Arc::new(TodoStorage::new()));

        let mut agent = AgentCore::new(
            self.session_id.clone(),
            self.brain,
            self.trace,
            self.available_tools,
            self.permissions,
            self.compaction_config,
            self.verification_config,
            self.fs_operation_log,
            self.working_dir,
            todo_storage,
        );
        agent.redaction_secrets = self.redaction_secrets;
        agent.display_secrets = self.display_secrets;
        agent
    }

    /// Also keep the configured provider values of the given config out of
    /// the model the agent reports.
    pub fn with_config_display_secrets(mut self, config: Option<&ShaiConfig>) -> Self {
        for value in crate::config::model_switch::provider_secret_values(config) {
            if !self.display_secrets.contains(&value) {
                self.display_secrets.push(value);
            }
        }
        self
    }

    /// Create an AgentBuilder from an AgentConfig
    pub async fn from_config(mut config: AgentConfig) -> Result<Self, AgentError> {
        // Create LLM client from provider config using the utility method
        let llm_client = Arc::new(
            LlmClient::create_provider(
                &config.llm_provider.provider,
                &config.llm_provider.env_vars,
            )
            .map_err(|e| AgentError::LlmError(e.to_string()))?,
        );

        // Create brain with custom system prompt and temperature
        let brain = Box::new(CoderBrain::with_custom_prompt(
            llm_client.clone(),
            config.llm_provider.model.clone(),
            config.system_prompt.clone(),
            config.temperature,
        ));

        // Create tools
        let fs_log = Arc::new(FsOperationLog::new());
        let (tools, todo_storage, mcp_status) =
            Self::create_tools_from_config(&mut config, fs_log.clone()).await?;

        // Display available tools by category
        let mut tool_groups: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();

        for tool in &tools {
            let group_name = tool.group().unwrap_or("unknown").to_string();
            tool_groups.entry(group_name).or_default().push(tool.name());
        }

        // Display builtin tools first
        if let Some(builtin_tools) = tool_groups.remove("builtin") {
            debug!(target: "agent::builder", "builtin: {}", builtin_tools.join(", "));
        }

        // Display MCP tools
        for (group_name, group_tools) in tool_groups {
            if group_name != "unknown" {
                debug!(target: "agent::builder", "mcp({}): {}", group_name, group_tools.join(", "));
            }
        }

        let mut builder = Self::with_brain(brain);
        builder.compaction_config = config.compaction.clone();
        builder.verification_config = config.verification.clone();
        builder.fs_operation_log = fs_log;
        builder.mcp_status = mcp_status;
        builder.redaction_secrets = agent_redaction_secrets(&config, |key| std::env::var(key).ok());
        // Values from the agent file need not be in the environment: keep
        // them out of provider requests as well.
        remember_agent_secrets(&config.llm_provider.provider, &builder.redaction_secrets);
        builder = builder.with_config_display_secrets(ShaiConfig::load().ok().as_ref());
        for value in config.llm_provider.env_vars.values() {
            if !value.is_empty() && !builder.display_secrets.contains(value) {
                builder.display_secrets.push(value.clone());
            }
        }
        Ok(builder
            .tools(tools)
            .set_todo_storage(todo_storage)
            .id(&format!("agent-{}", config.name)))
    }

    /// Create tools from config
    async fn create_tools_from_config(
        config: &mut AgentConfig,
        fs_log: Arc<FsOperationLog>,
    ) -> Result<
        (
            Vec<Box<dyn AnyTool>>,
            Arc<TodoStorage>,
            Vec<McpServerStatus>,
        ),
        AgentError,
    > {
        let mut tools: Vec<Box<dyn AnyTool>> = Vec::new();
        let mut mcp_status: Vec<McpServerStatus> = Vec::new();

        // Create shared storage for todo tools
        let todo_storage = Arc::new(TodoStorage::new());

        // Add builtin tools based on config
        let builtin_tools_to_add = if config.tools.builtin.contains(&"*".to_string()) {
            TOOL_NAMES.to_vec()
        } else {
            // Add only specified tools
            config.tools.builtin.iter().map(|s| s.as_str()).collect()
        };

        for tool_name in builtin_tools_to_add {
            // Skip if tool is in builtin excluded list
            if config
                .tools
                .builtin_excluded
                .contains(&tool_name.to_string())
            {
                continue;
            }

            match create_tool(
                tool_name,
                fs_log.clone(),
                todo_storage.clone(),
                &config.compaction.find_exclude_patterns.clone(),
                &config.tools.bash,
            ) {
                Some(tool) => tools.push(tool),
                None => {
                    return Err(AgentError::ConfigurationError(format!(
                        "Unknown builtin tool: {}",
                        tool_name
                    )))
                }
            }
        }

        // Add MCP tools
        let mut config_changed = false;
        for (mcp_name, mcp_tool_config) in &mut config.tools.mcp {
            // Try to check OAuth and connect
            let oauth_result = Self::mcp_check_oauth(mcp_name, &mut mcp_tool_config.config).await;

            match oauth_result {
                Ok(oauth_changed) => {
                    if oauth_changed {
                        config_changed = true;
                    }
                }
                Err(e) => {
                    if mcp_tool_config.required {
                        return Err(e);
                    } else {
                        warn!(target: "agent::builder", "MCP '{}' failed to connect: {}. Skipping (not required).", mcp_name, e);
                        mcp_status.push(McpServerStatus {
                            name: mcp_name.clone(),
                            connected: false,
                            tool_count: 0,
                            error: Some(e.to_string()),
                        });
                        continue;
                    }
                }
            }

            // Get all tools from MCP client
            let mcp_client = create_mcp_client(mcp_tool_config.config.clone());
            let mcp_tools_result = get_mcp_tools(mcp_client, mcp_name).await;

            let all_mcp_tools = match mcp_tools_result {
                Ok(tools) => tools,
                Err(e) => {
                    if mcp_tool_config.required {
                        return Err(AgentError::ConfigurationError(format!(
                            "Failed to get tools from MCP '{}': {}",
                            mcp_name, e
                        )));
                    } else {
                        warn!(target: "agent::builder", "MCP '{}' failed to get tools: {}. Skipping (not required).", mcp_name, e);
                        mcp_status.push(McpServerStatus {
                            name: mcp_name.clone(),
                            connected: false,
                            tool_count: 0,
                            error: Some(e.to_string()),
                        });
                        continue;
                    }
                }
            };

            // Count tools before filtering
            let mut added_count = 0;

            // Check if we should add all tools or filter by enabled_tools
            if mcp_tool_config.enabled_tools.contains(&"*".to_string()) {
                // Add all tools from this MCP client (except excluded ones)
                for tool in all_mcp_tools {
                    let tool_name = tool.name();
                    if !mcp_tool_config.excluded_tools.contains(&tool_name) {
                        tools.push(tool);
                        added_count += 1;
                    }
                }
            } else {
                // Filter and add only enabled tools (except excluded ones)
                for tool in all_mcp_tools {
                    let tool_name = tool.name();
                    if mcp_tool_config.enabled_tools.contains(&tool_name)
                        && !mcp_tool_config.excluded_tools.contains(&tool_name)
                    {
                        tools.push(tool);
                        added_count += 1;
                    }
                }

                // Check if all enabled tools were found (only when not using wildcard)
                for enabled_tool in &mcp_tool_config.enabled_tools {
                    let found = tools.iter().any(|t| t.name() == *enabled_tool);
                    if !found {
                        if mcp_tool_config.required {
                            return Err(AgentError::ConfigurationError(format!(
                                "Tool '{}' not found in MCP client '{}'",
                                enabled_tool, mcp_name
                            )));
                        } else {
                            warn!(target: "agent::builder", "Tool '{}' not found in MCP client '{}'. Skipping (not required).", enabled_tool, mcp_name);
                        }
                    }
                }
            }

            mcp_status.push(McpServerStatus {
                name: mcp_name.clone(),
                connected: true,
                tool_count: added_count,
                error: None,
            });
        }

        // Save config if OAuth flow added new tokens
        if config_changed {
            config.save().map_err(|e| {
                AgentError::ConfigurationError(format!("Failed to save agent config: {}", e))
            })?;
        }

        Ok((tools, todo_storage, mcp_status))
    }

    /// Handle OAuth flow for MCP connections if needed
    async fn mcp_check_oauth(
        mcp_name: &str,
        mcp_config: &mut McpConfig,
    ) -> Result<bool, AgentError> {
        use crate::tools::mcp::McpConfig;
        let mut config_changed = false;

        // Only handle HTTP configs that might need OAuth
        if let McpConfig::Http { url, auth } = mcp_config {
            let needs_new_token = match auth {
                Some(token) if token.is_expired() => {
                    debug!(target: "agent::builder", "MCP '{}' token expired, refreshing...", mcp_name);
                    true
                }
                Some(_) => {
                    // Test connection with existing token
                    let test_config = McpConfig::Http {
                        url: url.clone(),
                        auth: auth.clone(),
                    };
                    let mut test_client = create_mcp_client(test_config);
                    if test_client.connect().await.is_ok() {
                        debug!(target: "agent::builder", "MCP '{}' connected (authenticated)", mcp_name);
                        false
                    } else {
                        debug!(target: "agent::builder", "MCP '{}' authentication failed, refreshing token...", mcp_name);
                        true
                    }
                }
                None => {
                    // Test connection without auth
                    let test_config = McpConfig::Http {
                        url: url.clone(),
                        auth: None,
                    };
                    let mut test_client = create_mcp_client(test_config);
                    if test_client.connect().await.is_ok() {
                        debug!(target: "agent::builder", "MCP '{}' connected (no auth required)", mcp_name);
                        false
                    } else {
                        debug!(target: "agent::builder", "MCP '{}' requires authentication, starting OAuth flow...", mcp_name);
                        true
                    }
                }
            };

            if needs_new_token {
                let url_clone = url.clone();
                match signin_oauth(&url_clone).await {
                    Ok(token) => {
                        debug!(target: "agent::builder", "MCP '{}' OAuth successful", mcp_name);
                        *auth = Some(token);
                        config_changed = true;
                    }
                    Err(e) => {
                        return Err(AgentError::ConfigurationError(format!(
                            "OAuth failed for MCP '{}': {}",
                            mcp_name, e
                        )));
                    }
                }
            }
        }
        // SSE and Stdio don't need OAuth handling for now

        Ok(config_changed)
    }
}

/// Provider credential names read when a client is built.
fn provider_credential_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "openai" => &["OPENAI_API_KEY"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "openai_compatible" => &["OPENAI_COMPATIBLE_API_KEY", "OPENAI_COMPATIBLE_BASE_URL"],
        "ollama" => &["OLLAMA_API_KEY", "OLLAMA_BASE_URL"],
        "ovhcloud" => &["OVH_API_KEY", "OVH_BASE_URL"],
        _ => &[],
    }
}

/// Provider and MCP values an advisor should keep out of what it is sent.
///
/// [`LlmClient::create_provider`] takes a credential from the agent's
/// `env_vars` and, when it is missing there, from the environment. The same
/// lookup is done here, through `env`, so that a value the client was
/// actually built with is known even when the agent file leaves it out.
fn agent_redaction_secrets(
    config: &AgentConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let entry: &HashMap<String, String> = &config.llm_provider.env_vars;
    let mut secrets: Vec<(String, String)> = entry
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    for key in provider_credential_names(&config.llm_provider.provider) {
        let value = entry.get(*key).cloned().or_else(|| env(key));
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            if !secrets.iter().any(|(_, existing)| *existing == value) {
                secrets.push(((*key).to_string(), value));
            }
        }
    }
    for mcp in config.tools.mcp.values() {
        for (name, value) in crate::advisor::mcp_settings(&mcp.config) {
            secrets.push((name.to_string(), value));
        }
    }
    secrets
}

/// Have every scrubber of the process know the secrets among an agent's
/// settings, by the rules used for the environment: a value whose name says
/// it is a credential (a plain word under a name that only suggests one is
/// not), the password of any URL value, and, whatever their form, the
/// provider's own API keys and MCP access tokens. A base URL is not a key:
/// a plain `http://localhost:11434/v1` stays readable. One with any userinfo,
/// a query, a fragment or a token-like path segment is remembered whole, and
/// the password in it as well. The address of a named agent's MCP server
/// follows the same rule.
fn remember_agent_secrets(provider: &str, settings: &[(String, String)]) {
    let credentials = provider_credential_names(provider);
    for (name, value) in settings {
        // Names are compared as the rule for the environment reads them,
        // whatever their case.
        let upper = name.to_ascii_uppercase();
        let named = credentials.contains(&upper.as_str());
        let is_key = named && !upper.ends_with("_BASE_URL");
        let is_address = ((named && upper.ends_with("_BASE_URL")) || upper == "MCP_SERVER_URL")
            && shai_llm::secrets::address_is_hidden_whole(value);
        if shai_llm::secrets::env_value_is_secret(name, value)
            || upper == "MCP_ACCESS_TOKEN"
            || is_key
        {
            shai_llm::secrets::remember(value);
        }
        if is_address {
            // The address whole, and the user name and secret query values
            // in it, which may be written apart from the address.
            shai_llm::secrets::remember_address(value);
        }
        for password in shai_llm::secrets::url_password_forms(value) {
            shai_llm::secrets::remember(&password);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_env::ENV_TEST_LOCK;

    fn named_openai(env_vars: serde_json::Value) -> AgentConfig {
        serde_json::from_value(serde_json::json!({
            "name": "reviewer",
            "description": "has its own provider",
            "llm_provider": {
                "provider": "openai",
                "env_vars": env_vars,
                "model": "gpt-4o",
                "tool_method": "FunctionCall"
            }
        }))
        .expect("named openai agent should deserialize")
    }

    #[test]
    fn a_named_agents_environment_key_is_collected_for_redaction() {
        const KEY: &str = "OPENAI_API_KEY";
        const VALUE: &str = "user-env-key-for-advisor-redaction";
        let config = named_openai(serde_json::json!({}));

        let secrets =
            agent_redaction_secrets(&config, |key| (key == KEY).then(|| VALUE.to_string()));

        assert!(
            secrets
                .iter()
                .any(|(name, value)| name == KEY && value == VALUE),
            "a key taken from the environment must be kept out of what the advisor is sent; known names: {:?}",
            secrets.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_agents_own_key_wins_over_the_environment_and_is_kept_once() {
        const KEY: &str = "OPENAI_API_KEY";
        let config = named_openai(serde_json::json!({ KEY: "from-the-agent-file" }));

        let secrets =
            agent_redaction_secrets(&config, |_| Some("from-the-environment".to_string()));

        let values: Vec<&str> = secrets
            .iter()
            .filter(|(name, _)| name == KEY)
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(values, vec!["from-the-agent-file"]);
    }
    #[test]
    fn an_agent_setting_is_remembered_by_the_rules_of_the_environment() {
        // The process-wide scrub setting is changed by tests that hold it.
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let password = format!("db{}", "Pass7word".repeat(2));
        let plain_key = format!("plain{}", "ProviderKey".repeat(2));
        let settings = vec![
            ("AUTH".to_string(), "production".to_string()),
            (
                "DATABASE_URL".to_string(),
                format!("postgres://app:{password}@db.example.test/main"),
            ),
            ("OPENAI_API_KEY".to_string(), plain_key.clone()),
        ];
        remember_agent_secrets("openai", &settings);
        // A scrubber of the process environment: the one that follows what
        // the process remembers. Scrubbing must be on for this to mean
        // anything: fail rather than pass without checking.
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        // A plain word under a name that only suggests a credential.
        assert_eq!(
            scrubber.scrub_text("Deploy to production"),
            "Deploy to production"
        );
        // The password of a URL, whatever the variable's name.
        let scrubbed = scrubber.scrub_text(&format!("pw {password} db.example.test"));
        assert!(!scrubbed.contains(&password), "{scrubbed}");
        assert!(scrubbed.contains("db.example.test"), "{scrubbed}");
        // The provider's key.
        assert!(!scrubber.scrub_text(&plain_key).contains(&plain_key));
    }

    /// What the process-wide scrubber does to `use <url> now`, for a named
    /// agent whose base URL is `url`. Fails rather than passes when
    /// scrubbing is off.
    fn scrubbed_base_url(url: &str) -> String {
        remember_agent_secrets(
            "openai_compatible",
            &[("OPENAI_COMPATIBLE_BASE_URL".to_string(), url.to_string())],
        );
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        scrubber.scrub_text(&format!("use {url} now"))
    }

    /// A base URL of this shape is replaced whole, and what is replaced
    /// holds none of `secrets`.
    fn assert_hidden_whole(url: &str, secrets: &[&str]) {
        let scrubbed = scrubbed_base_url(url);
        assert!(scrubbed.starts_with("use ") && scrubbed.ends_with(" now"));
        assert!(!scrubbed.contains("example.test"), "{scrubbed}");
        assert!(!scrubbed.contains("::1"), "{scrubbed}");
        for secret in secrets {
            assert!(!scrubbed.contains(secret), "{scrubbed}");
        }
    }

    #[test]
    fn a_named_agents_plain_base_url_is_not_hidden() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let urls = [
            "http://localhost:11434",
            "http://localhost:11434/v1",
            "http://[::1]:11434/v1",
            "https://models.example.test:8080/openai/deployments/chat-model/v1",
            "https://models.example.test/api/v1beta/openai-compatible-gateway",
        ];
        for (provider, base_name) in [
            ("ollama", "OLLAMA_BASE_URL"),
            ("openai_compatible", "OPENAI_COMPATIBLE_BASE_URL"),
            ("ovhcloud", "OVH_BASE_URL"),
        ] {
            for url in urls {
                remember_agent_secrets(provider, &[(base_name.to_string(), url.to_string())]);
            }
        }
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        for url in urls {
            let text = format!("curl {url}/chat");
            assert_eq!(scrubber.scrub_text(&text), text);
        }
    }

    #[test]
    fn a_named_agents_base_url_with_a_password_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let password = format!("url{}", "Pass5word".repeat(2));
        assert_hidden_whole(
            &format!("http://bot:{password}@models.example.test:8080/v1"),
            &[&password, "bot:"],
        );
    }

    #[test]
    fn a_named_agents_base_url_with_a_percent_encoded_password_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let password = format!("p@ss/{}", "Word7".repeat(3));
        let encoded = password.replace('@', "%40").replace('/', "%2F");
        let scrubbed = scrubbed_base_url(&format!("http://bot:{encoded}@models.example.test/v1"));
        assert!(!scrubbed.contains(&encoded), "{scrubbed}");
        assert!(!scrubbed.contains("example.test"), "{scrubbed}");
        // The decoded password is known too, wherever it turns up.
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(!scrubber
            .scrub_text(&format!("password is {password}"))
            .contains(&password));
    }

    #[test]
    fn a_named_agents_base_url_with_only_a_user_name_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Bq3Nv8Zt".repeat(2));
        assert_hidden_whole(
            &format!("https://{token}@models.example.test/v1"),
            &[&token],
        );
    }

    #[test]
    fn a_named_agents_base_url_with_a_query_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Cr4Mw9Yu".repeat(2));
        assert_hidden_whole(
            &format!("https://models.example.test/v1?api_key={token}"),
            &[&token],
        );
        assert_hidden_whole(
            &format!("https://models.example.test/v1?x=1&token={token}"),
            &[&token],
        );
        // On an IPv6 host.
        assert_hidden_whole(&format!("http://[::1]:11434/v1?api_key={token}"), &[&token]);
    }

    #[test]
    fn a_named_agents_base_url_under_a_lower_case_name_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Lw5Kq2Hp".repeat(2));
        let url = format!("https://models.example.test/v1?api_key={token}");
        remember_agent_secrets(
            "openai_compatible",
            &[("openai_compatible_base_url".to_string(), url.clone())],
        );
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(scrubber.is_enabled(), "scrubbing is off");
        let scrubbed = scrubber.scrub_text(&format!("use {url} now"));
        assert!(!scrubbed.contains("example.test"), "{scrubbed}");
        assert!(!scrubbed.contains(&token), "{scrubbed}");
    }

    #[test]
    fn a_named_agents_mcp_settings_under_lower_case_names_are_hidden() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Mc4Jv7Rn".repeat(2));
        let url = format!("https://mcp.example.test/v1?api_key={token}");
        // A token that starts with a slash is only remembered because of
        // its name: the rule for the environment leaves such values out.
        let access = "/Zq8Lw3Kp5RtVn".to_string();
        remember_agent_secrets(
            "openai",
            &[
                ("mcp_server_url".to_string(), url.clone()),
                ("mcp_access_token".to_string(), access.clone()),
            ],
        );
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(scrubber.is_enabled(), "scrubbing is off");
        let scrubbed = scrubber.scrub_text(&format!("use {url} and {access} now"));
        assert!(!scrubbed.contains("example.test"), "{scrubbed}");
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(!scrubbed.contains(&access), "{scrubbed}");
    }

    #[test]
    fn a_named_agents_base_url_with_a_fragment_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Ds5Lx2Xv".repeat(2));
        assert_hidden_whole(
            &format!("https://models.example.test/v1#{token}"),
            &[&token],
        );
    }

    #[test]
    fn a_named_agents_base_url_with_a_token_in_its_path_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let segment = format!("Ab1{}", "xY7q".repeat(5));
        assert_hidden_whole(
            &format!("https://models.example.test/{segment}/v1"),
            &[&segment],
        );
    }

    /// Remember what a named agent with one MCP server at `url` carries, the
    /// way the builder does, and scrub `text` with a scrubber of the process.
    fn scrubbed_named_agent_mcp(url: &str, text: &str) -> String {
        let mut config = named_openai(serde_json::json!({"OPENAI_API_KEY": "k"}));
        config.tools.mcp.insert(
            "remote".to_string(),
            serde_json::from_value(serde_json::json!({
                "config": {"type": "sse", "url": url}
            }))
            .expect("mcp config should deserialize"),
        );
        let settings = agent_redaction_secrets(&config, |_| None);
        assert!(settings
            .iter()
            .any(|(name, value)| name == "MCP_SERVER_URL" && value == url));
        remember_agent_secrets("openai", &settings);
        shai_llm::secrets::set_enabled(true);
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        scrubber.scrub_text(text)
    }

    fn assert_named_agent_mcp_hidden_whole(url: &str, secret: &str) {
        let scrubbed = scrubbed_named_agent_mcp(url, &format!("connect to {url} now"));
        assert!(!scrubbed.contains(secret), "{scrubbed}");
        assert!(!scrubbed.contains("mcp.example.test"), "{scrubbed}");
    }

    #[test]
    fn a_named_agents_mcp_address_with_a_query_token_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("mcptok{}", "Et6Ky3Wx".repeat(2));
        assert_named_agent_mcp_hidden_whole(
            &format!("https://mcp.example.test/sse?api_key={token}"),
            &token,
        );
    }

    #[test]
    fn a_named_agents_mcp_address_with_a_fragment_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("mcptok{}", "Fu7Jz4Vy".repeat(2));
        assert_named_agent_mcp_hidden_whole(
            &format!("https://mcp.example.test/sse#{token}"),
            &token,
        );
    }

    #[test]
    fn a_named_agents_mcp_address_with_only_a_user_name_is_hidden_whole() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("mcptok{}", "Gv8Ha5Uz".repeat(2));
        assert_named_agent_mcp_hidden_whole(
            &format!("https://{token}@mcp.example.test/sse"),
            &token,
        );
    }

    #[test]
    fn a_named_agents_plain_mcp_address_stays_readable() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let url = "https://mcp.example.test/sse";
        let text = format!("connect to {url} now");
        assert_eq!(scrubbed_named_agent_mcp(url, &text), text);
    }

    #[test]
    fn a_query_token_of_a_named_agents_base_url_is_scrubbed_in_a_request_line() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Hw9Gb6Ta".repeat(2));
        let url = format!("https://host.test/v1?api_key={token}");
        let line = format!("POST https://host.test/v1/chat/completions?api_key={token}");
        assert_hidden_whole(&url, &[&token]);
        let scrubbed = shai_llm::secrets::SecretScrubber::new().scrub_text(&line);
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(
            scrubbed.contains("host.test/v1/chat/completions"),
            "{scrubbed}"
        );
    }

    #[test]
    fn a_user_name_only_token_of_a_named_agents_base_url_is_scrubbed_on_its_own() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let token = format!("tok{}", "Ix2Fc7Sb".repeat(2));
        scrubbed_base_url(&format!("https://{token}@models.example.test/v1"));
        let scrubbed =
            shai_llm::secrets::SecretScrubber::new().scrub_text(&format!("user {token} here"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
    }

    #[test]
    fn a_short_or_benign_query_value_of_a_named_agents_base_url_is_not_scrubbed() {
        let _guard = ENV_TEST_LOCK.blocking_lock();
        let word = format!("word{}", "benignly".repeat(2));
        let url = format!("https://benign.example.test/v1?v=1&n=42&api-version={word}&format=json");
        assert_hidden_whole(&url, &[]);
        let text = format!("set v=1 and n=42 with api-version={word}");
        assert_eq!(
            shai_llm::secrets::SecretScrubber::new().scrub_text(&text),
            text
        );
    }
}
