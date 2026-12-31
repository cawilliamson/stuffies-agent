//! the provider's own http calls: model listing, headers and failures.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

mod common;

use common::MockLlm;
use sa_core::llm::{LlmError, RigProvider};
use serde_json::json;

const MODEL: &str = "wire-model";

#[tokio::test]
async fn the_model_catalog_is_read_from_the_endpoint_over_http() {
    let mock = MockLlm::start(MODEL, Vec::new()).await;
    mock.set_models_body(json!({
        "object": "list",
        "data": [
            {"id": "context-length", "object": "model", "context_length": 32_000},
            {"id": "max-model-len", "object": "model", "max_model_len": 1_000_000},
            {"id": "top-provider", "object": "model", "top_provider": {"max_input_tokens": 8_192}},
            {"id": "meta", "object": "model", "meta": {"context_length": 16_384}},
            {"id": "silent", "object": "model"}
        ]
    }));
    let provider = RigProvider::new(mock.endpoint(), "sk-catalog").expect("provider");

    let models = provider.list_models().await.expect("catalog");
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "context-length",
            "max-model-len",
            "top-provider",
            "meta",
            "silent"
        ]
    );
    let limits: Vec<Option<u64>> = models.iter().map(|model| model.context_limit).collect();
    assert_eq!(
        limits,
        vec![
            Some(32_000),
            Some(1_000_000),
            Some(8_192),
            Some(16_384),
            None
        ],
        "each advertised window shape is read, and none is invented"
    );
    for model in &models {
        assert_eq!(model.effort_levels, ["low", "medium", "high", "max"]);
        assert_eq!(model.default_effort.as_deref(), Some("high"));
    }

    let recorded = mock.recorded();
    assert_eq!(recorded.len(), 1, "one listing request");
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].path, "/v1/models");
    assert_eq!(
        recorded[0].header("authorization"),
        Some("Bearer sk-catalog"),
        "the catalog request carries the bearer token"
    );

    mock.set_models_error(500, r#"{"error":"upstream down"}"#);
    let error = provider.list_models().await.expect_err("the listing fails");
    match error {
        LlmError::Status { status, body } => {
            assert_eq!(status, 500);
            assert!(body.contains("upstream down"), "{body}");
        }
        other => panic!("expected a status error, got {other}"),
    }
}

#[tokio::test]
async fn verify_checks_the_endpoint_auth_and_lists_models() {
    let mock = MockLlm::start(MODEL, Vec::new()).await;
    let provider = RigProvider::new(mock.endpoint(), "sk-verify").expect("provider");
    let models = provider.verify().await.expect("verification");
    assert_eq!(models, vec![MODEL.to_owned()]);
    let recorded = mock.recorded();
    let request = recorded.last().expect("a request");
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/v1/models");
    assert_eq!(request.header("authorization"), Some("Bearer sk-verify"));

    mock.set_models_error(401, r#"{"error":"invalid api key"}"#);
    let error = provider.verify().await.expect_err("auth failure");
    match error {
        LlmError::Status { status, body } => {
            assert_eq!(status, 401);
            assert!(body.contains("invalid api key"), "{body}");
        }
        other => panic!("expected a status error, got {other}"),
    }
}
