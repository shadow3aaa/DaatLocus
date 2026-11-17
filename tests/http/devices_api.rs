//! Devices HTTP contracts.
use crate::support::Fixture;
use crate::support::fixture_enrollment;
use daat_locus::actors::ApprovalDecision;
use daat_locus::config::Config;
use daat_locus::config::ProviderConfig;
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;

fn join_account(source: &Fixture, target: &Fixture, can_enroll: bool) {
    let request = target.stage.host.initialize(false).unwrap();
    target
        .stage
        .host
        .join(
            fixture_enrollment(&source.stage.host, &request, can_enroll, Default::default())
                .unwrap(),
            &source.stage.host.account_id().unwrap(),
        )
        .unwrap();
    daat_locus::stage::ledger::StageLedger::attach(target.system.store(), target.stage.host.local)
        .import_peer(
            source.stage.host.enrollment().unwrap(),
            Default::default(),
            chrono::Utc::now().timestamp_millis(),
        )
        .unwrap();
}

async fn start_relay(relay: &crate::support::relay::Relay, fixtures: [&Fixture; 2]) {
    for fixture in fixtures {
        let mut settings = fixture.stage.host.settings();
        settings.mode = daat_locus::stage::host::Connectivity::Relay;
        settings.relay_origin = Some(relay.endpoint.clone());
        fixture.stage.host.save_settings(settings).unwrap();
        fixture.stage.start().await.unwrap();
    }
}

async fn wait_for_account_configuration(
    source: &Fixture,
    target: &Fixture,
    phase: &str,
    ready: impl Fn(&Config) -> bool,
) {
    let expected_revision = source
        .stage
        .host
        .configurations
        .revision(&source.stage.host)
        .expect("source configuration revision must be readable")
        .expect("source must publish its configuration before waiting for synchronization");
    let started = std::time::Instant::now();
    // This checks convergence, not a five-second performance contract. Dialing
    // still leaves reset negotiation and durable configuration import pending.
    let synchronized = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if ready(&target.system.config())
                && target
                    .stage
                    .host
                    .configurations
                    .revision(&target.stage.host)
                    .expect("target configuration revision must be readable")
                    .as_ref()
                    == Some(&expected_revision)
                && target.auth.current().unwrap().is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        synchronized.is_ok(),
        "account configuration did not converge during {phase} after {:?}; \
         expected_revision={expected_revision:?}; target_revision={:?}; \
         target_models={:?}; source_credentials_present={:?}; target_credentials_present={:?}; \
         source_link={:?}; source_error={:?}; target_link={:?}; target_error={:?}",
        started.elapsed(),
        target
            .stage
            .host
            .configurations
            .revision(&target.stage.host),
        target.system.config().models.keys().collect::<Vec<_>>(),
        source.auth.current().map(|record| record.is_some()),
        target.auth.current().map(|record| record.is_some()),
        source.stage.state(target.stage.host.local),
        source.stage.last_error(target.stage.host.local),
        target.stage.state(source.stage.host.local),
        target.stage.last_error(source.stage.host.local),
    );
}

