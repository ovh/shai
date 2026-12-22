pub mod advisor;
pub mod agent;
pub mod config;
pub mod lenient;
pub mod prewalk;
pub mod roles;
pub(crate) mod section;
pub mod tui;

/// Locks for tests that change process environment variables.
#[cfg(test)]
pub(crate) mod test_env {
    /// Held by tests that set or read `XDG_CONFIG_HOME`.
    pub(crate) static XDG_CONFIG_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    /// Held by tests that set or read `HOME`.
    pub(crate) static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}
