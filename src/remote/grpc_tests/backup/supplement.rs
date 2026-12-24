//! 复用直传、代传和完整预演夹具。附加数据只使用虚构地址、证书与表文件。
use super::*;
use serde_json::{Value, json};

#[derive(Clone, PartialEq, Message)]
struct TestImage {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(bytes = "vec", repeated, tag = "2")]
    parts: Vec<Vec<u8>>,
    #[prost(bytes = "vec", tag = "3")]
    vertical_json: Vec<u8>,
}

fn snapshot(data: &Value) -> Vec<u8> {
    TestImage {
        version: 2,
        parts: vec![b"dsp-only-part".to_vec()],
        vertical_json: serde_json::to_vec(data).unwrap(),
    }
    .encode_to_vec()
}

fn projection(address: &str, device: &str) -> Value {
    let mut value = json!({
        "version": 1, "address_state": address, "device_state": device,
        "addresses": [], "tables": {}, "certificates": []
    });
    if address == "ready" {
        value["addresses"] = json!([
            "192.0.2.1",
            "192.0.2.2",
            "192.0.2.3",
            "192.0.2.4",
            "192.0.2.5",
            "192.0.2.6"
        ]);
    }
    if device == "ready" {
        value["tables"] = json!({"network":"YWJj","routes":"","tunnels":"","policies":""});
        value["certificates"] = json!([{"name":"site.cer","data":"AQID"}]);
    }
    value
}

fn upload_frames(token: &str, id: &str, base: &str, value: &Value) -> Vec<BackupFrame> {
    snapshot_frames(
        token,
        id,
        base,
        &snapshot(value),
        2,
        value["address_state"].as_str().unwrap(),
        value["device_state"].as_str().unwrap(),
    )
}

impl Fixture {
    async fn upload_v2(
        &mut self,
        token: &str,
        id: &str,
        base: &str,
        value: &Value,
    ) -> BackupRecord {
        let parts = upload_frames(token, id, base, value);
        let input = direct(tokio_stream::iter(parts), token);
        self.backup.upload_backup(input).await.unwrap().into_inner()
    }

    async fn maintenance(&self, id: &str, allowed: bool) {
        self.store
            .set_grants(
                id,
                vec![Grant {
                    account_id: self.account.clone(),
                    allow_grpc: true,
                    allow_ssh: allowed,
                }],
            )
            .await
            .unwrap();
    }

    async fn selected(
        &mut self,
        source: &Value,
        target: &Value,
    ) -> (RestoreSelection, String, BackupRecord) {
        let token = self.token.clone();
        let original = self.upload_v2(&token, "field", "", source).await;
        let replacement = self
            .store
            .create(
                NewDevice {
                    device_id: "replacement".into(),
                    device_sn: "SN-replacement".into(),
                    display_name: "新机".into(),
                    region: None,
                },
                vec![],
                "root",
            )
            .await
            .unwrap();
        self.maintenance("replacement", true).await;
        let current = self
            .upload_v2(&replacement.token, "replacement", "", target)
            .await;
        let choice = RestoreSelection {
            source_device_id: "field".into(),
            snapshot_id: original.snapshot_id,
            target_device_id: "replacement".into(),
            current_sha256: current.sha256.clone(),
            request_id: "d".repeat(32),
        };
        (choice, replacement.token, current)
    }

    async fn supplement(&mut self, scope: &RestoreSupplementRequest) -> Value {
        let req = request(scope.clone(), &self.user);
        let mut stream = self
            .backup
            .get_restore_supplement(req)
            .await
            .unwrap()
            .into_inner();
        let first = stream.message().await.unwrap().unwrap();
        assert!(first.data.is_empty());
        assert_eq!(first.header.len(), 12);
        let mut bytes = vec![];
        while let Some(frame) = stream.message().await.unwrap() {
            assert!(frame.header.is_empty());
            assert!((1..=262144).contains(&frame.data.len()));
            bytes.extend(frame.data);
        }
        let id = &scope.selection.as_ref().unwrap().request_id;
        let nonce = aead::Nonce::try_assume_unique_for_key(&first.header).unwrap();
        let plain = cipher(key(&self.user, "supplement", id))
            .open_in_place(nonce, aead::Aad::from(scope.encode_to_vec()), &mut bytes)
            .unwrap();
        serde_json::from_slice(plain).unwrap()
    }
}

