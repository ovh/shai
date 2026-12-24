use super::advisor::AdvisorConfig;
use super::lenient::Lenient;
use super::prewalk::PrewalkConfig;
use super::roles::RolesConfig;
use super::secrets::SecretsConfig;
use crate::tools::mcp::McpConfig;
use json_comments::StripComments;
use reqwest::Url;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use shai_llm::{LlmClient, ToolCallMethod};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub provider: String,
    pub env_vars: std::collections::HashMap<String, String>,
    pub model: String,
    pub tool_method: ToolCallMethod,
}

#[derive(Debug, Clone)]
pub struct ShaiConfig {
    pub providers: Vec<ProviderConfig>,
    pub selected_provider: usize,
    pub mcp_configs: HashMap<String, McpConfig>,
    /// Named secondary models, see [`crate::config::roles`].
    pub roles: RolesConfig,
    /// One-shot handoff to another model, see [`crate::config::prewalk`].
    pub prewalk: Lenient<PrewalkConfig>,
    /// Second model that reviews the agent's work, see [`crate::config::advisor`].
    pub advisor: Lenient<AdvisorConfig>,
    /// Keeping secrets out of provider requests, see crate::config::secrets.
    pub secrets: Lenient<SecretsConfig>,
}

// Reading and writing are spelled out instead of derived for the sake of the
// optional sections (see `super::section`): a section the file gives twice
// has to survive loading and saving as it is, which a derived field cannot
// do. The other keys of the object are read as the derive read them:
// `providers` and `selected_provider` are required, `mcp_configs` is
// optional, none of the three may be repeated, and unknown keys are ignored.
// A config has to be a JSON object: the array of positional values that the
// derive also happened to accept is not read.
impl Serialize for ShaiConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("providers", &self.providers)?;
        map.serialize_entry("selected_provider", &self.selected_provider)?;
        map.serialize_entry("mcp_configs", &self.mcp_configs)?;
        self.roles.section().write("roles", &mut map)?;
        self.prewalk.section().write("prewalk", &mut map)?;
        self.advisor.section().write("advisor", &mut map)?;
        self.secrets.section().write("secrets", &mut map)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for ShaiConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ConfigVisitor;

        /// Read the value of a key that may appear only once.
        fn once<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
            slot: &mut Option<T>,
            field: &'static str,
            map: &mut A,
        ) -> Result<(), A::Error> {
            if slot.is_some() {
                return Err(de::Error::duplicate_field(field));
            }
            *slot = Some(map.next_value()?);
            Ok(())
        }

        impl<'de> Visitor<'de> for ConfigVisitor {
            type Value = ShaiConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a config object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ShaiConfig, A::Error> {
                let mut providers = None;
                let mut selected_provider = None;
                let mut mcp_configs = None;
                let mut roles = RolesConfig::default();
                let mut prewalk = Lenient::unset();
                let mut advisor = Lenient::unset();
                let mut secrets = Lenient::unset();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "providers" => once(&mut providers, "providers", &mut map)?,
                        "selected_provider" => {
                            once(&mut selected_provider, "selected_provider", &mut map)?
                        }
                        "mcp_configs" => once(&mut mcp_configs, "mcp_configs", &mut map)?,
                        // Optional sections: every copy is kept as text.
                        "roles" => roles.section_mut().push(map.next_value()?),
                        "prewalk" => prewalk.section_mut().push(map.next_value()?),
                        "advisor" => advisor.section_mut().push(map.next_value()?),
                        "secrets" => secrets.section_mut().push(map.next_value()?),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                Ok(ShaiConfig {
                    providers: providers.ok_or_else(|| de::Error::missing_field("providers"))?,
                    selected_provider: selected_provider
                        .ok_or_else(|| de::Error::missing_field("selected_provider"))?,
                    mcp_configs: mcp_configs.unwrap_or_default(),
                    roles,
                    prewalk,
                    advisor,
                    secrets,
                })
            }
        }

        deserializer.deserialize_map(ConfigVisitor)
    }
}

