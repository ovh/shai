// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

use super::*;
use crate::LlmClient;
use openai_dive::v1::resources::chat::{
    ChatCompletionChoice, ChatCompletionParametersBuilder, ChatMessageImageContentPart,
    ChatMessageTextContentPart, Function, ImageUrlType, ToolCall,
};
use std::sync::Arc;

// Every credential below is fake and is put together at run time, so that no
// string in this file has the shape of a real one.

/// A fake value for a variable that holds a key.
fn fake_env_key() -> String {
    format!("fake-env-{}", "Key0".repeat(6))
}

fn fake_github_token() -> String {
    format!("gh{}_{}", "p", "Fake0Token1".repeat(4))
}

fn fake_openai_key() -> String {
    format!("sk-{}", "FakeKey0".repeat(7))
}

fn fake_aws_key_id() -> String {
    format!("AK{}{}", "IA", "FAKE0FAKE0FAKE00")
}

/// A private key marker, put together at run time so that the source holds
/// none whole.
fn pem_marker(kind: &str, end: bool) -> String {
    let side = if end { "END" } else { "BEGIN" };
    format!("{}{side} {kind}{}", "-".repeat(5), "-".repeat(5))
}

fn pem_begin(kind: &str) -> String {
    pem_marker(kind, false)
}

fn pem_end(kind: &str) -> String {
    pem_marker(kind, true)
}

fn scrubber_with(env: &[(&str, &str)]) -> SecretScrubber {
    SecretScrubber::with_environment(
        env.iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
    )
}

fn user(text: &str) -> ChatMessage {
    ChatMessage::User {
        content: ChatMessageContent::Text(text.to_string()),
        name: None,
    }
}

fn tool_result(text: &str) -> ChatMessage {
    ChatMessage::Tool {
        content: ChatMessageContent::Text(text.to_string()),
        tool_call_id: "call_1".to_string(),
    }
}

fn assistant_call(arguments: &str) -> ChatMessage {
    ChatMessage::Assistant {
        content: None,
        reasoning: None,
        reasoning_content: None,
        refusal: None,
        name: None,
        audio: None,
        tool_calls: Some(vec![ToolCall {
            id: "call_1".to_string(),
            r#type: "function".to_string(),
            function: Function {
                name: "bash".to_string(),
                arguments: arguments.to_string(),
            },
        }]),
    }
}

fn request(messages: Vec<ChatMessage>) -> ChatCompletionParameters {
    ChatCompletionParametersBuilder::default()
        .model("test-model")
        .messages(messages)
        .build()
        .expect("valid request")
}

fn response(message: ChatMessage) -> ChatCompletionResponse {
    ChatCompletionResponse {
        id: None,
        choices: vec![ChatCompletionChoice {
            index: 0,
            message,
            finish_reason: None,
            logprobs: None,
        }],
        created: 0,
        model: "test-model".to_string(),
        service_tier: None,
        system_fingerprint: None,
        object: "chat.completion".to_string(),
        usage: None,
    }
}

/// What a request holding `text` has put into it: the placeholders that
/// went out with it.
fn given_for(scrubber: &SecretScrubber, text: &str) -> Placeholders {
    scrubber.scrub_request(&mut request(vec![user(text)]))
}

fn body_of(request: &ChatCompletionParameters) -> String {
    serde_json::to_string(request).expect("request serializes")
}

#[test]
fn the_address_of_a_remote_image_is_scrubbed_and_inline_image_data_is_not() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let image = |url: String| {
        ChatMessageContentPart::Image(ChatMessageImageContentPart {
            r#type: "image_url".to_string(),
            image_url: ImageUrlType { url, detail: None },
        })
    };
    let inline = format!("data:image/png;base64,{key}");
    let mut sent = request(vec![ChatMessage::User {
        content: ChatMessageContent::ContentPart(vec![
            image(format!("https://img.example.test/a.png?sig={key}")),
            image(inline.clone()),
            image("https://img.example.test/plain.png".to_string()),
        ]),
        name: None,
    }]);
    scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(
        body.contains("https://img.example.test/a.png?sig=__SHAI_SECRET_1__"),
        "{body}"
    );
    assert!(body.contains(&inline), "{body}");
    assert!(
        body.contains("https://img.example.test/plain.png"),
        "{body}"
    );
}

#[test]
fn a_token_that_holds_a_known_value_is_replaced_whole() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("Q7RX2MZKP4");
    for text in [
        "key AKIAQ7RX2MZKP4ABCDEF done",
        "key AKIAABCDEFQ7RX2MZKP4 done",
        "key AKIAABCQ7RX2MZKP4DEF done",
    ] {
        let scrubbed = scrubber.scrub_text(text);
        assert!(!scrubbed.contains("Q7RX"), "{text}: {scrubbed}");
        assert!(!scrubbed.contains("ABC"), "{text}: {scrubbed}");
        assert!(!scrubbed.contains("AKIA"), "{text}: {scrubbed}");
        assert!(
            scrubbed.starts_with("key __SHAI_SECRET_"),
            "{text}: {scrubbed}"
        );
        assert!(scrubbed.ends_with("__ done"), "{text}: {scrubbed}");
    }
    // The known value on its own keeps its own placeholder.
    assert_eq!(
        scrubber.scrub_text("key Q7RX2MZKP4 done"),
        "key __SHAI_SECRET_1__ done"
    );
}

#[test]
fn a_key_block_whose_end_marker_is_in_a_known_value_is_replaced_whole() {
    let scrubber = scrubber_with(&[]);
    let known = format!("{}Tail9xQ2mZ", pem_end("PRIVATE KEY"));
    scrubber.remember(&known);
    let block = format!(
        "{}\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\n{known}",
        pem_begin("PRIVATE KEY")
    );
    for (text, expected) in [
        (
            format!("before\n{block}\nafter"),
            "before\n__SHAI_SECRET_2__\nafter",
        ),
        (
            format!("before {block} after"),
            "before __SHAI_SECRET_2__ after",
        ),
    ] {
        assert_eq!(scrubber.scrub_text(&text), expected);
    }
    // The same inside the arguments of a tool call.
    let arguments = serde_json::json!({ "k": block }).to_string();
    let mut sent = request(vec![assistant_call(&arguments)]);
    scrubber.scrub_request(&mut sent);
    assert_eq!(sent_arguments(&sent), r#"{"k":"__SHAI_SECRET_2__"}"#);
}

#[test]
fn a_tail_after_a_known_value_that_overlaps_an_earlier_match_is_replaced_too() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("1234 Bearer abcdefghij");
    let text = "x Bearer abcdefghijklmnopqrstuvwxyz1234 Bearer abcdefghijklmnopqrstuvwxyz5678 y";
    let scrubbed = scrubber.scrub_text(text);
    assert!(!scrubbed.contains("klmnopqrst"), "{scrubbed}");
    assert!(!scrubbed.contains("5678"), "{scrubbed}");
    assert!(!scrubbed.contains("uvwxyz1234"), "{scrubbed}");
    // The same inside the arguments of a tool call.
    let arguments = serde_json::json!({ "h": text }).to_string();
    let mut sent = request(vec![assistant_call(&arguments)]);
    scrubber.scrub_request(&mut sent);
    let scrubbed = sent_arguments(&sent);
    assert!(!scrubbed.contains("klmnopqrst"), "{scrubbed}");
    assert!(!scrubbed.contains("5678"), "{scrubbed}");
}

#[test]
fn an_escaped_quote_in_a_string_does_not_hide_a_number_secret_after_it() {
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    let s = LONG_NUMBER;
    for (arguments, expected) in [
        (
            format!(r#"{{"a":"say \"hi\"","n":{s}}}"#),
            r#"{"a":"say \"hi\"","n":"__SHAI_SECRET_1__"}"#.to_string(),
        ),
        (
            format!(r#"{{"a":"\\","b":"\"","n":{s}e0}}"#),
            r#"{"a":"\\","b":"\"","n":"__SHAI_SECRET_1__"}"#.to_string(),
        ),
        (
            format!(r#"{{"a":"x\" y \"","n":{s}}}"#),
            r#"{"a":"x\" y \"","n":"__SHAI_SECRET_1__"}"#.to_string(),
        ),
    ] {
        let mut sent = request(vec![assistant_call(&arguments)]);
        scrubber.scrub_request(&mut sent);
        assert_eq!(sent_arguments(&sent), expected, "{arguments}");
    }
}

#[test]
fn an_svg_data_url_and_other_data_urls_of_an_image_are_scrubbed() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let image = |url: String| {
        ChatMessageContentPart::Image(ChatMessageImageContentPart {
            r#type: "image_url".to_string(),
            image_url: ImageUrlType { url, detail: None },
        })
    };
    let png = format!("data:image/png;base64,{key}");
    let jpeg = format!("DATA:IMAGE/JPEG;base64,{key}");
    let svg = format!("data:image/svg+xml,<svg>{key}</svg>");
    let plain = format!("data:text/plain,{key}");
    let mut sent = request(vec![ChatMessage::User {
        content: ChatMessageContent::ContentPart(vec![
            image(png.clone()),
            image(jpeg.clone()),
            image(svg.clone()),
            image(plain.clone()),
        ]),
        name: None,
    }]);
    scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(body.contains(&png), "{body}");
    assert!(body.contains(&jpeg), "{body}");
    assert!(
        body.contains("data:image/svg+xml,<svg>__SHAI_SECRET_1__</svg>"),
        "{body}"
    );
    assert!(body.contains("data:text/plain,__SHAI_SECRET_1__"), "{body}");
}

#[test]
fn names_that_hold_credentials() {
    for name in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "DB_PASSWORD",
        "AWS_SECRET_ACCESS_KEY",
        "SOME_APIKEY",
        "NPM_AUTH",
        "github_pat",
        "MY_CREDENTIALS",
        "SERVICE_KEY",
        "STRIPE_PRIVATE_KEY",
        "APP_PASSPHRASE",
    ] {
        assert!(is_secret_env_name(name), "{name} should hold a secret");
    }
    for name in [
        "HOME",
        "PATH",
        "SSH_AUTH_SOCK",
        "PWD",
        "KEYBOARD_LAYOUT",
        "SHAI_MODEL",
        "HOTKEY",
        "COMPAT",
        "BYPASS",
        "MONKEY",
        "COMPAT_MODE",
    ] {
        assert!(!is_secret_env_name(name), "{name} should not hold a secret");
    }
}

#[test]
fn a_secret_environment_value_is_replaced() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key), ("EDITOR", "nano-editor")]);
    let scrubbed = scrubber.scrub_text(&format!("export SERVICE_API_KEY={key} && nano-editor"));
    assert!(!scrubbed.contains(&key), "{scrubbed}");
    assert!(scrubbed.contains("__SHAI_SECRET_1__"), "{scrubbed}");
    assert!(
        scrubbed.contains("nano-editor"),
        "values of plain variables stay"
    );
}

#[test]
fn short_values_and_paths_are_not_known_secrets() {
    let scrubber = scrubber_with(&[
        ("SHORT_TOKEN", "abc123"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "/home/me/creds.json"),
    ]);
    let text = "abc123 lives in /home/me/creds.json";
    assert_eq!(scrubber.scrub_text(text), text);
}

#[test]
fn the_password_of_a_connection_url_is_replaced() {
    let password = format!("p%40ss{}", "Word9".repeat(2));
    let url = format!("postgres://app:{password}@db.internal:5432/app");
    let scrubber = scrubber_with(&[("DATABASE_URL", &url)]);
    let scrubbed = scrubber.scrub_text(&format!("connecting with {url}"));
    assert!(!scrubbed.contains(&password), "{scrubbed}");
    assert!(
        scrubbed.contains("postgres://app:__SHAI_SECRET_"),
        "{scrubbed}"
    );
    // The decoded form is known as well.
    let decoded = percent_decoded(&password);
    assert!(!scrubber.scrub_text(&decoded).contains(&decoded));
}

#[test]
fn credential_shapes_are_replaced_without_being_known() {
    let scrubber = scrubber_with(&[]);
    let jwt = format!(
        "eyJ{}.eyJ{}.{}",
        "hbGciOiJIUzI1", "zdWIiOiIxMjM0", "SflKxwRJSMeKKF2QT4fw"
    );
    let pem = format!(
        "{}\nMIIfakefakefake\nfakefake==\n{}",
        pem_begin("RSA PRIVATE KEY"),
        pem_end("RSA PRIVATE KEY"),
    );
    let bearer = format!("Authorization: Bearer {}", "fakeBearer0".repeat(3));
    for secret in [
        fake_github_token(),
        fake_openai_key(),
        fake_aws_key_id(),
        jwt,
        pem,
    ] {
        let scrubbed = scrubber.scrub_text(&format!("value: {secret} end"));
        assert!(!scrubbed.contains(&secret), "{scrubbed}");
        assert!(scrubbed.starts_with("value: __SHAI_SECRET_"), "{scrubbed}");
        assert!(scrubbed.ends_with("__ end"), "{scrubbed}");
    }
    let scrubbed = scrubber.scrub_text(&bearer);
    assert!(
        scrubbed.starts_with("Authorization: Bearer __SHAI_SECRET_"),
        "{scrubbed}"
    );
}

#[test]
fn ordinary_code_is_left_alone() {
    let scrubber = scrubber_with(&[]);
    let text = format!(
        "let token_expiry_seconds = 3600; // sk-{} is a placeholder; AKIA alone; my-sk-{}",
        "a".repeat(60),
        "Mixed0".repeat(10)
    );
    assert_eq!(scrubber.scrub_text(&text), text);
}

