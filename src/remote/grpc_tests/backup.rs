//! 复用真实上位机登录、设备登记、授权和 gRPC 连接。现场代传不需要设备上线。
use super::*;
use prost::Message;
use ring::{aead, hmac};
use sha2::{Digest, Sha256};

mod supplement;

fn direct<T>(body: T, token: &str) -> Request<T> {
    let mut req = request(body, token);
    req.metadata_mut()
        .insert("x-mskdsp-backup-mode", "direct".parse().unwrap());
    req
}

fn sha(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

fn key(token: &str, purpose: &str, device: &str) -> hmac::Tag {
    let k = hmac::Key::new(hmac::HMAC_SHA256, sha(token.as_bytes()).as_bytes());
    let label = format!("mskdsp/config-backup/v1/{purpose}/{device}");
    hmac::sign(&k, label.as_bytes())
}

fn cipher(key: hmac::Tag) -> aead::LessSafeKey {
    let cipher = aead::UnboundKey::new(&aead::AES_256_GCM, key.as_ref());
    aead::LessSafeKey::new(cipher.unwrap())
}

fn frames(token: &str, id: &str, base: &str, data: &[u8]) -> Vec<BackupFrame> {
    snapshot_frames(token, id, base, data, 1, "", "")
}

fn snapshot_frames(
    token: &str,
    id: &str,
    base: &str,
    data: &[u8],
    schema_version: u32,
    address_state: &str,
    device_state: &str,
) -> Vec<BackupFrame> {
    let nonce: [u8; 12] = uuid::Uuid::new_v4().as_bytes()[..12].try_into().unwrap();
    let mut header = BackupHeader {
        purpose: "upload".into(),
        device_id: id.into(),
        nonce: nonce.to_vec(),
        sha256: sha(data),
        byte_count: data.len() as u64,
        section_count: 0,
        schema_version,
        address_state: address_state.into(),
        device_state: device_state.into(),
        base_id: base.into(),
        ..Default::default()
    }
    .encode_to_vec();
    // 未知字段参与 AAD，可检出平台误用解码后重新编码的首帧。
    header.extend_from_slice(&[0x78, 1]);
    let mut encrypted = data.to_vec();
    cipher(key(token, "upload", id))
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(&header),
            &mut encrypted,
        )
        .unwrap();
    let mut result = vec![BackupFrame {
        header,
        data: vec![],
    }];
    for chunk in encrypted.chunks(262144) {
        result.push(BackupFrame {
            header: vec![],
            data: chunk.to_vec(),
        });
    }
    result
}

impl Fixture {
    async fn upload(&mut self, id: &str, token: &str, base: &str, data: &[u8]) -> BackupRecord {
        let input = tokio_stream::iter(frames(token, id, base, data));
        self.backup
            .upload_backup(direct(input, token))
            .await
            .unwrap()
            .into_inner()
    }

    async fn head(&mut self) -> Option<BackupRecord> {
        let target = BackupTarget {
            device_id: "field".into(),
        };
        self.backup
            .get_backup_head(direct(target, &self.token))
            .await
            .unwrap()
            .into_inner()
            .latest
    }

    async fn backup_devices(&mut self, query: BackupDeviceQuery) -> BackupDeviceList {
        self.backup
            .list_backup_devices(request(query, &self.user))
            .await
            .unwrap()
            .into_inner()
    }

    async fn preview(
        &mut self,
        choice: &RestoreSelection,
        token: &str,
        expected: &[u8],
    ) -> BackupHeader {
        let mut stream = self
            .backup
            .prepare_restore(request(choice.clone(), &self.user))
            .await
            .unwrap()
            .into_inner();
        let first = stream.message().await.unwrap().unwrap();
        assert!(first.data.is_empty());
        let header = BackupHeader::decode(first.header.as_slice()).unwrap();
        assert_eq!(header.restore.as_ref(), Some(choice));
        assert_eq!(header.source_sn, "SN-field");
        assert_eq!(header.target_sn, "SN-replacement");
        assert_eq!(header.purpose, "restore");
        assert_eq!(header.device_id, choice.target_device_id);
        assert_eq!(header.sha256, sha(expected));
        let mut body = Vec::new();
        while let Some(part) = stream.message().await.unwrap() {
            assert!(part.header.is_empty());
            assert!((1..=262144).contains(&part.data.len()));
            body.extend(part.data);
        }
        let nonce = aead::Nonce::try_assume_unique_for_key(&header.nonce).unwrap();
        let plain = cipher(key(token, "restore", &choice.target_device_id))
            .open_in_place(nonce, aead::Aad::from(first.header), &mut body)
            .unwrap();
        assert_eq!(plain, expected);
        header
    }
}

