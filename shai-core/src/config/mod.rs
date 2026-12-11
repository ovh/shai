pub mod agent;
pub mod config;
pub mod tui;

/// Serializes unit tests that mutate the process-wide `HOME`.
#[cfg(test)]
pub(crate) mod test_env {
    use std::path::Path;
    use std::sync::Mutex;

    /// Serializes tests that read or mutate process-wide `HOME` (prompt/skill
    /// discovery under `~/.config/shai/...`).
    pub static HOME_LOCK: Mutex<()> = Mutex::new(());

    /// Restores the previous `HOME` when dropped, including when a test panics.
    pub struct HomeGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl HomeGuard {
        pub fn set(home: impl AsRef<Path>) -> Self {
            let previous = std::env::var_os("HOME");
            std::env::set_var("HOME", home.as_ref());
            Self { previous }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
    }
}
