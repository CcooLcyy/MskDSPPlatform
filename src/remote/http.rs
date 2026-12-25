//! 设备管理 API；凭据仅创建或轮换时返回，不进入设备列表。
use super::{hub::Hub, region::DEVICE_REGIONS_JSON, store::*};
use crate::{accounts::AccountStore, auth, http::HttpState};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post, put},
};
use serde::{Deserialize, Deserializer, Serialize};
#[derive(Clone)]
struct DeviceState {
    http: HttpState,
    store: DeviceStore,
    accounts: AccountStore,
    hub: Hub,
}
pub fn router(http: HttpState, store: DeviceStore, accounts: AccountStore, hub: Hub) -> Router {
    let state = DeviceState {
        http,
        store,
        accounts,
        hub,
    };
    Router::new()
        .route("/devices", get(page))
        .route_layer(middleware::from_fn_with_state(
            state.http.clone(),
            auth::require_admin,
        ))
        .merge(
            Router::new()
                .route("/api/v1/devices", get(list))
                .route("/api/v1/device-regions", put(set_regions))
                .route(
                    "/api/v1/devices/{id}",
                    get(detail).put(update).delete(delete),
                )
                .route("/api/v1/devices/{id}/grants", get(grants).put(set_grants))
                .route("/api/v1/devices/{id}/token", post(rotate))
                .route_layer(middleware::from_fn_with_state(
                    state.http.clone(),
                    auth::require_admin_api,
                )),
        )
        .route("/devices/create", get(create_page))
        .route("/api/v1/devices", post(create))
        .route("/api/v1/device-regions", get(regions))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn(auth::no_cache))
        .with_state(state)
}
async fn page() -> Html<&'static str> {
    Html(concat!(
        include_str!("../../web/devices.html"),
        "\n<!--\n",
        include_str!("../../web/device-regions.LICENSE.txt"),
        "\n-->\n"
    ))
}
async fn create_page(State(state): State<DeviceState>, headers: HeaderMap) -> Response {
    match state.http.auth.device_creator(&headers).await {
        Ok(_) => Html(concat!(
            include_str!("../../web/device-create.html"),
            "\n<!--\n",
            include_str!("../../web/device-regions.LICENSE.txt"),
            "\n-->\n"
        ))
        .into_response(),
        Err(response) if response.status() == StatusCode::UNAUTHORIZED => {
            Redirect::to("/login").into_response()
        }
        Err(response) if response.status() == StatusCode::FORBIDDEN => {
            Redirect::to("/no-access").into_response()
        }
        Err(response) => response,
    }
}
fn error(code: StatusCode, message: impl ToString) -> Response {
    (code, Json(serde_json::json!({"error":message.to_string()}))).into_response()
}
impl IntoResponse for StoreError {
    fn into_response(self) -> Response {
        let code = match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict | Self::SerialConflict | Self::BackupRegistrationRequired => {
                StatusCode::CONFLICT
            }
            Self::Denied => StatusCode::FORBIDDEN,
            Self::Storage => StatusCode::SERVICE_UNAVAILABLE,
        };
        error(code, self)
    }
}
struct ApiError(StatusCode, &'static str);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error(self.0, self.1)
    }
}
fn action(headers: &HeaderMap) -> Result<(), ApiError> {
    if auth::action_allowed_for(headers, "device") {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::FORBIDDEN,
            "缺少操作标记或请求来源不正确",
        ))
    }
}
fn body<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    value
        .map(|Json(v)| v)
        .map_err(|e| ApiError(e.status(), "设备请求格式不正确或超过大小限制"))
}
#[derive(Serialize)]
struct View {
    #[serde(flatten)]
    device: DeviceRecord,
    online: bool,
    via_relay: bool,
    services: Vec<String>,
    agent_version: String,
}
async fn view(state: &DeviceState, device: DeviceRecord) -> View {
    let live = state.hub.snapshot(&device.device_id).await;
    View {
        device,
        online: live.is_some(),
        via_relay: live.as_ref().is_some_and(|d| d.field.is_some()),
        services: live
            .as_ref()
            .map(|d| {
                d.services
                    .iter()
                    .filter(|name| !uses_ssh_permission(name) || d.allow_maintenance())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
        agent_version: live.map(|d| d.agent_version).unwrap_or_default(),
    }
}
async fn list(State(state): State<DeviceState>) -> Response {
    match state.store.list().await {
        Ok(devices) => {
            let mut result = Vec::with_capacity(devices.len());
            for device in devices {
                result.push(view(&state, device).await);
            }
            Json(result).into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn regions(State(state): State<DeviceState>, headers: HeaderMap) -> Response {
    if let Err(response) = state.http.auth.device_creator(&headers).await {
        return response;
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        DEVICE_REGIONS_JSON,
    )
        .into_response()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceRegionsInput {
    device_ids: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    region: Option<DeviceRegion>,
}
async fn set_regions(
    State(state): State<DeviceState>,
    headers: HeaderMap,
    input: Result<Json<DeviceRegionsInput>, JsonRejection>,
) -> Response {
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    let input = match body(input) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let count = input.device_ids.len();
    match state
        .store
        .set_regions(input.device_ids, input.region)
        .await
    {
        Ok(()) => {
            tracing::info!(actor=%state.http.auth.username(),count,"管理员已批量更新设备地区");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn detail(State(state): State<DeviceState>, Path(id): Path<String>) -> Response {
    match state.store.get(&id).await {
        Ok(device) => Json(view(&state, device).await).into_response(),
        Err(e) => e.into_response(),
    }
}
async fn create(
    State(state): State<DeviceState>,
    headers: HeaderMap,
    input: Result<Json<NewDevice>, JsonRejection>,
) -> Response {
    let user = match state.http.auth.device_creator(&headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    let mut input = match body(input) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if !user.is_admin() {
        input.device_id = new_device_id();
    }
    // 普通账号必须逐台明确授权，管理员通过角色自动获得设备访问权限。
    match state.store.create(input, vec![], &user.username).await {
        Ok(created) => {
            tracing::info!(actor=%user.username,device_id=%created.device.device_id,"已创建设备，普通账号授权默认为空");
            (StatusCode::CREATED, Json(created)).into_response()
        }
        Err(e) => e.into_response(),
    }
}
// 省略字段保留原值，显式 null 和数字均不能用来清空或改写铭牌。
fn present_sn<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceUpdateInput {
    #[serde(default, deserialize_with = "present_sn")]
    device_sn: Option<String>,
    display_name: String,
    enabled: bool,
    #[serde(default)]
    grants: Option<Vec<Grant>>,
    #[serde(default)]
    region: RegionUpdate,
}
async fn update(
    State(state): State<DeviceState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    input: Result<Json<DeviceUpdateInput>, JsonRejection>,
) -> Response {
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    let input = match body(input) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if let Some(grants) = &input.grants {
        if let Err(response) = validate_accounts(&state.accounts, grants).await {
            return response;
        }
    }
    let enabled = input.enabled;
    let settings = DeviceUpdate {
        device_sn: input.device_sn,
        display_name: input.display_name,
        enabled,
        region: input.region,
    };
    let actor = state.http.auth.username();
    let result = match input.grants {
        Some(grants) => {
            state
                .store
                .update_with_grants(&id, settings, Some(grants), actor)
                .await
        }
        None => state.store.update(&id, settings, actor).await,
    };
    match result {
        Ok(device) => {
            if !enabled {
                state.hub.disconnect(&id).await;
            }
            tracing::info!(actor=%state.http.auth.username(),device_id=%id,enabled,"管理员已更新设备");
            Json(view(&state, device).await).into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn delete(
    State(state): State<DeviceState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    match state.store.delete(&id).await {
        Ok(()) => {
            state.hub.disconnect(&id).await;
            tracing::info!(actor=%state.http.auth.username(),device_id=%id,"管理员已删除设备");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn rotate(
    State(state): State<DeviceState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    match state.store.rotate(&id).await {
        Ok(created) => {
            state.hub.disconnect(&id).await;
            tracing::info!(actor=%state.http.auth.username(),device_id=%id,"管理员已轮换设备凭据");
            Json(created).into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn grants(State(state): State<DeviceState>, Path(id): Path<String>) -> Response {
    match state.store.grants(&id).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => e.into_response(),
    }
}
async fn set_grants(
    State(state): State<DeviceState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    input: Result<Json<Vec<Grant>>, JsonRejection>,
) -> Response {
    if let Err(e) = action(&headers) {
        return e.into_response();
    }
    let input = match body(input) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if let Err(response) = validate_accounts(&state.accounts, &input).await {
        return response;
    }
    match state.store.set_grants(&id, input).await {
        Ok(()) => {
            tracing::info!(actor=%state.http.auth.username(),device_id=%id,"管理员已更新设备账号授权");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => e.into_response(),
    }
}
async fn validate_accounts(accounts: &AccountStore, grants: &[Grant]) -> Result<(), Response> {
    for grant in grants {
        match accounts.get(&grant.account_id).await {
            Ok(_) => {}
            Err(crate::accounts::AccountError::NotFound) => {
                return Err(error(StatusCode::BAD_REQUEST, "授权账号不存在"));
            }
            Err(_) => {
                return Err(error(StatusCode::SERVICE_UNAVAILABLE, "账号存储暂不可用"));
            }
        }
    }
    Ok(())
}
#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