// 离线同名设备按 ID 分开，多个交错版本只占一个位置，选中后独立查询该机历史。
#[tokio::test]
async fn replacement_pages_sources_before_reading_single_device_history() {
    let mut f = Fixture::start().await;
    let other = f
        .store
        .create(
            NewDevice {
                device_id: "east".into(),
                device_sn: "000123".into(),
                display_name: "现场".into(),
                region: None,
            },
            vec![Grant {
                account_id: f.account.clone(),
                allow_grpc: true,
                allow_ssh: false,
            }],
            "root",
        )
        .await
        .unwrap();
    let token = f.token.clone();
    let first = f.upload("field", &token, "", b"A").await;
    let page = f.backup_devices(Default::default()).await;
    assert_eq!(page.devices.len(), 1);
    assert_eq!(page.devices[0].device_id, "field");
    let east = f.upload("east", &other.token, "", b"X").await;
    let last = f.upload("field", &token, &first.snapshot_id, b"B").await;
    let mut query = BackupDeviceQuery {
        search: " 现场 ".into(),
        limit: 1,
        ..Default::default()
    };
    let page = f.backup_devices(query.clone()).await;
    assert!(page.has_more);
    assert_eq!(page.devices.len(), 1);
    let source = &page.devices[0];
    assert_eq!(source.device_id, "field");
    assert_eq!(source.backup_count, 2);
    assert_eq!(source.last_backup_at_ms, last.created_at_ms);
    assert!(!source.retired);
    query.offset = 1;
    let second = f.backup_devices(query.clone()).await;
    assert!(!second.has_more);
    assert_eq!(second.devices.len(), 1);
    assert_eq!(second.devices[0].device_id, "east");
    assert_eq!(second.devices[0].device_sn, "000123");
    assert_eq!(second.devices[0].last_backup_at_ms, east.created_at_ms);
    assert_eq!(second.devices[0].backup_count, 1);
    query.offset = 0;
    query.exclude_device_id = "field".into();
    assert_eq!(f.backup_devices(query.clone()).await, second);
    query.exclude_device_id.clear();
    for search in ["EAST", "000123"] {
        query.search = search.into();
        assert_eq!(f.backup_devices(query.clone()).await, second);
    }
    let history = BackupQuery {
        device_id: source.device_id.clone(),
        ..Default::default()
    };
    let req = request(history, &f.user);
    let versions = f.backup.list_backups(req).await.unwrap().into_inner();
    assert_eq!(versions.records, vec![last, first]);
    // 撤销模块授权后，只有 SSH 权限的来源不能占用列表位置或泄露有下一页。
    f.store
        .set_grants(
            "field",
            vec![Grant {
                account_id: f.account.clone(),
                allow_grpc: false,
                allow_ssh: true,
            }],
        )
        .await
        .unwrap();
    query.search.clear();
    assert_eq!(f.backup_devices(query).await, second);
}

#[tokio::test]
async fn backup_sources_reject_invalid_filters_and_hide_disabled_devices_from_admin() {
    let mut f = Fixture::start().await;
    for query in [
        BackupDeviceQuery {
            exclude_device_id: "bad id".into(),
            ..Default::default()
        },
        BackupDeviceQuery {
            search: "x".repeat(257),
            ..Default::default()
        },
    ] {
        let req = request(query, &f.user);
        let result = f.backup.list_backup_devices(req).await;
        assert_eq!(result.unwrap_err().code(), Code::InvalidArgument);
    }
    let token = f.token.clone();
    f.upload("field", &token, "", b"A").await;
    f.role("admin").await;
    f.store
        .update(
            "field",
            DeviceUpdate {
                device_sn: None,
                display_name: "现场".into(),
                enabled: false,
                region: RegionUpdate::Keep,
            },
            "root",
        )
        .await
        .unwrap();
    let page = f.backup_devices(Default::default()).await;
    assert!(page.devices.is_empty());
    assert!(!page.has_more);
}