// Match the service runtime so one device's synchronous storage does not stall
// both devices' transport and heartbeat tasks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oauth_credentials_sync_privately_and_follow_token_rotation() {
    use daat_locus::providers::{
        CodexOAuthTokens, OpenCodeOAuthTokens, write_codex_oauth_tokens,
        write_opencode_oauth_tokens,
    };
    let source = Fixture::new().await;
    let target = Fixture::with_config_and_account(Config::default(), false).await;
    let codex_path = source._temp.path().join("source-codex.json");
    let opencode_path = source._temp.path().join("source-console.json");
    let codex = CodexOAuthTokens {
        id_token: "fixture-id".into(),
        access_token: "fixture-codex-access".into(),
        refresh_token: "fixture-codex-refresh".into(),
        account_id: Some("fixture-account".into()),
        last_refresh_at_ms: 1,
    };
    let mut console = OpenCodeOAuthTokens {
        access_token: "fixture-console-access".into(),
        refresh_token: "fixture-console-refresh".into(),
        expires_at_ms: 4_102_444_800_000,
        server: Some("https://fixture.invalid".into()),
        org_id: Some("fixture-org".into()),
    };
    write_codex_oauth_tokens(&codex_path, &codex).await.unwrap();
    write_opencode_oauth_tokens(&opencode_path, &console)
        .await
        .unwrap();
    let mut config = source.system.config();
    config.providers.insert(
        "codex".into(),
        ProviderConfig::Codex {
            api_key: None,
            base_url: None,
            auth_file: codex_path.to_string_lossy().into_owned(),
        },
    );
    config.providers.insert(
        "github".into(),
        ProviderConfig::GithubCopilot {
            github_token: "fixture-github-oauth".into(),
        },
    );
    for (name, kind) in [
        ("console", "open-code-console-oauth"),
        ("go", "open-code-go-oauth"),
    ] {
        config.providers.insert(
            name.into(),
            serde_json::from_value(json!({"type":kind,"auth_file":opencode_path})).unwrap(),
        );
    }
    source.system.update_config(config).await.unwrap();
    join_account(&source, &target, true);
    let relay = crate::support::relay::Relay::new().await;
    for fixture in [&source, &target] {
        let mut settings = fixture.stage.host.settings();
        settings.mode = daat_locus::stage::host::Connectivity::Relay;
        settings.relay_origin = Some(relay.endpoint.clone());
        fixture.stage.reconfigure(settings).await.unwrap();
    }
    wait_for_account_configuration(&source, &target, "OAuth import", |config| {
        config.providers.contains_key("go")
    })
    .await;
    target.login_cookie().await;
    let imported = target.system.config();
    assert!(
        matches!(&imported.providers["github"],ProviderConfig::GithubCopilot {github_token} if github_token == "fixture-github-oauth")
    );
    let path = |provider: &ProviderConfig| match provider {
        ProviderConfig::Codex { auth_file, .. }
        | ProviderConfig::OpenCodeConsoleOauth { auth_file, .. }
        | ProviderConfig::OpenCodeGoOauth { auth_file, .. } => std::path::PathBuf::from(auth_file),
        _ => panic!("OAuth provider"),
    };
    let target_codex = path(&imported.providers["codex"]);
    let target_console = path(&imported.providers["console"]);
    assert!(
        target_codex
            .canonicalize()
            .unwrap()
            .starts_with(target._temp.path().canonicalize().unwrap())
    );
    assert!(
        target_console
            .canonicalize()
            .unwrap()
            .starts_with(target._temp.path().canonicalize().unwrap())
    );
    assert_eq!(target_console, path(&imported.providers["go"]));
    assert_eq!(
        serde_json::from_slice::<CodexOAuthTokens>(&std::fs::read(&target_codex).unwrap()).unwrap(),
        codex
    );
    assert_eq!(
        serde_json::from_slice::<OpenCodeOAuthTokens>(&std::fs::read(&target_console).unwrap())
            .unwrap(),
        console
    );
    assert!(daat_locus::config_setup::readiness_for_config(&imported).is_complete());
    let record = source.stage.host.configurations.current().unwrap().unwrap();
    assert!(!format!("{record:?}").contains("fixture-console-access"));
    use base64::Engine;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&record.proof.payload)
        .unwrap();
    let payload = String::from_utf8(payload).unwrap();
    assert!(!payload.contains("source-console.json"));
    assert!(!payload.contains("source-codex.json"));
    let revision = source
        .stage
        .host
        .configurations
        .revision(&source.stage.host)
        .unwrap();
    console.access_token = "rotated-console-access".into();
    console.refresh_token = "rotated-console-refresh".into();
    write_opencode_oauth_tokens(&opencode_path, &console)
        .await
        .unwrap();
    crate::support::relay::wait(|| {
        source
            .stage
            .host
            .configurations
            .revision(&source.stage.host)
            .unwrap()
            != revision
    })
    .await
    .unwrap();
    wait_for_account_configuration(&source, &target, "OAuth token rotation", |_| true).await;
    crate::support::relay::wait(|| {
        std::fs::read(&target_console)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<OpenCodeOAuthTokens>(&bytes).ok())
            .is_some_and(|tokens| tokens == console)
    })
    .await
    .unwrap();
    let response: Value = target
        .owner(reqwest::Method::GET, "/v1/config")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!response.to_string().contains("rotated-console-access"));
    let saved = target
        .owner(reqwest::Method::PUT, "/v1/config")
        .json(&response)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(
        path(&target.system.config().providers["console"]),
        target_console
    );
    source.stage.stop().await;
    target.stage.stop().await;
    let saved = target.stage.host.configurations.current().unwrap().unwrap();
    std::fs::remove_file(&target_console).unwrap();
    target
        .stage
        .host
        .configurations
        .restore(&target.stage.host, &saved)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<OpenCodeOAuthTokens>(&std::fs::read(&target_console).unwrap())
            .unwrap(),
        console
    );
    source.system.shutdown().await;
    target.system.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_model_definitions_sync_privately_without_replacing_device_preferences() {
    let relay = crate::support::relay::Relay::new().await;
    let a = Fixture::new().await;
    let mut local = Config::default();
    local.daemon.port = 45990;
    let b = Fixture::with_config_and_account(local, false).await;
    join_account(&a, &b, true);
    start_relay(&relay, [&a, &b]).await;
    crate::support::relay::wait(|| b.stage.handle(a.stage.host.local).is_ok())
        .await
        .unwrap();
    wait_for_account_configuration(&a, &b, "initial model and credential import", |config| {
        config.models.contains_key("mock")
    })
    .await;
    b.login_cookie().await;
    let readiness: Value = b
        .owner(reqwest::Method::GET, "/v1/config/readiness")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        readiness["ready"], true,
        "synced configuration must immediately drive readiness"
    );
    let revision = b
        .stage
        .host
        .configurations
        .revision(&b.stage.host)
        .unwrap()
        .unwrap();
    assert_eq!(b.system.config().daemon.port, 45990);
    let mut next = a.system.config();
    let model = next.models["mock"].clone();
    next.models.insert("account-model".into(), model);
    if let ProviderConfig::OpenaiCompatible { api_key, .. } =
        next.providers.get_mut("mock").unwrap()
    {
        *api_key = "synchronized-private-key".into();
    }
    let persistent = next.clone();
    let host = a.stage.host.clone();
    a.system
        .update_config_with(next, async move {
            host.configurations.publish(&host, &persistent)?;
            Ok(())
        })
        .await
        .unwrap();
    wait_for_account_configuration(&a, &b, "model addition", |config| {
        config.models.contains_key("account-model")
    })
    .await;
    assert_eq!(b.system.config().daemon.port, 45990);
    assert!(
        matches!(&b.system.config().providers["mock"],ProviderConfig::OpenaiCompatible {api_key,..} if api_key=="synchronized-private-key")
    );
    let next_revision = b
        .stage
        .host
        .configurations
        .revision(&b.stage.host)
        .unwrap()
        .unwrap();
    assert_ne!(
        revision, next_revision,
        "a new synced model must trigger client model refresh even while readiness remains true"
    );
    assert!(!next_revision.contains("synchronized-private-key"));
    let config: Value = b
        .owner(reqwest::Method::GET, "/v1/config")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        config["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["name"] == "account-model")
    );
    let record = a.stage.host.configurations.current().unwrap().unwrap();
    assert!(!format!("{record:?}").contains("synchronized-private-key"));
    let foreign = Fixture::new().await;
    assert!(
        foreign
            .stage
            .host
            .configurations
            .needs_import(&foreign.stage.host, &record)
            .is_err()
    );
    let child = b.child("kept-after-provider-removal").await;
    let mut preference = b.system.actor(&child).unwrap().config;
    preference.model = Some("account-model".into());
    b.system.update_owned(&child, preference).await.unwrap();
    let mut empty = a.system.config();
    empty.providers.clear();
    empty.models.clear();
    empty.main_model.clear();
    empty.approval_model = None;
    let persistent = empty.clone();
    let host = a.stage.host.clone();
    a.system
        .update_config_with(empty, async move {
            host.configurations.publish(&host, &persistent)?;
            Ok(())
        })
        .await
        .unwrap();
    wait_for_account_configuration(&a, &b, "last provider removal", |config| {
        config.models.is_empty()
    })
    .await;
    assert_eq!(b.system.config().daemon.port, 45990);
    assert!(b.system.actor(&child).unwrap().config.model.is_none());
    assert!(b.system.config().validate().is_err());
    a.stage.stop().await;
    b.stage.stop().await;
    a.system.shutdown().await;
    b.system.shutdown().await;
    foreign.system.shutdown().await;
}