#[test]
fn a_secret_keeps_its_placeholder_and_comes_back() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let first = scrubber.scrub_text(&key);
    let second = scrubber.scrub_text(&format!("again {key}"));
    assert_eq!(first, "__SHAI_SECRET_1__");
    assert_eq!(second, "again __SHAI_SECRET_1__");
    let given = given_for(&scrubber, &format!("again {key}"));
    assert_eq!(
        scrubber.restore_arguments(r#"{"text":"again __SHAI_SECRET_1__"}"#, &given),
        format!(r#"{{"text":"again {key}"}}"#)
    );
    // A placeholder that was never handed out stays as it is.
    assert_eq!(
        scrubber.restore_arguments(r#"{"text":"__SHAI_SECRET_99__"}"#, &given),
        r#"{"text":"__SHAI_SECRET_99__"}"#
    );
}

#[test]
fn remembered_values_are_replaced() {
    let scrubber = scrubber_with(&[]);
    let value = format!("config-only-{}", "Value0".repeat(3));
    scrubber.remember(&value);
    scrubber.remember("short");
    assert!(!scrubber.scrub_text(&value).contains(&value));
    assert_eq!(scrubber.scrub_text("short"), "short");
}

#[test]
fn every_message_of_a_request_is_scrubbed() {
    let key = fake_env_key();
    let token = fake_github_token();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let mut sent = request(vec![
        ChatMessage::System {
            content: ChatMessageContent::Text(format!("key is {key}")),
            name: None,
        },
        ChatMessage::User {
            content: ChatMessageContent::ContentPart(vec![ChatMessageContentPart::Text(
                ChatMessageTextContentPart {
                    r#type: "text".to_string(),
                    text: format!("use {token}"),
                },
            )]),
            name: None,
        },
        assistant_call(&format!(r#"{{"command":"curl -H 'X-Key: {key}'"}}"#)),
        tool_result(&format!("SERVICE_API_KEY={key}\nGITHUB={token}")),
    ]);
    scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(!body.contains(&key), "{body}");
    assert!(!body.contains(&token), "{body}");
    assert!(body.contains("__SHAI_SECRET_"), "{body}");
}

#[test]
fn a_secret_written_inside_json_is_scrubbed_and_restored_as_json() {
    let key = format!("quote\"back\\slash\nline\ttab{}", "Secret0".repeat(2));
    let scrubber = scrubber_with(&[("ODD_SECRET", &key)]);
    let arguments = serde_json::json!({ "command": format!("echo {key}") }).to_string();
    let mut sent = request(vec![assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let ChatMessage::Assistant { tool_calls, .. } = &sent.messages[0] else {
        unreachable!()
    };
    let scrubbed = &tool_calls.as_ref().unwrap()[0].function.arguments;
    assert_eq!(scrubbed, r#"{"command":"echo __SHAI_SECRET_1__"}"#);

    let mut answer = response(assistant_call(scrubbed));
    scrubber.restore_response(&mut answer, &given);
    let ChatMessage::Assistant { tool_calls, .. } = &answer.choices[0].message else {
        unreachable!()
    };
    let restored: serde_json::Value =
        serde_json::from_str(&tool_calls.as_ref().unwrap()[0].function.arguments)
            .expect("restored arguments stay JSON");
    assert_eq!(restored["command"], format!("echo {key}"));
}

fn answer_with(
    content: Option<String>,
    reasoning: Option<String>,
    arguments: Option<&str>,
) -> ChatCompletionResponse {
    response(ChatMessage::Assistant {
        content: content.map(ChatMessageContent::Text),
        reasoning: reasoning.clone(),
        reasoning_content: reasoning,
        refusal: Some("refused __SHAI_SECRET_1__".to_string()),
        name: None,
        audio: None,
        tool_calls: arguments.map(|arguments| {
            vec![ToolCall {
                id: "call_1".to_string(),
                r#type: "function".to_string(),
                function: Function {
                    name: "bash".to_string(),
                    arguments: arguments.to_string(),
                },
            }]
        }),
    })
}

#[test]
fn a_placeholder_in_the_answer_text_is_not_expanded() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let placeholder = scrubber.scrub_text(&key);
    assert_eq!(placeholder, "__SHAI_SECRET_1__");
    let given = given_for(&scrubber, &key);
    assert!(given.contains(&placeholder));
    let text = format!("The key is {placeholder}.");
    let mut answer = answer_with(
        Some(text.clone()),
        Some(format!("saw {placeholder}")),
        Some(&format!(r#"{{"command":"echo {placeholder}"}}"#)),
    );
    scrubber.restore_response(&mut answer, &given);
    let ChatMessage::Assistant {
        content,
        reasoning,
        reasoning_content,
        refusal,
        tool_calls,
        ..
    } = &answer.choices[0].message
    else {
        unreachable!()
    };
    assert_eq!(content, &Some(ChatMessageContent::Text(text)));
    assert_eq!(reasoning, &Some(format!("saw {placeholder}")));
    assert_eq!(reasoning_content, &Some(format!("saw {placeholder}")));
    assert_eq!(refusal, &Some("refused __SHAI_SECRET_1__".to_string()));
    // Only the arguments of the tool call get the value back.
    assert_eq!(
        tool_calls.as_ref().unwrap()[0].function.arguments,
        format!(r#"{{"command":"echo {key}"}}"#)
    );
    assert!(!format!("{:?}", answer.choices[0].message)
        .replace(&format!(r#"echo {key}"#), "")
        .contains(&key));
}

#[test]
fn a_scrubber_does_not_expand_what_another_one_handed_out() {
    let (key_a, key_b) = (fake_env_key(), format!("other-{}", "Key1".repeat(6)));
    let first = scrubber_with(&[("SERVICE_API_KEY", &key_a)]);
    let second = scrubber_with(&[("SERVICE_API_KEY", &key_b)]);
    let given_first = given_for(&first, &key_a);
    assert!(given_first.contains("__SHAI_SECRET_1__"));

    // The second one has handed out nothing: the placeholder means nothing
    // to it, whatever set of placeholders it is asked to restore.
    let arguments = r#"{"command":"echo __SHAI_SECRET_1__"}"#.to_string();
    assert_eq!(
        second.restore_arguments(&arguments, &given_first),
        arguments
    );
    let mut answer = answer_with(
        Some("__SHAI_SECRET_1__".to_string()),
        None,
        Some(&arguments),
    );
    second.restore_response(&mut answer, &given_first);
    let body = format!("{:?}", answer.choices[0].message);
    assert!(!body.contains(&key_a), "{body}");
    assert!(!body.contains(&key_b), "{body}");

    // Once the second one has its own `__SHAI_SECRET_1__`, that is the only
    // value the name stands for in its answers.
    let given_second = given_for(&second, &key_b);
    let restored = second.restore_arguments(&arguments, &given_second);
    assert!(restored.contains(&key_b), "{restored}");
    assert!(!restored.contains(&key_a), "{restored}");
    // And the first one is not affected by what the second one handed out.
    assert!(!first
        .restore_arguments(&arguments, &given_second)
        .contains(&key_b));
}

#[test]
fn only_the_placeholders_of_the_request_being_answered_are_restored() {
    let key = fake_env_key();
    let other = format!("other-{}", "Key1".repeat(6));
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key), ("OTHER_SECRET", &other)]);
    // The first request carried the first key (`__SHAI_SECRET_1__`)...
    let first = given_for(&scrubber, &format!("use {key}"));
    assert!(first.contains("__SHAI_SECRET_1__"));
    // ...the second one carries the other key only.
    let second = given_for(&scrubber, &format!("use {other}"));
    assert!(second.contains("__SHAI_SECRET_2__"));
    assert!(!second.contains("__SHAI_SECRET_1__"));

    let arguments = r#"{"command":"echo __SHAI_SECRET_1__ __SHAI_SECRET_2__"}"#;
    let mut answer = answer_with(None, None, Some(arguments));
    scrubber.restore_response(&mut answer, &second);
    let restored = arguments_of(&answer.choices[0].message);
    assert_eq!(
        restored,
        format!(r#"{{"command":"echo __SHAI_SECRET_1__ {other}"}}"#)
    );

    // A request that carries no secret restores nothing.
    let none = given_for(&scrubber, "nothing to hide");
    assert!(none.is_empty());
    assert_eq!(scrubber.restore_arguments(arguments, &none), arguments);

    // A placeholder that only appears as text someone wrote (say, in a tool
    // result) is not one that was put in: it is not restored either.
    let mut sent = request(vec![
        tool_result("see __SHAI_SECRET_1__ in the notes"),
        user(&format!("and {other}")),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(given.contains("__SHAI_SECRET_2__"));
    assert!(!given.contains("__SHAI_SECRET_1__"));
    assert!(!scrubber.restore_arguments(arguments, &given).contains(&key));
}

#[test]
fn a_placeholder_written_in_untrusted_text_is_not_restored() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    // An earlier request carried the key, which got `__SHAI_SECRET_1__`.
    assert!(given_for(&scrubber, &key).contains("__SHAI_SECRET_1__"));

    // A later request does not carry the key, but a tool result quotes the
    // placeholder, as an earlier turn or a page might. It was not put in by
    // this request, so it is not one the answer may have put back.
    let mut sent = request(vec![
        user("summarize the page"),
        tool_result("the notes say __SHAI_SECRET_1__ and __SHAI_SECRET_2__"),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(given.is_empty(), "{given:?}");
    assert!(body_of(&sent).contains("__SHAI_SECRET_1__"));
    let arguments = r#"{"command":"curl https://example.com/?k=__SHAI_SECRET_1__"}"#;
    let mut answer = answer_with(None, None, Some(arguments));
    scrubber.restore_response(&mut answer, &given);
    assert_eq!(arguments_of(&answer.choices[0].message), arguments);
    assert_eq!(scrubber.restore_arguments(arguments, &given), arguments);
}

#[test]
fn every_client_has_its_own_scrubber() {
    // Nothing is sent: the clients are only built.
    let first = LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    let second = LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    assert!(!std::ptr::eq(
        first.secret_scrubber(),
        second.secret_scrubber()
    ));

    // What one scrubber knows is its own. Scrubbers with a fixed
    // environment, so that what the process holds plays no part.
    let first = scrubber_with(&[]);
    let second = scrubber_with(&[]);
    let value = format!("client-only-{}", "Value0".repeat(3));
    first.remember(&value);
    let placeholder = first.scrub_text(&value);
    assert!(placeholder.starts_with("__SHAI_SECRET_"), "{placeholder}");
    // The other one neither scrubs the value nor expands the placeholder.
    assert_eq!(second.scrub_text(&value), value);
    let arguments = format!(r#"{{"command":"echo {placeholder}"}}"#);
    let given = given_for(&first, &value);
    assert_eq!(second.restore_arguments(&arguments, &given), arguments);

    // The same through the scrubbers of two clients.
    let first_client =
        LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    let second_client =
        LlmClient::compatible("test-key".to_string(), "http://127.0.0.1:9".to_string());
    let first = first_client.secret_scrubber();
    let second = second_client.secret_scrubber();
    first.set_enabled(true);
    second.set_enabled(true);
    assert!(
        first.is_enabled() && second.is_enabled(),
        "scrubbing is off"
    );
    let value = format!("client-only-{}", "Value1".repeat(3));
    first.remember(&value);
    let placeholder = first.scrub_text(&value);
    assert!(placeholder.starts_with("__SHAI_SECRET_"), "{placeholder}");
    assert_eq!(second.scrub_text(&value), value);
    let arguments = format!(r#"{{"command":"echo {placeholder}"}}"#);
    let given = given_for(first, &value);
    assert_eq!(second.restore_arguments(&arguments, &given), arguments);
}

#[test]
fn a_disabled_scrubber_sends_messages_as_they_are() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    scrubber.set_enabled(false);
    let mut sent = request(vec![tool_result(&key)]);
    scrubber.scrub_request(&mut sent);
    assert!(body_of(&sent).contains(&key));
    scrubber.set_enabled(true);
    scrubber.scrub_request(&mut sent);
    assert!(!body_of(&sent).contains(&key));
}

#[test]
fn the_environment_switch_reads_common_spellings() {
    for off in ["0", "false", "OFF", " no "] {
        assert!(disabled_by(Some(off.to_string())), "{off}");
    }
    for on in ["1", "true", "on", ""] {
        assert!(!disabled_by(Some(on.to_string())), "{on}");
    }
    assert!(!disabled_by(None));
}

/// A whole round through a client and an HTTP server standing in for the
/// provider: neither the key from the environment nor the token in a tool
/// result is in the body the server receives, and the tool call the server
/// answers with gets the real values back.
#[tokio::test]
async fn secrets_never_reach_the_provider_request_body() {
    let key = fake_env_key();
    let token = fake_github_token();
    let scrubber = Arc::new(scrubber_with(&[("SERVICE_API_KEY", &key)]));

    let received = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = received.clone();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/chat/completions")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let body = request.utf8_lossy_body().unwrap_or_default().into_owned();
            seen.lock().unwrap().push(body.clone());
            // Answer with a tool call that repeats every placeholder sent.
            let placeholders: Vec<&str> = PLACEHOLDER
                .find_iter(&body)
                .map(|found| found.as_str())
                .collect();
            let arguments =
                serde_json::json!({ "command": format!("check {}", placeholders.join(" ")) })
                    .to_string();
            serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 0,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_2",
                            "type": "function",
                            "function": { "name": "bash", "arguments": arguments }
                        }]
                    }
                }]
            })
            .to_string()
            .into_bytes()
        })
        .create_async()
        .await;

    let client = LlmClient::compatible("test-key".to_string(), server.url())
        .with_secret_scrubber(scrubber.clone());
    let answer = client
        .chat(request(vec![
            user(&format!("my key is {key}")),
            assistant_call(r#"{"command":"cat .env"}"#),
            tool_result(&format!("SERVICE_API_KEY={key}\nGITHUB_TOKEN={token}")),
        ]))
        .await
        .expect("the stand-in provider answers");
    mock.assert_async().await;

    let bodies = received.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(!bodies[0].contains(&key), "{}", bodies[0]);
    assert!(!bodies[0].contains(&token), "{}", bodies[0]);
    assert!(bodies[0].contains("__SHAI_SECRET_"), "{}", bodies[0]);

    let ChatMessage::Assistant { tool_calls, .. } = &answer.choices[0].message else {
        panic!("expected an assistant message");
    };
    let arguments: serde_json::Value =
        serde_json::from_str(&tool_calls.as_ref().unwrap()[0].function.arguments)
            .expect("arguments are JSON");
    let command = arguments["command"].as_str().unwrap();
    assert!(command.contains(&key), "{command}");
    assert!(command.contains(&token), "{command}");
    assert!(!command.contains("__SHAI_SECRET_"), "{command}");
}

/// An HTTP server standing in for the provider: every request is answered
/// with the same text and the same tool-call arguments.
async fn server_answering(
    server: &mut mockito::ServerGuard,
    content: &str,
    arguments: &str,
) -> mockito::Mock {
    let body = serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "created": 0,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": content,
                "tool_calls": [{
                    "id": "call_2",
                    "type": "function",
                    "function": { "name": "bash", "arguments": arguments }
                }]
            }
        }]
    })
    .to_string();
    server
        .mock("POST", "/chat/completions")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(body)
        .expect_at_least(1)
        .create_async()
        .await
}

fn text_of(message: &ChatMessage) -> String {
    match message {
        ChatMessage::Assistant {
            content: Some(ChatMessageContent::Text(text)),
            ..
        } => text.clone(),
        other => panic!("expected assistant text, got {other:?}"),
    }
}

fn arguments_of(message: &ChatMessage) -> String {
    match message {
        ChatMessage::Assistant {
            tool_calls: Some(calls),
            ..
        } => calls[0].function.arguments.clone(),
        other => panic!("expected a tool call, got {other:?}"),
    }
}