impl ShaiConfig {
    pub async fn pull_from_url(url: Url) -> Result<Self, Box<dyn std::error::Error>> {
        let response = reqwest::get(url).await?;
        let config_json = response.text().await?;
        Self::from_pulled_json(&config_json)
    }

    /// Parse a config that was downloaded rather than written by the user.
    ///
    /// Sections that send a session's data to additional models are opt-in,
    /// and only the user's own file may opt in: they are dropped here.
    pub(super) fn from_pulled_json(config_json: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let mut config: ShaiConfig = serde_json::from_str(config_json)?;
        config.roles = RolesConfig::default();
        config.prewalk = Lenient::unset();
        config.advisor = Lenient::unset();
        // Scrubbing can only be turned off by the user's own file, and not
        // by a provider entry that would export the variable that does it.
        config.secrets = Lenient::unset();
        for provider in &mut config.providers {
            provider
                .env_vars
                .retain(|name, _| !name.eq_ignore_ascii_case(shai_llm::secrets::DISABLE_ENV));
        }
        Ok(config)
    }

    pub fn add_provider(
        &mut self,
        provider: String,
        env_vars: std::collections::HashMap<String, String>,
        model: String,
    ) -> usize {
        let provider_config = ProviderConfig {
            provider,
            env_vars,
            model,
            tool_method: ToolCallMethod::FunctionCall,
        };

        self.providers.push(provider_config);
        self.providers.len() - 1
    }

    pub fn is_duplicate_config(
        &self,
        provider_name: &str,
        env_vars: &std::collections::HashMap<String, String>,
        model: &str,
    ) -> bool {
        self.providers.iter().any(|provider_config| {
            provider_config.provider == provider_name
                && provider_config.env_vars == *env_vars
                && provider_config.model.eq(model)
        })
    }

    pub fn get_selected_provider(&self) -> Option<&ProviderConfig> {
        self.providers.get(self.selected_provider)
    }

    pub fn get_selected_provider_mut(&mut self) -> Option<&mut ProviderConfig> {
        self.providers.get_mut(self.selected_provider)
    }

    pub fn set_selected_provider(&mut self, index: usize) -> Result<(), String> {
        if index < self.providers.len() {
            self.selected_provider = index;
            Ok(())
        } else {
            Err(format!(
                "Provider index {} out of bounds (have {} providers)",
                index,
                self.providers.len()
            ))
        }
    }