#[tokio::test]
async fn a_paired_device_without_enrollment_authority_cannot_import_login_credentials() {
    let relay = crate::support::relay::Relay::new().await;
    use daat_locus::stage::protocol::Body;
    let a = Fixture::new().await;
    let b = Fixture::with_config_and_account(a.system.config(), false).await;
    join_account(&a, &b, false);
    start_relay(&relay, [&a, &b]).await;
    crate::support::relay::wait(|| b.stage.handle(a.stage.host.local).is_ok())
        .await
        .unwrap();
    let peer = b.stage.handle(a.stage.host.local).unwrap();
    let denied = peer
        .rpc(Body::AccountConfigurationQuery {
            known_binding: None,
        })
        .await;
    assert!(
        matches!(denied, Err(_) | Ok(Body::Error { .. })),
        "conversation membership cannot read model credentials"
    );
    assert!(b.stage.host.configurations.current().unwrap().is_none());
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        peer.rpc(Body::AccountCredentialsQuery {
            known_binding: None,
        }),
    )
    .await
    .unwrap();
    assert!(
        matches!(response, Err(_) | Ok(Body::Error { .. })),
        "private credentials must not be returned"
    );
    assert!(b.auth.current().unwrap().is_none());
    b.stage.stop().await;
    a.stage.stop().await;
    b.system.shutdown().await;
    a.system.shutdown().await;
}

