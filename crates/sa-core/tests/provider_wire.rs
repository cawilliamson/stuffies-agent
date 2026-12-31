//! the provider's own http calls: model listing, effort probing, headers and failures.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

mod common;

use common::{MockLlm, MockResponse, Reply};
use sa_core::llm::{DiscoveredEfforts, LlmError, OpenAiProvider, Provider, EFFORT_CANDIDATES};
use serde_json::{json, Value};

const MODEL: &str = "wire-model";

fn profile_text(chars: usize) -> String {
    "a".repeat(chars)
}

fn response_for(effort: Option<&str>) -> MockResponse {
    let reply = |reasoning: usize, content: usize| {
        Reply::text(profile_text(content)).with_reasoning("t".repeat(reasoning))
    };
    match effort {
        None | Some("none") => reply(0, 10).into(),
        Some("minimal") => reply(5, 10).into(),
        Some("low" | "medium") => reply(40, 10).into(),
        Some("high") => reply(120, 10).into(),
        Some("xhigh") => MockResponse::Http {
            status: 400,
            body: json!({"error": {"message": "unknown reasoning effort"}}).to_string(),
        },
        Some("max") => reply(200, 10).into(),
        Some(other) => MockResponse::Http {
            status: 400,
            body: format!("unexpected effort {other}"),
        },
    }
}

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
    let provider = OpenAiProvider::new(mock.endpoint(), "sk-catalog").expect("provider");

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
        assert_eq!(model.effort_levels, [] as [String; 0]);
        assert!(model.default_effort.is_none());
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
async fn effort_probes_send_every_candidate_and_keep_the_accepted() {
    let mock = MockLlm::start_dynamic(MODEL, |_request, body| {
        response_for(body.get("reasoning_effort").and_then(Value::as_str))
    })
    .await;
    let provider = OpenAiProvider::new(mock.endpoint(), "sk-probe").expect("provider");

    let found = provider.probe_efforts(MODEL).await;
    assert_eq!(
        found,
        DiscoveredEfforts::new(
            vec![
                "none".to_owned(),
                "minimal".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "max".to_owned(),
            ],
            Some("none".to_owned())
        ),
        "every accepted level is kept in ladder order, with the unique control match as default"
    );

    let requests = mock.recorded();
    assert_eq!(
        requests.len(),
        EFFORT_CANDIDATES.len() + 1,
        "one control probe and one per ladder candidate"
    );
    let mut seen = Vec::new();
    let mut control = 0usize;
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer sk-probe"));
        let body = request.body.as_ref().expect("probe body");
        assert_eq!(body["model"], json!(MODEL));
        assert_eq!(body["max_tokens"], json!(96));
        assert_eq!(body["temperature"], json!(0.0));
        assert_ne!(
            body["stream"],
            json!(true),
            "a probe is a unary call: {body}"
        );
        assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            body["messages"][0]["content"],
            json!("Think it through, then answer: what is 17*23?")
        );
        match body.get("reasoning_effort").and_then(Value::as_str) {
            Some(effort) => seen.push(effort.to_owned()),
            None => control += 1,
        }
    }
    assert_eq!(control, 1, "exactly one probe sends no effort, the control");
    seen.sort();
    let mut expected: Vec<String> = EFFORT_CANDIDATES
        .iter()
        .map(|candidate| (*candidate).to_owned())
        .collect();
    expected.sort();
    assert_eq!(seen, expected, "every ladder candidate is probed once");
}

#[tokio::test]
async fn effort_probing_keeps_a_control_that_no_candidate_matches() {
    let mock = MockLlm::start_dynamic(MODEL, |_request, body| {
        if body.get("reasoning_effort").is_some() {
            Reply::text(profile_text(10))
                .with_reasoning("t".repeat(50))
                .into()
        } else {
            Reply::text(profile_text(10)).into()
        }
    })
    .await;
    let provider = OpenAiProvider::new(mock.endpoint(), "sk-probe").expect("provider");

    let found = provider.probe_efforts(MODEL).await;
    assert_eq!(
        found.default, None,
        "nothing behaves like the server default, so no level claims to be it"
    );
    assert_eq!(
        found.levels,
        EFFORT_CANDIDATES
            .iter()
            .map(|candidate| (*candidate).to_owned())
            .collect::<Vec<_>>(),
        "every accepted name is kept even when they behave alike"
    );
}

#[tokio::test]
async fn effort_probing_says_nothing_when_the_endpoint_cannot_answer() {
    let mock = MockLlm::start_dynamic(MODEL, |_request, _body| MockResponse::Http {
        status: 500,
        body: r#"{"error":"unavailable"}"#.to_owned(),
    })
    .await;
    let provider = OpenAiProvider::new(mock.endpoint(), "sk-probe").expect("provider");

    let found = provider.probe_efforts(MODEL).await;
    assert_eq!(
        found,
        DiscoveredEfforts::default(),
        "a failed probe invents no levels"
    );
    assert_eq!(
        mock.recorded().len(),
        EFFORT_CANDIDATES.len() + 1,
        "the probes were attempted"
    );
}
