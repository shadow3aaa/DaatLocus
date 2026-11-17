use super::{ApiError, ApiResult, ServiceState, manage, owner};
use crate::config_setup::{
    self, DeviceAuthMethod, DeviceAuthOutcome, SetupConfigRequest, SetupDiscoverModelsRequest,
    SetupProviderAuthCompleteRequest, SetupProviderAuthRunRequest, SetupProviderAuthStartRequest,
    SetupProviderAuthStartResponse,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

pub(super) struct AuthFlow {
    start: SetupProviderAuthStartResponse,
    method: DeviceAuthMethod,
    outcome: DeviceAuthOutcome,
    interval: Duration,
    next_poll: Instant,
}
impl AuthFlow {
    fn new(start: SetupProviderAuthStartResponse, method: DeviceAuthMethod) -> Self {
        let interval = Duration::from_secs(start.interval_secs.max(5));
        Self {
            start,
            method,
            outcome: DeviceAuthOutcome::Pending,
            interval,
            next_poll: Instant::now() + interval,
        }
    }
    fn view(&mut self) -> Value {
        if self.outcome.pending()
            && chrono::Utc::now().timestamp_millis() >= self.start.expires_at_ms
        {
            self.outcome = DeviceAuthOutcome::Expired;
        }
        let mut value =
            serde_json::to_value(&self.outcome).expect("serializable authorization status");
        value["retry_after_ms"] = json!(if self.outcome.pending() {
            self.next_poll
                .saturating_duration_since(Instant::now())
                .as_millis()
        } else {
            0
        });
        value
    }
    async fn complete(&mut self) -> Value {
        let view = self.view();
        if !self.outcome.pending() || Instant::now() < self.next_poll {
            return view;
        }
        // Cancellation or any unknown exchange/write result must never restore polling.
        self.outcome = DeviceAuthOutcome::Uncertain;
        self.outcome = config_setup::complete_setup_provider_auth(&self.method)
            .await
            .unwrap_or(DeviceAuthOutcome::Uncertain);
        if matches!(self.outcome, DeviceAuthOutcome::SlowDown) {
            self.interval += Duration::from_secs(5);
        }
        self.next_poll = Instant::now() + self.interval;
        self.view()
    }
}

pub(super) fn routes() -> Router<ServiceState> {
    Router::new()
        .route("/v1/access", get(access))
        .route("/v1/config/readiness", get(readiness))
        .route("/v1/config/websearch", get(websearch).patch(save_websearch))
        .route("/v1/config", get(config).put(save_config))
        .route("/v1/config/preview", post(preview_config))
        .route("/v1/config/models/discover", post(discover_models))
        .route("/v1/config/auth/run", post(auth_run))
        .route("/v1/config/auth/start", post(auth_start))
        .route("/v1/config/auth/complete", post(auth_complete))
        .route("/v1/config/auth/{flow}", get(auth_status))
        .route("/v1/logs", get(logs))
        .route("/v1/actors/{actor}/usage", get(usage))
}
fn websearch_view(state: &ServiceState) -> Value {
    use crate::websearch_app::settings::Provider;
    let settings = state.system.websearch_settings().get();
    json!({"provider":settings.provider,"providers":Provider::ALL.into_iter().map(|id|json!({"id":id,"credential_configured":settings.keys.get(&id).is_some_and(|key|!key.is_empty())})).collect::<Vec<_>>()})
}
async fn websearch(
    State(state): State<ServiceState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    Ok(Json(websearch_view(&state)))
}
async fn save_websearch(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(patch): Json<crate::websearch_app::settings::Patch>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    state
        .system
        .websearch_settings()
        .update(patch)
        .map_err(|_| ApiError::invalid())?;
    Ok(Json(websearch_view(&state)))
}
async fn access(State(state): State<ServiceState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    Ok(Json(
        json!({"kind": "owner", "manage": true, "session_id":super::auth::client_session_id(&state, &headers).await,"account":super::auth::account_metadata(&state,&headers).await.map(|account|json!({"account_id":account.account_id,"name":account.name,"revision":account.revision}))}),
    ))
}
fn readiness_json(report: config_setup::ConfigReadinessReport) -> Value {
    json!({"kind": report.kind, "port": report.port, "recovered": report.recovery_note.is_some(), "ready": report.is_complete()})
}
async fn readiness(
    State(state): State<ServiceState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    Ok(Json(readiness_json(config_setup::readiness_for_config(
        &state.system.config(),
    ))))
}
async fn config(State(state): State<ServiceState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    config_view(&state.system.config()).map(Json)
}
// A process-local secret keeps revisions opaque even when only a low-entropy key changes.
fn config_revision(config: &crate::config::Config) -> String {
    use sha2::Digest;
    static KEY: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
    let mut hash = sha2::Sha256::new();
    hash.update(KEY.get_or_init(uuid::Uuid::new_v4).as_bytes());
    hash.update(
        serde_json::to_vec(&config_setup::setup_config_from_config(config))
            .expect("serializable configuration"),
    );
    hex::encode(hash.finalize())
}
fn config_view(config: &crate::config::Config) -> ApiResult<Value> {
    let mut value = serde_json::to_value(config_setup::setup_config_from_config(config))
        .map_err(|_| ApiError::internal())?;
    value["revision"] = json!(config_revision(config));
    if let Some(providers) = value.get_mut("providers").and_then(Value::as_array_mut) {
        for provider in providers {
            let configured = provider
                .get("api_key")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty());
            provider["api_key"] = Value::Null;
            provider["credential_configured"] = Value::Bool(configured);
        }
    }
    Ok(value)
}
#[derive(serde::Deserialize)]
struct ConfigUpdate {
    revision: String,
    #[serde(flatten)]
    config: SetupConfigRequest,
}
impl ConfigUpdate {
    fn prepare(mut self, base: crate::config::Config) -> miette::Result<crate::config::Config> {
        if self.revision != config_revision(&base) {
            return Err(crate::actors::ActorError::Conflict("Configuration changed".into()).into());
        }
        preserve_credentials(&mut self.config, &base);
        config_setup::prepare_setup_config_with_base(&self.config, base)
            .map_err(|_| crate::actors::ActorError::Invalid("Invalid configuration".into()).into())
    }
}
fn preserve_credentials(request: &mut SetupConfigRequest, config: &crate::config::Config) {
    if request
        .providers
        .iter()
        .all(|provider| provider.api_key.is_some())
    {
        return;
    }
    let existing = config_setup::setup_config_from_config(config);
    for provider in &mut request.providers {
        if provider.api_key.is_none()
            && let Some(old) = existing.providers.iter().find(|old| {
                old.name
                    == provider
                        .credential_name
                        .as_deref()
                        .unwrap_or(&provider.name)
                    && old.kind == provider.kind
            })
        {
            provider.api_key = old.api_key.clone();
        }
    }
}
async fn save_config(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<ConfigUpdate>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    let system = state.system.clone();
    let account_host = state.stage.as_ref().map(|runtime| runtime.host.clone());
    let saved = state
        .system
        .update_config_using(
            |base| request.prepare(base),
            |persistent| async move {
                crate::accounts::configuration::persist_device_config(&system, &persistent)?;
                if let Some(host) = account_host {
                    host.configurations.publish(&host, &persistent)?;
                }
                Ok(())
            },
        )
        .await
        .map_err(ApiError::from_report)?;
    config_view(&saved).map(Json)
}
async fn preview_config(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<ConfigUpdate>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    let names = request
        .config
        .providers
        .iter()
        .map(|provider| config_setup::required_name(&provider.name, "provider.name"))
        .collect::<miette::Result<Vec<_>>>()
        .map_err(|_| ApiError::invalid())?;
    let candidate = request
        .prepare(state.system.config())
        .map_err(ApiError::from_report)?;
    Ok(Json(
        json!({"candidate_revision":config_revision(&candidate),"provider_names":names}),
    ))
}
async fn discover_models(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(mut request): Json<SetupDiscoverModelsRequest>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    if request.provider.api_key.is_none() {
        let existing = config_setup::setup_config_from_config(&state.system.config());
        if let Some(old) = existing.providers.iter().find(|provider| {
            provider.name
                == request
                    .provider
                    .credential_name
                    .as_deref()
                    .unwrap_or(&request.provider.name)
                && provider.kind == request.provider.kind
                && provider
                    .base_url
                    .as_deref()
                    .map(crate::config::normalize_provider_base_url)
                    == request
                        .provider
                        .base_url
                        .as_deref()
                        .map(crate::config::normalize_provider_base_url)
        }) {
            request.provider.api_key = old.api_key.clone();
        }
    }
    Ok(Json(
        serde_json::to_value(
            config_setup::discover_setup_models(request, &state.system.config())
                .await
                .map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::internal())?,
    ))
}
async fn auth_run(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<SetupProviderAuthRunRequest>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    Ok(Json(
        serde_json::to_value(
            config_setup::run_setup_provider_auth(request, &state.system.config())
                .await
                .map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::internal())?,
    ))
}
async fn auth_start(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<SetupProviderAuthStartRequest>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    let (start, method) = config_setup::start_setup_provider_auth(request, &state.system.config())
        .await
        .map_err(|_| ApiError::unavailable())?;
    let mut flows = state.auth_flows.lock().await;
    flows.retain(|_, flow| match flow.try_lock() {
        Ok(flow) => {
            chrono::Utc::now().timestamp_millis() < flow.start.expires_at_ms.saturating_add(300_000)
        }
        Err(_) => true,
    });
    let response = serde_json::to_value(&start).map_err(|_| ApiError::internal())?;
    flows.insert(
        start.flow_id.clone(),
        Arc::new(Mutex::new(AuthFlow::new(start, method))),
    );
    Ok(Json(response))
}
async fn auth_complete(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<SetupProviderAuthCompleteRequest>,
) -> ApiResult<Json<Value>> {
    manage(&state, &headers).await?;
    let flow = auth_flow(&state, &request.flow_id).await?;
    Ok(Json(flow.lock().await.complete().await))
}
async fn auth_flow(state: &ServiceState, id: &str) -> ApiResult<Arc<Mutex<AuthFlow>>> {
    state
        .auth_flows
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(ApiError::not_found)
}
async fn auth_status(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    let flow = auth_flow(&state, &id).await?;
    Ok(Json(flow.lock().await.view()))
}

