//! managed provider profiles: rig's provider list, persistence, credentials and the wire.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::sync::Arc;
use std::time::Duration;

mod common;

use common::{MockLlm, Reply};
use sa_core::dispatcher::{ConnState, Dispatcher};
use sa_core::llm::{supported_providers, Provider, RigProvider};
use sa_core::manager::{Manager, ManagerConfig};
use sa_core::providers::ProviderRegistry;
use sa_core::store::Store;
use sa_paths::{AppConfig, ProviderProfile};
use sa_proto::rpc::{Id, Request};
use serde_json::{json, Value};

fn profile(id: &str, vendor: &str, format: &str) -> ProviderProfile {
    let mut profile = ProviderProfile::default();
    profile.id = id.to_owned();
    profile.vendor = vendor.to_owned();
    profile.format = format.to_owned();
    profile
}

fn registry_at(dir: &std::path::Path) -> (Arc<ProviderRegistry>, std::path::PathBuf) {
    let path = dir.join("config.json");
    let registry = Arc::new(ProviderRegistry::new(
        AppConfig::default(),
        path.clone(),
        Duration::from_secs(5),
    ));
    (registry, path)
}

#[test]
fn rig_supports_every_provider_family_in_the_chooser() {
    let supported = supported_providers();
    assert!(
        supported.len() > 10,
        "rig should list its providers: {supported:?}"
    );
    let selections: Vec<&str> = supported
        .iter()
        .map(|provider| provider.selection.as_str())
        .collect();
    for expected in ["anthropic/anthropic", "gcp.gemini/gemini", "openai/openai"] {
        assert!(
            selections.contains(&expected),
            "{expected} is missing: {selections:?}"
        );
    }
    let mut sorted = selections.clone();
    sorted.sort_unstable();
    assert_eq!(selections, sorted, "the chooser is sorted");
    let openai = supported
        .iter()
        .find(|provider| provider.selection == "openai/openai")
        .expect("openai");
    assert!(openai.requires_credential);
    assert_eq!(openai.default_base_url, "https://api.openai.com/v1");
    let anthropic = supported
        .iter()
        .find(|provider| provider.selection == "anthropic/anthropic")
        .expect("anthropic");
    assert_eq!(anthropic.default_base_url, "https://api.anthropic.com");
    assert_ne!(anthropic.default_anthropic_version, "");
    let azure = supported
        .iter()
        .find(|provider| provider.selection == "azure.openai/openai")
        .expect("azure");
    assert_ne!(azure.default_api_version, "");
}

#[test]
fn a_profile_is_saved_persisted_and_activated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (registry, path) = registry_at(dir.path());
    let mut custom = profile("clankers", "openai", "openai");
    custom.model = "clankers-model".to_owned();
    custom.base_url = "http://127.0.0.1:9/v1".to_owned();
    custom.api_key = "sk-test".to_owned();
    custom.models = vec!["clankers-fast".to_owned(), "clankers-second".to_owned()];
    custom.route = "chat".to_owned();

    let saved = registry.save(custom.clone()).expect("save");
    assert_eq!(saved.profiles.len(), 2);
    assert_eq!(saved.profiles[0].id, "clankers", "profiles stay sorted");
    assert_eq!(saved.profiles[1].id, "default");
    let on_disk: AppConfig = AppConfig::load_from(&path).expect("load");
    assert_eq!(on_disk.profile("clankers"), Some(&custom));
    assert!(
        saved.profiles[0].has_api_key,
        "the view says a key is configured"
    );
    let wire = serde_json::to_string(&saved).expect("view json");
    assert!(
        !wire.contains("sk-test"),
        "provider.list never sends the api key back: {wire}"
    );
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode, 0o600, "the config file is private");

    let mut edit = custom;
    edit.model = "clankers-model-2".to_owned();
    edit.api_key.clear();
    let edited = registry.save(edit).expect("save without retyping the key");
    assert!(
        edited.profiles[0].has_api_key,
        "a blank api key on an existing profile keeps the stored key"
    );
    let on_disk: AppConfig = AppConfig::load_from(&path).expect("load");
    let kept = on_disk.profile("clankers").expect("clankers");
    assert_eq!(kept.api_key, "sk-test");
    assert_eq!(kept.model, "clankers-model-2");

    let activated = registry.activate("clankers").expect("activate");
    assert_eq!(activated.active, "clankers");
    assert!(activated.error.is_none(), "{activated:?}");
    let models = registry.models().lock().expect("models").clone();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(
        ids,
        ["clankers-model-2", "clankers-fast", "clankers-second"]
    );
    assert_eq!(
        models.first().and_then(|model| model.context_limit),
        Some(32_768),
        "an unknown model falls back to the profile's context limit"
    );
    let mut verify_form = profile("clankers", "openai", "openai");
    verify_form.base_url = "http://127.0.0.1:9/v1".to_owned();
    let prepared = registry
        .prepare_profile(verify_form)
        .expect("a blank key takes the stored key");
    assert_eq!(prepared.api_key, "sk-test");

    let refused = registry
        .delete("clankers")
        .expect_err("active delete is refused");
    assert!(refused.to_string().contains("active"), "{refused}");
    registry.activate("default").expect("activate default");
    let deleted = registry.delete("clankers").expect("delete");
    assert_eq!(deleted.profiles.len(), 1);
    assert!(deleted
        .profiles
        .iter()
        .all(|profile| profile.id != "clankers"));
    let on_disk: AppConfig = AppConfig::load_from(&path).expect("load");
    assert!(on_disk.profile("clankers").is_none());
}