    pub fn config_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
        let config_dir = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| {
                dirs::home_dir()
                    .map(|home| home.join(".config"))
                    .ok_or("Could not find home directory")
            })?;

        let shai_config_dir = config_dir.join("shai");
        std::fs::create_dir_all(&shai_config_dir)?;

        Ok(shai_config_dir.join("auth.config.json"))
    }

    pub(crate) fn legacy_config_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
        let config_dir = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| {
                dirs::home_dir()
                    .map(|home| home.join(".config"))
                    .ok_or("Could not find home directory")
            })?;

        Ok(config_dir.join("shai").join("auth.config"))
    }

    pub fn load() -> Result<ShaiConfig, Box<dyn std::error::Error>> {
        Self::load_from_paths(&Self::config_path()?, &Self::legacy_config_path()?)
    }

    /// Load the config from `config_path`, or from `legacy_path` when the
    /// former does not exist. A missing file is an error, not a default.
    pub(crate) fn load_from_paths(
        config_path: &Path,
        legacy_path: &Path,
    ) -> Result<ShaiConfig, Box<dyn std::error::Error>> {
        for path in [config_path, legacy_path] {
            if path.exists() {
                let content_bytes = fs::read(path)?;
                let content_stripped = StripComments::new(&content_bytes[..]);
                let mut config: ShaiConfig = serde_json::from_reader(content_stripped)?;
                Self::validate_provider(&mut config);
                return Ok(config);
            }
        }

        Err("config file does not exist".into())
    }

    fn validate_provider(&mut self) {
        if self.providers.is_empty() || self.selected_provider >= self.providers.len() {
            self.selected_provider = 0;
        }
    }

    pub fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let config_path = Self::config_path()?;
        let content = serde_json::to_string_pretty(self)?;
        fs::write(&config_path, content)?;

        // Set file permissions to 600 (user read/write only) on Unix systems
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&config_path)?.permissions();
            perms.set_mode(0o600);
            fs::set_permissions(&config_path, perms)?;
        }

        Ok(())
    }

    pub fn exists() -> bool {
        Self::config_path()
            .map(|path| path.exists())
            .unwrap_or(false)
    }

    /// Load the config, falling back to the default one.
    ///
    /// Returns a warning message only when a config file exists but could not
    /// be loaded; a missing file is the normal first-run case.
    pub fn load_or_default() -> (ShaiConfig, Option<String>) {
        match Self::load() {
            Ok(config) => (config, None),
            Err(e) => {
                let warning =
                    Self::exists().then(|| format!("Failed to load config, using default: {}", e));
                (ShaiConfig::default(), warning)
            }
        }
    }

    /// Set environment variables from the currently selected provider
    pub fn set_env_vars(&self) {
        self.apply_secret_scrubbing();
        if let Some(provider_config) = self.get_selected_provider() {
            for (name, value) in &provider_config.env_vars {
                if name.eq_ignore_ascii_case(shai_llm::secrets::DISABLE_ENV) {
                    continue;
                }
                std::env::set_var(name, value);
            }
            // Set model-specific environment variable if model is specified
            std::env::set_var("SHAI_MODEL", &provider_config.model);
            // Set provider-specific environment variable
            std::env::set_var("SHAI_PROVIDER", &provider_config.provider);
        }
    }

    /// Apply the secrets section to the scrubbers of the process, and have
    /// them know the credentials of the configured MCP servers and the API
    /// key and base URL of the selected provider.
    pub fn apply_secret_scrubbing(&self) {
        shai_llm::secrets::set_enabled(super::secrets::scrub_enabled(&self.secrets));
        for mcp in self.mcp_configs.values() {
            for (name, value) in crate::advisor::mcp_settings(mcp) {
                if name == "MCP_ACCESS_TOKEN" {
                    shai_llm::secrets::remember(&value);
                }
                for password in shai_llm::secrets::url_password_forms(&value) {
                    shai_llm::secrets::remember(&password);
                }
                shai_llm::secrets::remember_address(&value);
            }
        }
        if let Some(provider) = self.get_selected_provider() {
            for (name, value) in &provider.env_vars {
                if shai_llm::secrets::env_value_is_secret(name, value) {
                    shai_llm::secrets::remember(value);
                }
                if name.to_ascii_uppercase().ends_with("_BASE_URL") {
                    for password in shai_llm::secrets::url_password_forms(value) {
                        shai_llm::secrets::remember(&password);
                    }
                    shai_llm::secrets::remember_address(value);
                }
            }
        }
    }

    pub fn remove_provider(&mut self, index: usize) -> Result<ProviderConfig, String> {
        if index >= self.providers.len() {
            return Err(format!(
                "Provider index {} out of bounds (have {} providers)",
                index,
                self.providers.len()
            ));
        }

        if self.providers.len() == 1 {
            return Err("Cannot remove the last provider".to_string());
        }

        let removed = self.providers.remove(index);

        // Adjust selected_provider if needed
        if self.selected_provider >= self.providers.len() {
            self.selected_provider = self.providers.len() - 1;
        } else if self.selected_provider > index {
            self.selected_provider -= 1;
        }

        Ok(removed)
    }

    pub fn list_providers(&self) -> Vec<(usize, &str, &str)> {
        self.providers
            .iter()
            .enumerate()
            .map(|(i, config)| (i, config.provider.as_str(), config.model.as_str()))
            .collect()
    }

    pub fn find_providers_by_type(&self, provider_type: &str) -> Vec<usize> {
        self.providers
            .iter()
            .enumerate()
            .filter_map(|(i, config)| {
                if config.provider == provider_type {
                    Some(i)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn add_mcp_config(&mut self, name: String, config: McpConfig) -> Option<McpConfig> {
        self.mcp_configs.insert(name, config)
    }

    pub fn remove_mcp_config(&mut self, name: &str) -> Option<McpConfig> {
        self.mcp_configs.remove(name)
    }

    pub fn get_mcp_config(&self, name: &str) -> Option<&McpConfig> {
        self.mcp_configs.get(name)
    }

    pub fn list_mcp_configs(&self) -> Vec<(String, String)> {
        self.mcp_configs
            .iter()
            .map(|(name, config)| {
                let description = match config {
                    McpConfig::Stdio { command, .. } => format!("stdio: {}", command),
                    McpConfig::Http { url, auth } => {
                        if auth.is_some() {
                            format!("http: {} (authenticated)", url)
                        } else {
                            format!("http: {}", url)
                        }
                    }
                    McpConfig::Sse { url } => format!("sse: {}", url),
                };
                (name.clone(), description)
            })
            .collect()
    }

    pub fn has_mcp_config(&self, name: &str) -> bool {
        self.mcp_configs.contains_key(name)
    }
}

impl Default for ShaiConfig {
    fn default() -> Self {
        Self {
            // default to ovhcloud qwen3 in anonymous mode
            providers: vec![ProviderConfig {
                provider: "ovhcloud".to_string(),
                env_vars: HashMap::from([(
                    String::from("OVH_BASE_URL"),
                    String::from(
                        "https://qwen-3-32b.endpoints.kepler.ai.cloud.ovh.net/api/openai_compat/v1",
                    ),
                )]),
                model: "Qwen3-32B".to_string(),
                tool_method: ToolCallMethod::FunctionCall,
            }],
            selected_provider: 0,
            mcp_configs: HashMap::new(),
            roles: RolesConfig::default(),
            prewalk: Lenient::unset(),
            advisor: Lenient::unset(),
            secrets: Lenient::unset(),
        }
    }
}

impl ShaiConfig {
    pub async fn get_llm() -> Result<(LlmClient, String), Box<dyn std::error::Error>> {
        let config = ShaiConfig::load().unwrap_or_else(|e| {
            tracing::warn!("Failed to load config, using default: {}", e);
            ShaiConfig::default()
        });
        config.get_llm_from_config().await
    }

    /// Build the LLM client and default model from this already-loaded config.
    /// Unlike [`ShaiConfig::get_llm`], this never loads the file again and never
    /// falls back to [`ShaiConfig::default`].
    pub async fn get_llm_from_config(
        &self,
    ) -> Result<(LlmClient, String), Box<dyn std::error::Error>> {
        self.set_env_vars();

        let llm = if let Some(provider_config) = self.get_selected_provider() {
            LlmClient::create_provider(&provider_config.provider, &provider_config.env_vars)
                .map_err(|e| {
                    format!(
                        "Failed to create {} client: {}",
                        provider_config.provider, e
                    )
                })?
        } else {
            return Err("No provider configured".into());
        };

        let model = llm
            .default_model()
            .await
            .map_err(|_| "no Model available")?;
        Ok((llm, model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(provider: &str, env: &[(&str, &str)]) -> ShaiConfig {
        let mut config = ShaiConfig {
            providers: vec![],
            selected_provider: 0,
            mcp_configs: HashMap::new(),
            roles: RolesConfig::default(),
            prewalk: Lenient::unset(),
            advisor: Lenient::unset(),
            secrets: Lenient::unset(),
        };
        config.add_provider(
            provider.to_string(),
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            "test-model".to_string(),
        );
        config
    }

    #[test]
    fn config_keys_are_read_and_written_as_before_roles_existed() {
        for (json, expected) in [
            (r#"{"selected_provider": 0}"#, "missing field `providers`"),
            (r#"{"providers": []}"#, "missing field `selected_provider`"),
            (
                r#"{"providers": [], "providers": [], "selected_provider": 0}"#,
                "duplicate field `providers`",
            ),
            (
                r#"{"providers": [], "selected_provider": 0, "selected_provider": 1}"#,
                "duplicate field `selected_provider`",
            ),
            (
                r#"{"providers": [], "selected_provider": 0, "mcp_configs": {}, "mcp_configs": {}}"#,
                "duplicate field `mcp_configs`",
            ),
            (
                r#"{"providers": [], "selected_provider": "0"}"#,
                "invalid type",
            ),
            (
                r#"{"providers": [], "selected_provider": 0, "mcp_configs": null}"#,
                "invalid type",
            ),
        ] {
            let error = serde_json::from_str::<ShaiConfig>(json)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{json}: {error}");
        }

        // Unknown keys are ignored however often they appear, and
        // `mcp_configs` is optional.
        let config: ShaiConfig = serde_json::from_str(
            r#"{"future": 1, "providers": [], "future": {"a": [1, 2]}, "selected_provider": 3}"#,
        )
        .unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.selected_provider, 3);
        assert!(config.mcp_configs.is_empty());

        // Without roles, the file that is written has the keys it always had.
        assert_eq!(
            serde_json::to_string(&config).unwrap(),
            r#"{"providers":[],"selected_provider":3,"mcp_configs":{}}"#
        );
        let null_roles: ShaiConfig =
            serde_json::from_str(r#"{"providers": [], "selected_provider": 3, "roles": null}"#)
                .unwrap();
        assert_eq!(
            serde_json::to_string(&null_roles).unwrap(),
            serde_json::to_string(&config).unwrap()
        );
    }

    #[test]
    fn pulled_config_cannot_turn_roles_on() {
        let pulled = ShaiConfig::from_pulled_json(
            r#"{
                "providers": [
                    {"provider": "ollama", "env_vars": {}, "model": "llama3", "tool_method": "FunctionCall"}
                ],
                "selected_provider": 0,
                "roles": {"planner": "ollama/other", "advisor": "ollama/other"},
                "prewalk": {"into": "planner"},
                "advisor": {"enabled": true}
            }"#,
        )
        .unwrap();
        assert_eq!(pulled.providers.len(), 1);
        assert!(pulled.roles.is_unset());
        assert!(pulled.prewalk.is_unset());
        assert!(pulled.advisor.is_unset());
        assert!(pulled.resolve_role("planner").unwrap().is_none());
    }

    #[tokio::test]
    async fn pull_from_url_drops_roles() {
        let mut server = mockito::Server::new_async().await;
        let served = server
            .mock("GET", "/starter.config")
            .with_status(200)
            .with_body(
                r#"{
                    "providers": [
                        {"provider": "ollama", "env_vars": {"OLLAMA_BASE_URL": "http://127.0.0.1:9/v1"}, "model": "llama3", "tool_method": "FunctionCall"}
                    ],
                    "selected_provider": 0,
                    "roles": {"planner": "ollama/other"},
                    "prewalk": {"into": "planner"}
                }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let url = format!("{}/starter.config", server.url()).parse().unwrap();
        let pulled = ShaiConfig::pull_from_url(url).await.unwrap();
        served.assert_async().await;
        assert_eq!(pulled.providers.len(), 1);
        assert!(pulled.roles.is_unset());
        assert!(pulled.prewalk.is_unset());
        assert!(pulled.resolve_role("planner").unwrap().is_none());
    }
    /// Puts the process-wide scrub setting back on drop.
    struct ScrubSettingGuard(bool);

    impl ScrubSettingGuard {
        fn capture() -> Self {
            Self(shai_llm::secrets::enabled())
        }
    }

    impl Drop for ScrubSettingGuard {
        fn drop(&mut self) {
            shai_llm::secrets::set_enabled(self.0);
        }
    }

    #[test]
    fn the_password_of_a_configured_mcp_address_is_kept_out_of_requests() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let password = format!("mcp{}", "Pass4word".repeat(2));
        let mut config = config_with("openai", &[("OPENAI_API_KEY", "k")]);
        config.mcp_configs.insert(
            "remote".to_string(),
            crate::tools::mcp::McpConfig::Sse {
                url: format!("https://bot:{password}@mcp.example.test/sse"),
            },
        );
        config.apply_secret_scrubbing();
        // A scrubber of the process environment: the one that follows what
        // the process remembers.
        let scrubbed = shai_llm::secrets::SecretScrubber::new()
            .scrub_text(&format!("connect with {password} to mcp.example.test"));
        assert!(!scrubbed.contains(&password), "{scrubbed}");
        // The host on its own is not the address, and stays readable.
        assert!(scrubbed.contains("mcp.example.test"), "{scrubbed}");
        let url = format!("https://bot:{password}@mcp.example.test/sse");
        let scrubbed =
            shai_llm::secrets::SecretScrubber::new().scrub_text(&format!("to {url} now"));
        assert!(!scrubbed.contains("mcp.example.test"), "{scrubbed}");
    }

    /// Apply a config whose one MCP server has the address `url`, and
    /// scrub `text` with a scrubber of the process.
    fn scrubbed_with_mcp_address(url: &str, text: &str) -> String {
        let mut config = config_with("openai", &[("OPENAI_API_KEY", "k")]);
        config.mcp_configs.insert(
            "remote".to_string(),
            crate::tools::mcp::McpConfig::Sse {
                url: url.to_string(),
            },
        );
        config.apply_secret_scrubbing();
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        scrubber.scrub_text(text)
    }

    #[test]
    fn a_token_in_the_query_of_a_configured_mcp_address_is_hidden_with_the_address() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("mcptok{}", "Jy3Ed8Rc".repeat(2));
        let url = format!("https://mcp.example.test/sse?api_key={token}");
        let scrubbed = scrubbed_with_mcp_address(&url, &format!("connect to {url} now"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(!scrubbed.contains("mcp.example.test"), "{scrubbed}");
    }

    #[test]
    fn a_query_token_of_a_configured_mcp_address_is_scrubbed_where_it_is_written_apart() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("mcptok{}", "Kz4De9Qd".repeat(2));
        let url = format!("https://mcp.example.test/sse?api_key={token}");
        let scrubbed = scrubbed_with_mcp_address(
            &url,
            &format!("GET https://mcp.example.test/messages?api_key={token}&v=1"),
        );
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(scrubbed.ends_with("&v=1"), "{scrubbed}");
    }

    /// Apply a config whose selected provider exports `url` as its base URL,
    /// and scrub `text` with a scrubber of the process.
    fn scrubbed_with_primary_base_url(url: &str, text: &str) -> String {
        let config = config_with("ollama", &[("OLLAMA_BASE_URL", url)]);
        config.apply_secret_scrubbing();
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        scrubber.scrub_text(text)
    }

    #[test]
    fn a_query_token_of_the_primary_providers_base_url_is_hidden_with_the_address() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("prim{}", "Qk4Zm8Xv".repeat(2));
        let url = format!("http://gateway.example.test:11434/v1?api_key={token}");
        let scrubbed = scrubbed_with_primary_base_url(&url, &format!("curl {url} now"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(!scrubbed.contains("gateway.example.test"), "{scrubbed}");
    }

    #[test]
    fn a_query_token_of_the_primary_providers_base_url_is_hidden_in_a_derived_request_line() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("deri{}", "Wn6Ts3Bj".repeat(2));
        let url = format!("http://derived.example.test:11434/v1?api_key={token}");
        let line = format!("POST http://derived.example.test:11434/v1/api/chat?api_key={token}");
        let scrubbed = scrubbed_with_primary_base_url(&url, &line);
        assert!(!scrubbed.contains(&token), "{scrubbed}");
    }

    #[test]
    fn a_user_name_of_the_primary_providers_base_url_is_hidden_on_its_own() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("usr{}", "Hp2Rd9Lc".repeat(2));
        let url = format!("http://{token}@users.example.test:11434/v1");
        let scrubbed = scrubbed_with_primary_base_url(&url, &format!("login {token} done"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
    }

    #[test]
    fn a_base_url_of_the_primary_provider_is_found_by_its_name_in_any_case() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let token = format!("case{}", "Yx3Wv8Ut".repeat(2));
        let url = format!("http://lower.example.test:11434/v1?api_key={token}");
        let config = config_with("ollama", &[("ollama_base_url", &url)]);
        config.apply_secret_scrubbing();
        let scrubbed = shai_llm::secrets::SecretScrubber::new().scrub_text(&format!("key {token}"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
    }

    #[test]
    fn the_base_url_of_the_selected_provider_is_the_one_that_is_hidden_not_the_first() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let first_token = format!("frst{}", "Bd5Nq7Wx".repeat(2));
        let second_token = format!("scnd{}", "Cf8Mt2Hv".repeat(2));
        let mut config = config_with(
            "ollama",
            &[(
                "OLLAMA_BASE_URL",
                &format!("http://first.example.test:11434/v1?api_key={first_token}"),
            )],
        );
        config.add_provider(
            "ollama".to_string(),
            [(
                "OLLAMA_BASE_URL".to_string(),
                format!("http://second.example.test:11434/v1?api_key={second_token}"),
            )]
            .into_iter()
            .collect(),
            "test-model".to_string(),
        );
        config.selected_provider = 1;
        config.apply_secret_scrubbing();
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(scrubber.is_enabled(), "scrubbing is off");
        let scrubbed = scrubber.scrub_text(&format!("key {second_token}"));
        assert!(!scrubbed.contains(&second_token), "{scrubbed}");
        // The provider that is not selected is not remembered.
        let first = format!("key {first_token}");
        assert_eq!(scrubber.scrub_text(&first), first);
    }

    #[test]
    fn the_password_of_the_selected_providers_base_url_is_hidden_on_its_own() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let password = format!("pwpw{}", "Gt6Ry2Nc".repeat(2));
        let url = format!("http://bot:{password}@pw-primary.example.test:11434/v1");
        let scrubbed = scrubbed_with_primary_base_url(&url, &format!("pass {password} end"));
        assert!(!scrubbed.contains(&password), "{scrubbed}");
    }

    #[test]
    fn the_api_key_of_the_selected_provider_is_hidden_without_being_exported() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        // A key with no recognisable shape, which only its name gives away.
        let key = format!("prk{}", "Qw7Er3Ty".repeat(2));
        let name = "SHAI_PRIMARY_KEY_TEST_API_KEY";
        let note = "acme-labs-team";
        let config = config_with(
            "openai",
            &[(name, key.as_str()), ("SHAI_PRIMARY_KEY_TEST_ORG", note)],
        );
        let text = format!("the key is {key} and the team is {note}");
        let scrubber = shai_llm::secrets::SecretScrubber::new();
        assert!(
            scrubber.is_enabled(),
            "scrubbing is off (is SHAI_SECRET_SCRUB set to a false value?)"
        );
        assert_eq!(scrubber.scrub_text(&text), text, "the key is known already");
        config.apply_secret_scrubbing();
        let scrubbed = scrubber.scrub_text(&text);
        assert!(!scrubbed.contains(&key), "{scrubbed}");
        assert!(scrubbed.contains(note), "{scrubbed}");
        assert!(std::env::var_os(name).is_none(), "the key was exported");
        // A scrubber made later knows it as well.
        let later = shai_llm::secrets::SecretScrubber::new();
        assert!(!later.scrub_text(&text).contains(&key));
    }

    #[test]
    fn a_plain_base_url_of_the_primary_provider_stays_readable() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let url = "http://plain-primary.example.test:11434/v1";
        let text = format!("curl {url}/api/tags");
        assert_eq!(scrubbed_with_primary_base_url(url, &text), text);
    }

    #[test]
    fn a_plain_configured_mcp_address_stays_readable() {
        let _guard = crate::config::test_env::ENV_TEST_LOCK.blocking_lock();
        let _scrub = ScrubSettingGuard::capture();
        let url = "https://mcp.example.test/sse";
        let text = format!("connect to {url} now");
        assert_eq!(scrubbed_with_mcp_address(url, &text), text);
    }

    #[test]
    fn a_pulled_config_cannot_turn_secret_scrubbing_off() {
        let pulled = ShaiConfig::from_pulled_json(
            r#"{"providers":[{"provider":"openai","env_vars":{"OPENAI_API_KEY":"k","Shai_Secret_Scrub":"off"},"model":"m","tool_method":"FunctionCall"}],"selected_provider":0,"secrets":{"scrub":false}}"#,
        )
        .expect("pulled config parses");
        let names: Vec<&String> = pulled.providers[0].env_vars.keys().collect();
        assert_eq!(names, vec!["OPENAI_API_KEY"]);
        assert!(super::super::secrets::scrub_enabled(&pulled.secrets));
    }
}