#[cfg(test)]
#[path = "provider_auth_tests.rs"]
mod provider_auth_tests;
async fn logs(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Query(query): Query<crate::daemon::logs::LogReadQuery>,
) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    if query.limit.is_some_and(|limit| limit == 0 || limit > 200) {
        return Err(ApiError::invalid());
    }
    let paths = crate::daat_locus_paths::daat_locus_paths().await;
    let read = crate::daemon::logs::read_log_path(
        &paths.logs_file(crate::logging::DAEMON_LOG_FILE_NAME),
        &query,
    )
    .await
    .map_err(|_| ApiError::not_found())?;
    let mut value = serde_json::to_value(read).map_err(|_| ApiError::internal())?;
    super::redact(&mut value, &state.system);
    Ok(Json(value))
}

async fn usage(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path(actor): Path<String>,
) -> ApiResult<Json<Value>> {
    owner(&state, &headers).await?;
    let actor = state.system.actor(&actor).map_err(ApiError::from_report)?;
    #[derive(serde::Serialize)]
    struct Usage<'a> {
        #[serde(flatten)]
        totals: &'a crate::core::TokenUsageInfo,
        models: &'a [crate::actors::ModelUsage],
    }
    Ok(Json(
        serde_json::to_value(Usage {
            totals: &actor.context.usage,
            models: &actor.context.model_usage,
        })
        .map_err(|_| ApiError::internal())?,
    ))
}
