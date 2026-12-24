// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! `SHAI_SECRET_SCRUB` is read when a scrubber (with its client) is created,
//! not again afterwards. The variable is process-wide, so this is an
//! integration test, built as its own binary, and holds a single test. No
//! request is sent: clients are only constructed.

use shai_llm::secrets::{SecretScrubber, DISABLE_ENV};
use shai_llm::LlmClient;

#[test]
fn the_environment_switch_is_read_when_the_client_is_created() {
    std::env::set_var(DISABLE_ENV, "0");
    let off = LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    let off_scrubber = SecretScrubber::new();
    assert!(!off.secret_scrubber().is_enabled());
    assert!(!off_scrubber.is_enabled());

    // Turned back on afterwards: what was created while it was off stays off.
    std::env::remove_var(DISABLE_ENV);
    assert!(!off.secret_scrubber().is_enabled());
    assert!(!off_scrubber.is_enabled());
    let on = LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    let on_scrubber = SecretScrubber::new();
    assert!(on.secret_scrubber().is_enabled());
    assert!(on_scrubber.is_enabled());

    // Turned off afterwards: what was created while it was on stays on.
    std::env::set_var(DISABLE_ENV, "off");
    assert!(on.secret_scrubber().is_enabled());
    assert!(on_scrubber.is_enabled());
    let later = SecretScrubber::new();
    assert!(!later.is_enabled());
    std::env::remove_var(DISABLE_ENV);
}