#[tokio::test]
async fn first_backup_deduplicates_across_paths_but_keeps_return_to_a() {
    let mut f = Fixture::start().await;
    assert!(f.head().await.is_none());
    let token = f.token.clone();
    let data = vec![0x5a; 262144 + 1];
    let first = f.upload("field", &token, "", &data).await;
    assert_eq!(first.via, "direct");
    assert_eq!(first.section_count, 0);
    assert_eq!(first.device_sn, "SN-field");
    let relay = tokio_stream::iter(frames(&token, "field", "", &data));
    let retry = f.backup.upload_backup(request(relay, &f.user)).await;
    assert_eq!(retry.unwrap().into_inner(), first);
    let second = f.upload("field", &token, &first.snapshot_id, b"B").await;
    let old = tokio_stream::iter(frames(&token, "field", &first.snapshot_id, b"C"));
    let conflict = f.backup.upload_backup(request(old, &f.user)).await;
    assert_eq!(conflict.unwrap_err().code(), Code::Aborted);
    assert_eq!(f.head().await.as_ref(), Some(&second));
    let input = tokio_stream::iter(frames(&token, "field", &second.snapshot_id, &data));
    let receipt = f.backup.upload_backup(request(input, &f.user)).await;
    let third = receipt.unwrap().into_inner();
    assert_eq!(third.via, "relay");
    assert_eq!(third.sha256, first.sha256);
    assert_ne!(third.snapshot_id, first.snapshot_id);
    let query = BackupQuery {
        search: "现场".into(),
        limit: 2,
        ..Default::default()
    };
    let page = f
        .backup
        .list_backups(request(query, &f.user))
        .await
        .unwrap();
    assert!(page.get_ref().has_more);
    assert_eq!(page.into_inner().records, vec![third, second]);
    let path = f._dir.path().join("backups");
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 3);
    let object = path.join(format!("{}.bin", first.snapshot_id));
    let bytes = std::fs::read(object).unwrap();
    assert!(!bytes.windows(32).any(|v| v == &data[..32]));
}

#[tokio::test]
async fn bad_frames_wrong_device_and_ssh_only_grants_do_not_create_a_version() {
    let mut f = Fixture::start().await;
    for case in ["short", "extra", "tag", "head", "both", "none", "size"] {
        let mut parts = frames(&f.token, "field", "", b"S");
        match case {
            "short" => parts[1].data.truncate(16),
            "extra" => parts[1].data.push(1),
            "tag" => parts[1].data[16] ^= 1,
            "head" => parts[0].header[0] = 0,
            "both" => parts[0].data.push(1),
            "none" => parts[1].data.clear(),
            "size" => parts[1].data.resize(262145, 1),
            _ => unreachable!(),
        }
        let req = direct(tokio_stream::iter(parts), &f.token);
        assert!(f.backup.upload_backup(req).await.is_err(), "{case}");
    }
    let req = direct(BackupQuery::default(), &f.token);
    let result = f.backup.list_backups(req).await;
    assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
    let req = direct(BackupDeviceQuery::default(), &f.token);
    let result = f.backup.list_backup_devices(req).await;
    assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
    let other = BackupTarget {
        device_id: "other".into(),
    };
    let result = f.backup.get_backup_head(direct(other, &f.token)).await;
    assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
    f.store
        .set_grants(
            "field",
            vec![Grant {
                account_id: f.account.clone(),
                allow_grpc: false,
                allow_ssh: true,
            }],
        )
        .await
        .unwrap();
    let input = tokio_stream::iter(frames(&f.token, "field", "", b"X"));
    let result = f.backup.upload_backup(request(input, &f.user)).await;
    assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
    assert!(f.head().await.is_none());
}

