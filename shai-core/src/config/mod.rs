pub mod advisor;
pub mod agent;
pub mod config;
pub mod lenient;
pub mod model_switch;
pub mod prewalk;
pub mod roles;
pub mod secrets;
pub(crate) mod section;
pub mod tui;

/// Serializes unit tests that mutate process-wide environment variables.
#[cfg(test)]
pub(crate) mod test_env {
    pub(crate) static ENV_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}