fn scope(choice: &RestoreSelection, dispatch: bool, vertical: bool) -> RestoreSupplementRequest {
    RestoreSupplementRequest {
        selection: Some(choice.clone()),
        include_dispatch: dispatch,
        include_vertical: vertical,
    }
}

fn confirm(scope: &RestoreSupplementRequest) -> RestoreConfirmation {
    RestoreConfirmation {
        selection: scope.selection.clone(),
        source_sn: "SN-field".into(),
        target_sn: "SN-replacement".into(),
        confirmed: true,
        confirm_replacement: true,
        include_dispatch: scope.include_dispatch,
        include_vertical: scope.include_vertical,
        ..Default::default()
    }
}

// 同一快照代传和直传只保留一个版本，读取失败后仍能找到原来的完整版本。
#[tokio::test]
async fn second_schema_cross_path_history_preserves_independent_states() {
    let mut f = Fixture::start().await;
    let token = f.token.clone();
    let ready = projection("ready", "ready");
    let first = f.upload_v2(&token, "field", "", &ready).await;
    assert_eq!(first.schema_version, 2);
    assert_eq!(first.address_state, "ready");
    assert_eq!(first.device_state, "ready");
    let input = tokio_stream::iter(upload_frames(&token, "field", "", &ready));
    let relay = f.backup.upload_backup(request(input, &f.user)).await;
    assert_eq!(relay.unwrap().into_inner(), first);
    let partial = projection("missing", "unauthorized");
    let last = f
        .upload_v2(&token, "field", &first.snapshot_id, &partial)
        .await;
    assert_eq!(last.address_state, "missing");
    assert_eq!(last.device_state, "unauthorized");
    assert_eq!(f.head().await.as_ref(), Some(&last));
    let query = request(BackupQuery::default(), &f.user);
    let list = f.backup.list_backups(query).await.unwrap().into_inner();
    assert_eq!(list.records, vec![last, first]);
}