#[tokio::test]
async fn restore_requires_both_grants_a_current_backup_and_single_use_confirmation() {
    let mut f = Fixture::start().await;
    let token = f.token.clone();
    let source = f.upload("field", &token, "", b"old").await;
    f.store.rotate("field").await.unwrap();
    let probe = BackupTarget {
        device_id: "field".into(),
    };
    let expired = f.backup.get_backup_head(direct(probe, &token)).await;
    assert_eq!(expired.unwrap_err().code(), Code::PermissionDenied);
    let target = f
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
    let mut selection = RestoreSelection {
        source_device_id: "field".into(),
        snapshot_id: source.snapshot_id,
        target_device_id: "replacement".into(),
        current_sha256: sha(b"new"),
        request_id: "a".repeat(32),
    };
    let req = request(selection.clone(), &f.user);
    let denied = f.backup.prepare_restore(req).await.unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    f.store
        .set_grants(
            "replacement",
            vec![Grant {
                account_id: f.account.clone(),
                allow_grpc: true,
                allow_ssh: false,
            }],
        )
        .await
        .unwrap();
    f.preview(&selection, &target.token, b"old").await;
    let mut confirm = RestoreConfirmation {
        selection: Some(selection.clone()),
        source_sn: "SN-field".into(),
        target_sn: "SN-replacement".into(),
        confirmed: true,
        confirm_replacement: true,
        include_network: false,
        ..Default::default()
    };
    let req = request(confirm.clone(), &f.user);
    let denied = f.backup.authorize_restore(req).await.unwrap_err();
    assert_eq!(denied.code(), Code::FailedPrecondition);
    let safe = f.upload("replacement", &target.token, "", b"new").await;
    confirm.confirm_replacement = false;
    let req = request(confirm.clone(), &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
    confirm.confirm_replacement = true;
    confirm.confirmed = false;
    let req = request(confirm.clone(), &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
    confirm.confirmed = true;
    let mut changed = confirm.clone();
    changed.target_sn = "SN-other".into();
    let req = request(changed, &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
    let login = f.auth.login("operator", "field-password-123").await;
    let other = login.unwrap();
    let req = request(confirm.clone(), &other.access_token);
    assert!(f.backup.authorize_restore(req).await.is_err());
    // 即使安全副本仍有正确索引和文件长度，也必须核实密文认证标签。
    let folder = f._dir.path().join("backups");
    let path = folder.join(format!("{}.bin", safe.snapshot_id));
    let mut saved = std::fs::read(&path).unwrap();
    saved[12] ^= 1;
    std::fs::write(&path, &saved).unwrap();
    let req = request(confirm.clone(), &f.user);
    let result = f.backup.authorize_restore(req).await;
    assert_eq!(result.unwrap_err().code(), Code::DataLoss);
    saved[12] ^= 1;
    std::fs::write(&path, &saved).unwrap();
    let req = request(confirm.clone(), &f.user);
    let permit = f.backup.authorize_restore(req).await.unwrap().into_inner();
    assert_eq!(permit.confirmation, confirm.encode_to_vec());
    let key = key(&target.token, "permit", "replacement");
    let mac = hmac::Key::new(hmac::HMAC_SHA256, key.as_ref());
    hmac::verify(&mac, &permit.confirmation, &permit.mac).unwrap();
    let req = request(confirm, &f.user);
    assert!(f.backup.authorize_restore(req).await.is_err());
    f.store.delete("field").await.unwrap();
    selection.request_id = "b".repeat(32);
    let req = request(selection.clone(), &f.user);
    assert!(f.backup.prepare_restore(req).await.is_err());
    let sources = BackupDeviceQuery {
        exclude_device_id: "replacement".into(),
        ..Default::default()
    };
    let page = f.backup_devices(sources.clone()).await;
    assert!(page.devices.is_empty());
    assert!(!page.has_more);
    f.role("admin").await;
    let page = f.backup_devices(sources).await;
    assert_eq!(page.devices.len(), 1);
    assert!(page.devices[0].retired);
    assert_eq!(page.devices[0].display_name, "现场");
    assert_eq!(page.devices[0].device_sn, "SN-field");
    f.preview(&selection, &target.token, b"old").await;
    let query = BackupQuery {
        search: "SN-field".into(),
        ..Default::default()
    };
    let page = f
        .backup
        .list_backups(request(query, &f.user))
        .await
        .unwrap();
    assert_eq!(page.get_ref().records.len(), 1);
    assert!(page.get_ref().records[0].retired);
}

#[tokio::test]
async fn simultaneous_uploads_with_the_same_base_cannot_overwrite_each_other() {
    let mut f = Fixture::start().await;
    let direct_data = tokio_stream::iter(frames(&f.token, "field", "", b"A"));
    let relay_data = tokio_stream::iter(frames(&f.token, "field", "", b"B"));
    let mut relay = f.backup.clone();
    let (a, b) = tokio::join!(
        f.backup.upload_backup(direct(direct_data, &f.token)),
        relay.upload_backup(request(relay_data, &f.user)),
    );
    let (winner, conflict) = match (a, b) {
        (Ok(a), Err(b)) => (a.into_inner(), b),
        (Err(a), Ok(b)) => (b.into_inner(), a),
        _ => panic!("两个不同内容只能提交一个版本"),
    };
    assert_eq!(conflict.code(), Code::Aborted);
    assert_eq!(f.head().await, Some(winner));
    let files = std::fs::read_dir(f._dir.path().join("backups")).unwrap();
    assert_eq!(files.count(), 1);
}

#[tokio::test]
async fn missing_key_disables_only_backups_and_does_not_reset_history() {
    use backup_service_server::BackupService;

    let mut f = Fixture::start().await;
    let token = f.token.clone();
    let first = f.upload("field", &token, "", b"A").await;
    let root = f._dir.path();
    let key = root.join("backup-keys/master.key");
    let saved = root.join("saved.key");
    let probe = BackupTarget {
        device_id: "field".into(),
    };
    std::fs::rename(&key, &saved).unwrap();
    let store = f.store.clone();
    let offline = Backup::open(root, None, store.clone(), f.auth.clone()).await;
    let req = direct(probe.clone(), &token);
    let unavailable = offline.get_backup_head(req).await.unwrap_err();
    assert_eq!(unavailable.code(), Code::Unavailable);
    assert!(!key.exists());
    let device = store.authenticate(&token).await.unwrap();
    assert_eq!(device.device_id, "field");
    std::fs::rename(&saved, &key).unwrap();
    let restored = Backup::open(root, None, store, f.auth.clone()).await;
    let req = direct(probe, &token);
    let head = restored.get_backup_head(req).await.unwrap().into_inner();
    assert_eq!(head.latest, Some(first));
}

#[tokio::test]
async fn legacy_device_can_back_up_before_registration_but_only_restore_afterward() {
    let mut f = Fixture::start().await;
    let token = "0".repeat(64);
    let digest = sha(token.as_bytes());
    let other = sha("1".repeat(64).as_bytes());
    // 模拟旧版设备表未登记的新设备。两条旧记录都有配置历史。
    f.store
        .run(move |db| {
            for (id, hash) in [("legacy", digest), ("other", other)] {
                db.execute(
                    "INSERT INTO devices(id,display_name,enabled,token_hash,created_at)
                     VALUES(?1,'旧设备',1,?2,1)",
                    [id, &hash],
                )
                .unwrap();
            }
            Ok(())
        })
        .await
        .unwrap();
    let first = f.upload("legacy", &token, "", b"legacy").await;
    assert!(first.device_sn.is_empty());
    f.upload("other", &"1".repeat(64), "", b"other").await;
    assert!(matches!(
        f.store.delete("other").await,
        Err(StoreError::BackupRegistrationRequired)
    ));
    // 旧版进程直接删除时仍须永久保留已有备份的 ID。
    f.store
        .run(|db| {
            db.execute("DELETE FROM devices WHERE id='other'", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let reuse = f
        .store
        .create(
            NewDevice {
                device_id: "other".into(),
                device_sn: "SN-other".into(),
                display_name: "另一台设备".into(),
                region: None,
            },
            vec![],
            "root",
        )
        .await;
    assert!(matches!(reuse, Err(StoreError::Conflict)));
    f.role("admin").await;
    let query = BackupDeviceQuery {
        search: "legacy".into(),
        ..Default::default()
    };
    let page = f.backup_devices(query).await;
    assert_eq!(page.devices.len(), 1);
    assert!(page.devices[0].device_sn.is_empty());
    let selection = RestoreSelection {
        source_device_id: "legacy".into(),
        snapshot_id: first.snapshot_id,
        target_device_id: "legacy".into(),
        current_sha256: first.sha256,
        request_id: "b".repeat(32),
    };
    let req = request(selection.clone(), &f.user);
    let result = f.backup.prepare_restore(req).await;
    assert_eq!(result.unwrap_err().code(), Code::FailedPrecondition);
    f.store
        .update(
            "legacy",
            DeviceUpdate {
                device_sn: Some("0001".into()),
                display_name: "补录设备".into(),
                enabled: true,
                region: RegionUpdate::Keep,
            },
            "root",
        )
        .await
        .unwrap();
    let query = BackupDeviceQuery {
        search: "0001".into(),
        ..Default::default()
    };
    let page = f.backup_devices(query).await;
    assert_eq!(page.devices.len(), 1);
    assert_eq!(page.devices[0].device_sn, "0001");
    assert_eq!(page.devices[0].display_name, "补录设备");
    let req = request(selection.clone(), &f.user);
    let mut stream = f.backup.prepare_restore(req).await.unwrap().into_inner();
    let first = stream.message().await.unwrap().unwrap();
    let header = BackupHeader::decode(first.header.as_slice()).unwrap();
    assert_eq!(header.source_sn, "0001");
    assert_eq!(header.target_sn, "0001");
    while stream.message().await.unwrap().is_some() {}
    let confirm = RestoreConfirmation {
        selection: Some(selection),
        source_sn: "0001".into(),
        target_sn: "0001".into(),
        confirmed: true,
        ..Default::default()
    };
    f.store.rotate("legacy").await.unwrap();
    let req = request(confirm, &f.user);
    let result = f.backup.authorize_restore(req).await;
    assert_eq!(result.unwrap_err().code(), Code::FailedPrecondition);
}