#[test]
fn an_invalid_profile_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (registry, path) = registry_at(dir.path());
    let mut bad_name = profile("bad name", "openai", "openai");
    bad_name.id = "bad name".to_owned();
    let err = registry.save(bad_name).expect_err("bad name refused");
    assert!(err.to_string().contains("provider name"), "{err}");
    let bad_vendor = profile("nope", "not-a-provider", "openai");
    let err = registry.save(bad_vendor).expect_err("bad vendor refused");
    assert!(err.to_string().contains("not-a-provider"), "{err}");
    let mut bad_url = profile("url", "openai", "openai");
    bad_url.base_url = "ftp://example.com".to_owned();
    let err = registry.save(bad_url).expect_err("bad url refused");
    assert!(err.to_string().contains("http"), "{err}");
    let mut bad_route = profile("route", "openai", "openai");
    bad_route.route = "telepathy".to_owned();
    let err = registry.save(bad_route).expect_err("bad route refused");
    assert!(err.to_string().contains("route"), "{err}");
    assert!(AppConfig::load_from(&path)
        .expect("load")
        .profile("nope")
        .is_none());
}

#[test]
fn a_missing_credential_fails_model_calls_without_stopping_the_manager() {
    let dir = tempfile::tempdir().expect("tempdir");
    let custom = profile("missing", "openai", "openai");
    let mut app = AppConfig::default();
    app.providers.active = "missing".to_owned();
    app.providers.profiles = vec![custom];
    let registry =
        ProviderRegistry::new(app, dir.path().join("config.json"), Duration::from_secs(5));
    let view = registry.view();
    assert!(
        view.error
            .as_deref()
            .is_some_and(|error| error.contains("no api key")),
        "the manager names the missing credential: {view:?}"
    );
    let err = registry
        .model("m")
        .expect_err("no model without a credential");
    assert!(err.to_string().contains("no api key"), "{err}");

    let mut valid = profile("openai", "openai", "openai");
    valid.api_key = "sk-present".to_owned();
    let provider = RigProvider::from_profile(&valid, Duration::from_secs(5))
        .expect("a configured key builds the provider");
    assert!(provider.model("gpt").is_ok(), "the provider yields a model");
}

fn call(
    dispatcher: &Dispatcher,
    conn: &mut ConnState,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let request = Request::new(Id::Number(id), method, Some(params));
    let response = dispatcher.handle(conn, request).expect("response");
    serde_json::to_value(response).expect("frame")
}