// 重开旧库只增加空状态列，旧密文原始认证数据必须仍能校验。
#[tokio::test]
async fn legacy_schema_migration_keeps_the_old_vault_and_record() {
    use backup_service_server::BackupService;

    let mut f = Fixture::start().await;
    let token = f.token.clone();
    let old = f.upload("field", &token, "", b"old").await;
    f.store
        .run(|db| {
            db.execute_batch(
                "ALTER TABLE config_backups DROP COLUMN address_state;
                 ALTER TABLE config_backups DROP COLUMN device_state;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let service = Backup::open(f._dir.path(), None, f.store.clone(), f.auth.clone()).await;
    assert_eq!(f.head().await, Some(old.clone()));
    let choice = RestoreSelection {
        source_device_id: "field".into(),
        snapshot_id: old.snapshot_id,
        target_device_id: "field".into(),
        current_sha256: old.sha256,
        request_id: "e".repeat(32),
    };
    let req = request(choice.clone(), &f.user);
    let mut stream = service.prepare_restore(req).await.unwrap().into_inner();
    while let Some(frame) = tokio_stream::StreamExt::next(&mut stream).await {
        frame.unwrap();
    }
    let req = request(
        RestoreConfirmation {
            selection: Some(choice),
            source_sn: "SN-field".into(),
            target_sn: "SN-field".into(),
            confirmed: true,
            include_network: true,
            ..Default::default()
        },
        &f.user,
    );
    service.authorize_restore(req).await.unwrap();
}

// 即使上传凭据和密文均有效，状态造假和不完整的附加内容也不能入库。
#[tokio::test]
async fn invalid_status_or_files_rejected_prior_to_commit() {
    let mut f = Fixture::start().await;
    for case in [
        "header",
        "version",
        "address",
        "name",
        "base64",
        "other",
        "table",
        "duplicate",
        "case_alias",
        "key_name",
        "key_content",
        "legacy",
    ] {
        let mut data = projection("ready", "ready");
        match case {
            "version" => data["version"] = json!(2),
            "address" => data["addresses"][1] = json!("192.0.2.256"),
            "name" => data["certificates"][0]["name"] = json!("../bad.cer"),
            "base64" => data["tables"]["network"] = json!("!"),
            "other" => data["unknown"] = json!(1),
            "table" => data["tables"]["routes"] = Value::Null,
            "duplicate" => {
                let row = data["certificates"][0].clone();
                data["certificates"] = json!([row, row]);
            }
            "case_alias" => {
                let mut row = data["certificates"][0].clone();
                row["name"] = json!("SITE.CER");
                data["certificates"].as_array_mut().unwrap().push(row);
            }
            "key_name" => data["certificates"][0]["name"] = json!("local.key"),
            "key_content" => data["certificates"][0]["data"] = json!("UFJJVkFURSBLRVk="),
            "header" | "legacy" => {}
            _ => unreachable!(),
        }
        let schema = if case == "legacy" { 1 } else { 2 };
        let status = if case == "header" { "busy" } else { "ready" };
        let input = snapshot_frames(
            &f.token,
            "field",
            "",
            &snapshot(&data),
            schema,
            "ready",
            status,
        );
        let req = direct(tokio_stream::iter(input), &f.token);
        let err = f.backup.upload_backup(req).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{case}");
    }
    // 头和正文状态一致，仍不能让未就绪分区夹带旧数据，或用旧头封装新载荷。
    let mut stale = projection("ready", "ready");
    stale["device_state"] = json!("stale");
    let mut missing = projection("ready", "ready");
    missing["address_state"] = json!("missing");
    for input in [
        upload_frames(&f.token, "field", "", &stale),
        upload_frames(&f.token, "field", "", &missing),
        frames(
            &f.token,
            "field",
            "",
            &snapshot(&projection("ready", "ready")),
        ),
    ] {
        let req = direct(tokio_stream::iter(input), &f.token);
        let err = f.backup.upload_backup(req).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
    }
    assert!(f.head().await.is_none());
}

// 每个勾选组合只解出来源与目标的选中字段，确认不得扩权、缩减或改用旧开关。
#[tokio::test]
async fn supplement_projects_both_versions_and_binds_confirmed_scope() {
    let mut f = Fixture::start().await;
    let mut source = projection("ready", "ready");
    source["tables"]["network"] = json!("YWJj".repeat(90_000));
    let mut target = projection("missing", "ready");
    target["tables"]["network"] = json!("");
    target["certificates"] = json!([]);
    let (mut choice, token, _) = f.selected(&source, &target).await;
    for (id, dispatch, vertical) in [("a", true, false), ("b", false, true), ("c", true, true)] {
        choice.request_id = id.repeat(32);
        let selected = scope(&choice, dispatch, vertical);
        let head = f.preview(&choice, &token, &snapshot(&source)).await;
        assert_eq!(head.address_state, "ready");
        assert_eq!(head.device_state, "ready");
        let req = request(confirm(&selected), &f.user);
        assert!(f.backup.authorize_restore(req).await.is_err());
        let data = f.supplement(&selected).await;
        let mut expected = json!({"source": source, "target": target});
        for side in ["source", "target"] {
            if !dispatch {
                expected[side]["addresses"] = json!([]);
            }
            if !vertical {
                expected[side]["tables"] = json!({});
                expected[side]["certificates"] = json!([]);
            }
        }
        assert_eq!(data, expected);
        let mut edited = confirm(&selected);
        edited.include_dispatch = !dispatch;
        let req = request(edited, &f.user);
        assert!(f.backup.authorize_restore(req).await.is_err());
        let mut legacy = confirm(&selected);
        legacy.include_network = true;
        let req = request(legacy, &f.user);
        assert!(f.backup.authorize_restore(req).await.is_err());
        let req = request(confirm(&selected), &f.user);
        let permit = f.backup.authorize_restore(req).await.unwrap().into_inner();
        assert_eq!(permit.confirmation, confirm(&selected).encode_to_vec());
        let req = request(selected, &f.user);
        assert!(f.backup.get_restore_supplement(req).await.is_err());
    }
}

// 确认前两次核对双方维护权限，不能借用其他登录会话、设备直传凭据或过时的目标版本。
#[tokio::test]
async fn supplement_requires_a_live_preview_and_both_maintenance_grants() {
    let mut f = Fixture::start().await;
    let source = projection("ready", "ready");
    let target = projection("missing", "ready");
    let (choice, token, current) = f.selected(&source, &target).await;
    let selected = scope(&choice, true, true);
    let req = request(selected.clone(), &f.user);
    assert!(f.backup.get_restore_supplement(req).await.is_err());
    f.preview(&choice, &token, &snapshot(&source)).await;
    let req = direct(selected.clone(), &token);
    let error = f.backup.get_restore_supplement(req).await.unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    let other = f
        .auth
        .login("operator", "field-password-123")
        .await
        .unwrap();
    let req = request(selected.clone(), &other.access_token);
    assert!(f.backup.get_restore_supplement(req).await.is_err());
    for id in ["field", "replacement"] {
        f.maintenance(id, false).await;
        let req = request(selected.clone(), &f.user);
        let error = f.backup.get_restore_supplement(req).await.unwrap_err();
        assert_eq!(error.code(), Code::PermissionDenied);
        f.maintenance(id, true).await;
    }
    f.supplement(&selected).await;
    for id in ["field", "replacement"] {
        f.maintenance(id, false).await;
        let req = request(confirm(&selected), &f.user);
        let error = f.backup.authorize_restore(req).await.unwrap_err();
        assert_eq!(error.code(), Code::PermissionDenied);
        f.maintenance(id, true).await;
    }
    let changed = f
        .upload_v2(&token, "replacement", &current.snapshot_id, &source)
        .await;
    f.upload_v2(&token, "replacement", &changed.snapshot_id, &target)
        .await;
    let req = request(confirm(&selected), &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
}

// 未知状态不能视作空表，只有确实未安装六地址时，才允许只恢复拨号。
#[tokio::test]
async fn unavailable_target_does_not_block_business_or_the_independent_dispatch_scope() {
    let mut f = Fixture::start().await;
    let source = projection("missing", "ready");
    let target = projection("ready", "unavailable");
    let (mut choice, token, _) = f.selected(&source, &target).await;
    f.preview(&choice, &token, &snapshot(&source)).await;
    let vertical = scope(&choice, false, true);
    let req = request(vertical, &f.user);
    let error = f.backup.get_restore_supplement(req).await.unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    let dispatch = scope(&choice, true, false);
    let data = f.supplement(&dispatch).await;
    assert_eq!(data["source"]["address_state"], "missing");
    assert_eq!(data["target"]["addresses"], target["addresses"]);
    let req = request(confirm(&dispatch), &f.user);
    f.backup.authorize_restore(req).await.unwrap();
    choice.request_id = "b".repeat(32);
    f.maintenance("replacement", false).await;
    f.preview(&choice, &token, &snapshot(&source)).await;
    let business = confirm(&scope(&choice, false, false));
    let mut legacy = business.clone();
    legacy.include_network = true;
    let req = request(legacy, &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
    let req = request(business, &f.user);
    f.backup.authorize_restore(req).await.unwrap();
}

// 来源和目标地址读取失败都不能充当“未配置”，但不影响已读到的纵密四表。
#[tokio::test]
async fn address_error_blocks_only_the_dispatch_selection() {
    let mut f = Fixture::start().await;
    let source = projection("error", "ready");
    let target = projection("error", "ready");
    let (choice, token, _) = f.selected(&source, &target).await;
    f.preview(&choice, &token, &snapshot(&source)).await;
    for selected in [scope(&choice, true, false), scope(&choice, true, true)] {
        let req = request(selected, &f.user);
        let error = f.backup.get_restore_supplement(req).await.unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
    }
    let vertical = scope(&choice, false, true);
    let answer = f.supplement(&vertical).await;
    assert_eq!(answer["source"], source);
    assert_eq!(answer["target"], target);
    let req = request(confirm(&vertical), &f.user);
    f.backup.authorize_restore(req).await.unwrap();
}
