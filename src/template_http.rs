use crate::{
    auth,
    http::HttpState,
    modbus_templates::{StoreError, TemplateStore},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tracing::{info, warn};

const LIMIT: usize = 10 * 1024 * 1024;

#[derive(Clone)]
struct TemplateState {
    templates: TemplateStore,
    action: &'static str,
}

pub fn router(auth: HttpState, templates: TemplateStore) -> Router {
    template_router(
        auth,
        templates,
        "/api/v1/modbus-templates",
        "modbus-template",
    )
}

pub fn pcd_router(auth: HttpState, templates: TemplateStore) -> Router {
    template_router(auth, templates, "/api/v1/pcd-templates", "pcd-template")
}

fn template_router(
    auth: HttpState,
    templates: TemplateStore,
    prefix: &str,
    action: &'static str,
) -> Router {
    let state = TemplateState { templates, action };
    let mut routes = Router::new()
        .route(prefix, get(list).post(create))
        .route(&format!("{prefix}/trash"), get(list_trash))
        .route(&format!("{prefix}/trash/{{id}}/restore"), post(restore))
        .route(
            &format!("{prefix}/{{id}}"),
            get(detail).put(update).delete(delete),
        )
        .route(&format!("{prefix}/{{id}}/download"), get(download));
    if action == "pcd-template" {
        routes = routes.route(&format!("{prefix}/validate"), post(validate));
    }
    routes
        .layer(DefaultBodyLimit::max(LIMIT))
        .route_layer(middleware::from_fn_with_state(
            auth,
            auth::require_admin_api,
        ))
        .layer(middleware::from_fn(auth::no_cache))
        .with_state(state)
}

pub async fn page() -> Html<&'static str> {
    Html(include_str!("../web/modbus-templates.html"))
}

pub async fn pcd_page() -> Html<&'static str> {
    Html(include_str!("../web/pcd-templates.html"))
}

fn error(status: StatusCode, message: impl ToString) -> Response {
    (status, Json(json!({"error": message.to_string()}))).into_response()
}

fn storage_error(failure: StoreError) -> Response {
    let status = failure.status();
    warn!(status = status.as_u16(), error = %failure, "点表操作失败");
    error(status, failure)
}

struct RequestError {
    status: StatusCode,
    message: &'static str,
}

impl IntoResponse for RequestError {
    fn into_response(self) -> Response {
        error(self.status, self.message)
    }
}

fn request_error(status: StatusCode, message: &'static str) -> RequestError {
    RequestError { status, message }
}

fn action(headers: &HeaderMap, required: &str) -> Result<(), RequestError> {
    let actions: Vec<_> = headers.get_all("X-MskDSP-Action").iter().collect();
    if actions.len() != 1 || actions[0] != required {
        return Err(request_error(StatusCode::FORBIDDEN, "缺少点表操作标记"));
    }
    let hosts: Vec<_> = headers.get_all(header::HOST).iter().collect();
    let origins: Vec<_> = headers.get_all(header::ORIGIN).iter().collect();
    if hosts.len() != 1 || origins.len() > 1 {
        return Err(request_error(StatusCode::FORBIDDEN, "点表请求来源不正确"));
    }
    let host = hosts[0].to_str().unwrap_or_default();
    if host.contains('@')
        || host.parse::<axum::http::uri::Authority>().is_err()
        || (!origins.is_empty()
            && !origins[0].to_str().is_ok_and(|origin| {
                origin.eq_ignore_ascii_case(&format!("http://{host}"))
                    || origin.eq_ignore_ascii_case(&format!("https://{host}"))
            }))
    {
        return Err(request_error(StatusCode::FORBIDDEN, "不允许跨源点表操作"));
    }
    Ok(())
}

fn revision(headers: &HeaderMap) -> Result<u64, RequestError> {
    let values: Vec<_> = headers.get_all(header::IF_MATCH).iter().collect();
    if values.is_empty() {
        return Err(request_error(
            StatusCode::PRECONDITION_REQUIRED,
            "请提供点表版本后再保存、删除或恢复",
        ));
    }
    if values.len() != 1 {
        return Err(request_error(StatusCode::BAD_REQUEST, "点表版本格式不正确"));
    }
    values[0]
        .to_str()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| request_error(StatusCode::BAD_REQUEST, "点表版本格式不正确"))
}

