use super::*;
use crate::config_setup::{DeviceAuthMethod, SetupProviderAuthStartResponse, SetupProviderKind};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;

struct Provider {
    url: String,
    calls: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}
impl Provider {
    async fn new(replies: Vec<(StatusCode, &'static str)>) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(move || {
            let replies = replies.clone();
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                let (status, body) = replies
                    .lock()
                    .await
                    .pop_front()
                    .expect("unexpected provider replay");
                (status, [("content-type", "application/json")], body)
            }
        });
        Self {
            url,
            calls,
            server: tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }),
        }
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.server.abort();
    }
}
fn flow(method: DeviceAuthMethod) -> AuthFlow {
    let mut flow = AuthFlow::new(
        SetupProviderAuthStartResponse {
            flow_id: "test-flow".into(),
            provider_kind: SetupProviderKind::OpenCodeConsole,
            verification_url: "https://example.invalid/device".into(),
            user_code: "USER-CODE".into(),
            expires_at_ms: chrono::Utc::now().timestamp_millis() + 60000,
            interval_secs: 5,
        },
        method,
    );
    flow.next_poll = Instant::now();
    flow
}
fn due(flow: &mut AuthFlow) {
    flow.next_poll = Instant::now();
}
async fn body(response: axum::response::Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn pending_device_auth_survives_http_confirmation_and_success_is_observation_only() {
    let provider = Provider::new(vec![(StatusCode::BAD_REQUEST,r#"{"error":"authorization_pending"}"#),(StatusCode::BAD_REQUEST,r#"{"error":"slow_down"}"#),(StatusCode::OK,r#"{"access_token":"private-access","refresh_token":"private-refresh","expires_in":300}"#)]).await;
    let directory = tempfile::tempdir().unwrap();
    let auth_file = directory.path().join("bound-auth.json");
    let entry = Arc::new(Mutex::new(flow(DeviceAuthMethod::OpenCode {
        server: provider.url.clone(),
        device_code: "private-code".into(),
        auth_file: auth_file.clone(),
    })));
    let system = crate::actors::ActorSystem::open_account_gated(
        directory.path().join("actors"),
        directory.path().join("workspace"),
        Default::default(),
    )
    .await
    .unwrap();
    let mut state = ServiceState::new(system.clone(), "http://localhost".into()).unwrap();
    state
        .auth_flows
        .lock()
        .await
        .insert("test-flow".into(), entry.clone());
    let anonymous = auth_status(
        State(state.clone()),
        HeaderMap::new(),
        Path("test-flow".into()),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    state.control_owner = true;
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/v1/config/auth/complete")
            .header("origin", "http://localhost")
            .header("x-daat-request", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"flow_id":"test-flow"}"#))
            .unwrap()
    };
    let app = routes().with_state(state.clone());
    entry.lock().await.next_poll = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        body(app.clone().oneshot(request()).await.unwrap()).await["status"],
        "pending"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    due(&mut *entry.lock().await);
    let pending = body(app.clone().oneshot(request()).await.unwrap()).await;
    assert_eq!(pending["status"], "pending");
    assert!(pending["retry_after_ms"].as_u64().unwrap() > 0);
    assert!(!auth_file.exists());
    let _ = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    due(&mut *entry.lock().await);
    let slower = body(app.clone().oneshot(request()).await.unwrap()).await;
    assert_eq!(slower["status"], "slow_down");
    assert_eq!(entry.lock().await.interval, Duration::from_secs(10));
    due(&mut *entry.lock().await);
    // The first success response can be lost; concurrent confirmation and GET recover it without another exchange.
    let (a, b) = tokio::join!(
        app.clone().oneshot(request()),
        app.clone().oneshot(request())
    );
    for response in [a.unwrap(), b.unwrap()] {
        assert_eq!(body(response).await["status"], "complete");
    }
    let observed = body(
        app.oneshot(
            Request::builder()
                .uri("/v1/config/auth/test-flow")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(observed["result"]["auth_file"], auth_file.to_str().unwrap());
    let stored: Value = serde_json::from_slice(&std::fs::read(auth_file).unwrap()).unwrap();
    assert_eq!(stored["access_token"], "private-access");
    assert_eq!(stored["refresh_token"], "private-refresh");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    system.shutdown().await;
}

#[tokio::test]
async fn terminal_device_auth_outcomes_never_repeat_a_token_request() {
    let directory = tempfile::tempdir().unwrap();
    for (reply, expected) in [
        (r#"{"error":"authorization_pending"}"#, "pending"),
        (r#"{"error":"slow_down"}"#, "slow_down"),
        (r#"{"error":"access_denied"}"#, "failed"),
        (r#"{"error":"expired_token"}"#, "expired"),
        (r#"{"access_token":"private-github-key"}"#, "complete"),
        ("unreadable response", "uncertain"),
        (
            r#"{"access_token":"","error":"authorization_pending"}"#,
            "uncertain",
        ),
    ] {
        let status = if expected == "complete" {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        let provider = Provider::new(vec![(status, reply)]).await;
        let mut flow = flow(DeviceAuthMethod::Github {
            device_code: "private-code".into(),
            token_url: provider.url.clone(),
        });
        assert_eq!(flow.complete().await["status"], expected);
        assert_eq!(flow.complete().await["status"], expected);
        assert_eq!(flow.view()["status"], expected);
        if expected == "complete" {
            assert_eq!(flow.view()["result"]["api_key"], "private-github-key");
        }
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
    let provider = Provider::new(vec![(
        StatusCode::OK,
        r#"{"access_token":"issued-token","refresh_token":"issued-refresh"}"#,
    )])
    .await;
    let mut failed_write = flow(DeviceAuthMethod::OpenCode {
        server: provider.url.clone(),
        device_code: "code".into(),
        auth_file: directory.path().to_owned(),
    });
    assert_eq!(failed_write.complete().await["status"], "uncertain");
    assert_eq!(failed_write.complete().await["status"], "uncertain");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let provider = Provider::new(vec![(StatusCode::OK, r#"{"access_token":""}"#)]).await;
    let path = directory.path().join("empty-token.json");
    let mut expired = flow(DeviceAuthMethod::OpenCode {
        server: provider.url.clone(),
        device_code: "code".into(),
        auth_file: path.clone(),
    });
    expired.start.expires_at_ms = 0;
    assert_eq!(expired.complete().await["status"], "expired");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let mut empty = flow(DeviceAuthMethod::OpenCode {
        server: provider.url.clone(),
        device_code: "code".into(),
        auth_file: path.clone(),
    });
    assert_eq!(empty.complete().await["status"], "uncertain");
    assert!(!path.exists());
}

#[tokio::test]
async fn cancelled_token_exchange_is_fenced_even_after_the_provider_received_it() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let seen = entered.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(move || {
        let seen = seen.clone();
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            seen.notify_one();
            std::future::pending::<()>().await;
            StatusCode::OK
        }
    });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut flow = flow(DeviceAuthMethod::Github {
        device_code: "code".into(),
        token_url: server,
    });
    {
        let completion = flow.complete();
        tokio::pin!(completion);
        tokio::select! {_ = &mut completion=>panic!("provider has not replied"),result = tokio::time::timeout(Duration::from_secs(5),entered.notified())=>{result.unwrap();}}
    }
    assert_eq!(flow.view()["status"], "uncertain");
    assert_eq!(flow.complete().await["status"], "uncertain");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn codex_one_time_exchange_failure_does_not_return_to_device_polling() {
    let provider = Provider::new(vec![
        (StatusCode::NOT_FOUND, ""),
        (
            StatusCode::OK,
            r#"{"authorization_code":"one-time-code","code_verifier":"private-verifier"}"#,
        ),
        (StatusCode::OK, "lost token response"),
    ])
    .await;
    let mut flow = flow(DeviceAuthMethod::Codex {
        device_auth_id: "private-device".into(),
        user_code: "code".into(),
        issuer: provider.url.clone(),
    });
    assert_eq!(flow.complete().await["status"], "pending");
    due(&mut flow);
    assert_eq!(flow.complete().await["status"], "uncertain");
    assert_eq!(flow.complete().await["status"], "uncertain");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
}