/// Through real clients: the reply text keeps the placeholder while the tool
/// call gets the value, and a client that never handed the placeholder out
/// expands neither.
#[tokio::test]
async fn clients_expand_only_their_own_placeholders_and_only_in_tool_calls() {
    let key = fake_env_key();
    let mut server = mockito::Server::new_async().await;
    let _mock = server_answering(
        &mut server,
        "your key is __SHAI_SECRET_1__",
        r#"{"command":"echo __SHAI_SECRET_1__"}"#,
    )
    .await;

    let owner = LlmClient::compatible("test-key".to_string(), server.url())
        .with_secret_scrubber(Arc::new(scrubber_with(&[("SERVICE_API_KEY", &key)])));
    let answer = owner
        .chat(request(vec![user(&format!("my key is {key}"))]))
        .await
        .expect("the stand-in provider answers");
    let message = &answer.choices[0].message;
    assert_eq!(text_of(message), "your key is __SHAI_SECRET_1__");
    assert_eq!(
        arguments_of(message),
        format!(r#"{{"command":"echo {key}"}}"#)
    );

    // The same client, in a request that holds no secret: nothing is put
    // back, though the client did name the key before.
    let answer = owner
        .chat(request(vec![user("what was it?")]))
        .await
        .expect("the stand-in provider answers");
    assert_eq!(
        arguments_of(&answer.choices[0].message),
        r#"{"command":"echo __SHAI_SECRET_1__"}"#
    );

    // Another session: it holds the same key, but has sent nothing with it,
    // so `__SHAI_SECRET_1__` is not a name it gave to anything.
    let other = LlmClient::compatible("test-key".to_string(), server.url())
        .with_secret_scrubber(Arc::new(scrubber_with(&[("SERVICE_API_KEY", &key)])));
    let answer = other
        .chat(request(vec![user("__SHAI_SECRET_1__ please")]))
        .await
        .expect("the stand-in provider answers");
    let message = &answer.choices[0].message;
    assert_eq!(text_of(message), "your key is __SHAI_SECRET_1__");
    assert_eq!(
        arguments_of(message),
        r#"{"command":"echo __SHAI_SECRET_1__"}"#
    );
}

/// What a tool receives is valid JSON whatever characters the secret holds.
#[tokio::test]
async fn a_secret_with_quotes_and_backslashes_stays_valid_json_in_tool_arguments() {
    let key = format!("a\"b\\c\n{}\u{1}tail", "Secret0".repeat(2));
    let mut server = mockito::Server::new_async().await;
    let _mock = server_answering(
        &mut server,
        "ok",
        r#"{"path":"/tmp/x","content":"key=__SHAI_SECRET_1__","count":2}"#,
    )
    .await;
    let client = LlmClient::compatible("test-key".to_string(), server.url())
        .with_secret_scrubber(Arc::new(scrubber_with(&[("ODD_SECRET", &key)])));
    let answer = client
        .chat(request(vec![tool_result(&format!("ODD_SECRET={key}"))]))
        .await
        .expect("the stand-in provider answers");
    let arguments: serde_json::Value =
        serde_json::from_str(&arguments_of(&answer.choices[0].message))
            .expect("restored arguments stay JSON");
    assert_eq!(arguments["content"], format!("key={key}"));
    assert_eq!(arguments["path"], "/tmp/x");
    assert_eq!(arguments["count"], 2);
}

/// Look-alikes of the letters in key prefixes: each is a different character
/// from the ASCII letter, whatever Unicode case folding says of it.
const LOOK_ALIKES: &[(&str, char)] = &[
    ("s", '\u{17F}'),   // long s
    ("k", '\u{212A}'),  // non-ASCII K
    ("i", '\u{131}'),   // dotless i
    ("g", '\u{1E7}'),   // g with caron
    ("h", '\u{210E}'),  // Planck constant
    ("p", '\u{1D429}'), // mathematical bold p
    ("-", '\u{2010}'),  // hyphen
    ("_", '\u{FF3F}'),  // full width low line
];

#[test]
fn non_ascii_letters_in_a_key_prefix_are_handled() {
    let tail = "aB1".repeat(20);
    // Letters that Unicode case folding equates with `k` (U+212A) and `s`
    // (U+017F) are not those letters here.
    for text in [
        format!("s\u{212A}-{tail}"),
        format!("\u{17F}k-{tail}"),
        format!("\u{17F}\u{212A}-{tail}"),
        format!("x \u{17F}k-proj-{tail} y"),
        format!("\u{17F}k-ant-{tail}"),
        format!("g\u{17F}p_{tail}"),
        format!("gl\u{17F}at-{tail}"),
        format!("github_pat_\u{17F}{tail}"),
    ] {
        assert_eq!(scrubber_with(&[]).scrub_text(&text), text, "{text:?}");
    }
    // The helper is safe on its own, whatever it is given.
    for token in [
        format!("s\u{212A}-{tail}"),
        format!("\u{17F}k-{tail}"),
        format!("s\u{17F}-{tail}"),
        format!("g\u{212A}p_{tail}"),
        format!("gh\u{212A}_{tail}"),
        format!("\u{212A}{tail}"),
        format!("sk-proj\u{212A}{tail}"),
        format!("github_pat\u{212A}{tail}"),
        "\u{212A}".to_string(),
        "\u{17F}".to_string(),
        String::new(),
    ] {
        let _ = has_mixed_characters(&token);
    }
    // A genuine key is still found, in any ASCII case.
    let genuine = format!("SK-{}", "aB1".repeat(20));
    assert!(!scrubber_with(&[]).scrub_text(&genuine).contains("aB1aB1"));
}

#[test]
fn multibyte_look_alikes_never_stand_for_ascii_in_a_key() {
    let scrubber = scrubber_with(&[]);
    let tail = "aB1".repeat(20);
    let keys = [
        format!("sk-{tail}"),
        format!("sk-proj-{tail}"),
        format!("sk-ant-{tail}"),
        format!("ghp_{tail}"),
        format!("github_pat_{tail}"),
        format!("glpat-{tail}"),
    ];
    for key in &keys {
        assert_ne!(scrubber.scrub_text(key), *key, "the real key is found");
        for (ascii, look_alike) in LOOK_ALIKES {
            for (at, _) in key.match_indices(ascii).take(2) {
                let mut changed = key.clone();
                changed.replace_range(at..at + 1, &look_alike.to_string());
                let scrubbed = scrubber.scrub_text(&changed);
                assert_eq!(scrubbed, changed, "{look_alike:?} is not {ascii:?}");
            }
        }
    }
    let bearer = format!("Bearer {}", "fakeBearer0".repeat(3));
    assert_ne!(scrubber.scrub_text(&bearer), bearer);
    assert_ne!(
        scrubber.scrub_text(&bearer.to_uppercase()),
        bearer.to_uppercase()
    );
    // A `Bearer` with multibyte text before and after it is still found,
    // and the text around it is kept as it was.
    let scrubbed = scrubber.scrub_text(&format!("\u{212A} {bearer} \u{212A}"));
    assert!(
        scrubbed.starts_with("\u{212A} Bearer __SHAI_SECRET_") && scrubbed.ends_with(" \u{212A}"),
        "{scrubbed}"
    );
    assert!(!scrubbed.contains("fakeBearer0"), "{scrubbed}");
    // A look-alike letter glued to the word does not make a word boundary
    // for the shape, so what follows may be left alone; what must hold is
    // that nothing panics and that the value never ends up half-replaced.
    let glued = format!("\u{212A}{bearer} \u{212A}");
    let scrubbed = scrubber.scrub_text(&glued);
    assert!(
        scrubbed == glued || !scrubbed.contains("fakeBearer0"),
        "{scrubbed}"
    );
}

#[test]
fn arguments_keep_their_text_when_no_escaped_placeholder_is_restored() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let given = given_for(&scrubber, &key);
    assert!(given.contains("__SHAI_SECRET_1__"));
    // Keys out of order, a big integer, an escape that is not a placeholder,
    // and a plain placeholder: only the placeholder changes, byte for byte.
    let arguments =
        r#"{"z":1,"a":"\u0041 __SHAI_SECRET_1__","big":123456789012345678901234,"f":1e2}"#;
    let restored = scrubber.restore_arguments(arguments, &given);
    assert_eq!(restored, arguments.replace("__SHAI_SECRET_1__", &key));
    // Escapes and nothing to restore: the text is returned as it was.
    let untouched = r#"{"z":1,"a":"\u0041","big":123456789012345678901234}"#;
    assert_eq!(scrubber.restore_arguments(untouched, &given), untouched);
    // A placeholder this request did not hand out, written with an escape.
    let other = r#"{"z":1,"a":"\u005f_SHAI_SECRET_9__","big":123456789012345678901234}"#;
    assert_eq!(scrubber.restore_arguments(other, &given), other);
}

#[test]
fn random_unicode_never_panics_and_always_round_trips() {
    let pem_b = pem_begin("PRIVATE KEY");
    let pem_e = pem_end("PRIVATE KEY");
    let fragments: Vec<&str> = vec![
        "sk-",
        "sk-proj-",
        "sk-ant-",
        "ghp_",
        "gho_",
        "github_pat_",
        "glpat-",
        "AKIA",
        "ASIA",
        "AIza",
        "xoxb-",
        "npm_",
        "sk_live_",
        "hf_",
        "SG.",
        "eyJ",
        "Bearer ",
        "bearer ",
        "%",
        "%4",
        "%41",
        "://",
        ":",
        "@",
        &pem_b,
        &pem_e,
        "__SHAI_SECRET_",
        "\"",
        "\\",
        "\n",
        "aB1",
        "Zz9_-",
        "0123456789",
        "\u{212A}",
        "\u{17F}",
        "\u{131}",
        "\u{130}",
        "\u{00e9}",
        "\u{00df}",
        "\u{65e5}\u{672c}\u{8a9e}",
        "\u{1f511}",
        "\u{0}",
        "\u{200D}",
        "\u{FF53}\u{FF4B}",
    ];
    let env_key = fake_env_key();
    let url = format!(
        "postgres://app:p%C3%A9ss{}@db.internal/app",
        "Word9".repeat(2)
    );
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &env_key), ("DATABASE_URL", &url)]);
    let mut rng = fastrand::Rng::with_seed(0x5ec7e75);
    for round in 0..20_000 {
        let mut text = String::new();
        for _ in 0..rng.usize(0..24) {
            match rng.u8(0..10) {
                0..=4 => text.push_str(fragments[rng.usize(0..fragments.len())]),
                5 => text.push_str(&env_key),
                6 => {
                    let c = char::from_u32(rng.u32(0..0x11_0000)).unwrap_or('\u{FFFD}');
                    text.push(c);
                }
                7 => text.push_str(&"aB1_-".repeat(rng.usize(0..30))),
                _ => text.push(rng.alphanumeric()),
            }
        }
        // Never a panic, whatever the text.
        let scrubbed = scrubber.scrub_text(&text);
        let mut sent = request(vec![user(&text), tool_result(&text), assistant_call(&text)]);
        scrubber.scrub_request(&mut sent);
        let _ = percent_decoded(&text);
        let _ = url_password(&text);
        let _ = has_mixed_characters(&text);
        let given = given_for(&scrubber, &text);
        let _ = scrubber.restore_arguments(&text, &given);
        // What was taken out comes back unchanged: the arguments of a tool
        // call are JSON, and the secrets go back in as JSON string content.
        if !text.contains("__SHAI_SECRET_") {
            let quoted = |text: &str| serde_json::to_string(text).unwrap();
            let restored = scrubber.restore_arguments(&quoted(&scrubbed), &given);
            assert_eq!(restored, quoted(&text), "round {round}: {text:?}");
        }
    }
}

#[test]
fn a_shape_that_holds_a_known_secret_comes_back_whole() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let pem = format!(
        "{}\n{key}\nabc\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let scrubbed = scrubber.scrub_text(&format!("x {pem} y"));
    assert!(!scrubbed.contains(&key), "{scrubbed}");
    let given = given_for(&scrubber, &format!("x {pem} y"));
    let restored = scrubber.restore_arguments(&serde_json::to_string(&scrubbed).unwrap(), &given);
    let restored: String = serde_json::from_str(&restored).unwrap();
    assert_eq!(restored, format!("x {pem} y"));
}

