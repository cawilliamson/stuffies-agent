//! a live check against the configured endpoint. ignored by default because it needs
//! credentials: `cargo test -p sa-core --test live -- --ignored --test-threads=1 --nocapture`.
//! one at a time: a shared endpoint throttles parallel callers, which reads as a flake.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]
#![expect(
    clippy::print_stderr,
    reason = "the binary writes its own terminal output"
)]

use rig_core::completion::message::ToolName;
use rig_core::completion::{AssistantContent, CompletionRequest, Message, ToolDefinition};
use sa_core::llm::{OpenAiProvider, Provider};
use serde_json::json;

#[tokio::test]
#[ignore = "needs OPENAI_API_TOKEN; run with --ignored"]
async fn the_provider_streams_an_answer() {
    let provider = OpenAiProvider::from_env().expect("credentials");
    let model = provider.model(&std::env::var("SA_MODEL").unwrap_or_default());
    let request =
        CompletionRequest::new(Message::user("Reply with exactly the word: hello")).max_tokens(64);
    let response = model.call(request).await.expect("completion");
    let text: String = response
        .choice
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    eprintln!("TEXT: {text:?}");
    assert!(!text.trim().is_empty(), "the model must answer");
}

#[tokio::test]
#[ignore = "needs OPENAI_API_TOKEN; run with --ignored"]
async fn a_tool_call_and_its_result_round_trip() {
    let provider = OpenAiProvider::from_env().expect("credentials");
    let model_id = std::env::var("SA_MODEL").unwrap_or_default();
    let model = provider.model(&model_id);
    let tools = vec![ToolDefinition::new(
        ToolName::new("read").expect("name"),
        "Read a file as text.",
        json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
    )];
    let ask = Message::user("Read the file Cargo.toml with the read tool, then say what it is.");

    // a model may answer directly instead of calling the tool; that is a property of the
    // model, not of this code, so the phase is retried rather than failed.
    let mut calls = Vec::new();
    for _ in 0..5 {
        let response = model
            .call(
                CompletionRequest::new(ask.clone())
                    .tools(tools.clone())
                    .max_tokens(256),
            )
            .await
            .expect("completion");
        for part in &response.choice {
            if let AssistantContent::ToolCall(call) = part {
                calls.push(call.clone());
            }
        }
        if !calls.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(!calls.is_empty(), "the model must call the tool");
    eprintln!("[call] {:?}", calls[0]);

    // the assistant turn must carry the call verbatim, and the result must name the tool.
    let call = sa_core::llm::ToolCall::new(
        calls[0].id.to_string(),
        calls[0].function.name.to_string(),
        serde_json::Value::Object(calls[0].function.arguments.clone()).to_string(),
    );
    let assistant = sa_core::llm::message::assistant_with_calls("", std::slice::from_ref(&call))
        .expect("assistant");
    let result = sa_core::llm::message::tool_result(
        &call,
        "[package]\nname = \"sa\"\nversion = \"0.1.0\"",
        &[],
    )
    .expect("result");

    let response = model
        .call(
            CompletionRequest::new(ask)
                .messages([assistant, result])
                .tools(tools)
                .max_tokens(256),
        )
        .await
        .expect("completion after tool result");
    let text: String = response
        .choice
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    eprintln!("ANSWER: {text:?}");
    assert!(
        !text.trim().is_empty(),
        "the model must answer after the tool result"
    );
}

#[tokio::test]
#[ignore = "needs OPENAI_API_TOKEN; run with --ignored"]
async fn the_catalog_is_read_from_the_endpoint() {
    let provider = OpenAiProvider::from_env().expect("credentials");
    let models = provider.list_models().await.expect("catalog");
    assert!(!models.is_empty(), "the endpoint must list a model");
    eprintln!("catalog: {models:?}");

    // the window is whatever the endpoint says, under whatever it calls the field.
    assert!(
        models[0].context_limit.is_some(),
        "the context window must be discovered, not assumed"
    );
}

#[tokio::test]
#[ignore = "needs OPENAI_API_TOKEN; run with --ignored"]
async fn the_effort_levels_are_probed_against_the_servers_own_default() {
    let provider = OpenAiProvider::from_env().expect("credentials");
    let model_id = std::env::var("SA_MODEL").unwrap_or_default();
    let found = provider.discover_efforts(&model_id).await;
    eprintln!(
        "efforts for {model_id}: levels {:?}, default {:?}",
        found.levels, found.default
    );
    assert!(
        !found.levels.is_empty(),
        "a server that publishes no list still has its levels probed"
    );
}