#[test]
fn the_provider_wire_manages_profiles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (registry, path) = registry_at(dir.path());
    let store = Store::open(&dir.path().join("sa.db")).expect("store");
    let manager = Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new(
                "test-host".to_owned(),
                Arc::clone(&registry) as Arc<dyn Provider>,
            )
            .with_providers(Arc::clone(&registry))
            .with_projects_dir(dir.path().join("projects"))
            .with_context_dir(dir.path().join("context")),
        ),
    ));
    let dispatcher = Dispatcher::new(manager);
    let mut conn = ConnState::new(1);
    let hello = call(
        &dispatcher,
        &mut conn,
        1,
        "hello",
        json!({"protocol": 1, "client": "spec", "client_version": "0"}),
    );
    assert!(hello["error"].is_null(), "{hello}");

    let listed = call(&dispatcher, &mut conn, 2, "provider.list", json!({}));
    assert!(listed["error"].is_null(), "{listed}");
    assert_eq!(listed["result"]["active"], "default");
    assert!(listed["result"]["supported"]
        .as_array()
        .is_some_and(|rows| rows.len() > 10));
    assert_eq!(listed["result"]["config_path"], path.display().to_string());

    let saved = call(
        &dispatcher,
        &mut conn,
        3,
        "provider.save",
        json!({"profile": {
            "id": "second",
            "vendor": "anthropic",
            "format": "anthropic",
            "model": "claude",
            "api_key": "sk-ant-test",
        }}),
    );
    assert!(saved["error"].is_null(), "{saved}");
    let ids: Vec<&str> = saved["result"]["profiles"]
        .as_array()
        .expect("profiles")
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, ["default", "second"]);
    assert!(
        !saved.to_string().contains("sk-ant-test"),
        "provider.list does not leak the key: {saved}"
    );
    assert_eq!(saved["result"]["profiles"][1]["has_api_key"], json!(true));

    let activated = call(
        &dispatcher,
        &mut conn,
        4,
        "provider.activate",
        json!({"id": "second"}),
    );
    assert!(activated["error"].is_null(), "{activated}");
    assert_eq!(activated["result"]["active"], "second");

    let deleted = call(
        &dispatcher,
        &mut conn,
        5,
        "provider.delete",
        json!({"id": "default"}),
    );
    assert!(deleted["error"].is_null(), "{deleted}");
    let bad = call(
        &dispatcher,
        &mut conn,
        6,
        "provider.delete",
        json!({"id": "absent"}),
    );
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
}

#[tokio::test]
async fn a_verification_job_checks_a_profile_without_saving_it() {
    let model = "clankers-model";
    let mock = MockLlm::start_dynamic(model, |_request, _body| Reply::text("ok").into()).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.json");
    let mut app = AppConfig::default();
    app.providers.active = "clankers".to_owned();
    app.providers.profiles = vec![{
        let mut profile = profile("clankers", "openai", "openai");
        profile.base_url = mock.endpoint().to_owned();
        profile.api_key = "sk-verify".to_owned();
        profile.model = model.to_owned();
        profile
    }];
    let registry = Arc::new(ProviderRegistry::new(
        app,
        path.clone(),
        Duration::from_secs(5),
    ));
    let store = Store::open(&dir.path().join("sa.db")).expect("store");
    let manager = Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new(
                "test-host".to_owned(),
                Arc::clone(&registry) as Arc<dyn Provider>,
            )
            .with_providers(Arc::clone(&registry)),
        ),
    ));
    let (conn, mut rx) = manager.register_connection().expect("connection");
    let mut probe = profile("probe", "openai", "openai");
    probe.base_url = mock.endpoint().to_owned();
    probe.api_key = "sk-verify".to_owned();
    probe.models = vec!["manual-model".to_owned()];
    let job = manager
        .start_verify_provider(conn, probe)
        .expect("job started");
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("notification in time")
        .expect("notification");
    assert_eq!(frame["method"], "provider.verify.done", "{frame}");
    assert_eq!(frame["params"]["job_id"], job);
    assert_eq!(frame["params"]["models"], json!([model]));
    assert!(frame["params"]["latency_ms"].is_u64());
    assert!(
        !path.exists(),
        "verification never writes the managed config"
    );
    assert_eq!(manager.provider_list().expect("list").profiles.len(), 1);
}