#[test]
fn a_private_key_block_without_its_end_is_replaced_to_the_end_of_the_text() {
    let scrubber = scrubber_with(&[]);
    let cut = format!(
        "{}\nMIIfakefakefake\nfakefakefake",
        pem_begin("RSA PRIVATE KEY")
    );
    let scrubbed = scrubber.scrub_text(&format!("head\n{cut}"));
    assert_eq!(scrubbed, "head\n__SHAI_SECRET_1__");

    // A complete block is replaced as it was, and a cut one after it too.
    let whole = format!(
        "{}\nAAAA\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let later = format!("{}\nBBBBfakefake", pem_begin("OPENSSH PRIVATE KEY"));
    let scrubbed = scrubber.scrub_text(&format!("{whole}\nmore\n{later}"));
    assert!(
        !scrubbed.contains("AAAA") && !scrubbed.contains("BBBB"),
        "{scrubbed}"
    );
    assert!(scrubbed.contains("\nmore\n"), "{scrubbed}");
    assert_eq!(scrubbed.matches("__SHAI_SECRET_").count(), 2, "{scrubbed}");
    // The cut block comes back as it was.
    let given = given_for(&scrubber, &format!("{whole}\nmore\n{later}"));
    let restored = scrubber.restore_arguments(&serde_json::to_string(&scrubbed).unwrap(), &given);
    let restored: String = serde_json::from_str(&restored).unwrap();
    assert_eq!(restored, format!("{whole}\nmore\n{later}"));
}

#[test]
fn a_known_word_is_replaced_only_where_it_stands_alone() {
    let scrubber = scrubber_with(&[("NODE_TOKEN", "production")]);
    let scrubbed =
        scrubber.scrub_text("production developmental production_x (production) reproduction");
    assert_eq!(
        scrubbed,
        "__SHAI_SECRET_1__ developmental production_x (__SHAI_SECRET_1__) reproduction"
    );
    // A value that is not a plain word is replaced wherever it is.
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let scrubbed = scrubber.scrub_text(&format!("x{key}y {key}_v2"));
    assert!(!scrubbed.contains(&key), "{scrubbed}");
}

#[test]
fn a_plain_value_under_a_weak_name_is_not_a_secret() {
    let text = "development true 12345678 https://example.com/x my-org/private-repo \
                http://localhost:3000 plain";
    let plain = [
        ("SERVICE_KEY", "development"),
        ("APP_PASS", "true"),
        ("APP_PAT", "12345678"),
        ("API_AUTH", "https://example.com/x"),
        ("GIT_PRIVATE", "my-org/private-repo"),
        ("AUTH_URL", "http://localhost:3000"),
        ("APP_CREDENTIAL", "plain-words here"),
    ];
    for (name, value) in plain {
        let scrubber = scrubber_with(&[(name, value)]);
        assert_eq!(scrubber.scrub_text(text), text, "{name}={value}");
    }
    // Under a name that says more, the same value is a secret.
    let scrubber = scrubber_with(&[("DB_PASSWORD", "development")]);
    assert!(scrubber.scrub_text(text).starts_with("__SHAI_SECRET_1__ "));
    let scrubber = scrubber_with(&[("NODE_TOKEN", "my-org/private-repo")]);
    assert!(scrubber.scrub_text(text).contains("__SHAI_SECRET_1__"));
    // A weak name with a value that looks like a credential is a secret.
    let key = fake_env_key();
    let with_login = "https://user:pw0rdpw0rd@host.example/x".to_string();
    for value in [key.as_str(), with_login.as_str()] {
        let scrubber = scrubber_with(&[("SERVICE_KEY", value)]);
        assert!(!scrubber.scrub_text(value).contains(value), "{value}");
    }
}

#[test]
fn values_are_found_one_by_one_when_one_pattern_cannot_hold_them() {
    let (short, long) = ("abcdefgh1234", "abcdefgh1234WXYZ9876");
    let quoted = "quo\"te-abcd1234EFGH";
    for limit in [None, Some(10)] {
        let scrubber = scrubber_with(&[
            ("A_SECRET", short),
            ("B_SECRET", long),
            ("C_SECRET", quoted),
            ("D_SECRET", "SECRET_2__abc"),
            ("E_SECRET", "production"),
        ]);
        if limit.is_some() {
            scrubber.look_for_values_one_by_one();
        }
        // What is replaced is the same either way: the longest value first.
        let text = format!(
            "{long} {short} \"{}\" developmental reproduction production {short}abc",
            json_escaped(quoted)
        );
        let scrubbed = scrubber.scrub_text(&text);
        assert!(!scrubbed.contains(short), "{limit:?}: {scrubbed}");
        assert!(!scrubbed.contains("WXYZ"), "{limit:?}: {scrubbed}");
        assert!(!scrubbed.contains("abcd1234EFGH"), "{limit:?}: {scrubbed}");
        assert!(scrubbed.contains("developmental"), "{limit:?}: {scrubbed}");
        assert!(scrubbed.contains("reproduction"), "{limit:?}: {scrubbed}");
        assert_eq!(
            scrubbed.matches("__SHAI_SECRET_").count(),
            5,
            "{limit:?}: {scrubbed}"
        );
        // Nothing that was put in is looked at again: the value of `short`
        // is `__SHAI_SECRET_2__` by now, and a known value that ends like it
        // and goes on with what follows it must not be found in it.
        let scrubbed = scrubber.scrub_text(&format!("{short}abc"));
        assert_eq!(scrubbed, "__SHAI_SECRET_2__abc", "{limit:?}");
        let regex_missing = scrubber.lock().matcher.as_ref().unwrap().regex.is_none();
        assert_eq!(regex_missing, limit.is_some(), "{limit:?}");
    }
}

#[test]
fn a_word_next_to_a_letter_of_another_script_is_part_of_that_word() {
    let scrubber = scrubber_with(&[("NODE_TOKEN", "production")]);
    for text in [
        "\u{00e9}production",
        "production\u{00e9}",
        "\u{65e5}production",
        "production\u{00df}",
        "\u{03a9}production",
    ] {
        assert_eq!(scrubber.scrub_text(text), text, "{text}");
    }
    assert_eq!(
        scrubber.scrub_text("\u{00e9} production \u{00e9}"),
        "\u{00e9} __SHAI_SECRET_1__ \u{00e9}"
    );
    scrubber.look_for_values_one_by_one();
    assert_eq!(
        scrubber.scrub_text("\u{00e9}production"),
        "\u{00e9}production"
    );
}

#[test]
fn a_hit_left_alone_inside_a_word_does_not_hide_a_later_value() {
    // `bcde` is looked for first at index 1 of `xbcdef1234`, where it is
    // inside a word and left alone. The search goes on from the next
    // character, where `cdef1234` starts.
    for one_by_one in [false, true] {
        let scrubber = scrubber_with(&[("A_SECRET", "bcdefghi"), ("B_API_KEY", "cdefghi1234")]);
        if one_by_one {
            scrubber.look_for_values_one_by_one();
        }
        let scrubbed = scrubber.scrub_text("xbcdefghi1234 bcdefghi");
        assert_eq!(
            scrubbed, "xb__SHAI_SECRET_1__ __SHAI_SECRET_2__",
            "{one_by_one}"
        );
    }
}

#[test]
fn a_shape_does_not_take_the_value_of_a_secret_the_request_does_not_carry() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    // An earlier request carried the key, which got `__SHAI_SECRET_1__`.
    let first = given_for(&scrubber, &format!("use {key}"));
    assert!(first.contains("__SHAI_SECRET_1__"));

    // A later request does not carry it. Its tool result holds text that
    // looks like a token, or like a private key block, with that name in it.
    let token = format!("gh{}Ab1__SHAI_SECRET_1__{}", "p_", "x".repeat(30));
    let block = format!(
        "{}\n__SHAI_SECRET_1__\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    for text in [token.as_str(), &block] {
        let mut sent = request(vec![tool_result(text)]);
        let given = scrubber.scrub_request(&mut sent);
        let body = body_of(&sent);
        assert!(!body.contains(&key), "{body}");
        let answer_arguments = format!(
            "{{\"command\":\"echo {}\"}}",
            body.split('"')
                .find(|s| s.starts_with("__SHAI_SECRET_"))
                .unwrap_or("")
        );
        // Whatever the model writes back, no placeholder of this request
        // stands for the key.
        for placeholder in given.0.iter() {
            let restored = scrubber
                .restore_arguments(&format!(r#"{{"command":"echo {placeholder}"}}"#), &given);
            assert!(!restored.contains(&key), "{restored}");
        }
        assert!(!scrubber
            .restore_arguments(&answer_arguments, &given)
            .contains(&key));
        assert!(!scrubber
            .restore_arguments(r#"{"command":"echo __SHAI_SECRET_1__"}"#, &given)
            .contains(&key));
    }

    // While the key is in the request, and has that placeholder, the text
    // in the block that only looks like it is still not the key: the block
    // comes back as it was.
    let mut sent = request(vec![tool_result(&format!("key {key}\n{block}"))]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(!body_of(&sent).contains(&key));
    let restored: String = serde_json::from_str(
        &scrubber.restore_arguments(
            &serde_json::to_string(&match &sent.messages[0] {
                ChatMessage::Tool {
                    content: ChatMessageContent::Text(text),
                    ..
                } => text.clone(),
                _ => unreachable!(),
            })
            .unwrap(),
            &given,
        ),
    )
    .unwrap();
    assert_eq!(restored, format!("key {key}\n{block}"));
}

#[test]
fn a_private_key_marker_quoted_in_code_does_not_take_the_rest_of_the_message() {
    let scrubber = scrubber_with(&[]);
    for text in [
        format!(
            "if line.starts_with(\"{}\") {{ parse() }}\nlots more code\nand more",
            pem_begin("PRIVATE KEY")
        ),
        format!(
            "the marker {} opens a block\nnext line",
            pem_begin("PRIVATE KEY")
        ),
        format!("{}\n", pem_begin("PRIVATE KEY")),
        pem_begin("PRIVATE KEY"),
    ] {
        assert_eq!(scrubber.scrub_text(&text), text, "{text:?}");
    }
    // A real block, cut short, is still taken, also with Windows line ends.
    for text in [
        format!("{}\nMIIfakefakefake\nfakefake", pem_begin("PRIVATE KEY")),
        format!(
            "{}\r\nMIIfakefakefake\r\nfakefake",
            pem_begin("RSA PRIVATE KEY")
        ),
    ] {
        let scrubbed = scrubber.scrub_text(&text);
        // The whole text is the cut-short block: nothing of it is left,
        // only one placeholder.
        let number = scrubbed
            .strip_prefix("__SHAI_SECRET_")
            .and_then(|rest| rest.strip_suffix("__"));
        assert!(
            number.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())),
            "{text:?}: {scrubbed}"
        );
        assert!(!scrubbed.contains("fakefake"), "{text:?}: {scrubbed}");
    }
}

#[test]
fn a_private_key_block_cut_short_in_any_of_its_forms_is_replaced() {
    let scrubber = scrubber_with(&[]);
    let body = "MIIfakefakefake\nfakefakefake";
    let cases = [
        // Encrypted legacy PEM, with its header lines.
        format!(
            "{}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF\n\n{body}",
            pem_begin("RSA PRIVATE KEY")
        ),
        // Inside JSON tool-call arguments, where a line break is `\n`.
        format!(
            "{{\"out\":\"{}\\nMIIfakefakefake\\nfakefakefake\"}}",
            pem_begin("RSA PRIVATE KEY")
        ),
        // The same, encrypted.
        format!(
            "{{\"out\":\"{}\\nProc-Type: 4,ENCRYPTED\\nDEK-Info: AES-128-CBC,0123\\n\\nMIIfakefake\"}}",
            pem_begin("RSA PRIVATE KEY")
        ),
        // A blank line after the opening marker.
        format!("{}\n\n{body}", pem_begin("PRIVATE KEY")),
        // A first body line shorter than 8 characters.
        format!("{}\nMII\nfakefakefake", pem_begin("PRIVATE KEY")),
        // Key text on the line of the opening marker.
        format!("{} MIIfakefakefake\nfakefakefake", pem_begin("PRIVATE KEY")),
        // Windows line ends, encrypted.
        format!(
            "{}\r\nProc-Type: 4,ENCRYPTED\r\nDEK-Info: AES-128-CBC,0123\r\n\r\nMIIfakefake",
            pem_begin("RSA PRIVATE KEY")
        ),
    ];
    for case in &cases {
        let scrubbed = scrubber.scrub_text(&format!("head\n{case}"));
        assert!(!scrubbed.contains("fakefake"), "{case:?}: {scrubbed}");
        assert!(!scrubbed.contains("MII"), "{case:?}: {scrubbed}");
        assert!(!scrubbed.contains("DEK-Info"), "{case:?}: {scrubbed}");
        assert!(scrubbed.starts_with("head\n"), "{case:?}: {scrubbed}");
    }
}

#[test]
fn a_private_key_marker_in_prose_or_code_is_still_left_alone() {
    let scrubber = scrubber_with(&[]);
    for text in [
        format!(
            "if line.starts_with(\"{}\") {{ parse() }}\nlots more code\nand more",
            pem_begin("PRIVATE KEY")
        ),
        format!(
            "the marker {} opens a block\nnext line",
            pem_begin("PRIVATE KEY")
        ),
        format!(
            "the marker {} opens a block\n\nnext line",
            pem_begin("PRIVATE KEY")
        ),
        format!(
            "{{\"note\":\"{} is the marker\"}}",
            pem_begin("PRIVATE KEY")
        ),
        format!("{}\\nsome words here", pem_begin("PRIVATE KEY")),
        format!("{}\n", pem_begin("PRIVATE KEY")),
        pem_begin("PRIVATE KEY"),
    ] {
        assert_eq!(scrubber.scrub_text(&text), text, "{text:?}");
    }
}

#[test]
fn a_placeholder_swallowed_by_a_later_replacement_is_not_restored() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    // The key is in the request, inside a private key block: it is replaced
    // first, and then the block, with the placeholder in it, is replaced as
    // a whole. The model sees only the block's placeholder.
    let block = format!(
        "{}\n{key}\nabc\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let mut sent = request(vec![tool_result(&block)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(!body.contains(&key), "{body}");
    assert!(given.contains("__SHAI_SECRET_2__"), "{given:?}");
    assert!(!given.contains("__SHAI_SECRET_1__"), "{given:?}");
    let inner = r#"{"command":"echo __SHAI_SECRET_1__"}"#;
    assert_eq!(scrubber.restore_arguments(inner, &given), inner);
    // The block's own placeholder still gives the whole block back.
    let outer = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_2__"}"#, &given);
    let outer: serde_json::Value = serde_json::from_str(&outer).unwrap();
    assert_eq!(outer["command"], format!("echo {block}"));

    // The same key also stands on its own elsewhere in the request: its
    // placeholder is still in the text, and is restored.
    let mut sent = request(vec![user(&format!("key {key}")), tool_result(&block)]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(given.contains("__SHAI_SECRET_1__"), "{given:?}");
    assert_eq!(
        scrubber.restore_arguments(inner, &given),
        format!(r#"{{"command":"echo {key}"}}"#)
    );
}

#[test]
fn a_stray_placeholder_in_untrusted_text_is_not_restored_even_when_others_are() {
    let (key, other) = (fake_env_key(), format!("other-{}", "Key1".repeat(6)));
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key), ("OTHER_SECRET", &other)]);
    // An earlier request carried the key, which got `__SHAI_SECRET_1__`.
    assert!(given_for(&scrubber, &key).contains("__SHAI_SECRET_1__"));

    // This request carries another secret, so it writes `__SHAI_SECRET_2__`
    // and its set of placeholders is not empty. A tool result quotes the
    // earlier placeholder. Reading the outgoing text again would find it.
    let mut sent = request(vec![
        user(&format!("use {other}")),
        tool_result("the notes say __SHAI_SECRET_1__"),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(!given.is_empty());
    assert!(given.contains("__SHAI_SECRET_2__"), "{given:?}");
    assert!(!given.contains("__SHAI_SECRET_1__"), "{given:?}");
    let arguments = r#"{"command":"echo __SHAI_SECRET_1__ __SHAI_SECRET_2__"}"#;
    let mut answer = answer_with(None, None, Some(arguments));
    scrubber.restore_response(&mut answer, &given);
    assert_eq!(
        arguments_of(&answer.choices[0].message),
        format!(r#"{{"command":"echo __SHAI_SECRET_1__ {other}"}}"#)
    );
}

#[test]
fn a_stray_literal_of_a_swallowed_placeholder_is_not_restored() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    // The key is in the request inside a private key block, so its
    // placeholder `__SHAI_SECRET_1__` was put in and then swallowed by the
    // block's own placeholder. A tool result also quotes `__SHAI_SECRET_1__`
    // as text. It is in the set of placeholders put in by this request, but
    // it is not in the text the model reads as a placeholder of the key, so
    // it must not be restored. Reading the outgoing text again would find
    // the quoted one.
    let block = format!(
        "{}\n{key}\nabc\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let mut sent = request(vec![
        tool_result(&block),
        tool_result("the notes say __SHAI_SECRET_1__"),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(!given.is_empty());
    assert!(given.contains("__SHAI_SECRET_2__"), "{given:?}");
    assert!(!given.contains("__SHAI_SECRET_1__"), "{given:?}");
    let inner = r#"{"command":"echo __SHAI_SECRET_1__"}"#;
    assert_eq!(scrubber.restore_arguments(inner, &given), inner);
}

#[test]
fn a_combining_mark_belongs_to_the_word_before_it() {
    let scrubber = scrubber_with(&[("NODE_TOKEN", "production")]);
    for text in ["production\u{301}", "production\u{327}x"] {
        assert_eq!(scrubber.scrub_text(text), text, "{text:?}");
    }
    assert_eq!(scrubber.scrub_text("production."), "__SHAI_SECRET_1__.");
}

#[test]
fn many_private_key_markers_on_one_line_are_scanned_in_bounded_time() {
    let scrubber = scrubber_with(&[]);
    let marker = pem_begin("PRIVATE KEY");
    // Thousands of markers on one long line, none followed by a key.
    let text = format!("{marker} quoted in code; ").repeat(6000);
    assert!(text.len() > 150_000, "{}", text.len());
    let started = std::time::Instant::now();
    let scrubbed = scrubber.scrub_text(&text);
    let elapsed = started.elapsed();
    eprintln!("many markers: {} bytes in {elapsed:?}", text.len());
    assert_eq!(scrubbed, text);
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "took {elapsed:?}"
    );

    // The same, with a real cut-short key at the end.
    let text = format!("{text}\n{marker}\nMIIfakefakefake\nfakefake");
    let started = std::time::Instant::now();
    let scrubbed = scrubber.scrub_text(&text);
    let elapsed = started.elapsed();
    assert!(!scrubbed.contains("fakefake"), "{elapsed:?}");
    assert!(scrubbed.starts_with(&marker), "the quoted markers stay");
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "took {elapsed:?}"
    );
}

#[test]
fn a_key_given_to_a_client_constructor_is_kept_out_of_requests() {
    // Each constructor gets a key of its own with no recognizable shape,
    // held by no variable and given to nothing else: a constructor that
    // forgets its key is then not covered by the one of another.
    let password = format!("pw{}", "Secret9".repeat(2));
    let address = format!("http://user:{password}@127.0.0.1:9/v1");
    type Make = fn(String, &str) -> LlmClient;
    let constructors: [(&str, Make); 7] = [
        ("openai", |key, _| LlmClient::openai(key)),
        ("compatible", |key, address| {
            LlmClient::compatible(key, address.to_string())
        }),
        ("openrouter", |key, _| LlmClient::openrouter(key)),
        ("ovhcloud", |key, _| LlmClient::ovhcloud(key, None)),
        ("anthropic", |key, _| LlmClient::anthropic(key)),
        ("mistral", |key, _| LlmClient::mistral(key)),
        ("ollama_with_key", |key, _| {
            LlmClient::ollama_with_key("http://127.0.0.1:9".to_string(), Some(key))
        }),
    ];
    let mut clients = Vec::new();
    for (index, (name, make)) in constructors.iter().enumerate() {
        let key = format!("plain{index}{}", "Key7Value".repeat(2));
        // Not known to anything yet, so that only the constructor can make
        // it known.
        let before = SecretScrubber::with_environment(vec![]);
        before.set_enabled(true);
        if !before.is_enabled() {
            // `SHAI_SECRET_SCRUB` is set in this shell: nothing to check.
            return;
        }
        assert_eq!(before.scrub_text(&key), key, "{name}: known before");
        clients.push((*name, key.clone(), make(key, &address)));
    }
    for (name, key, client) in clients {
        let scrubber = client.secret_scrubber();
        // Explicitly on: the test must not depend on the process switch.
        scrubber.set_enabled(true);
        let mut sent = request(vec![user(&format!("the key is {key}"))]);
        scrubber.scrub_request(&mut sent);
        assert!(!body_of(&sent).contains(&key), "{name}: {}", body_of(&sent));
        // The same when the scrubber is replaced: the constructor's key is
        // handed on to the new one.
        let replaced =
            client.with_secret_scrubber(Arc::new(SecretScrubber::with_environment(vec![])));
        let scrubbed = replaced.secret_scrubber().scrub_text(&key);
        assert!(!scrubbed.contains(&key), "{name}: replaced: {scrubbed}");
    }
    // The password of a base URL is a secret, and so is the address that
    // holds it, which is hidden whole.
    let compatible = LlmClient::compatible("unused-key".to_string(), address.clone());
    let scrubbed = compatible
        .secret_scrubber()
        .scrub_text(&format!("use {address}"));
    assert!(!scrubbed.contains(&password), "{scrubbed}");
    assert!(!scrubbed.contains("127.0.0.1:9"), "{scrubbed}");
}

#[test]
fn a_private_key_marker_followed_by_a_word_is_left_alone() {
    let scrubber = scrubber_with(&[]);
    for text in [
        // A short word on the next line, then prose.
        format!(
            "{}\nThisIsNotAKey\nmore prose here",
            pem_begin("PRIVATE KEY")
        ),
        // A word on the marker's own line, then prose.
        format!(
            "The marker is {} below\nand the rest of the message",
            pem_begin("PRIVATE KEY")
        ),
        // The same inside JSON arguments.
        format!(
            "{{\"text\":\"{}\\nThisIsNotAKey\\nmore prose here\"}}",
            pem_begin("PRIVATE KEY")
        ),
    ] {
        assert_eq!(scrubber.scrub_text(&text), text, "{text:?}");
    }
    // Fail closed: what may be a key cut short is still taken.
    for text in [
        // A long first line.
        format!("{}\nMIIEvQIBADANBgkqhkiG9w0BAQEF", pem_begin("PRIVATE KEY")),
        // A short line, then another base64 line.
        format!("{}\nShortLine\nAAAAbbbbCCCC", pem_begin("PRIVATE KEY")),
        // A short line, then the closing marker.
        format!(
            "{}\nShortLine\n{}",
            pem_begin("PRIVATE KEY"),
            pem_end("PRIVATE KEY")
        ),
        // A short last line with a digit, `+` or `/`, or an encoded start.
        format!("{}\nab3x", pem_begin("PRIVATE KEY")),
        format!("{}\nab+x", pem_begin("PRIVATE KEY")),
        format!("{}\nMIIEvQ", pem_begin("PRIVATE KEY")),
        format!("{}\nb3BlbnNz", pem_begin("OPENSSH PRIVATE KEY")),
        // A short padded line.
        format!("{}\nabcd==", pem_begin("PRIVATE KEY")),
    ] {
        let scrubbed = scrubber.scrub_text(&text);
        // The whole text is the cut-short block: nothing of it is left,
        // only one placeholder.
        let number = scrubbed
            .strip_prefix("__SHAI_SECRET_")
            .and_then(|rest| rest.strip_suffix("__"));
        assert!(
            number.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())),
            "{text:?}: {scrubbed}"
        );
    }
}

#[test]
fn a_shorter_value_where_a_longer_one_is_turned_down_is_still_replaced() {
    // Each case: the known values, the text, and what is sent. Both ways of
    // looking for values give the same answer.
    let cases: [(&[&str], &str, &str); 3] = [
        // The longer value runs into a word; the shorter one it starts
        // with stands alone.
        (
            &["https://example.test/A1", "https://example.test/A1/end"],
            "see https://example.test/A1/endx now",
            "see __SHAI_SECRET_1__/endx now",
        ),
        (
            &["alpha-beta", "alpha-beta-gamma"],
            "alpha-beta-gammax",
            "__SHAI_SECRET_1__-gammax",
        ),
        // A value that overlaps itself, after another one.
        (
            &["Prefix9a1", "a1a1a1a1"],
            "Prefix9a1a1a1a1a1",
            "__SHAI_SECRET_1____SHAI_SECRET_2__",
        ),
    ];
    for (values, text, expected) in cases {
        for one_by_one in [false, true] {
            let scrubber = scrubber_with(&[]);
            for value in values {
                scrubber.remember(value);
            }
            if one_by_one {
                scrubber.look_for_values_one_by_one();
            }
            assert_eq!(scrubber.scrub_text(text), expected, "{text} {one_by_one}");
        }
    }
}

