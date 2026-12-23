use super::*;
use crate::{
    auth::{AdminAuth, AuthConfig, hash_password},
    state::SessionRegistry,
    web_accounts::WebAccountStore,
};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use tower::ServiceExt;
async fn call(
    app: &Router,
    method: &str,
    path: &str,
    cookie: &str,
    action: &str,
    value: Value,
) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("Host", "platform.test")
                .header("Content-Type", "application/json")
                .header("Cookie", cookie)
                .header("X-MskDSP-Action", action)
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}
async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}
fn test_admin_auth() -> AdminAuth {
    AdminAuth::new(AuthConfig {
        password_hash: hash_password("admin-test-password").unwrap(),
        ..AuthConfig::default()
    })
    .unwrap()
}

fn http_state(auth: AdminAuth) -> HttpState {
    HttpState {
        auth,
        sessions: SessionRegistry::default(),
        protocol_version: "platform.v1".into(),
    }
}

async fn login(app: &Router, username: &str, password: &str) -> (Response, String) {
    let response = call(
        app,
        "POST",
        "/api/v1/auth/login",
        "",
        "auth",
        json!({"username": username, "password": password}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (response, cookie)
}

async fn admin_app(store: DeviceStore, accounts: AccountStore) -> (Router, String) {
    let state = http_state(test_admin_auth());
    let app =
        crate::http::router(state.clone()).merge(router(state, store, accounts, Hub::default()));
    let (_, cookie) = login(&app, "root", "admin-test-password").await;
    (app, cookie)
}

#[tokio::test]
async fn web_operator_can_create_enabled_device_until_permission_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.sqlite3"))
        .await
        .unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let web_accounts = WebAccountStore::open(dir.path().join("web-accounts.sqlite3"))
        .await
        .unwrap();
    let state = http_state(test_admin_auth().with_web_accounts(web_accounts.clone()));
    let app = crate::http::router(state.clone())
        .merge(crate::web_account_http::router(state.clone(), web_accounts))
        .merge(router(state, store.clone(), accounts, Hub::default()));
    let (_, root_cookie) = login(&app, "root", "admin-test-password").await;

    let web_accounts_path = "/api/v1/web-accounts";
    let username = "device-creator";
    let password = "operator-test-password";
    let account_input = json!({
        "username": username,
        "password": password,
        "can_create_device": true,
    });
    let account = call(
        &app,
        "POST",
        web_accounts_path,
        &root_cookie,
        "web-account",
        account_input.clone(),
    )
    .await;
    assert_eq!(account.status(), StatusCode::CREATED);
    let account = json_body(account).await;
    let account_id = account["id"].as_str().unwrap();
    let account_path = format!("{web_accounts_path}/{account_id}");

    let (response, operator_cookie) = login(&app, username, password).await;
    let operator = json_body(response).await;
    assert_eq!(operator["role"], "operator");
    assert_eq!(operator["landing_page"], "/devices/create");
    assert_eq!(operator["can_create_device"], true);
    for path in ["/devices/create", "/api/v1/device-regions"] {
        let response = call(&app, "GET", path, &operator_cookie, "", Value::Null).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
    }

    let devices_path = "/api/v1/devices";
    let missing = call(
        &app,
        "POST",
        devices_path,
        &operator_cookie,
        "device",
        json!({"display_name": "现场新增设备"}),
    )
    .await;
    assert!(missing.status().is_client_error());
    let device_input = json!({"display_name": "现场新增设备", "device_sn": "  0001A  "});
    let created = call(
        &app,
        "POST",
        devices_path,
        &operator_cookie,
        "device",
        device_input.clone(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    assert_eq!(created["enabled"], true);
    assert_eq!(created["device_sn"], "0001A");
    let device_id = created["device_id"].as_str().unwrap();
    let token = created["token"].as_str().unwrap();
    assert_eq!(
        store.authenticate(token).await.unwrap().device_id,
        device_id
    );

    let device_path = format!("{devices_path}/{device_id}");
    let token_path = format!("{device_path}/token");
    let detail = call(&app, "GET", &device_path, &root_cookie, "", Value::Null).await;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail = json_body(detail).await;
    assert_eq!(detail["device_id"], device_id);
    assert_eq!(detail["device_sn"], "0001A");
    assert_eq!(detail["enabled"], true);
    assert!(detail.get("token").is_none());
    let listed = call(&app, "GET", devices_path, &root_cookie, "", Value::Null).await;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = json_body(listed).await;
    assert_eq!(listed[0]["device_id"], device_id);
    assert_eq!(listed[0]["device_sn"], "0001A");
    assert_eq!(listed[0]["enabled"], true);

    let remove_permission = json!({
        "revision": account["revision"],
        "enabled": true,
        "can_create_device": false,
    });
    for (method, path, action, input) in [
        ("GET", devices_path, "", Value::Null),
        ("GET", device_path.as_str(), "", Value::Null),
        (
            "PUT",
            device_path.as_str(),
            "device",
            json!({"display_name":"现场新增设备","device_sn":"0002","enabled":true}),
        ),
        ("POST", token_path.as_str(), "device", Value::Null),
        ("GET", web_accounts_path, "", Value::Null),
        ("POST", web_accounts_path, "web-account", account_input),
        (
            "PUT",
            account_path.as_str(),
            "web-account",
            remove_permission.clone(),
        ),
    ] {
        let response = call(&app, method, path, &operator_cookie, action, input).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
    let me = call(
        &app,
        "GET",
        "/api/v1/auth/me",
        &operator_cookie,
        "",
        Value::Null,
    )
    .await;
    assert_eq!(me.status(), StatusCode::UNAUTHORIZED);

    let revoked = call(
        &app,
        "PUT",
        &account_path,
        &root_cookie,
        "web-account",
        remove_permission,
    )
    .await;
    assert_eq!(revoked.status(), StatusCode::OK);
    let revoked = json_body(revoked).await;
    let session_path = "/api/v1/auth/session";
    let session = call(&app, "GET", session_path, &operator_cookie, "", Value::Null).await;
    assert_eq!(session.status(), StatusCode::OK);
    let session = json_body(session).await;
    assert_eq!(session["can_create_device"], false);
    assert_eq!(session["landing_page"], "/no-access");
    let denied = call(
        &app,
        "POST",
        devices_path,
        &operator_cookie,
        "device",
        device_input,
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(store.list().await.unwrap().len(), 1);

    let disabled = call(
        &app,
        "PUT",
        &account_path,
        &root_cookie,
        "web-account",
        json!({
            "revision": revoked["revision"],
            "enabled": false,
            "can_create_device": false,
        }),
    )
    .await;
    assert_eq!(disabled.status(), StatusCode::OK);
    let session = call(&app, "GET", session_path, &operator_cookie, "", Value::Null).await;
    assert_eq!(session.status(), StatusCode::UNAUTHORIZED);
}

// 首次登记按 UTF-8 字节校验，在其他设备补录或纠正时同样不能占用已登记的编号。
#[tokio::test]
async fn device_sn_is_required_unique_and_can_be_backfilled_without_changing_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("devices.sqlite3");
    let store = DeviceStore::open(path.clone()).await.unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let (app, cookie) = admin_app(store.clone(), accounts).await;
    let devices = "/api/v1/devices";
    for input in [
        json!({"display_name":"设备"}),
        json!({"display_name":"设备","device_sn":null}),
        json!({"display_name":"设备","device_sn":1}),
        json!({"display_name":"设备","device_sn":"　 "}),
        json!({"display_name":"设备","device_sn":"0\n01"}),
        json!({"display_name":"设备","device_sn":"测".repeat(43)}),
    ] {
        let invalid = call(&app, "POST", devices, &cookie, "device", input).await;
        assert!(invalid.status().is_client_error());
    }
    assert!(store.list().await.unwrap().is_empty());
    let sn = format!("00{}", "测".repeat(42));
    let registered = json!({"display_name":"设备","device_sn":format!(" {sn} ")});
    let created = call(&app, "POST", devices, &cookie, "device", registered).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    assert_eq!(created["device_sn"], sn);
    let conflict = call(
        &app,
        "POST",
        devices,
        &cookie,
        "device",
        json!({"display_name":"同号设备","device_sn":sn}),
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let reason = json_body(conflict).await;
    assert_eq!(reason["error"], "设备铭牌编号已登记，不能重复使用");
    assert_eq!(store.list().await.unwrap().len(), 1);

    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "INSERT INTO devices VALUES('legacy','存量设备',1,'legacy-token-hash',1);
         INSERT INTO grants VALUES('legacy','existing',1,0,1);",
    )
    .unwrap();
    let legacy = "/api/v1/devices/legacy";
    let detail = call(&app, "GET", legacy, &cookie, "", Value::Null).await;
    assert_eq!(json_body(detail).await["device_sn"], "");
    db.execute("INSERT INTO device_backup_ids VALUES('legacy')", [])
        .unwrap();
    let blocked = call(&app, "DELETE", legacy, &cookie, "device", Value::Null).await;
    assert_eq!(blocked.status(), StatusCode::CONFLICT);
    let reason = json_body(blocked).await;
    assert_eq!(
        reason["error"],
        "该设备已有配置备份，请先补录设备编号并保存，再删除设备"
    );
    let unchanged = call(
        &app,
        "PUT",
        legacy,
        &cookie,
        "device",
        json!({"display_name":"存量设备","enabled":true}),
    )
    .await;
    assert_eq!(unchanged.status(), StatusCode::OK);
    assert_eq!(json_body(unchanged).await["device_sn"], "");
    let rotated = call(
        &app,
        "POST",
        "/api/v1/devices/legacy/token",
        &cookie,
        "device",
        Value::Null,
    )
    .await;
    let rotated = json_body(rotated).await;
    assert_eq!(rotated["device_sn"], "");
    let token = rotated["token"].as_str().unwrap();
    for value in [" 001 ", "002"] {
        let update = json!({"display_name":"存量设备","enabled":true,"device_sn":value});
        let saved = call(&app, "PUT", legacy, &cookie, "device", update).await;
        assert_eq!(saved.status(), StatusCode::OK);
        let saved = json_body(saved).await;
        assert_eq!(saved["device_sn"], value.trim());
        assert_eq!(saved["device_id"], "legacy");
        assert!(saved.get("token").is_none());
        let identity = store.authenticate(token).await.unwrap();
        assert_eq!(identity.device_sn, value.trim());
        let authorized = store.for_account("existing").await.unwrap();
        assert_eq!(authorized[0].0.device_sn, value.trim());
        assert!(authorized[0].1.allow_grpc);
        assert!(!authorized[0].1.allow_ssh);
    }
    let conflict = call(
        &app,
        "PUT",
        legacy,
        &cookie,
        "device",
        json!({"display_name":"冲突","enabled":false,"device_sn":sn,"grants":[]}),
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let unchanged = store.authenticate(token).await.unwrap();
    assert_eq!(unchanged.display_name, "存量设备");
    assert_eq!(unchanged.device_sn, "002");
    assert_eq!(store.for_account("existing").await.unwrap().len(), 1);
    let audit_count: i64 = db
        .query_row(
            "SELECT count(*) FROM device_sn_audit WHERE device_id='legacy' AND actor='root'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audit_count, 2);
    // 纠错释放误填的编号，只有注销时实际登记的编号需要永久保留。
    let corrected = call(
        &app,
        "POST",
        devices,
        &cookie,
        "device",
        json!({"display_name":"正确设备","device_sn":"001"}),
    )
    .await;
    assert_eq!(corrected.status(), StatusCode::CREATED);
    let deleted = call(&app, "DELETE", legacy, &cookie, "device", Value::Null).await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
}

// 创建设备不自动授权已有账号；旧设备明确授权、禁用状态和后建账号不受影响。
#[tokio::test]
async fn device_creation_keeps_existing_accounts_ungranted_without_changing_other_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let device_db = dir.path().join("devices.sqlite3");
    let store = DeviceStore::open(device_db.clone()).await.unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let mut existing_accounts = Vec::new();
    for username in ["operator-one", "operator-two", "disabled-operator"] {
        existing_accounts.push(
            accounts
                .create(crate::accounts::NewAccount {
                    role: "operator".into(),
                    username: username.into(),
                    password: "field-password-123".into(),
                    display_name: username.into(),
                })
                .await
                .unwrap(),
        );
    }
    let disabled = &existing_accounts[2];
    accounts
        .update(
            &disabled.id,
            disabled.revision,
            crate::accounts::AccountUpdate {
                role: None,
                display_name: disabled.display_name.clone(),
                enabled: false,
            },
        )
        .await
        .unwrap();
    let custom_grants = vec![Grant {
        account_id: existing_accounts[0].id.clone(),
        allow_grpc: false,
        allow_ssh: true,
    }];
    store
        .create(
            NewDevice {
                device_id: "old-device".into(),
                device_sn: "SN-old-device".into(),
                display_name: "原有设备".into(),
                region: None,
            },
            custom_grants.clone(),
            "root",
        )
        .await
        .unwrap();
    store
        .create(
            NewDevice {
                device_id: "old-ungranted-device".into(),
                device_sn: "SN-old-ungranted-device".into(),
                display_name: "原有未授权设备".into(),
                region: None,
            },
            vec![],
            "root",
        )
        .await
        .unwrap();
    let (app, cookie) = admin_app(store, accounts.clone()).await;
    let created = call(
        &app,
        "POST",
        "/api/v1/devices",
        &cookie,
        "device",
        json!({"display_name":"研发测试","device_sn":"SN-lab"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    let id = created["device_id"].as_str().unwrap();
    let grants_path = format!("/api/v1/devices/{id}/grants");
    let expected: Vec<Grant> = vec![];
    let response = call(&app, "GET", &grants_path, &cookie, "", json!(null)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!(expected));

    // 重新打开数据库，确认权限在创建成功时已经落盘。
    let reopened = DeviceStore::open(device_db).await.unwrap();
    assert_eq!(json!(reopened.grants(id).await.unwrap()), json!(expected));
    for account in &existing_accounts {
        for service in ["DataCenter", "ssh"] {
            assert!(matches!(
                reopened.authorize(id, &account.id, service).await,
                Err(StoreError::Denied)
            ));
        }
    }
    assert!(
        accounts
            .verify("operator-one", "field-password-123")
            .await
            .is_ok()
    );
    assert!(matches!(
        accounts
            .verify("disabled-operator", "field-password-123")
            .await,
        Err(crate::accounts::AccountError::Unauthorized)
    ));
    assert_eq!(
        json!(reopened.grants("old-device").await.unwrap()),
        json!(custom_grants)
    );
    assert!(
        reopened
            .grants("old-ungranted-device")
            .await
            .unwrap()
            .is_empty()
    );

    let later = accounts
        .create(crate::accounts::NewAccount {
            role: "operator".into(),
            username: "later-operator".into(),
            password: "field-password-123".into(),
            display_name: "后建账号".into(),
        })
        .await
        .unwrap();
    assert_eq!(json!(reopened.grants(id).await.unwrap()), json!(expected));
    assert!(reopened.for_account(&later.id).await.unwrap().is_empty());
    for service in ["DataCenter", "ssh"] {
        assert!(matches!(
            reopened.authorize(id, &later.id, service).await,
            Err(StoreError::Denied)
        ));
    }
}

// 没有上位机账号时仍可创建设备，设备凭据有效且授权为空。
#[tokio::test]
async fn device_creation_without_accounts_keeps_empty_grants() {
    let dir = tempfile::tempdir().unwrap();
    let device_db = dir.path().join("devices.sqlite3");
    let store = DeviceStore::open(device_db.clone()).await.unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let (app, cookie) = admin_app(store, accounts).await;
    let created = call(
        &app,
        "POST",
        "/api/v1/devices",
        &cookie,
        "device",
        json!({"device_id":"first-device","display_name":"首台设备","device_sn":"SN-1"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    assert_eq!(created["device_id"], "first-device");
    assert_eq!(created.get("region"), Some(&Value::Null));
    let reopened = DeviceStore::open(device_db).await.unwrap();
    assert!(reopened.grants("first-device").await.unwrap().is_empty());
    assert_eq!(
        reopened
            .authenticate(created["token"].as_str().unwrap())
            .await
            .unwrap()
            .device_id,
        "first-device"
    );
}

// 管理员权限与操作标记保护设备凭据；创建、授权、轮换、删除均可实际执行。
#[tokio::test]
async fn device_management_is_admin_only_and_token_is_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.sqlite3"))
        .await
        .unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let account = accounts
        .create(crate::accounts::NewAccount {
            role: "operator".into(),
            username: "operator".into(),
            password: "field-password-123".into(),
            display_name: "维护".into(),
        })
        .await
        .unwrap();
    let state = http_state(test_admin_auth());
    let app = crate::http::router(state.clone()).merge(router(
        state,
        store.clone(),
        accounts,
        Hub::default(),
    ));
    assert_eq!(
        call(&app, "GET", "/api/v1/devices", "", "", json!(null))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let (_, cookie) = login(&app, "root", "admin-test-password").await;
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/v1/devices",
            &cookie,
            "",
            json!({"device_id":"field","display_name":"现场","device_sn":"SN-1"})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let created = call(
        &app,
        "POST",
        "/api/v1/devices",
        &cookie,
        "device",
        json!({"display_name":"现场","device_sn":"SN-1"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    let id = created["device_id"].as_str().unwrap();
    assert!(id.starts_with("device-"));
    assert_eq!(created["display_name"], "现场");
    assert_eq!(created["enabled"], true);
    let device_path = format!("/api/v1/devices/{id}");
    let grants_path = format!("{device_path}/grants");
    let token_path = format!("{device_path}/token");
    let token = created["token"].as_str().unwrap();
    assert_eq!(store.authenticate(token).await.unwrap().device_id, id);
    assert_eq!(created["token"].as_str().unwrap().len(), 64);
    assert_eq!(
        call(&app, "GET", &device_path, &cookie, "", json!(null))
            .await
            .status(),
        StatusCode::OK
    );
    let listed =
        json_body(call(&app, "GET", "/api/v1/devices", &cookie, "", json!(null)).await).await;
    assert!(listed[0].get("token").is_none());
    assert!(listed[0].get("token_hash").is_none());
    assert_eq!(listed[0]["device_id"], id);
    let grants = json!([{"account_id":account.id,"allow_grpc":true,"allow_ssh":false}]);
    assert_eq!(
        call(&app, "PUT", &grants_path, &cookie, "device", grants)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            &grants_path,
            &cookie,
            "device",
            json!([{"account_id":"missing","allow_grpc":true,"allow_ssh":false}])
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let rotated =
        json_body(call(&app, "POST", &token_path, &cookie, "device", json!(null)).await).await;
    assert_eq!(rotated["device_id"], id);
    assert_eq!(rotated["device_sn"], "SN-1");
    assert!(store.authenticate(token).await.is_err());
    assert!(
        store
            .authenticate(rotated["token"].as_str().unwrap())
            .await
            .is_ok()
    );
    assert_eq!(
        call(&app, "DELETE", &device_path, &cookie, "device", json!(null))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(store.list().await.unwrap().is_empty());

    // 兼容既有 API 调用，显式设备 ID 继续原样保存。
    let legacy = call(
        &app,
        "POST",
        "/api/v1/devices",
        &cookie,
        "device",
        json!({"device_id":"field","display_name":"已有接口","device_sn":"SN-2"}),
    )
    .await;
    assert_eq!(legacy.status(), StatusCode::CREATED);
    assert_eq!(json_body(legacy).await["device_id"], "field");
}

// 统一请求写入设备与授权；非法输入不能部分更新，旧设备与授权 API 保持兼容。
#[tokio::test]
async fn unified_device_update_validates_and_preserves_legacy_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("devices.sqlite3");
    let store = DeviceStore::open(path.clone()).await.unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let account = accounts
        .create(crate::accounts::NewAccount {
            role: "operator".into(),
            username: "worker".into(),
            password: "field-password-123".into(),
            display_name: "运维".into(),
        })
        .await
        .unwrap();
    let original = Grant {
        account_id: account.id.clone(),
        allow_grpc: true,
        allow_ssh: false,
    };
    store
        .create(
            NewDevice {
                device_id: "field".into(),
                device_sn: "SN-field".into(),
                display_name: "原设备".into(),
                region: None,
            },
            vec![original.clone()],
            "root",
        )
        .await
        .unwrap();
    let (app, cookie) = admin_app(store.clone(), accounts).await;
    let path = "/api/v1/devices/field";
    let region = json!({"province":"浙江省","city":"杭州市","district":"余杭区"});
    for input in [
        json!({"display_name":"新设备","enabled":false,"device_sn":null}),
        json!({"display_name":"新设备","enabled":false,"device_sn":"   "}),
        json!({"display_name":"新设备","enabled":false,"device_sn":23}),
        json!({"display_name":"新设备","enabled":false,"grants":[{"account_id":"missing","allow_grpc":true,"allow_ssh":true}]}),
        json!({"display_name":"新设备","enabled":false,"grants":[original.clone(),original.clone()]}),
        json!({"display_name":" ","enabled":false,"grants":[]}),
        json!({"display_name":"新设备","enabled":false,"grants":[{"account_id":account.id,"allow_grpc":"true","allow_ssh":false}]}),
        json!({"display_name":"新设备","enabled":false,"region":{"province":"浙江省","city":"杭州市","district":"朝阳区"}}),
    ] {
        let response = call(&app, "PUT", path, &cookie, "device", input).await;
        assert!(response.status().is_client_error());
        let device = store.get("field").await.unwrap();
        assert_eq!(device.display_name, "原设备");
        assert_eq!(device.device_sn, "SN-field");
        assert!(device.enabled);
        assert!(device.region.is_none());
        assert_eq!(
            json!(store.grants("field").await.unwrap()),
            json!([original.clone()])
        );
    }
    let replacement = json!([{"account_id":account.id,"allow_grpc":false,"allow_ssh":true}]);
    let response = call(
        &app,
        "PUT",
        path,
        &cookie,
        "device",
        json!({
            "display_name":"统一保存","device_sn":"  000998  ","enabled":false,
            "grants":replacement,"region":region
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let saved = json_body(response).await;
    assert_eq!(saved["display_name"], "统一保存");
    assert_eq!(saved["device_sn"], "000998");
    assert_eq!(saved["enabled"], false);
    assert_eq!(saved["region"], region);
    assert_eq!(json!(store.grants("field").await.unwrap()), replacement);
    assert_eq!(
        call(
            &app,
            "PUT",
            path,
            &cookie,
            "device",
            json!({"display_name":"旧接口","enabled":true})
        )
        .await
        .status(),
        StatusCode::OK
    );
    let detail = call(&app, "GET", path, &cookie, "", json!(null)).await;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail = json_body(detail).await;
    assert_eq!(detail["region"], region);
    assert_eq!(detail["device_sn"], "000998");
    assert_eq!(json!(store.grants("field").await.unwrap()), replacement);
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/v1/devices/field/grants",
            &cookie,
            "device",
            json!([])
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert!(store.grants("field").await.unwrap().is_empty());
    let cleared = call(
        &app,
        "PUT",
        path,
        &cookie,
        "device",
        json!({"display_name":"旧接口","enabled":true,"region":null}),
    )
    .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(json_body(cleared).await.get("region"), Some(&Value::Null));
    let input = json!({"display_name":"不应保存","enabled":false,"grants":[]});
    assert_eq!(
        call(&app, "PUT", path, "", "device", input.clone())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, "PUT", path, &cookie, "", input).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(store.get("field").await.unwrap().display_name, "旧接口");
}

#[tokio::test]
async fn batch_regions_check_permissions_and_commit_all_devices_together() {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.sqlite3"))
        .await
        .unwrap();
    let accounts = AccountStore::open(dir.path().join("accounts.sqlite3"))
        .await
        .unwrap();
    let (app, cookie) = admin_app(store.clone(), accounts).await;
    let path = "/api/v1/device-regions";
    let assigned = json!({"province":"浙江省","city":"杭州市","district":"余杭区"});
    let new_region = json!({"province":"浙江省","city":"杭州市","district":null});
    assert_eq!(
        call(&app, "GET", path, "", "", json!(null)).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let catalog = call(&app, "GET", path, &cookie, "", json!(null)).await;
    assert_eq!(catalog.status(), StatusCode::OK);
    assert_eq!(catalog.headers()["content-type"], "application/json");
    assert_eq!(json_body(catalog).await["广东省"]["东莞市"], json!([]));
    for (id, region) in [("first", assigned.clone()), ("second", Value::Null)] {
        let response = call(
            &app,
            "POST",
            "/api/v1/devices",
            &cookie,
            "device",
            json!({"device_id":id,"display_name":id,"device_sn":format!("SN-{id}"),"region":region}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(json_body(response).await["region"], region);
    }
    let new_values =
        json!({"device_ids":["first","second"],"region":{"province":"浙江省","city":"杭州市"}});
    assert_eq!(
        call(&app, "PUT", path, &cookie, "", new_values.clone())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for (input, status) in [
        (
            json!({"device_ids":["first","missing"],"region":new_region}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"device_ids":["first","first"],"region":null}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"device_ids":["first"],"region":{"province":"广东省","city":"杭州市","district":"余杭区"}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"device_ids":["first"],"region":{"province":"浙江省","city":"杭州市","district":"南山区"}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"device_ids":["first"]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            call(&app, "PUT", path, &cookie, "device", input)
                .await
                .status(),
            status
        );
        assert_eq!(json!(store.get("first").await.unwrap().region), assigned);
        assert!(store.get("second").await.unwrap().region.is_none());
    }
    let grant = Grant {
        account_id: "operator".into(),
        allow_grpc: true,
        allow_ssh: false,
    };
    store
        .set_grants("first", vec![grant.clone()])
        .await
        .unwrap();
    assert_eq!(
        call(&app, "PUT", path, &cookie, "device", new_values)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let list = call(&app, "GET", "/api/v1/devices", &cookie, "", json!(null)).await;
    assert_eq!(list.status(), StatusCode::OK);
    let list = json_body(list).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["region"], new_region);
    assert_eq!(list[1]["region"], new_region);
    assert_eq!(
        call(
            &app,
            "PUT",
            path,
            &cookie,
            "device",
            json!({"device_ids":["first","second"],"region":null})
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    for device in store.list().await.unwrap() {
        assert!(device.region.is_none());
        assert!(device.enabled);
    }
    assert_eq!(json!(store.grants("first").await.unwrap()), json!([grant]));
}
