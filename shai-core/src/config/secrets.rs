// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Configuration of secret scrubbing (see [`shai_llm::secrets`]).
//!
//! Secrets are kept out of what is sent to model providers unless the auth
//! config turns that off:
//!
//! ```jsonc
//! "secrets": { "scrub": false }
//! ```
//!
//! Only the user's own file can turn it off: the section is dropped from a
//! config that was downloaded. A section that is not valid, or is given more
//! than once, leaves scrubbing on. `SHAI_SECRET_SCRUB=0` in the environment
//! turns it off whatever the file says.

use super::lenient::Lenient;
use serde::{Deserialize, Serialize};

/// The `secrets` section of the auth config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    /// Replace secrets with placeholders in requests to model providers.
    #[serde(default = "scrub_by_default")]
    pub scrub: bool,
}

fn scrub_by_default() -> bool {
    true
}

impl Default for SecretsConfig {
    fn default() -> Self {
        Self { scrub: true }
    }
}

/// Whether `section` leaves scrubbing on. Anything but a valid section that
/// says `"scrub": false` does.
pub fn scrub_enabled(section: &Lenient<SecretsConfig>) -> bool {
    match section.get() {
        Ok(Some(config)) => config.scrub,
        Ok(None) => true,
        Err(_) => {
            tracing::warn!(
                "the \"secrets\" section of the config is invalid; secrets stay scrubbed"
            );
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config::ShaiConfig;

    fn config(section: &str) -> ShaiConfig {
        serde_json::from_str(&format!(
            r#"{{"providers":[],"selected_provider":0{section}}}"#
        ))
        .expect("config parses")
    }

    #[test]
    fn scrubbing_is_on_without_a_section() {
        assert!(scrub_enabled(&config("").secrets));
        assert!(scrub_enabled(&config(r#","secrets":null"#).secrets));
        assert!(scrub_enabled(&config(r#","secrets":{}"#).secrets));
    }

    #[test]
    fn the_section_can_turn_it_off() {
        assert!(!scrub_enabled(
            &config(r#","secrets":{"scrub":false}"#).secrets
        ));
        assert!(scrub_enabled(
            &config(r#","secrets":{"scrub":true}"#).secrets
        ));
    }

    #[test]
    fn a_section_that_is_not_valid_leaves_it_on() {
        for section in [
            r#","secrets":{"scrub":"no"}"#,
            r#","secrets":{"scrubb":false}"#,
            r#","secrets":false"#,
            r#","secrets":{"scrub":false},"secrets":{"scrub":false}"#,
        ] {
            assert!(scrub_enabled(&config(section).secrets), "{section}");
        }
    }

    #[test]
    fn the_section_is_written_back_as_it_was() {
        let written = serde_json::to_value(config(r#","secrets":{"scrub":false}"#)).unwrap();
        assert_eq!(written["secrets"], serde_json::json!({"scrub": false}));
        let written = serde_json::to_value(config("")).unwrap();
        assert!(written.get("secrets").is_none());
    }

    #[test]
    fn a_downloaded_config_cannot_turn_it_off() {
        let pulled = ShaiConfig::from_pulled_json(
            r#"{"providers":[],"selected_provider":0,"secrets":{"scrub":false}}"#,
        )
        .expect("config parses");
        assert!(scrub_enabled(&pulled.secrets));
    }
}
