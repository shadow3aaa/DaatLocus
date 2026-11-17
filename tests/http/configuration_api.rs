//! Configuration HTTP contracts.
use crate::support::Fixture;
use daat_locus::config::ProviderConfig;
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;

async fn ok_json(request: reqwest::RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

#[tokio::test]
async fn model_native_search_switch_roundtrips_through_owner_configuration() {
    let fixture = Fixture::new().await;
    let mut config = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await;
    assert!(config["models"][0]["native_web_search"].is_null());
    let original = config["models"][0]["model_id"].clone();
    for setting in [false, true] {
        config["models"][0]["native_web_search"] = json!(setting);
        assert_eq!(
            fixture
                .owner(reqwest::Method::PUT, "/v1/config")
                .json(&config)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        config = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await;
        assert_eq!(config["models"][0]["native_web_search"], setting);
        assert_eq!(config["models"][0]["model_id"], original);
        assert_eq!(
            fixture
                .system
                .config()
                .models
                .values()
                .next()
                .unwrap()
                .native_web_search,
            Some(setting)
        );
    }
}

#[tokio::test]
async fn configuration_versions_confirm_exact_credentials_and_fence_concurrent_edits() {
    let fixture = Fixture::new().await;
    let original = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await;
    let mut config = original.clone();
    assert_eq!(config["providers"][0]["api_key"], Value::Null);
    assert_eq!(config["providers"][0]["credential_name"], "mock");
    assert!(!config.to_string().contains("fixture-secret-key"));
    config["providers"][0]["name"] = json!("New Provider");
    config["models"][0]["provider_name"] = json!("New Provider");
    let preview = ok_json(
        fixture
            .owner(reqwest::Method::POST, "/v1/config/preview")
            .json(&config),
    )
    .await;
    assert_eq!(preview["provider_names"], json!(["New-Provider"]));
    assert!(fixture.system.config().providers.contains_key("mock"));
    config = ok_json(
        fixture
            .owner(reqwest::Method::PUT, "/v1/config")
            .json(&config),
    )
    .await;
    assert_eq!(config["revision"], preview["candidate_revision"]);
    assert_eq!(config["providers"][0]["credential_name"], "New-Provider");
    assert_eq!(config["providers"][0]["credential_configured"], true);
    assert!(!config.to_string().contains("fixture-secret-key"));
    for path in ["/v1/config", "/v1/config/preview"] {
        let method = if path.ends_with("preview") {
            reqwest::Method::POST
        } else {
            reqwest::Method::PUT
        };
        assert_eq!(
            fixture
                .owner(method, path)
                .json(&original)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
    }
    let redacted = config["providers"].clone();
    let previous = config["revision"].clone();
    config["providers"][0]["api_key"] = json!("replacement-secret");
    let preview = ok_json(
        fixture
            .owner(reqwest::Method::POST, "/v1/config/preview")
            .json(&config),
    )
    .await;
    config = ok_json(
        fixture
            .owner(reqwest::Method::PUT, "/v1/config")
            .json(&config),
    )
    .await;
    assert_eq!(config["providers"], redacted);
    assert_ne!(config["revision"], previous);
    assert_eq!(config["revision"], preview["candidate_revision"]);
    let mut competing = config.clone();
    config["models"][0]["capabilities"] = json!("first candidate");
    competing["models"][0]["capabilities"] = json!("second candidate");
    let (a, b) = tokio::join!(
        fixture
            .owner(reqwest::Method::PUT, "/v1/config")
            .json(&config)
            .send(),
        fixture
            .owner(reqwest::Method::PUT, "/v1/config")
            .json(&competing)
            .send()
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(matches!(
        (a.status(), b.status()),
        (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
    ));
    let winner = if a.status() == StatusCode::OK {
        "first candidate"
    } else {
        "second candidate"
    };
    let current = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await;
    assert_eq!(current["models"][0]["capabilities"], winner);
    match &fixture.system.config().providers["New-Provider"] {
        ProviderConfig::OpenaiCompatible { api_key, .. } => {
            assert_eq!(api_key, "replacement-secret")
        }
        _ => panic!("provider kind changed"),
    }
}

#[tokio::test]
async fn actor_usage_requires_owner_and_starts_with_no_input_tokens() {
    let fixture = Fixture::new().await;
    let usage = fixture
        .owner(reqwest::Method::GET, "/v1/actors/root/usage")
        .send()
        .await
        .unwrap();
    assert_eq!(usage.status(), StatusCode::OK);
    let initial: Value = usage.json().await.unwrap();
    assert_eq!(initial["total_token_usage"]["input_tokens"], 0);
    assert_eq!(initial["models"], json!([]));
    let mut actor = fixture.system.actor("root").unwrap();
    actor
        .context
        .usage
        .append_last_usage(daat_locus::core::TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 120,
            ..Default::default()
        });
    actor
        .context
        .model_usage
        .push(daat_locus::actors::ModelUsage {
            model: "former-model".into(),
            provider: "former-provider".into(),
            model_id: "original-v1".into(),
            usage: actor.context.usage.clone(),
        });
    fixture.system.store().save_actor(&actor).unwrap();
    let recorded = ok_json(fixture.owner(reqwest::Method::GET, "/v1/actors/root/usage")).await;
    assert_eq!(recorded["models"][0]["model"], "former-model");
    assert_eq!(recorded["models"][0]["provider"], "former-provider");
    assert_eq!(recorded["models"][0]["model_id"], "original-v1");
    assert_eq!(
        recorded["models"][0]["total_token_usage"]["total_tokens"],
        120
    );
    assert_eq!(
        fixture
            .client
            .get(format!("{}/v1/actors/root/usage", fixture.url))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn configured_model_discovery_uses_private_credentials_only_at_the_bound_endpoint() {
    let fixture = Fixture::new().await;
    let contacted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = contacted.clone();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let fake_provider = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let seen = seen.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret-key");
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(json!({"data":[{"id":"local-discovered-model"}]}))
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, fake_provider).await.unwrap();
    });
    let mut config = fixture.system.config();
    config.providers.insert(
        "mock".into(),
        ProviderConfig::OpenaiCompatible {
            base_url: endpoint.clone(),
            api_key: "fixture-secret-key".into(),
        },
    );
    fixture.system.update_config(config).await.unwrap();
    let response = fixture.owner(reqwest::Method::POST, "/v1/config/models/discover")
        .json(&json!({"provider":{"kind":"openai_compatible", "name":"mock", "base_url":endpoint, "api_key":null}}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("local-discovered-model") && !text.contains("fixture-secret-key"));
    assert_eq!(contacted.load(std::sync::atomic::Ordering::SeqCst), 1);
    let response = fixture.owner(reqwest::Method::POST, "/v1/config/models/discover")
        .json(&json!({"provider":{"kind":"openai_compatible", "name":"mock", "base_url":format!("{endpoint}/changed"), "api_key":null}}))
        .send().await.unwrap();
    assert!(!response.status().is_success());
    assert_eq!(contacted.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn composer_model_preferences_preserve_device_scopes_and_reject_permission_settings() {
    let fixture = Fixture::new().await;
    let actor = fixture.child("preference-project").await;
    let mut config = fixture.system.config();
    config
        .models
        .insert("alternate".into(), config.models["mock"].clone());
    fixture.system.update_config(config).await.unwrap();
    let base = std::env::current_dir().unwrap().join("target");
    std::fs::create_dir_all(&base).unwrap();
    let extra = tempfile::Builder::new()
        .prefix("preference-scope-")
        .tempdir_in(base)
        .unwrap();
    let mut application = fixture.approval(&actor).await;
    application.id = uuid::Uuid::new_v4().to_string();
    application.call.id = uuid::Uuid::new_v4().to_string();
    application.requested = daat_locus::sandbox::SandboxScopeRequest {
        readable_roots: vec![extra.path().to_owned()],
        writable_roots: vec![],
    };
    application.scopes =
        vec![daat_locus::sandbox::SandboxScope::filesystem(extra.path(), false).unwrap()];
    let application = fixture.system.store().create_approval(application).unwrap();
    fixture
        .system
        .store()
        .resolve_approval(
            &application.id,
            daat_locus::actors::ApprovalDecision::Approved,
            "fixture scope",
        )
        .unwrap();
    let scopes = fixture.system.store().sandbox_scopes().unwrap();
    let endpoint = "/v1/actors/core";
    let response = fixture
        .owner(reqwest::Method::PATCH, endpoint)
        .json(&json!({"model":"alternate"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fixture
            .system
            .actor("core")
            .unwrap()
            .config
            .model
            .as_deref(),
        Some("alternate")
    );
    assert_eq!(fixture.system.store().sandbox_scopes().unwrap(), scopes);
    let response = fixture
        .owner(reqwest::Method::PATCH, endpoint)
        .json(&json!({"model":null}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fixture.system.actor("core").unwrap().config.model, None);
    assert_eq!(fixture.system.actor(&actor).unwrap().config.model, None);
    for patch in [
        json!({}),
        json!({"permissions":{"writable_roots":["C:/"]}}),
        json!({"approval_mode":"none"}),
        json!({"approval_mode":null}),
        json!({"model":42}),
    ] {
        assert_eq!(
            fixture
                .owner(reqwest::Method::PATCH, endpoint)
                .json(&patch)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(fixture.system.store().sandbox_scopes().unwrap(), scopes);
}

#[tokio::test]
async fn removing_a_model_resets_old_actor_preferences_and_persists_in_the_service_profile() {
    let fixture = Fixture::new().await;
    let mut current = fixture.system.config();
    current
        .models
        .insert("specialized".into(), current.models["mock"].clone());
    fixture.system.update_config(current).await.unwrap();
    let actor = fixture.child("specialized-project").await;
    let mut config = fixture.system.actor(&actor).unwrap().config;
    config.model = Some("specialized".into());
    fixture.system.update_owned(&actor, config).await.unwrap();
    let scopes = fixture.system.store().sandbox_scopes().unwrap();
    let response = fixture.owner(reqwest::Method::PUT, "/v1/config").json(&json!({
        "revision": ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await["revision"],
        "providers": [{"kind": "openai_compatible", "name": "mock", "api_key": "fixture-secret-key", "base_url": "http://model.invalid/v1"}],
        "models": [{"name": "mock", "provider_name": "mock", "model_id": "mock"}],
        "main_model": "mock", "approval_model": null,
    })).send().await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    assert!(!fixture.system.config().models.contains_key("specialized"));
    assert_eq!(
        fixture
            .system
            .actor(&actor)
            .unwrap()
            .config
            .model
            .as_deref(),
        None
    );
    assert_eq!(fixture.system.store().sandbox_scopes().unwrap(), scopes);
    let directory = fixture
        .system
        .infrastructure_dir()
        .parent()
        .unwrap()
        .join("config");
    let saved: daat_locus::config::Config =
        toml::from_str(&std::fs::read_to_string(directory.join("config.toml")).unwrap()).unwrap();
    assert_eq!(saved.main_model, "mock");
    assert!(!saved.models.contains_key("specialized"));
    assert_eq!(
        std::fs::read(directory.join("config.toml")).unwrap(),
        std::fs::read(directory.join("config.toml.bak")).unwrap()
    );
}

#[tokio::test]
async fn the_last_provider_can_be_removed_without_deleting_actors_or_queued_inputs() {
    let fixture = Fixture::new().await;
    let actor = fixture.child("kept-project").await;
    let mut preference = fixture.system.actor(&actor).unwrap().config;
    preference.model = Some("mock".into());
    fixture
        .system
        .update_owned(&actor, preference)
        .await
        .unwrap();
    let queued = fixture.delegate(&actor, "Keep this input");
    let mut request = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config")).await;
    // A caller can remove the provider alone; the backend cascades its old models.
    request["providers"] = json!([]);
    let response = fixture
        .owner(reqwest::Method::PUT, "/v1/config")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    assert!(fixture.system.config().models.is_empty());
    assert!(fixture.system.config().main_model.is_empty());
    assert!(fixture.system.actor(&actor).unwrap().config.model.is_none());
    assert_eq!(
        fixture.system.store().message(&queued.id).unwrap().status,
        daat_locus::actors::MessageStatus::Queued
    );
    assert_eq!(
        fixture.system.actor(&actor).unwrap().config.name,
        "kept-project"
    );
    let readiness = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config/readiness")).await;
    assert_eq!(readiness["ready"], false);
    let record = fixture
        .stage
        .host
        .configurations
        .current()
        .unwrap()
        .unwrap();
    assert!(
        daat_locus::accounts::configuration::ConfigurationStore::candidate(
            &fixture.stage.host,
            &record
        )
        .unwrap()
        .models
        .is_empty()
    );
    fixture.system.shutdown().await;
}

#[tokio::test]
async fn readiness_reads_effective_service_configuration_without_global_file_repairs() {
    let ready = Fixture::new().await;
    let empty = Fixture::with_config(Default::default()).await;
    for (fixture, expected) in [(&ready, true), (&empty, false)] {
        let report = ok_json(fixture.owner(reqwest::Method::GET, "/v1/config/readiness")).await;
        assert_eq!(report["ready"], expected);
        assert_eq!(report["recovered"], false);
    }
    empty
        .system
        .update_config(ready.system.config())
        .await
        .unwrap();
    let report = ok_json(empty.owner(reqwest::Method::GET, "/v1/config/readiness")).await;
    assert_eq!(report["ready"], true);
    ready.system.shutdown().await;
    empty.system.shutdown().await;
}