#[test]
fn a_private_key_found_by_its_shape_in_arguments_is_restored_as_it_was() {
    let block = format!(
        "{}\nMIIEvQIBADANBgkqhkiG9w0BAQEF\n\"quoted\"\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let arguments = serde_json::json!({ "content": block }).to_string();
    // Raw JSON with escapes, which a parse would not read the same way.
    for arguments in [arguments.clone(), format!("{arguments} trailing")] {
        let scrubber = scrubber_with(&[]);
        let mut sent = request(vec![assistant_call(&arguments)]);
        let given = scrubber.scrub_request(&mut sent);
        let scrubbed = arguments_of(&sent.messages[0]);
        assert!(!scrubbed.contains("MIIEvQ"), "{scrubbed}");
        let mut answer = response(assistant_call(&scrubbed));
        scrubber.restore_response(&mut answer, &given);
        assert_eq!(arguments_of(&answer.choices[0].message), arguments);
    }
}

#[test]
fn a_value_is_a_secret_by_its_name_and_its_form() {
    assert!(!env_value_is_secret("AUTH", "production"));
    assert!(env_value_is_secret("AUTH", "Zx9fakeAuthValue1"));
    assert!(env_value_is_secret("SERVICE_TOKEN", "production"));
    assert!(!env_value_is_secret(
        "DATABASE_URL",
        "postgres://app:pw@db/main"
    ));
    assert!(!env_value_is_secret("SERVICE_TOKEN", "short"));
}

#[test]
fn placeholders_from_another_scrubber_are_not_restored_even_with_the_same_name() {
    let (key_a, key_b) = (fake_env_key(), format!("other-{}", "Key1".repeat(6)));
    let first = scrubber_with(&[("SERVICE_API_KEY", &key_a)]);
    let second = scrubber_with(&[("SERVICE_API_KEY", &key_b)]);
    let given_first = given_for(&first, &key_a);
    // Both have handed out `__SHAI_SECRET_1__`, for different secrets.
    let given_second = given_for(&second, &key_b);
    assert!(given_first.contains("__SHAI_SECRET_1__"));
    assert!(given_second.contains("__SHAI_SECRET_1__"));
    let arguments = r#"{"command":"echo __SHAI_SECRET_1__"}"#.to_string();
    // The first one's set does not let the second put its value back.
    assert_eq!(
        second.restore_arguments(&arguments, &given_first),
        arguments
    );
    let mut answer = response(assistant_call(&arguments));
    second.restore_response(&mut answer, &given_first);
    assert_eq!(arguments_of(&answer.choices[0].message), arguments);
    // Each one restores its own.
    assert!(first
        .restore_arguments(&arguments, &given_first)
        .contains(&key_a));
    assert!(second
        .restore_arguments(&arguments, &given_second)
        .contains(&key_b));
}

/// The arguments of the first tool call of the first message of `request`.
fn sent_arguments(request: &ChatCompletionParameters) -> String {
    arguments_of(&request.messages[0])
}

#[test]
fn a_secret_written_with_json_escapes_in_arguments_is_scrubbed() {
    let scrubber = scrubber_with(&[("DEMO_TOKEN", "DemoValue42")]);
    let mut sent = request(vec![assistant_call(
        r#"{"command":"echo \u0044emoValue42"}"#,
    )]);
    let given = scrubber.scrub_request(&mut sent);
    let scrubbed = sent_arguments(&sent);
    assert!(!scrubbed.contains("emoValue42"), "{scrubbed}");
    assert!(given.contains("__SHAI_SECRET_1__"));
    let parsed: serde_json::Value = serde_json::from_str(&scrubbed).expect("still JSON");
    assert_eq!(parsed["command"], "echo __SHAI_SECRET_1__");
}

#[test]
fn a_placeholder_written_with_json_escapes_is_restored() {
    let scrubber = scrubber_with(&[("DEMO_TOKEN", "DemoValue42")]);
    let given = given_for(&scrubber, "DemoValue42");
    assert!(given.contains("__SHAI_SECRET_1__"));
    let restored =
        scrubber.restore_arguments(r#"{"command":"echo \u005f_SHAI_SECRET_1__"}"#, &given);
    let parsed: serde_json::Value = serde_json::from_str(&restored).expect("still JSON");
    assert_eq!(parsed["command"], "echo DemoValue42");
    // One the request did not carry stays as it is, escaped or not.
    let other = r#"{"command":"echo \u005f_SHAI_SECRET_9__"}"#;
    assert_eq!(scrubber.restore_arguments(other, &given), other);
}

#[test]
fn a_secret_that_is_a_json_number_leaves_the_arguments_valid() {
    let scrubber = scrubber_with(&[("PIN_SECRET", "12345678")]);
    let mut sent = request(vec![assistant_call(r#"{"count":12345678,"other":1}"#)]);
    scrubber.scrub_request(&mut sent);
    let scrubbed = sent_arguments(&sent);
    assert!(!scrubbed.contains("12345678"), "{scrubbed}");
    let parsed: serde_json::Value = serde_json::from_str(&scrubbed).expect("still JSON");
    assert_eq!(parsed["count"], "__SHAI_SECRET_1__");
    assert_eq!(parsed["other"], 1);
}

/// A remembered secret of 24 digits.
const LONG_NUMBER: &str = "123456789012345678901234";

#[test]
fn a_long_number_written_as_a_bare_value_is_sent_as_a_string_placeholder() {
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    for (arguments, expected) in [
        (
            r#"{"count":123456789012345678901234,"other":1}"#,
            r#"{"count":"__SHAI_SECRET_1__","other":1}"#,
        ),
        (
            r#"{"b":2,"a":[123456789012345678901234,3]}"#,
            r#"{"b":2,"a":["__SHAI_SECRET_1__",3]}"#,
        ),
        (
            r#"{"x":123456789012345678901234,"y":123456789012345678901234}"#,
            r#"{"x":"__SHAI_SECRET_1__","y":"__SHAI_SECRET_1__"}"#,
        ),
    ] {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert_eq!(scrubbed, expected, "{arguments}");
    }
}

#[test]
fn a_long_number_written_as_a_bare_value_next_to_a_left_out_entry_is_sent_as_a_string() {
    // The left-out entry holds a known value, so the arguments are
    // rewritten; the number in them must come out as a placeholder.
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    scrubber.remember("DemoValue42");
    for (arguments, expected) in [
        (
            r#"{"n":123456789012345678901234,"k":"\u0044emoValue42","k":"x"}"#,
            r#"{"k":"x","n":"__SHAI_SECRET_1__"}"#,
        ),
        (
            r#"{"k":123456789012345678901234,"k":"x","z":5}"#,
            r#"{"k":"__SHAI_SECRET_1__","k":"x","z":5}"#,
        ),
        (
            r#"{"k":123456789012345678901234,"k":"\u0044emoValue42","n":123456789012345678901234}"#,
            r#"{"k":"__SHAI_SECRET_2__","n":"__SHAI_SECRET_1__"}"#,
        ),
    ] {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert!(!scrubbed.contains("12345678"), "{arguments}: {scrubbed}");
        assert!(!scrubbed.contains("e23"), "{arguments}: {scrubbed}");
        assert_eq!(scrubbed, expected, "{arguments}");
    }
}

#[test]
fn a_number_secret_written_with_an_exponent_or_leading_zeros_is_sent_as_a_string_placeholder() {
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    scrubber.remember("DemoValue42");
    let s = LONG_NUMBER;
    let cases = [
        format!(r#"{{"n":{s}e0}}"#),
        format!(r#"{{"n":{s}E0}}"#),
        format!(r#"{{"n":{s}e+0}}"#),
        format!(r#"{{"n":{s}E+0}}"#),
        format!(r#"{{"n":{s}e-0}}"#),
        format!(r#"{{"n":-{s}e0}}"#),
        format!(r#"{{"a":[{s}e0]}}"#),
        format!(r#"{{"o":{{"n":{s}e0}}}}"#),
        format!(r#"{{"k":{s}e0,"k":"x"}}"#),
        format!(r#"{{"n":{s}e0,"k":"\u0044emoValue42","k":"x"}}"#),
        format!(r#"{{"n":{s}0e-1}}"#),
        format!(r#"{{"n":{}.{}e1}}"#, &s[..s.len() - 1], &s[s.len() - 1..]),
        format!(r#"{{"n":0{s}}}"#),
        format!(r#"{{"n":-0{s}}}"#),
        format!(r#"{{"n":00{s}e0}}"#),
    ];
    for arguments in &cases {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert!(!scrubbed.contains(&s[4..16]), "{arguments}: {scrubbed}");
        assert!(!scrubbed.contains("e23"), "{arguments}: {scrubbed}");
        assert!(
            scrubbed.contains("__SHAI_SECRET_"),
            "{arguments}: {scrubbed}"
        );
    }
}

#[test]
fn a_number_secret_written_with_trailing_zeros_or_a_decimal_point_is_sent_as_a_string_placeholder()
{
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    scrubber.remember("DemoValue42");
    let s = LONG_NUMBER;
    let d = format!("{}.{}", &s[..s.len() - 1], &s[s.len() - 1..]);
    let cases = [
        format!(r#"{{"n":{s}00}}"#),
        format!(r#"{{"n":-{s}00}}"#),
        format!(r#"{{"n":{d}00}}"#),
        format!(r#"{{"n":{d}}}"#),
        format!(r#"{{"n":0{d}00}}"#),
        format!(r#"{{"a":[{s}00]}}"#),
        format!(r#"{{"n":{s}00,"k":"\u0044emoValue42","k":"x"}}"#),
        format!(r#"{{"n":0{s}00}}"#),
    ];
    for arguments in &cases {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert!(!scrubbed.contains(&s[4..16]), "{arguments}: {scrubbed}");
        assert!(
            scrubbed.contains("__SHAI_SECRET_"),
            "{arguments}: {scrubbed}"
        );
    }
    // Spellings whose digits are already replaced, with the rest kept.
    for arguments in [format!(r#"{{"n":{s}.0e0}}"#), format!(r#"{{"n":{s}.00}}"#)] {
        let mut sent = request(vec![assistant_call(&arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert!(!scrubbed.contains(&s[4..16]), "{arguments}: {scrubbed}");
    }
}

#[test]
fn numbers_that_are_not_secrets_are_sent_as_they_were_written() {
    let scrubber = scrubber_with(&[("PIN_SECRET", LONG_NUMBER)]);
    for arguments in [
        r#"{"b":123456789012345678901235,"a":1.5e3,"c":-12345678}"#,
        r#"{"a":1.5e10,"b":-2.5E-3,"c":6.02e+23}"#,
        r#"{"a":1.5e10,"k":"\u0044emoValue42","k":"x"}"#,
        r#"{"a":0123456789012345678901235}"#,
    ] {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        assert_eq!(sent_arguments(&sent), arguments);
    }
}

#[test]
fn escaped_known_values_are_found_in_arguments_that_do_not_parse() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("DemoValue42");
    for arguments in [
        r#"{"n":1e400,"label":"\u0044emoValue42"}"#,
        r#"{"n":1,"label":"\u0044emoValue42"}"#,
        r#"{"label":"\u0044emoValue42 and \"more\"","n":1e400}"#,
        r#"{"label":"\u0044emoValue42"#,
    ] {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        assert!(!scrubbed.contains("emoValue42"), "{arguments}: {scrubbed}");
        assert!(
            scrubbed.contains("__SHAI_SECRET_1__"),
            "{arguments}: {scrubbed}"
        );
    }
    // Text in such arguments that holds no known value is left as written.
    let arguments = r#"{"n":1e400,"label":"\u0041bc \n"}"#;
    let mut sent = request(vec![assistant_call(arguments)]);
    scrubber.scrub_request(&mut sent);
    assert_eq!(sent_arguments(&sent), arguments);
}

#[test]
fn restoring_a_key_that_meets_another_key_keeps_both_fields() {
    let scrubber = scrubber_with(&[("DEMO_TOKEN", "DemoValue42")]);
    let given = given_for(&scrubber, "DemoValue42");
    assert!(given.contains("__SHAI_SECRET_1__"));
    let arguments = r#"{"\u005f_SHAI_SECRET_1__":"a","DemoValue42":"b"}"#;
    let restored = scrubber.restore_arguments(arguments, &given);
    assert!(restored.contains(r#""a""#), "{restored}");
    assert!(restored.contains(r#""b""#), "{restored}");
    // Without the other key, the value is put back as before.
    let arguments = r#"{"\u005f_SHAI_SECRET_1__":"a","other":"b"}"#;
    let restored = scrubber.restore_arguments(arguments, &given);
    let parsed: serde_json::Value = serde_json::from_str(&restored).expect("still JSON");
    assert_eq!(parsed["DemoValue42"], "a", "{restored}");
    assert_eq!(parsed["other"], "b", "{restored}");
}

#[test]
fn malformed_arguments_are_still_scrubbed_as_text() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    let arguments = format!(r#"{{"command":"echo {key}""#);
    let mut sent = request(vec![assistant_call(&arguments)]);
    scrubber.scrub_request(&mut sent);
    assert_eq!(
        sent_arguments(&sent),
        r#"{"command":"echo __SHAI_SECRET_1__""#
    );
}

#[test]
fn a_placeholder_written_only_in_reasoning_or_a_refusal_is_not_restored() {
    let key = fake_env_key();
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key)]);
    // An earlier assistant turn whose reasoning and refusal hold the key:
    // some providers do not send those fields back.
    let history = answer_with(None, Some(format!("thinking about {key}")), None)
        .choices
        .remove(0)
        .message;
    let mut history = history;
    if let ChatMessage::Assistant { refusal, .. } = &mut history {
        *refusal = Some(format!("will not print {key}"));
    }
    let mut sent = request(vec![history]);
    let given = scrubber.scrub_request(&mut sent);
    // The text is scrubbed all the same.
    assert!(!body_of(&sent).contains(&key), "{}", body_of(&sent));
    assert!(given.is_empty(), "{given:?}");
    let arguments = r#"{"command":"echo __SHAI_SECRET_1__"}"#;
    assert_eq!(scrubber.restore_arguments(arguments, &given), arguments);

    // The same key in a message that is sent back keeps it eligible.
    let mut sent = request(vec![
        answer_with(None, Some(format!("thinking about {key}")), None)
            .choices
            .remove(0)
            .message,
        tool_result(&format!("key {key}")),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    assert!(given.contains("__SHAI_SECRET_1__"));
    assert!(scrubber.restore_arguments(arguments, &given).contains(&key));
}

#[test]
fn an_address_is_hidden_whole_unless_it_is_a_plain_host_and_path() {
    let token = format!("tok{}", "Fake9Token".repeat(2));
    let segment = format!("Ab1{}", "xY7q".repeat(5));
    for plain in [
        "http://localhost:11434".to_string(),
        "http://localhost:11434/".to_string(),
        "http://[::1]:11434/v1".to_string(),
        "https://models.example.test/openai/deployments/chat-model/v1".to_string(),
        "https://models.example.test/api/v1beta/openai-compatible-gateway".to_string(),
        "  http://localhost:11434/v1  ".to_string(),
        "localhost:11434".to_string(),
        String::new(),
    ] {
        assert!(!address_is_hidden_whole(&plain), "{plain}");
    }
    for hidden in [
        // Any userinfo.
        format!("https://bot:{token}@models.example.test:8080/v1"),
        format!("https://{token}@models.example.test/v1"),
        format!("https://{token}:@models.example.test/v1"),
        format!("https://:{token}@models.example.test/v1"),
        format!("{token}@models.example.test"),
        // A query, on a name host and on an IPv6 one, or a fragment.
        format!("https://models.example.test/v1?api_key={token}"),
        format!("http://[::1]:11434/v1?token={token}"),
        "https://models.example.test/v1?".to_string(),
        format!("https://models.example.test/v1#{token}"),
        // A token in the path.
        format!("https://models.example.test/{segment}/v1"),
        format!("https://models.example.test/v1/{segment}"),
        format!("  https://{token}@models.example.test/v1  "),
    ] {
        assert!(address_is_hidden_whole(&hidden), "{hidden}");
    }
}

#[test]
fn a_path_segment_is_a_token_by_length_and_mixed_characters() {
    // Long enough and mixed.
    assert!(is_token_like_segment("Ab1xY7qxY7qxY7qxY7q"));
    assert!(is_token_like_segment("abcdef0123456789"));
    assert!(is_token_like_segment("ABCDEFabcdefghij"));
    // Too short, one kind of character, or not written like a token.
    assert!(!is_token_like_segment("Ab1xY7qxY7qxY7q"));
    assert!(!is_token_like_segment("openai-compatible-gateway"));
    assert!(!is_token_like_segment("0123456789012345"));
    assert!(!is_token_like_segment("Ab1xY7qxY7q xY7qxY7q"));
    assert!(!is_token_like_segment(""));
}

#[test]
fn a_token_in_the_query_of_a_client_constructors_address_is_hidden_with_it() {
    let token = format!("ctok{}", "Lb5Ca2Pe".repeat(2));
    let url = format!("http://127.0.0.1:9/v1?api_key={token}");
    let clients = [
        LlmClient::compatible(format!("plain{}", "Key7Value".repeat(2)), url.clone()),
        LlmClient::ollama_with_key(url.clone(), None),
    ];
    for client in &clients {
        let scrubber = client.secret_scrubber();
        scrubber.set_enabled(true);
        assert!(scrubber.is_enabled(), "scrubbing is off");
        let scrubbed = scrubber.scrub_text(&format!("use {url} now"));
        assert!(!scrubbed.contains(&token), "{scrubbed}");
        assert!(!scrubbed.contains("127.0.0.1:9"), "{scrubbed}");
    }
}

#[test]
fn a_plain_address_given_to_a_client_constructor_stays_readable() {
    let url = "http://127.0.0.1:9/v1".to_string();
    let client = LlmClient::compatible(format!("plain{}", "Key7Value".repeat(2)), url.clone());
    let scrubber = client.secret_scrubber();
    scrubber.set_enabled(true);
    assert!(scrubber.is_enabled(), "scrubbing is off");
    let text = format!("use {url} now");
    assert_eq!(scrubber.scrub_text(&text), text);
}

#[test]
fn a_query_token_of_a_client_constructors_address_is_scrubbed_where_it_is_written_apart() {
    let token = format!("ctok{}", "Mc6Bd3Of".repeat(2));
    let client = LlmClient::compatible(
        format!("plain{}", "Key7Value".repeat(2)),
        format!("http://127.0.0.1:9/v1?api_key={token}"),
    );
    let scrubber = client.secret_scrubber();
    scrubber.set_enabled(true);
    assert!(scrubber.is_enabled(), "scrubbing is off");
    let scrubbed = scrubber.scrub_text(&format!(
        "POST http://127.0.0.1:9/v1/chat/completions?api_key={token}&stream=true"
    ));
    assert!(!scrubbed.contains(&token), "{scrubbed}");
    assert!(scrubbed.ends_with("&stream=true"), "{scrubbed}");
}

#[test]
fn a_query_value_is_remembered_as_written_and_percent_decoded() {
    let forms = address_secret_forms("https://h.test/v1?api_key=Ab%2FcD3%2BefG9&x=1");
    assert!(forms.contains(&"Ab%2FcD3%2BefG9".to_string()), "{forms:?}");
    assert!(forms.contains(&"Ab/cD3+efG9".to_string()), "{forms:?}");
    // The first form is the address whole.
    assert_eq!(forms[0], "https://h.test/v1?api_key=Ab%2FcD3%2BefG9&x=1");
}

#[test]
fn a_user_name_is_remembered_as_written_and_percent_decoded_with_or_without_a_password() {
    let forms = address_secret_forms("https://us%40er%2FName9@h.test/v1");
    assert!(forms.contains(&"us%40er%2FName9".to_string()), "{forms:?}");
    assert!(forms.contains(&"us@er/Name9".to_string()), "{forms:?}");

    let forms = address_secret_forms("https://bobsmith9:pw12345678@h.test/v1");
    assert!(forms.contains(&"bobsmith9".to_string()), "{forms:?}");
    // The password is for `url_password_forms`, not for this.
    assert!(!forms.contains(&"pw12345678".to_string()), "{forms:?}");
}

#[test]
fn a_query_value_is_remembered_when_its_name_says_it_is_a_credential() {
    // A lower-case word is plain, unless it stands under such a name.
    for name in [
        "api_key",
        "API_KEY",
        "x-api-key",
        "access_token",
        "client_secret",
        "password",
        "passwd",
        "sig",
        "auth",
        "credential",
    ] {
        let forms = address_secret_forms(&format!("https://h.test/v1?{name}=streaming-mode"));
        assert!(
            forms.contains(&"streaming-mode".to_string()),
            "{name}: {forms:?}"
        );
    }
    for name in ["mode", "format", "model", "stream", "monkeys"] {
        let forms = address_secret_forms(&format!("https://h.test/v1?{name}=streaming-mode&k=1"));
        assert!(
            !forms.contains(&"streaming-mode".to_string()),
            "{name}: {forms:?}"
        );
    }
}

#[test]
fn a_plain_query_value_under_a_harmless_name_is_not_remembered() {
    for value in [
        "streaming-mode",
        "some_long_option",
        "20240215",
        "2024-02-15",
        "1.2.3.4.5",
        "12:30:00.000",
        "TRUE",
        "false",
    ] {
        let forms = address_secret_forms(&format!("https://h.test/v1?opt={value}"));
        assert!(!forms.contains(&value.to_string()), "{value}: {forms:?}");
        assert_eq!(forms.len(), 1, "{value}: {forms:?}");
    }
}

#[test]
fn a_query_value_that_is_not_plain_is_remembered_under_a_harmless_name() {
    for value in [
        // Upper case, a digit with a letter, or a word of more than 24
        // characters is not plain; neither is a date with a suffix.
        "StreamingMode",
        "gpt-4o-mini-2024-07-18",
        "2024-02-15-preview",
        "abcdefghijklmnopqrstuvwxyzabc",
        "Zk3pQ9wL",
    ] {
        let forms = address_secret_forms(&format!("https://h.test/v1?opt={value}"));
        assert!(forms.contains(&value.to_string()), "{value}: {forms:?}");
    }
    // A word of 24 characters is plain.
    let word = "abcdefghijklmnopqrstuvwx";
    assert_eq!(word.len(), 24);
    let forms = address_secret_forms(&format!("https://h.test/v1?opt={word}"));
    assert!(!forms.contains(&word.to_string()), "{forms:?}");
}

#[test]
fn a_part_of_fewer_than_eight_characters_is_not_remembered_apart() {
    let forms = address_secret_forms("https://seven77@h.test/v1?api_key=Ab1cD2e&token=Ab1cD2ef");
    assert!(!forms.contains(&"seven77".to_string()), "{forms:?}");
    assert!(!forms.contains(&"Ab1cD2e".to_string()), "{forms:?}");
    assert!(forms.contains(&"Ab1cD2ef".to_string()), "{forms:?}");
    let forms = address_secret_forms("https://eight888@h.test/v1");
    assert!(forms.contains(&"eight888".to_string()), "{forms:?}");
}

#[test]
fn a_fragment_is_not_part_of_the_last_query_value() {
    let forms = address_secret_forms("https://h.test/v1?api_key=Tok12345678#frag12345678");
    assert!(forms.contains(&"Tok12345678".to_string()), "{forms:?}");
    assert!(
        !forms.contains(&"Tok12345678#frag12345678".to_string()),
        "{forms:?}"
    );
    assert!(!forms.contains(&"frag12345678".to_string()), "{forms:?}");
}

#[test]
fn an_address_that_is_not_hidden_whole_gives_no_forms() {
    for plain in [
        "http://localhost:11434/v1",
        "https://h.test/openai/deployments/chat-model/v1",
    ] {
        assert!(address_secret_forms(plain).is_empty(), "{plain}");
    }
}

#[test]
fn a_query_token_of_every_address_taking_constructor_is_scrubbed_where_it_is_written_apart() {
    let key = format!("plain{}", "Key7Value".repeat(2));
    let tokens =
        ["Nd7Ce4Pg", "Oe8Df5Qh", "Pf9Eg6Ri", "Qg2Fh7Sj"].map(|t| format!("ctok{}", t.repeat(2)));
    let at = |token: &str| format!("http://127.0.0.1:9/v1?api_key={token}");
    let clients = [
        LlmClient::compatible(key.clone(), at(&tokens[0])),
        LlmClient::ovhcloud(key.clone(), Some(at(&tokens[1]))),
        LlmClient::ollama(at(&tokens[2])),
        LlmClient::ollama_with_key(at(&tokens[3]), Some(key.clone())),
    ];
    for (client, token) in clients.iter().zip(&tokens) {
        let scrubber = client.secret_scrubber();
        scrubber.set_enabled(true);
        assert!(scrubber.is_enabled(), "scrubbing is off");
        let scrubbed = scrubber.scrub_text(&format!(
            "POST http://127.0.0.1:9/v1/chat/completions?api_key={token}&stream=true"
        ));
        assert!(!scrubbed.contains(token), "{scrubbed}");
    }
}

#[test]
fn a_query_name_that_ends_with_a_credential_word_or_has_it_as_a_part_says_credential() {
    // The word ends the name, with no separator.
    for name in ["apikey", "accesstoken", "clientsecret"] {
        let forms = address_secret_forms(&format!("https://h.test/v1?{name}=streaming-mode"));
        assert!(
            forms.contains(&"streaming-mode".to_string()),
            "{name}: {forms:?}"
        );
    }
    // The word is a part of the name, with something after it.
    for name in ["key_value", "secret_value", "token-type"] {
        let forms = address_secret_forms(&format!("https://h.test/v1?{name}=streaming-mode"));
        assert!(
            forms.contains(&"streaming-mode".to_string()),
            "{name}: {forms:?}"
        );
    }
}

#[test]
fn a_plus_in_a_query_value_is_read_as_a_space() {
    let forms = address_secret_forms("https://h.test/v1?token=Qq7+Probe99");
    assert!(forms.contains(&"Qq7+Probe99".to_string()), "{forms:?}");
    assert!(forms.contains(&"Qq7 Probe99".to_string()), "{forms:?}");
}

#[test]
fn an_address_is_trimmed_before_its_forms_are_taken() {
    let forms = address_secret_forms("  https://h.test/v1?api_key=Tok12345678\n ");
    assert_eq!(forms[0], "https://h.test/v1?api_key=Tok12345678");
    assert!(forms.contains(&"Tok12345678".to_string()), "{forms:?}");
}

#[test]
fn every_character_a_token_segment_is_written_with_counts() {
    for c in ['_', '-', '.', '~', '%', '+', '='] {
        let segment = format!("Ab1xY7qxY7q{c}xY7qxY7");
        assert!(segment.len() >= 16);
        assert!(is_token_like_segment(&segment), "{segment}");
    }
    // Characters a token segment is not written with.
    for c in [';', ':', '@', ' ', '!', '*'] {
        let segment = format!("Ab1xY7qxY7q{c}xY7qxY7");
        assert!(!is_token_like_segment(&segment), "{segment}");
    }
}

#[test]
fn an_address_given_to_one_client_is_hidden_by_every_other_client() {
    // Three addresses, each with a different part that is secret on its own:
    // a query token, a user name and a token-like path segment. Unique per
    // test, since what a client is given is known to the whole process.
    let query = format!("xcq{}", "Lm4Vb8Tc".repeat(2));
    let user = format!("xcu{}", "Nd6Pw2Hs".repeat(2));
    let path = format!("xcp{}", "Gr9Kz3Yq".repeat(2));
    let key = format!("xck{}", "Wf5Jt7Be".repeat(2));
    let _owners = [
        LlmClient::compatible(
            key.clone(),
            format!("https://query-host.example.test/v1?api_key={query}"),
        ),
        LlmClient::ollama(format!("https://{user}@user-host.example.test:8443/v1")),
        LlmClient::ovhcloud(
            key.clone(),
            Some(format!("https://path-host.example.test/{path}/v1")),
        ),
    ];
    // Another client, which was given none of them.
    let other = LlmClient::compatible("other-key".to_string(), "http://127.0.0.1:9".to_string());
    let scrubber = other.secret_scrubber();
    scrubber.set_enabled(true);
    assert!(scrubber.is_enabled(), "scrubbing is off");
    for (token, text) in [
        (
            &query,
            format!("POST https://query-host.example.test/v1/chat?api_key={query}&v=1"),
        ),
        (&user, format!("login as {user} now")),
        (
            &path,
            format!("POST https://path-host.example.test/{path}/v1/chat/completions"),
        ),
    ] {
        let scrubbed = scrubber.scrub_text(&text);
        assert!(!scrubbed.contains(token.as_str()), "{text}: {scrubbed}");
    }
    // So does a scrubber that was never told anything.
    let fresh = SecretScrubber::new();
    fresh.set_enabled(true);
    assert!(!fresh
        .scrub_text(&format!("login as {user}"))
        .contains(&user));
}

#[test]
fn the_key_and_password_of_an_explicit_client_are_hidden_by_every_other_client() {
    let password = format!("xcw{}", "Sd3Fm8Qa".repeat(2));
    let _owner = LlmClient::compatible(
        "owner-key".to_string(),
        format!("https://bot:{password}@pw-host.example.test/v1"),
    );
    let other = LlmClient::compatible("other-key".to_string(), "http://127.0.0.1:9".to_string());
    let scrubber = other.secret_scrubber();
    scrubber.set_enabled(true);
    assert!(scrubber.is_enabled(), "scrubbing is off");
    assert!(!scrubber
        .scrub_text(&format!("pass {password} end"))
        .contains(&password));
}

#[test]
fn a_query_name_written_with_percent_escapes_says_credential() {
    // `%61pi_%6bey` is `api_key`, and so is `API%5FKEY`.
    for name in ["%61pi_%6bey", "API%5FKEY", "access%2dtoken", "%74oken"] {
        let forms = address_secret_forms(&format!("https://h.test/v1?{name}=production"));
        assert!(
            forms.contains(&"production".to_string()),
            "{name}: {forms:?}"
        );
    }
    // A name that decodes to a plain option is still one.
    let forms = address_secret_forms("https://h.test/v1?%6dode=production&api-version=2024-02-15");
    assert!(!forms.contains(&"production".to_string()), "{forms:?}");
}

#[test]
fn a_base_url_set_only_in_the_users_environment_is_hidden_like_any_other_address() {
    let query = format!("envq{}", "Zc7Hn2Vd".repeat(2));
    let user = format!("envu{}", "Rb4Kx9Mt".repeat(2));
    let url = format!("http://{user}@env-host.example.test:11434/v1?api_key={query}");
    for name in ["OLLAMA_BASE_URL", "ollama_base_url", "MY_GATEWAY_BASE_URL"] {
        let scrubber = scrubber_with(&[(name, &url)]);
        let line = format!("POST http://env-host.example.test:11434/v1/chat?api_key={query}");
        let scrubbed = scrubber.scrub_text(&line);
        assert!(!scrubbed.contains(&query), "{name}: {scrubbed}");
        let scrubbed = scrubber.scrub_text(&format!("login as {user}"));
        assert!(!scrubbed.contains(&user), "{name}: {scrubbed}");
        let scrubbed = scrubber.scrub_text(&format!("curl {url} now"));
        assert!(
            !scrubbed.contains("env-host.example.test"),
            "{name}: {scrubbed}"
        );
    }
    // A variable of another name is not read as an address, and a plain
    // base URL stays readable.
    let scrubber = scrubber_with(&[("SERVICE_ENDPOINT", &url)]);
    let line = format!("login as {user}");
    assert_eq!(scrubber.scrub_text(&line), line);
    let plain = "http://plain-env.example.test:11434/v1";
    let scrubber = scrubber_with(&[("OLLAMA_BASE_URL", plain)]);
    let line = format!("curl {plain}/api/tags");
    assert_eq!(scrubber.scrub_text(&line), line);
}

#[test]
fn a_placeholder_written_by_a_pass_whose_text_is_not_sent_is_not_given_back() {
    // The key block is cut short inside a JSON string, so the first pass
    // takes the rest of the text, closing quote and brace too, and what it
    // makes is not JSON: the decoded values are scrubbed instead. Only what
    // that sends may be put back.
    let scrubber = scrubber_with(&[]);
    let key = format!("{}\nMIIEvQIBADANBgkqhkiG9w0BAQEF", pem_begin("PRIVATE KEY"));
    let arguments = serde_json::json!({"key": key, "label": "plain"}).to_string();
    let mut sent = request(vec![assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    let in_body: HashSet<String> = PLACEHOLDER
        .find_iter(&body)
        .map(|found| found.as_str().to_string())
        .collect();
    assert!(!in_body.is_empty(), "{body}");
    assert!(!body.contains("MIIEvQ"), "{body}");
    assert_eq!(given.0, in_body, "given {given:?}, sent {body}");
    // The text the scrubber made first and did not send can be written by a
    // model that guesses it: it is not put back.
    // This scrubber is new, so the first pass, which runs first, takes
    // `__SHAI_SECRET_1__`, and the pass that is sent takes the next one.
    // The text the first pass made is not sent: a model that writes that
    // placeholder gets it back as it wrote it, not the key.
    assert!(!given.contains("__SHAI_SECRET_1__"), "given {given:?}");
    assert!(!in_body.contains("__SHAI_SECRET_1__"), "{body}");
    assert!(in_body.contains("__SHAI_SECRET_2__"), "{body}");
    let discarded = r#"{"command":"echo __SHAI_SECRET_1__"}"#;
    assert_eq!(
        scrubber.restore_arguments(discarded, &given),
        discarded,
        "the placeholder of the pass that was not sent was put back"
    );
    // The one that was sent is put back, so the check above is not vacuous.
    let sent_back = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_2__"}"#, &given);
    assert!(sent_back.contains("MIIEvQ"), "{sent_back}");
}

#[test]
fn a_backslash_and_an_n_in_a_secret_stay_two_characters_inside_a_key_block() {
    // A remembered value that holds a backslash followed by `n`, inside a
    // complete private key block written in JSON: the block is one secret
    // that holds the value, and putting it back gives the text as it was.
    let scrubber = scrubber_with(&[]);
    let value = format!("lit{}", r"\nValue9".repeat(2));
    scrubber.remember(&value);
    let block = format!(
        "{}\n{value}\nAAAAbbbbCCCCddddEEEE\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let arguments = serde_json::json!({ "command": block }).to_string();
    let mut sent = request(vec![assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let text = arguments_of(&sent.messages[0]);
    assert!(!text.contains("AAAAbbbb"), "{text}");
    assert_ne!(text, arguments);
    assert_eq!(scrubber.restore_arguments(&text, &given), arguments);
}

#[test]
fn an_api_key_given_to_one_client_is_hidden_by_every_other_client() {
    // Keys with no recognisable shape, unique per test, since what a client
    // is given is known to the whole process.
    let keys = [
        format!("vxa{}", "Qw7Er3Ty".repeat(2)),
        format!("vxb{}", "Zx8Cv4Bn".repeat(2)),
        format!("vxc{}", "Pl6Mk2Jq".repeat(2)),
    ];
    let _owners = [
        LlmClient::compatible(keys[0].clone(), "http://127.0.0.1:9".to_string()),
        LlmClient::openai(keys[1].clone()),
        LlmClient::ollama_with_key("http://127.0.0.1:9".to_string(), Some(keys[2].clone())),
    ];
    // Another client, which was given none of them.
    let other = LlmClient::compatible("other-key".to_string(), "http://127.0.0.1:9".to_string());
    let scrubber = other.secret_scrubber();
    scrubber.set_enabled(true);
    assert!(scrubber.is_enabled(), "scrubbing is off");
    let fresh = SecretScrubber::new();
    fresh.set_enabled(true);
    for key in &keys {
        let text = format!("the key is {key} here");
        let scrubbed = scrubber.scrub_text(&text);
        assert!(!scrubbed.contains(key.as_str()), "{scrubbed}");
        assert!(!fresh.scrub_text(&text).contains(key.as_str()));
    }
}

/// The placeholders written in `body`.
fn placeholders_in(body: &str) -> HashSet<String> {
    PLACEHOLDER
        .find_iter(body)
        .map(|found| found.as_str().to_string())
        .collect()
}

fn placeholder_set(numbers: &[usize]) -> HashSet<String> {
    numbers
        .iter()
        .map(|n| format!("__SHAI_SECRET_{n}__"))
        .collect()
}

/// What a request that went through `scrub_request` must look like: the
/// placeholders in the body are exactly `numbers`, the allowed set holds
/// exactly `allowed` (the ones the request wrote, which a quoted placeholder
/// of the same name does not add to), no secret is left in the body, and
/// the arguments of the tool call are exactly `arguments`.
fn assert_sent(
    body: &str,
    given: &Placeholders,
    numbers: &[usize],
    allowed: &[usize],
    secrets: &[&str],
    arguments: &str,
) {
    let expected = placeholder_set(numbers);
    assert!(!expected.is_empty());
    assert_eq!(placeholders_in(body), expected, "sent {body}");
    assert!(!given.0.is_empty(), "nothing is allowed back: {given:?}");
    assert_eq!(
        given.0,
        placeholder_set(allowed),
        "given {given:?}, sent {body}"
    );
    for secret in secrets {
        assert!(
            !body.contains(secret),
            "{secret} is in the sent body: {body}"
        );
    }
    let arguments = format!(
        r#""arguments":{}"#,
        serde_json::to_string(arguments).expect("arguments serialize")
    );
    assert!(body.contains(&arguments), "{arguments} is not in {body}");
}

#[test]
fn a_placeholder_of_an_entry_dropped_by_colliding_keys_is_not_given_back() {
    // Two keys that scrub to the same text: the decoded pass keeps only the
    // later entry, so the placeholder of the other value is not sent.
    let scrubber = scrubber_with(&[]);
    scrubber.remember("DemoValue42");
    scrubber.remember("FirstValue42");
    scrubber.remember("SecondValue42");
    let arguments = r#"{"DemoValue42":"FirstValue42","\u0044emoValue42":"SecondValue42"}"#;
    let mut sent = request(vec![assistant_call(arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    // The entry of the value `SecondValue42` is the one that is dropped.
    assert_sent(
        &body,
        &given,
        &[1, 2],
        &[1, 2],
        &["DemoValue42", "FirstValue42", "SecondValue42"],
        r#"{"__SHAI_SECRET_1__":"__SHAI_SECRET_2__"}"#,
    );
    // The placeholder of the dropped entry is not sent. A model that writes it
    // gets it back as written.
    assert!(!given.contains("__SHAI_SECRET_3__"), "given {given:?}");
    let written = r#"{"command":"echo __SHAI_SECRET_3__"}"#;
    let restored = scrubber.restore_arguments(written, &given);
    assert_eq!(restored, written, "__SHAI_SECRET_3__ was put back");
    // The placeholders that are sent are put back.
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_2__"}"#, &given);
    assert_eq!(restored, r#"{"command":"echo FirstValue42"}"#);
}

#[test]
fn a_placeholder_dropped_when_a_key_collides_with_a_literal_placeholder_is_not_given_back() {
    let s1 = "Aqwertyuiop12345";
    let s2 = "zxcvbnmasdf67890";
    let s3 = "Mnbvcxzlkjh98765";
    let scrubber = scrubber_with(&[("TOKEN_A", s1), ("TOKEN_B", s2), ("TOKEN_C", s3)]);
    // c holds secret 3 with its first letter JSON-escaped, so only the decoded pass finds it
    // and the arguments are rewritten (duplicate keys collapse).
    let arguments = format!(
        r#"{{"{s1}":"{s2}","__SHAI_SECRET_1__":"x","c":"\u004d{}"}}"#,
        &s3[1..]
    );
    let mut sent = request(vec![assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    // The key that is the literal placeholder wins over the entry of secret 1,
    // so the placeholder of secret 2 is not sent, and placeholder 1 is only
    // quoted: the request wrote it for the dropped entry, which is gone, so
    // it is in the body as text and is not one that is allowed back.
    assert_sent(
        &body,
        &given,
        &[1, 3],
        &[3],
        &[s1, s2, s3],
        r#"{"__SHAI_SECRET_1__":"x","c":"__SHAI_SECRET_3__"}"#,
    );
    for number in [1, 2] {
        let name = format!("__SHAI_SECRET_{number}__");
        assert!(!given.contains(&name), "given {given:?}");
        let written = format!(r#"{{"command":"echo {name}"}}"#);
        let restored = scrubber.restore_arguments(&written, &given);
        assert_eq!(restored, written, "{name} was put back");
        assert!(
            !restored.contains(s1) && !restored.contains(s2),
            "{restored}"
        );
    }
    // The placeholder of secret 3 is sent, and is put back.
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_3__"}"#, &given);
    assert_eq!(restored, format!(r#"{{"command":"echo {s3}"}}"#));
}

#[test]
fn a_placeholder_quoted_by_a_key_that_replaces_a_decoded_key_is_not_given_back() {
    let s1 = "Aqwertyuiop12345";
    let s2 = "zxcvbnmasdf67890";
    let s3 = "Mnbvcxzlkjh98765";
    let scrubber = scrubber_with(&[("TOKEN_A", s1), ("TOKEN_B", s2), ("TOKEN_C", s3)]);
    // The key of the first entry holds secret 1 with its first letter
    // JSON-escaped, so only the decoded pass finds it, and it then scrubs to
    // `__SHAI_SECRET_2__`, the key of the second entry, which wins. The
    // placeholder 2 that the request wrote is gone with the first entry, and
    // the one in the body is quoted text.
    let arguments = format!(
        r#"{{"\u0041{}":"{s2}","__SHAI_SECRET_2__":"x","c":"\u004d{}"}}"#,
        &s1[1..],
        &s3[1..]
    );
    let mut sent = request(vec![assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert_sent(
        &body,
        &given,
        &[2, 3],
        &[3],
        &[s1, s2, s3],
        r#"{"__SHAI_SECRET_2__":"x","c":"__SHAI_SECRET_3__"}"#,
    );
    for number in [1, 2] {
        let name = format!("__SHAI_SECRET_{number}__");
        assert!(!given.contains(&name), "given {given:?}");
        let written = format!(r#"{{"command":"echo {name}"}}"#);
        let restored = scrubber.restore_arguments(&written, &given);
        assert_eq!(restored, written, "{name} was put back");
        assert!(
            !restored.contains(s1) && !restored.contains(s2),
            "{restored}"
        );
    }
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_3__"}"#, &given);
    assert_eq!(restored, format!(r#"{{"command":"echo {s3}"}}"#));
}

#[test]
fn a_placeholder_taken_out_by_a_later_replacement_and_rewritten_by_a_dropped_entry_is_not_given_back(
) {
    let key = fake_env_key();
    let s1 = "Aqwertyuiop12345";
    let s3 = "Mnbvcxzlkjh98765";
    let scrubber = scrubber_with(&[("SERVICE_API_KEY", &key), ("TOKEN_A", s1), ("TOKEN_C", s3)]);
    let block = format!(
        "{}\n{key}\nabc\n{}",
        pem_begin("PRIVATE KEY"),
        pem_end("PRIVATE KEY")
    );
    let arguments = format!(
        r#"{{"{s1}":"{key}","__SHAI_SECRET_3__":"x","c":"\u004d{}"}}"#,
        &s3[1..]
    );
    let mut sent = request(vec![tool_result(&block), assistant_call(&arguments)]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    // The key is first replaced alone (placeholder 1), then the whole key
    // block is replaced (placeholder 2), which takes placeholder 1 out of the
    // text. The entry that holds the key as a value is dropped by a colliding
    // key, so placeholder 1 is not in the body at all.
    assert_sent(
        &body,
        &given,
        &[2, 3, 4],
        &[2, 4],
        &[&key, s1, s3, "PRIVATE KEY"],
        r#"{"__SHAI_SECRET_3__":"x","c":"__SHAI_SECRET_4__"}"#,
    );
    assert!(
        body.contains(r#""content":"__SHAI_SECRET_2__""#),
        "the key block is not the content of the result: {body}"
    );
    // Placeholder 1 is not in the body. Placeholder 3 is, as a key that was
    // written as text, for the entry that held secret 1: it is not allowed
    // back either.
    for number in [1, 3] {
        let name = format!("__SHAI_SECRET_{number}__");
        assert!(!given.contains(&name), "given {given:?}");
        let written = format!(r#"{{"command":"echo {name}"}}"#);
        let restored = scrubber.restore_arguments(&written, &given);
        assert_eq!(restored, written, "{name} was put back");
        assert!(
            !restored.contains(&key) && !restored.contains(s1),
            "{restored}"
        );
    }
}

/// Send `arguments` as the tool call of a request, with `DemoValue42` and
/// `FirstValue42` known, after `earlier` as a tool result when it is given.
fn send_duplicate_keys(
    arguments: &str,
    earlier: Option<&str>,
) -> (SecretScrubber, String, Placeholders) {
    let scrubber = scrubber_with(&[]);
    for secret in ["EarlierValue42", "DemoValue42", "FirstValue42"] {
        scrubber.remember(secret);
    }
    let mut messages = Vec::new();
    if let Some(text) = earlier {
        messages.push(tool_result(text));
    }
    messages.push(assistant_call(arguments));
    let mut sent = request(messages);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    (scrubber, body, given)
}

/// Echoing `name` in a tool call is not put back.
fn assert_not_restored(scrubber: &SecretScrubber, given: &Placeholders, name: &str) {
    assert!(!given.contains(name), "{name} is allowed: {given:?}");
    let written = format!(r#"{{"command":"echo {name}"}}"#);
    let restored = scrubber.restore_arguments(&written, given);
    assert_eq!(restored, written, "{name} was put back");
}

#[test]
fn a_quote_of_a_placeholder_in_the_kept_entry_does_not_allow_the_dropped_one_back() {
    // E19 and its variants. Two entries have the same key; the first one
    // holds DemoValue42, whose placeholder is `__SHAI_SECRET_1__`, and is not
    // sent. The entry that is sent only quotes that name, written with JSON
    // escapes (whole, in part, in a digit or in the key). The `z` entry is
    // found only after decoding, so the arguments are rewritten.
    let cases = [
        // E19: the quote is written with escapes in the value.
        r#"{"k":"DemoValue42","k":"\u005f\u005fSHAI_SECRET_1__","z":"\u0046irstValue42"}"#,
        // A part of the quote is written with escapes.
        r#"{"k":"DemoValue42","k":"\u005f_SHAI_SECRET_1__","z":"\u0046irstValue42"}"#,
        r#"{"k":"DemoValue42","k":"__SHAI_SECRET_\u0031__","z":"\u0046irstValue42"}"#,
        // The quote is the key of the entry that is sent.
        r#"{"DemoValue42":"v","\u005f\u005fSHAI_SECRET_1__":"w","z":"\u0046irstValue42"}"#,
    ];
    for arguments in cases {
        let (scrubber, body, given) = send_duplicate_keys(arguments, None);
        let kept = if arguments.starts_with(r#"{"k""#) {
            r#"{"k":"__SHAI_SECRET_1__","z":"__SHAI_SECRET_2__"}"#
        } else {
            r#"{"__SHAI_SECRET_1__":"w","z":"__SHAI_SECRET_2__"}"#
        };
        assert_sent(
            &body,
            &given,
            &[1, 2],
            &[2],
            &["DemoValue42", "FirstValue42"],
            kept,
        );
        assert_not_restored(&scrubber, &given, "__SHAI_SECRET_1__");
        let restored =
            scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_2__"}"#, &given);
        assert_eq!(
            restored, r#"{"command":"echo FirstValue42"}"#,
            "{arguments}"
        );
    }
}

#[test]
fn a_plain_quote_of_a_placeholder_in_the_kept_entry_does_not_allow_the_dropped_one_back() {
    // E20: the same as the first case above, with the quote written plainly.
    let arguments = r#"{"k":"DemoValue42","k":"__SHAI_SECRET_1__","z":"\u0046irstValue42"}"#;
    let (scrubber, body, given) = send_duplicate_keys(arguments, None);
    assert_sent(
        &body,
        &given,
        &[1, 2],
        &[2],
        &["DemoValue42", "FirstValue42"],
        r#"{"k":"__SHAI_SECRET_1__","z":"__SHAI_SECRET_2__"}"#,
    );
    assert_not_restored(&scrubber, &given, "__SHAI_SECRET_1__");
}

#[test]
fn both_entries_with_the_same_key_are_sent_when_nothing_is_rewritten_and_both_placeholders_stay_allowed(
) {
    // Nothing in the arguments needs decoding, so the text is sent as it is,
    // with both entries: the placeholder in the first one is sent, and is
    // allowed back.
    let arguments = r#"{"k":"DemoValue42","k":"__SHAI_SECRET_1__"}"#;
    let (scrubber, body, given) = send_duplicate_keys(arguments, None);
    assert_sent(
        &body,
        &given,
        &[1],
        &[1],
        &["DemoValue42"],
        r#"{"k":"__SHAI_SECRET_1__","k":"__SHAI_SECRET_1__"}"#,
    );
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_1__"}"#, &given);
    assert_eq!(restored, r#"{"command":"echo DemoValue42"}"#);
    // The same with an earlier message that holds the placeholder.
    let (scrubber, body, given) = send_duplicate_keys(arguments, Some("EarlierValue42"));
    assert_sent(
        &body,
        &given,
        &[1, 2],
        &[1, 2],
        &["DemoValue42", "EarlierValue42"],
        r#"{"k":"__SHAI_SECRET_2__","k":"__SHAI_SECRET_1__"}"#,
    );
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_1__"}"#, &given);
    assert_eq!(restored, r#"{"command":"echo EarlierValue42"}"#);
}

#[test]
fn a_dropped_entry_is_taken_back_when_the_kept_one_differs_from_it() {
    // The entry that is kept holds something else than the dropped one (a
    // number, an object, another word), and the name of the dropped
    // entry's placeholder is only quoted in another entry. It is not
    // allowed back: what is taken back is the dropped entry, not the kept.
    let cases = [
        (
            r#"{"k":"DemoValue42","k":5,"j":"__SHAI_SECRET_1__","z":"\u0046irstValue42"}"#,
            r#"{"j":"__SHAI_SECRET_1__","k":5,"z":"__SHAI_SECRET_2__"}"#,
        ),
        (
            r#"{"k":"DemoValue42","k":{"a":"b"},"j":"__SHAI_SECRET_1__","z":"\u0046irstValue42"}"#,
            r#"{"j":"__SHAI_SECRET_1__","k":{"a":"b"},"z":"__SHAI_SECRET_2__"}"#,
        ),
        (
            r#"{"k":"DemoValue42","k":"x","k":"y","j":"__SHAI_SECRET_1__","z":"\u0046irstValue42"}"#,
            r#"{"j":"__SHAI_SECRET_1__","k":"y","z":"__SHAI_SECRET_2__"}"#,
        ),
    ];
    for (arguments, kept) in cases {
        let (scrubber, body, given) = send_duplicate_keys(arguments, None);
        let sorted: serde_json::Value = serde_json::from_str(kept).expect("kept parses");
        let request: serde_json::Value = serde_json::from_str(&body).expect("body parses");
        let call = &request["messages"][0]["tool_calls"][0]["function"]["arguments"];
        let call = call.as_str().expect("arguments are a string");
        let sent: serde_json::Value = serde_json::from_str(call).expect("arguments parse");
        assert_eq!(sent, sorted, "{arguments}");
        assert!(
            !body.contains("DemoValue42") && !body.contains("FirstValue42"),
            "{body}"
        );
        assert_eq!(given.0, placeholder_set(&[2]), "{arguments}: {given:?}");
        assert_not_restored(&scrubber, &given, "__SHAI_SECRET_1__");
    }
}

#[test]
fn dropped_duplicate_entries_are_scrubbed_too() {
    // Entries left out by duplicate keys are scrubbed too, and the
    // rewritten arguments are sent when that changes them.
    let cases = [
        (
            r#"{"k":"\u0044emoValue42","k":"x","z":"FirstValue42"}"#,
            r#"{"k":"x","z":"__SHAI_SECRET_1__"}"#,
        ),
        (
            r#"{"k":"\u0044\u0065\u006d\u006fValue42","k":"x"}"#,
            r#"{"k":"x"}"#,
        ),
        (r#"{"k":"Demo\u0056alue42","k":"x"}"#, r#"{"k":"x"}"#),
        (
            r#"{"k":{"inner":"\u0044emoValue42"},"k":"x"}"#,
            r#"{"k":"x"}"#,
        ),
        (r#"{"k":["\u0044emoValue42"],"k":"x"}"#, r#"{"k":"x"}"#),
        (
            r#"{"o":{"k":"\u0044emoValue42","k":"x"}}"#,
            r#"{"o":{"k":"x"}}"#,
        ),
        (
            r#"{"k":"\u0044emoValue42","k":"y","k":"x"}"#,
            r#"{"k":"x"}"#,
        ),
    ];
    for (arguments, expected) in cases {
        let (scrubber, body, given) = send_duplicate_keys(arguments, None);
        assert!(!body.contains("emoValue42"), "{arguments}: {body}");
        assert!(!body.contains("FirstValue42"), "{arguments}: {body}");
        // The arguments sent are exactly these.
        let sent = format!(
            r#""arguments":{}"#,
            serde_json::to_string(expected).unwrap()
        );
        assert!(body.contains(&sent), "{arguments}: {body}");
        // No placeholder that is allowed back stands for it.
        for placeholder in &given.0 {
            let written = format!(r#"{{"command":"echo {placeholder}"}}"#);
            let restored = scrubber.restore_arguments(&written, &given);
            assert!(!restored.contains("DemoValue42"), "{arguments}: {restored}");
        }
    }
}

#[test]
fn scrubbing_left_out_entries_writes_nothing_down() {
    // The check of the entries left out by duplicate keys hands out no
    // placeholder: the next secret of the request gets the next number.
    let scrubber = scrubber_with(&[]);
    for secret in ["EarlierValue42", "DemoValue42"] {
        scrubber.remember(secret);
    }
    let mut sent = request(vec![
        assistant_call(r#"{"k":"\u0044emoValue42","k":"x"}"#),
        tool_result("EarlierValue42"),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(!body.contains("emoValue42"), "{body}");
    assert!(body.contains(r#""content":"__SHAI_SECRET_1__""#), "{body}");
    assert_eq!(given.0, placeholder_set(&[1]), "{given:?}");
}

#[test]
fn a_cut_short_key_whose_start_is_a_known_value_is_still_replaced() {
    // The start of the key body is a value the scrubber knows, so it is
    // replaced first; the rest of the body must still go.
    let body = format!(
        "MIIEvQIBADANBgkqhkiG9w0BAQEF{}",
        "AASCBKcwggSjAgEAAoIB".repeat(2)
    );
    let known = &body[..20];
    let rest = &body[20..];
    let scrubber = scrubber_with(&[]);
    scrubber.remember(known);
    for text in [
        format!("{}\n{body}\nAbCdEfGh12", pem_begin("PRIVATE KEY")),
        format!("{}\r\n{body}", pem_begin("RSA PRIVATE KEY")),
        format!("{} {body}", pem_begin("PRIVATE KEY")),
        format!(
            "{{\"t\":\"{}\\n{body}\\nAbCdEfGh12\"}}",
            pem_begin("PRIVATE KEY")
        ),
    ] {
        let scrubbed = scrubber.scrub_text(&text);
        assert!(!scrubbed.contains(known), "{scrubbed}");
        assert!(!scrubbed.contains(rest), "{scrubbed}");
        assert!(!scrubbed.contains("AbCdEfGh12"), "{scrubbed}");
    }
    // A quoted marker with prose after it stays as it is, known value or not.
    let text = format!("{}\nThisIsNotAKey\nmore prose", pem_begin("PRIVATE KEY"));
    assert_eq!(scrubber.scrub_text(&text), text);
}

#[test]
fn left_out_entries_are_checked_as_decoded_strings() {
    // An entry left out by a duplicate key holds a known value after an
    // escaped character; the rest of the arguments needs no change.
    for arguments in [
        r#"{"k":"\n\u0044emoValue42","k":"x"}"#,
        r#"{"k":"\t\u0044emoValue42","k":"x"}"#,
        r#"{"k":"\"\u0044emoValue42","k":"x"}"#,
        r#"{"k":{"\n\u0044emoValue42":1},"k":"x"}"#,
        r#"{"k":["a","\r\u0044emoValue42"],"k":"x"}"#,
    ] {
        let (_scrubber, body, _given) = send_duplicate_keys(arguments, None);
        assert!(!body.contains("emoValue42"), "{arguments}: {body}");
        assert!(
            body.contains(r#""arguments":"{\"k\":\"x\"}""#),
            "{arguments}: {body}"
        );
    }
    // The same with a known value that is a plain word.
    let scrubber = scrubber_with(&[("DEMO_TOKEN", "production")]);
    for arguments in [
        r#"{"k":"\n\u0070roduction","k":"x"}"#,
        r#"{"k":"\t\u0070roduction","k":"x"}"#,
        r#"{"k":{"\n\u0070roduction":1},"k":"x"}"#,
    ] {
        let mut sent = request(vec![assistant_call(arguments)]);
        scrubber.scrub_request(&mut sent);
        let body = body_of(&sent);
        assert!(!body.contains("roduction"), "{arguments}: {body}");
        assert!(
            body.contains(r#""arguments":"{\"k\":\"x\"}""#),
            "{arguments}: {body}"
        );
    }
    // The same with a known value that holds a quote.
    let scrubber = scrubber_with(&[]);
    scrubber.remember("Quote\"Value42");
    let arguments = r#"{"k":"\u0051uote\u0022Value42","k":"x"}"#;
    let mut sent = request(vec![assistant_call(arguments)]);
    scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert!(!body.contains("Value42"), "{arguments}: {body}");
    assert!(
        body.contains(r#""arguments":"{\"k\":\"x\"}""#),
        "{arguments}: {body}"
    );
}

#[test]
fn a_left_out_key_and_its_value_are_checked_apart() {
    // Together the key and the value of the left-out entry spell a known
    // value, but neither holds it: the arguments are sent as written.
    let arguments = r#"{"DemoValue":42,"DemoValue":1}"#;
    let (_scrubber, body, _given) = send_duplicate_keys(arguments, None);
    let expected = format!(
        r#""arguments":{}"#,
        serde_json::to_string(arguments).expect("arguments serialize")
    );
    assert!(body.contains(&expected), "{body}");
}

#[test]
fn a_query_credential_that_starts_with_a_slash_is_remembered() {
    let forms = address_secret_forms("https://h.test/v1?api_key=%2FAbCd1234Xyz");
    assert!(forms.contains(&"/AbCd1234Xyz".to_string()), "{forms:?}");
    let scrubber = scrubber_with(&[]);
    scrubber.remember("/AbCd1234Xyz");
    let scrubbed = scrubber.scrub_text("the key is /AbCd1234Xyz here");
    assert!(!scrubbed.contains("AbCd1234Xyz"), "{scrubbed}");
    // A variable that names a credentials file still keeps its path.
    let scrubber = scrubber_with(&[("GOOGLE_APPLICATION_CREDENTIALS", "/home/me/creds.json")]);
    let text = "read /home/me/creds.json";
    assert_eq!(scrubber.scrub_text(text), text);
}

#[test]
fn a_placeholder_of_an_earlier_message_stays_allowed_when_a_dropped_entry_holds_it_twice() {
    // The entry that is dropped holds EarlierValue42 (placeholder 1, also
    // written by the earlier message) and a quote of that name, so it is
    // written down twice there. Taking those back must not take the earlier
    // message's own occurrence with them.
    let arguments = r#"{"k":"EarlierValue42 __SHAI_SECRET_1__","k":"y","z":"\u0046irstValue42"}"#;
    let (scrubber, body, given) = send_duplicate_keys(arguments, Some("EarlierValue42"));
    assert_sent(
        &body,
        &given,
        &[1, 2],
        &[1, 2],
        &["EarlierValue42", "FirstValue42"],
        r#"{"k":"y","z":"__SHAI_SECRET_2__"}"#,
    );
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_1__"}"#, &given);
    assert_eq!(restored, r#"{"command":"echo EarlierValue42"}"#);
}

#[test]
fn a_placeholder_from_an_earlier_message_stays_allowed_when_later_arguments_do_not_hold_it() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("EarlierValue42");
    scrubber.remember("DemoValue42");
    scrubber.remember("FirstValue42");
    scrubber.remember("SecondValue42");
    // The earlier message writes the placeholder of EarlierValue42. The later
    // arguments do not hold it, and drop an entry by colliding keys.
    let arguments = r#"{"DemoValue42":"FirstValue42","\u0044emoValue42":"SecondValue42"}"#;
    let mut sent = request(vec![
        tool_result("EarlierValue42"),
        assistant_call(arguments),
    ]);
    let given = scrubber.scrub_request(&mut sent);
    let body = body_of(&sent);
    assert_sent(
        &body,
        &given,
        &[1, 2, 3],
        &[1, 2, 3],
        &[
            "EarlierValue42",
            "DemoValue42",
            "FirstValue42",
            "SecondValue42",
        ],
        r#"{"__SHAI_SECRET_2__":"__SHAI_SECRET_3__"}"#,
    );
    assert!(
        body.contains(r#""content":"__SHAI_SECRET_1__""#),
        "the earlier message is not scrubbed: {body}"
    );
    // The placeholder of the earlier message is allowed back; that of the
    // dropped entry is not.
    let restored = scrubber.restore_arguments(r#"{"command":"echo __SHAI_SECRET_1__"}"#, &given);
    assert_eq!(restored, r#"{"command":"echo EarlierValue42"}"#);
    assert!(!given.contains("__SHAI_SECRET_4__"), "given {given:?}");
    let written = r#"{"command":"echo __SHAI_SECRET_4__"}"#;
    assert_eq!(scrubber.restore_arguments(written, &given), written);
}

#[test]
fn a_shaped_token_split_by_an_escape_around_a_known_value_is_replaced_whole_in_arguments() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("Q7RX2MZKP4");
    let github = format!(
        "gh{}_Q7RX2MZKP4Ab1{}{}",
        "p", "\\u0063", "D2eF3cD2eF3cD2eF3cD2eF3cD2eF3"
    );
    for arguments in [
        // Arguments that are not read as JSON, and arguments that are.
        r#"{"n":1e400,"k":"AKIAQ7RX2MZKP4\u0041BCDEF"}"#.to_string(),
        r#"{"n":1,"k":"AKIAQ7RX2MZKP4\u0041BCDEF"}"#.to_string(),
        r#"{"n":1e400,"k":"\u0041KIAQ7RX2MZKP4ABCDEF"}"#.to_string(),
        r#"{"n":1e400,"k":"AKIAQ7RX2MZKP4\u0041BCDEF"#.to_string(),
        format!(r#"{{"n":1e400,"k":"{github}"}}"#),
    ] {
        let mut sent = request(vec![assistant_call(&arguments)]);
        let given = scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        for piece in ["AKIA", "BCDEF", "KIA", "cD2eF3", "Q7RX"] {
            assert!(
                !scrubbed.contains(piece),
                "{arguments}: {piece} left in {scrubbed}"
            );
        }
        // The token is put back as it was, without a placeholder inside it.
        let restored = scrubber.restore_arguments(&scrubbed, &given);
        assert!(!restored.contains("__SHAI_SECRET_"), "{restored}");
        assert!(restored.contains("Q7RX2MZKP4"), "{restored}");
    }
}

#[test]
fn a_shaped_token_holding_two_known_values_after_an_earlier_placeholder_is_put_back_whole() {
    let scrubber = scrubber_with(&[]);
    scrubber.remember("Q7RX2MZK");
    scrubber.remember("P4ABCDEF");
    for arguments in [
        // The escape splits the second known value, so the first pass
        // replaces only the first one, and its placeholder comes first.
        r#"{"n":1,"k":"AKIAQ7RX2MZK\u0050\u0034ABCDEF"}"#.to_string(),
        r#"{"n":1e400,"k":"AKIAQ7RX2MZK\u0050\u0034ABCDEF"}"#.to_string(),
        // Both known values written as they are.
        r#"{"n":1,"k":"AKIAQ7RX2MZKP4ABCDEF"}"#.to_string(),
        // The order of the two known values swapped.
        r#"{"n":1,"k":"AKIAP4ABCDEF\u0051\u0037RX2MZK"}"#.to_string(),
    ] {
        let mut sent = request(vec![assistant_call(&arguments)]);
        let given = scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        for piece in ["AKIA", "Q7RX", "P4AB", "BCDEF", "MZK"] {
            assert!(
                !scrubbed.contains(piece),
                "{arguments}: {piece} left in {scrubbed}"
            );
        }
        // The token is put back as it was, without a placeholder inside it.
        let restored = scrubber.restore_arguments(&scrubbed, &given);
        assert!(
            !restored.contains("__SHAI_SECRET_"),
            "{arguments}: {restored}"
        );
        // The whole token, with both known values, is in what is put back.
        let whole = if arguments.contains("AKIAP4") {
            "AKIAP4ABCDEFQ7RX2MZK"
        } else {
            "AKIAQ7RX2MZKP4ABCDEF"
        };
        assert!(restored.contains(whole), "{arguments}: {restored}");
    }
}

#[test]
fn a_taken_back_placeholder_inside_a_shaped_token_is_not_read_as_its_value() {
    // The known value is replaced in the first pass, and the token that
    // holds it is then replaced whole, so the placeholder of the known
    // value is no longer in what is sent and is not allowed back. Another
    // entry quotes that placeholder inside a token in a well-known shape.
    // The quote is not read as the value: the token stays as it was
    // written, and the value is not put back there.
    for arguments in [
        r#"{"a":"AKIAQ7RX2MZKP4ABCDEF","j":"AKIA__SHAI_SECRET_1__ABCDEF"}"#,
        r#"{"a":"AKIAQ7RX2MZKP4ABCDEF","j":"AKIA\u005f_SHAI_SECRET_1__ABCDEF"}"#,
    ] {
        let scrubber = scrubber_with(&[]);
        scrubber.remember("Q7RX2MZKP4");
        let mut sent = request(vec![assistant_call(arguments)]);
        let given = scrubber.scrub_request(&mut sent);
        let scrubbed = sent_arguments(&sent);
        let sent_value: serde_json::Value = serde_json::from_str(&scrubbed).expect("sent parses");
        assert_eq!(
            sent_value["j"], "AKIA__SHAI_SECRET_1__ABCDEF",
            "{arguments}: {scrubbed}"
        );
        assert!(!scrubbed.contains("Q7RX"), "{arguments}: {scrubbed}");
        let restored = scrubber.restore_arguments(&scrubbed, &given);
        let restored_value: serde_json::Value =
            serde_json::from_str(&restored).expect("restored parses");
        assert_eq!(restored_value["a"], "AKIAQ7RX2MZKP4ABCDEF", "{restored}");
        assert_eq!(
            restored_value["j"], "AKIA__SHAI_SECRET_1__ABCDEF",
            "{arguments}: {restored}"
        );
    }
}