fn body(value: Result<Json<Value>, JsonRejection>) -> Result<Value, RequestError> {
    value.map(|Json(value)| value).map_err(|rejection| {
        request_error(
            rejection.status(),
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                "点表文件不能超过 10 MiB"
            } else {
                "点表请求必须是合法 JSON，内容类型为 application/json"
            },
        )
    })
}

async fn list(State(state): State<TemplateState>) -> Response {
    match state.templates.list().await {
        Ok(records) => Json(records).into_response(),
        Err(failure) => storage_error(failure),
    }
}

async fn list_trash(State(state): State<TemplateState>) -> Response {
    match state.templates.list_trash().await {
        Ok(records) => Json(records).into_response(),
        Err(failure) => storage_error(failure),
    }
}

async fn restore(
    State(state): State<TemplateState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = action(&headers, state.action) {
        return response.into_response();
    }
    let revision = match revision(&headers) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    match state.templates.restore(&id, revision).await {
        Ok(record) => {
            info!(id, revision = %record["revision"], "点表已从回收站恢复");
            Json(record).into_response()
        }
        Err(failure) => storage_error(failure),
    }
}

async fn detail(State(state): State<TemplateState>, Path(id): Path<String>) -> Response {
    match state.templates.get(&id).await {
        Ok(record) => Json(record).into_response(),
        Err(failure) => storage_error(failure),
    }
}

async fn validate(
    State(state): State<TemplateState>,
    headers: HeaderMap,
    value: Result<Json<Value>, JsonRejection>,
) -> Response {
    if let Err(response) = action(&headers, state.action) {
        return response.into_response();
    }
    let template = match body(value) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    match state.templates.check(&template) {
        Ok(()) => Json(template).into_response(),
        Err(failure) => storage_error(failure),
    }
}

async fn create(
    State(state): State<TemplateState>,
    headers: HeaderMap,
    value: Result<Json<Value>, JsonRejection>,
) -> Response {
    if let Err(response) = action(&headers, state.action) {
        return response.into_response();
    }
    let template = match body(value) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    match state.templates.create(template).await {
        Ok(record) => {
            info!(id = %record["id"], "点表已创建并保存");
            (StatusCode::CREATED, Json(record)).into_response()
        }
        Err(failure) => storage_error(failure),
    }
}

async fn update(
    State(state): State<TemplateState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    value: Result<Json<Value>, JsonRejection>,
) -> Response {
    if let Err(response) = action(&headers, state.action) {
        return response.into_response();
    }
    let revision = match revision(&headers) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    let template = match body(value) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    match state.templates.update(&id, revision, template).await {
        Ok(record) => {
            info!(id = %id, revision = %record["revision"], "点表修改已保存");
            Json(record).into_response()
        }
        Err(failure) => storage_error(failure),
    }
}

async fn delete(
    State(state): State<TemplateState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = action(&headers, state.action) {
        return response.into_response();
    }
    let revision = match revision(&headers) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    match state.templates.delete(&id, revision).await {
        Ok(()) => {
            info!(id = %id, revision, "点表已移入回收站，保留90天");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(failure) => storage_error(failure),
    }
}

async fn download(State(state): State<TemplateState>, Path(id): Path<String>) -> Response {
    match state.templates.get(&id).await {
        Ok(record) => {
            // 模板 id 经过白名单校验，文件名不会包含路径或响应头控制字符。
            let filename = record["template"]["id"].as_str().unwrap_or(&id);
            let attachment = format!("attachment; filename=\"{filename}.json\"");
            match serde_json::to_string_pretty(&record["template"]) {
                Ok(json) => (
                    [
                        (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                        (header::CONTENT_DISPOSITION, attachment.as_str()),
                    ],
                    json + "\n",
                )
                    .into_response(),
                Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "点表导出失败"),
            }
        }
        Err(failure) => storage_error(failure),
    }
}
