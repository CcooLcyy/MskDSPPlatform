use crate::{
    auth,
    http::HttpState,
    web_accounts::{NewWebAccount, WebAccountError, WebAccountStore, WebAccountUpdate},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, put},
};
use serde_json::json;

#[derive(Clone)]
struct WebAccountState {
    http: HttpState,
    store: WebAccountStore,
}

pub fn router(http: HttpState, store: WebAccountStore) -> Router {
    Router::new()
        .route("/web-accounts", get(page))
        .route_layer(middleware::from_fn_with_state(
            http.clone(),
            auth::require_admin,
        ))
        .merge(
            Router::new()
                .route("/api/v1/web-accounts", get(list).post(create))
                .route("/api/v1/web-accounts/{id}", put(update))
                .route_layer(middleware::from_fn_with_state(
                    http.clone(),
                    auth::require_admin_api,
                )),
        )
        .layer(DefaultBodyLimit::max(8192))
        .layer(middleware::from_fn(auth::no_cache))
        .with_state(WebAccountState { http, store })
}

async fn page() -> Html<&'static str> {
    Html(include_str!("../web/web-accounts.html"))
}

async fn list(State(state): State<WebAccountState>) -> Result<impl IntoResponse, WebAccountError> {
    Ok(Json(state.store.list().await?))
}

async fn create(
    State(state): State<WebAccountState>,
    headers: HeaderMap,
    input: Result<Json<NewWebAccount>, JsonRejection>,
) -> Result<impl IntoResponse, Response> {
    let input = checked_input(&headers, input)?;
    let actor = state.http.auth.username();
    let account = state
        .store
        .create(input, actor)
        .await
        .map_err(IntoResponse::into_response)?;
    tracing::info!(
        actor = %actor,
        account_id = %account.id,
        can_create_device = account.can_create_device,
        "平台管理员已创建 Web 账号"
    );
    Ok((StatusCode::CREATED, Json(account)))
}

async fn update(
    State(state): State<WebAccountState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    input: Result<Json<WebAccountUpdate>, JsonRejection>,
) -> Result<impl IntoResponse, Response> {
    let input = checked_input(&headers, input)?;
    let account = state
        .store
        .update(&id, input)
        .await
        .map_err(IntoResponse::into_response)?;
    if !account.enabled {
        state
            .http
            .auth
            .revoke_web_account(&account.id, account.auth_version)
            .await;
    }
    tracing::info!(
        actor = %state.http.auth.username(),
        account_id = %account.id,
        enabled = account.enabled,
        can_create_device = account.can_create_device,
        "平台管理员已更新 Web 账号"
    );
    Ok(Json(account))
}

fn checked_input<T>(
    headers: &HeaderMap,
    input: Result<Json<T>, JsonRejection>,
) -> Result<T, Response> {
    if !auth::action_allowed_for(headers, "web-account") {
        return Err(error(StatusCode::FORBIDDEN, "缺少操作标记或请求来源不正确"));
    }
    input
        .map(|Json(value)| value)
        .map_err(|rejection| error(rejection.status(), "Web 账号请求格式不正确或超过 8 KiB"))
}

impl IntoResponse for WebAccountError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict | Self::DuplicateUsername => StatusCode::CONFLICT,
            Self::Storage => StatusCode::SERVICE_UNAVAILABLE,
        };
        error(status, &self.to_string())
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