#[tokio::test]
async fn remote_actor_http_removes_owner_input_and_enforces_source_account_grants() {
    let relay = crate::support::relay::Relay::new().await;
    let a = Fixture::new().await;
    let b = Fixture::with_config_and_account(a.system.config(), false).await;
    a.stage.host.initialize(true).unwrap();
    let target = a.child("remote-source").await;
    let secret = a.child("private-source").await;
    // A recorded foreign account is never adopted during legacy-tree migration.
    rusqlite::Connection::open(a._temp.path().join("actors/actors.sqlite3"))
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO stage_account_actors VALUES(?1,'another-account')",
            [&secret],
        )
        .unwrap();
    join_account(&a, &b, true);
    start_relay(&relay, [&a, &b]).await;
    crate::support::relay::wait(|| b.stage.handle(a.stage.host.local).is_ok())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while b.auth.current().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    b.login_cookie().await;
    let path = format!("/v1/stages/{}/actors/{target}", a.stage.host.local);
    let detail = b.owner(reqwest::Method::GET, &path).send().await.unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail: Value = detail.json().await.unwrap();
    assert!(detail.get("access").is_none());
    assert_eq!(detail["role"], "worker");
    assert_eq!(detail["session_id"], "core");
    assert_eq!(detail["model_ready"], true);
    assert_eq!(
        detail["conversation_url"],
        format!("/stages/{}/actors/{target}", a.stage.host.local)
    );
    // Actors created through the Core hierarchy need no per-device grants either.
    let mut hosted_config = a.system.actor(&target).unwrap().config;
    hosted_config.name = "Hosted collaborator".into();
    let hosted = a.system.create_owned("core", hosted_config).unwrap();
    let mut nested_config = hosted.config.clone();
    nested_config.name = "Nested collaborator".into();
    let nested = a.system.create_owned(&hosted.id, nested_config).unwrap();
    // The session's worker catalog remains available across account devices.
    let mut after: Option<String> = None;
    let mut found = false;
    loop {
        let mut request = b
            .owner(
                reqwest::Method::GET,
                &format!("/v1/stages/{}/sessions/core/actors", a.stage.host.local),
            )
            .query(&[("limit", "1")]);
        if let Some(cursor) = &after {
            request = request.query(&[("after", cursor)]);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = response.json::<Value>().await.unwrap();
        for item in page["items"].as_array().unwrap() {
            if item["id"] == hosted.id {
                assert_eq!(
                    item["conversation_url"],
                    format!("/stages/{}/actors/{}", a.stage.host.local, hosted.id)
                );
                found = true;
            }
        }
        after = page["next_cursor"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
    }
    assert!(
        found,
        "a hosted account Actor must be discoverable across devices"
    );
    for id in [&hosted.id, &nested.id] {
        let response = b
            .owner(
                reqwest::Method::GET,
                &format!("/v1/stages/{}/actors/{id}/messages", a.stage.host.local),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let denied = format!("/v1/stages/{}/actors/{secret}", a.stage.host.local);
    assert_eq!(
        b.owner(reqwest::Method::GET, &denied)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        b.owner(reqwest::Method::PATCH, &path)
            .json(&json!({"approval_mode":"none"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        b.owner(reqwest::Method::PUT, &path)
            .json(&json!({"permissions":{"read_only":false}}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        b.owner(reqwest::Method::PATCH, &path)
            .json(&json!({"approval_mode":"none","permissions":{"read_only":false}}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        b.owner(reqwest::Method::DELETE, &path)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert!(a.system.actor(&target).is_ok());
    let before = a
        .system
        .store()
        .messages(&target, None, 100)
        .unwrap()
        .items
        .len();
    for (suffix, expected) in [
        ("messages", StatusCode::METHOD_NOT_ALLOWED),
        ("attachments", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            b.owner(reqwest::Method::POST, &format!("{path}/{suffix}"))
                .json(&json!({"content":"no direct owner input", "attachments":[]}))
                .send()
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    assert_eq!(
        a.system
            .store()
            .messages(&target, None, 100)
            .unwrap()
            .items
            .len(),
        before
    );
    let changed = b
        .owner(reqwest::Method::PATCH, &path)
        .json(&json!({"model":null}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        changed.status(),
        StatusCode::CONFLICT,
        "Worker model preferences are not Owner-editable"
    );
    assert!(a.system.actor(&target).unwrap().config.model.is_none());
    let approval = a.approval(&target).await;
    let remote_id = format!("{}~{}", a.stage.host.local, approval.id);
    let endpoint = format!("/v1/approvals/{remote_id}");
    let detail = b
        .owner(reqwest::Method::GET, &endpoint)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail: Value = detail.json().await.unwrap();
    assert_eq!(detail["id"], remote_id);
    for decision in ["approve", "deny"] {
        assert_eq!(
            b.owner(reqwest::Method::POST, &endpoint)
                .json(&json!({"decision":decision}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
    assert_eq!(
        a.system.store().approval(&approval.id).unwrap().decision,
        ApprovalDecision::Pending
    );
    assert_eq!(
        a.system
            .store()
            .approval(&approval.id)
            .unwrap()
            .call
            .arguments,
        approval.call.arguments
    );
    a.stage
        .host
        .revoke_account_device(b.stage.host.local)
        .unwrap();
    let revoked = b.owner(reqwest::Method::GET, &path).send().await.unwrap();
    assert!(matches!(
        revoked.status(),
        StatusCode::FORBIDDEN | StatusCode::SERVICE_UNAVAILABLE
    ));
    a.stage.stop().await;
    b.stage.stop().await;
    a.system.shutdown().await;
    b.system.shutdown().await;
}

#[tokio::test]
async fn retired_shared_core_recovery_routes_are_not_exposed() {
    let fixture = Fixture::new().await;
    for path in [
        "/v1/stage/recovery/archives?limit=30",
        "/v1/stage/recovery/archives?limit=101",
        "/v1/stage/recovery/archives?after=-1",
        "/v1/stage/recovery/archives/not-an-id/messages?limit=30",
    ] {
        assert_eq!(
            fixture
                .owner(reqwest::Method::GET, path)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }
}
#[tokio::test]
async fn joining_devices_keep_sessions_local_and_offline_peers_do_not_block_creation() {
    let relay = crate::support::relay::Relay::new().await;
    let desktop = Fixture::new().await;
    let phone = Fixture::with_config_and_account(desktop.system.config(), false).await;
    join_account(&desktop, &phone, true);
    start_relay(&relay, [&desktop, &phone]).await;
    crate::support::relay::wait(|| phone.stage.handle(desktop.stage.host.local).is_ok())
        .await
        .unwrap();
    wait_for_account_configuration(&desktop, &phone, "device login", |_| true).await;
    phone.login_cookie().await;
    let phone_session = phone
        .system
        .create_session(None, None, Some("phone-local"))
        .await
        .unwrap();
    let desktop_session = desktop
        .system
        .create_session(None, None, Some("desktop-local"))
        .await
        .unwrap();
    assert!(desktop.system.actor(&phone_session.id).is_err());
    assert!(phone.system.actor(&desktop_session.id).is_err());
    let changed = phone
        .owner(reqwest::Method::PATCH, "/v1/stage/settings")
        .json(&json!({"mode":"local"}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    assert_eq!(
        phone.stage.host.settings().mode,
        daat_locus::stage::host::Connectivity::Local
    );
    assert!(phone.stage.handle(desktop.stage.host.local).is_err());
    assert!(phone.system.actor(&phone_session.id).is_ok());
    tokio::time::timeout(Duration::from_secs(5), async {
        while desktop.stage.state(phone.stage.host.local).status
            == daat_locus::stage::connection::ConnectionStatus::Online
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let devices: Value = desktop
        .owner(reqwest::Method::GET, "/v1/stage/devices?limit=64")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let phone_id = phone.stage.host.local.to_string();
    let peer = devices["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["stage_id"] == phone_id)
        .unwrap();
    assert_eq!(peer["connection"]["status"], "unreachable");
    let status: Value = desktop
        .owner(reqwest::Method::GET, "/v1/stage/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.get("core").is_none());
    assert_eq!(status["model_ready"], true);
    let created = desktop
        .system
        .create_session(None, None, Some("offline-phone"))
        .await
        .unwrap();
    assert!(desktop.system.actor(&created.id).is_ok());
    assert!(desktop.system.actor(&desktop_session.id).is_ok());
    let changed = phone
        .owner(reqwest::Method::PATCH, "/v1/stage/settings")
        .json(&json!({"mode":"relay"}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    crate::support::relay::wait(|| phone.stage.handle(desktop.stage.host.local).is_ok())
        .await
        .unwrap();
    desktop.stage.stop().await;
    phone.stage.stop().await;
    desktop.system.shutdown().await;
    phone.system.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_local_does_not_wait_for_an_unresponsive_relay() {
    let fixture = Fixture::new().await;
    let peer = Fixture::new().await;
    fixture
        .stage
        .host
        .discover_member(
            fixture_enrollment(
                &fixture.stage.host,
                &peer.stage.host.initialize(false).unwrap(),
                true,
                Default::default(),
            )
            .unwrap(),
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut settings = fixture.stage.host.settings();
    settings.mode = daat_locus::stage::host::Connectivity::Relay;
    settings.relay_origin = Some(format!("ws://{}", listener.local_addr().unwrap()));
    let (connected, accepted) = tokio::sync::oneshot::channel();
    let stalled = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        connected.send(()).unwrap();
        std::future::pending::<()>().await;
        drop(stream);
    });
    fixture.stage.reconfigure(settings).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), accepted)
        .await
        .unwrap()
        .unwrap();
    let account = fixture.stage.host.account_id();
    let response = fixture
        .owner(reqwest::Method::PATCH, "/v1/stage/settings")
        .json(&json!({"mode":"local"}))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fixture.stage.host.account_id(), account);
    assert_eq!(
        fixture.stage.host.settings().mode,
        daat_locus::stage::host::Connectivity::Local
    );
    assert_eq!(
        fixture.stage.public_login_status().await.state,
        daat_locus::accounts::public_connection::PublicationState::NotConfigured
    );
    assert!(fixture.stage.handle(peer.stage.host.local).is_err());
    fixture.stage.stop().await;
    fixture.system.shutdown().await;
    peer.system.shutdown().await;
    stalled.abort();
    let _ = stalled.await;
}

#[tokio::test]
async fn session_input_requires_a_model_not_shared_core_synchronization() {
    let f = Fixture::with_config(Config::default()).await;
    let response = f
        .client
        .get(format!("{}/v1/stage/status", f.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let status: Value = f
        .owner(reqwest::Method::GET, "/v1/stage/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.get("core").is_none());
    assert_eq!(status["model_ready"], false);
    assert_eq!(status["public_login"]["state"], "not_configured");
    assert!(status["public_login"]["error_code"].is_null());
    let response = f
        .owner(reqwest::Method::POST, "/v1/sessions/core/messages")
        .header("idempotency-key", "unconfigured-core")
        .json(&json!({"content":"keep this draft","attachments":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["code"], "not_ready");
    let messages: Value = f
        .owner(reqwest::Method::GET, "/v1/actors/core/messages?limit=10")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(messages["items"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_session_conversation_pages_and_live_updates_do_not_replicate_execution() {
    use daat_locus::actors::MessageStatus;
    use reqwest::Method;
    let relay = crate::support::relay::Relay::new().await;
    let a = Fixture::new_with_factory(std::sync::Arc::new(CoreViewModel)).await;
    let b = Fixture::with_factory_and_account(
        a.system.config(),
        false,
        std::sync::Arc::new(CoreViewModel),
    )
    .await;
    let mut expected = Vec::new();
    for n in 0..45 {
        let record = a
            .system
            .send_user("core", format!("Archived request {n}"), vec![], None)
            .unwrap();
        a.system
            .store()
            .finish_message(
                &record.id,
                MessageStatus::Completed,
                Some("Archived reply"),
                None,
            )
            .unwrap();
        expected.push(record.id);
    }
    join_account(&a, &b, true);
    start_relay(&relay, [&a, &b]).await;
    a.system.resume_execution().await.unwrap();
    crate::support::relay::wait(|| b.stage.handle(a.stage.host.local).is_ok())
        .await
        .unwrap();
    wait_for_account_configuration(&a, &b, "lazy conversation view", |config| {
        config.models.contains_key("mock")
    })
    .await;
    b.login_cookie().await;
    assert!(
        b.system
            .store()
            .messages("core", None, 100)
            .unwrap()
            .items
            .is_empty()
    );
    let remote = format!("/v1/stages/{}/actors/core", a.stage.host.local);
    let unauthorized = b
        .client
        .get(format!("{}{remote}/messages?limit=5", b.url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let response = b
        .owner(Method::GET, &format!("{remote}/messages?limit=5"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: Value = response.json().await.unwrap();
    let ids: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, expected[40..].to_vec());
    let qualified_core = format!("{}~core", a.stage.host.local);
    assert!(
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["actor_id"] == qualified_core)
    );
    let before = page["next_cursor"]
        .as_i64()
        .expect("older messages remain paginated");
    let response = b
        .owner(
            Method::GET,
            &format!("{remote}/messages?limit=5&before={before}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let older: Value = response.json().await.unwrap();
    let ids: Vec<_> = older["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, expected[35..40].to_vec());
    assert!(
        b.system
            .store()
            .messages("core", None, 100)
            .unwrap()
            .items
            .is_empty(),
        "Remote reads cannot replicate session execution"
    );
    let mut events = b
        .owner(
            Method::GET,
            &format!(
                "{remote}/event-stream?after={}",
                page["event_cursor"].as_i64().unwrap()
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), StatusCode::OK);
    let original = a.system.store().message(&expected[44]).unwrap();
    let mut next = original.clone();
    next.seq = 0;
    next.id = uuid::Uuid::new_v4().to_string();
    next.content = "A newly published completed message".into();
    next.created_at_ms += 100;
    next.updated_at_ms += 100;
    let next = a.system.store().enqueue(next, None).unwrap();
    let mut text = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !text.contains(&next.id) {
            let bytes = events
                .chunk()
                .await
                .unwrap()
                .expect("incremental stream ended early");
            text.push_str(std::str::from_utf8(&bytes).unwrap());
        }
    })
    .await
    .expect("latest Core updates must stream without a full execution replica");
    assert!(
        !text.contains(&expected[0]),
        "opening the stream must not replay archived message history"
    );
    assert!(
        b.system
            .store()
            .messages("core", None, 100)
            .unwrap()
            .items
            .is_empty()
    );
    drop(events);
    let submit = || {
        b.owner(
            Method::POST,
            &format!("/v1/stages/{}/sessions/core/messages", a.stage.host.local),
        )
        .header("idempotency-key", "forward-before-execution-sync")
        .json(&json!({"content":"Send this without importing execution history", "attachments":[]}))
    };
    let reply = submit().send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let sent: Value = reply.json().await.unwrap();
    let retry: Value = submit().send().await.unwrap().json().await.unwrap();
    assert_eq!(
        retry["id"], sent["id"],
        "proxied retries must retain the durable input identity"
    );
    let sent_id = sent["id"].as_str().unwrap();
    let source = a.system.store().message(sent_id).unwrap();
    assert!(matches!(
        source.source,
        daat_locus::actors::MessageSource::User
    ));
    assert!(source.remote_authority.is_none());
    assert!(
        b.system
            .store()
            .messages("core", None, 100)
            .unwrap()
            .items
            .is_empty()
    );
    a.stage.stop().await;
    b.stage.stop().await;
    a.system.shutdown().await;
    b.system.shutdown().await;
}

struct CoreViewModel;
impl daat_locus::actors::ModelFactory for CoreViewModel {
    fn build(
        &self,
        _: &str,
        _: &Config,
    ) -> miette::Result<std::sync::Arc<dyn daat_locus::core::ModelProvider>> {
        Ok(std::sync::Arc::new(Self))
    }
}
#[async_trait::async_trait]
impl daat_locus::core::ModelProvider for CoreViewModel {
    async fn complete_json(
        &self,
        _: daat_locus::model_protocol::PromptRequest,
        _: daat_locus::core::ModelRequestOptions,
    ) -> miette::Result<Value> {
        panic!("Core view fixture must not request a review model")
    }
    async fn complete_agent_turn(
        &self,
        _: daat_locus::model_protocol::AgentTurnRequest,
        _: daat_locus::core::ModelRequestOptions,
    ) -> miette::Result<daat_locus::model_protocol::AgentTurnStreamResult> {
        std::future::pending().await
    }
    fn request_budget_limits(&self) -> daat_locus::context_budget::RequestBudgetLimits {
        daat_locus::context_budget::RequestBudgetLimits {
            context_window_tokens: 100_000,
            auto_compact_threshold_tokens: 90_000,
            reserved_output_tokens: 1000,
        }
    }
    fn token_usage_info(&self) -> daat_locus::core::TokenUsageInfo {
        Default::default()
    }
    fn model_name(&self) -> String {
        "core-view-fixture".into()
    }
}
