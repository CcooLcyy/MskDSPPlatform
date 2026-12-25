//! 复用真实账号、设备库和回环 gRPC，测试值均为合成数据。
use super::*;
use crate::{
    backup::credentials::proto::{
        vertical_credential_service_client::VerticalCredentialServiceClient, *,
    },
    grpc::{
        AgentGrpcService,
        agent::{LoginRequest, SessionRequest, agent_service_client::AgentServiceClient},
    },
    state::SessionRegistry,
};
use tokio::sync::watch;

type Api = VerticalCredentialServiceClient<Channel>;
type Accounts = AgentServiceClient<Channel>;

struct Private {
    // 离开作用域时通知独立监听关闭。
    _stop: watch::Sender<bool>,
    api: Api,
    accounts: Accounts,
}

impl Fixture {
    async fn private_listener(&self) -> Private {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let backup = Backup::open(
            self._dir.path(),
            None,
            self.store.clone(),
            self.auth.clone(),
        )
        .await;
        let login =
            AgentGrpcService::new(SessionRegistry::default(), "v1".into(), self.auth.clone());
        let (stop, shutdown) = watch::channel(false);
        tokio::spawn(async move {
            crate::runtime::serve_vertical(listener, login, backup, shutdown)
                .await
                .unwrap();
        });
        Private {
            api: Api::connect(endpoint.clone()).await.unwrap(),
            accounts: Accounts::connect(endpoint).await.unwrap(),
            _stop: stop,
        }
    }

    async fn credential_permissions(&self, module: bool, maintenance: bool) {
        self.store
            .set_grants(
                "field",
                vec![Grant {
                    account_id: self.account.clone(),
                    allow_grpc: module,
                    allow_ssh: maintenance,
                }],
            )
            .await
            .unwrap();
    }
}

impl Private {
    async fn login(&mut self) -> String {
        self.accounts
            .login(LoginRequest {
                username: "operator".into(),
                password: "field-password-123".into(),
            })
            .await
            .unwrap()
            .into_inner()
            .access_token
    }

    async fn current(&mut self, role: u32, bearer: &str) -> CredentialState {
        self.api
            .get_credential(request(get(role), bearer))
            .await
            .unwrap()
            .into_inner()
    }
}

fn get(role: u32) -> GetCredentialRequest {
    GetCredentialRequest {
        device_id: "field".into(),
        role,
    }
}

fn put(role: u32, version: u64, request_id: char) -> PutCredentialRequest {
    PutCredentialRequest {
        device_id: "field".into(),
        role,
        expected_generation: 1,
        expected_revision: version,
        request_id: request_id.to_string().repeat(32),
        username: match role {
            1 => "admin",
            2 => "secure",
            _ => panic!("仅为已知纵密角色生成合成凭据"),
        }
        .into(),
        auth_value: "AB".repeat(32),
        confirmed_at_ms: 1_700_000_000_000,
    }
}

fn invalidate(role: u32, version: u64, request_id: char) -> InvalidateCredentialRequest {
    InvalidateCredentialRequest {
        device_id: "field".into(),
        role,
        expected_generation: 1,
        expected_revision: version,
        request_id: request_id.to_string().repeat(32),
    }
}

// 不在断言失败信息中格式化可能包含敏感值的响应。
fn denied<T>(result: Result<tonic::Response<T>, tonic::Status>, code: Code) {
    assert_eq!(result.err().map(|err| err.code()), Some(code));
}

#[tokio::test]
async fn only_private_login_and_current_maintenance_grant_can_access_credentials() {
    let f = Fixture::start().await;
    let mut api = f.private_listener().await;
    let token = api.login().await;
    let mut public = Api::connect(f.public_address.clone()).await.unwrap();
    denied(
        public.get_credential(request(get(1), &token)).await,
        Code::Unimplemented,
    );
    denied(
        api.accounts
            .get_session(request(SessionRequest {}, &f.user))
            .await,
        Code::Unauthenticated,
    );
    denied(
        api.api.get_credential(request(get(1), &f.user)).await,
        Code::Unauthenticated,
    );
    denied(
        api.api.get_credential(request(get(1), &f.token)).await,
        Code::Unauthenticated,
    );
    let mut direct = request(get(1), &f.token);
    direct
        .metadata_mut()
        .insert("x-mskdsp-backup-mode", "direct".parse().unwrap());
    denied(api.api.get_credential(direct).await, Code::PermissionDenied);
    f.store
        .run(|db| {
            db.execute("UPDATE grants SET confirmed=0", []).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    denied(
        api.api.get_credential(request(get(1), &token)).await,
        Code::PermissionDenied,
    );
    f.credential_permissions(false, true).await;
    let before = api.current(1, &token).await;
    assert_eq!(
        (
            before.binding_generation,
            before.revision,
            before.verified_at_ms
        ),
        (1, 0, 0)
    );
    assert!(before.username.is_empty() && before.auth_value.is_empty());
    let update = put(1, 0, 'a');
    api.api
        .put_credential(request(update.clone(), &token))
        .await
        .unwrap();
    let other = api.login().await;
    let saved = api.current(1, &other).await;
    assert!(saved.username == update.username && saved.auth_value == update.auth_value);
    assert_eq!(
        (saved.administrator_revision, saved.operator_revision),
        (1, 0)
    );
    assert_eq!(saved.verified_at_ms, update.confirmed_at_ms);
    assert!(api.current(2, &other).await.auth_value.is_empty());
    // 授权范围内跨账号共享当前值。重复回执仍只属于原提交者。
    f.accounts
        .create(NewAccount {
            role: "admin".into(),
            username: "second-admin".into(),
            password: "field-password-123".into(),
            display_name: "另一位管理员".into(),
        })
        .await
        .unwrap();
    let admin = f
        .auth
        .for_agent_entry(true)
        .login("second-admin", "field-password-123")
        .await
        .unwrap()
        .access_token;
    assert!(api.current(1, &admin).await.auth_value == update.auth_value);
    denied(
        api.api
            .put_credential(request(update.clone(), &admin))
            .await,
        Code::AlreadyExists,
    );
    f.credential_permissions(true, false).await;
    denied(
        api.api.get_credential(request(get(1), &other)).await,
        Code::PermissionDenied,
    );
    denied(
        api.api.put_credential(request(update, &token)).await,
        Code::PermissionDenied,
    );
    denied(
        api.api
            .invalidate_credential(request(invalidate(1, 1, 'b'), &other))
            .await,
        Code::PermissionDenied,
    );
}

#[tokio::test]
async fn admin_needs_an_enabled_device_and_a_current_session() {
    let f = Fixture::start().await;
    f.role("admin").await;
    f.store.set_grants("field", vec![]).await.unwrap();
    let mut api = f.private_listener().await;
    let token = api.login().await;
    api.api
        .put_credential(request(put(2, 0, 'a'), &token))
        .await
        .unwrap();
    let second = api.login().await;
    api.accounts
        .logout(request(SessionRequest {}, &second))
        .await
        .unwrap();
    denied(
        api.api.get_credential(request(get(2), &second)).await,
        Code::Unauthenticated,
    );
    f.store
        .update(
            "field",
            DeviceUpdate {
                display_name: "现场".into(),
                enabled: false,
                device_sn: None,
                region: RegionUpdate::Keep,
            },
            "admin",
        )
        .await
        .unwrap();
    denied(
        api.api.get_credential(request(get(2), &token)).await,
        Code::PermissionDenied,
    );
}

#[tokio::test]
async fn compare_before_login_rejects_late_writes_and_invalidations_but_allows_a_new_confirmation()
{
    let f = Fixture::start().await;
    let mut api = f.private_listener().await;
    let token = api.login().await;
    let first = put(2, 0, 'a');
    let a = api
        .api
        .put_credential(request(first.clone(), &token))
        .await
        .unwrap()
        .into_inner();
    let again = api
        .api
        .put_credential(request(first.clone(), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(a, again);
    let mut changed = first.clone();
    changed.confirmed_at_ms += 1;
    denied(
        api.api.put_credential(request(changed, &token)).await,
        Code::AlreadyExists,
    );
    let mut changed = first.clone();
    changed.auth_value = "CD".repeat(32);
    denied(
        api.api.put_credential(request(changed, &token)).await,
        Code::AlreadyExists,
    );
    let mut confirmed = put(2, 1, 'b');
    confirmed.confirmed_at_ms = i64::MAX;
    let saved = api
        .api
        .put_credential(request(confirmed, &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(saved.revision, 2);
    let now = api.current(2, &token).await;
    assert!(
        now.verified_at_ms > first.confirmed_at_ms
            && now.verified_at_ms <= chrono::Utc::now().timestamp_millis()
    );
    denied(
        api.api
            .put_credential(request(put(2, 0, 'c'), &token))
            .await,
        Code::Aborted,
    );
    denied(
        api.api
            .invalidate_credential(request(invalidate(2, 1, 'd'), &token))
            .await,
        Code::Aborted,
    );
    let revoke = invalidate(2, 2, 'e');
    for _ in 0..2 {
        assert_eq!(
            api.api
                .invalidate_credential(request(revoke.clone(), &token))
                .await
                .unwrap()
                .into_inner()
                .revision,
            3
        );
    }
    assert_eq!(
        api.api
            .put_credential(request(first, &token))
            .await
            .unwrap()
            .into_inner(),
        a
    );
    let empty = api.current(2, &token).await;
    assert!(empty.username.is_empty() && empty.auth_value.is_empty());
    assert_eq!((empty.revision, empty.verified_at_ms), (3, 0));
    denied(
        api.api
            .put_credential(request(put(2, 2, 'f'), &token))
            .await,
        Code::Aborted,
    );
}

#[tokio::test]
async fn binding_change_is_atomic_and_rejects_old_writes() {
    let f = Fixture::start().await;
    let mut api = f.private_listener().await;
    let token = api.login().await;
    for (role, id) in [(1, 'a'), (2, 'b')] {
        api.api
            .put_credential(request(put(role, 0, id), &token))
            .await
            .unwrap();
    }
    let mut reset = ResetBindingRequest {
        device_id: "field".into(),
        expected_generation: 1,
        expected_administrator_revision: 1,
        expected_operator_revision: 0,
        request_id: "c".repeat(32),
    };
    denied(
        api.api.reset_binding(request(reset.clone(), &token)).await,
        Code::Aborted,
    );
    for role in [1, 2] {
        assert!(!api.current(role, &token).await.auth_value.is_empty());
    }
    reset.expected_operator_revision = 1;
    for _ in 0..2 {
        let answer = api
            .api
            .reset_binding(request(reset.clone(), &token))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            (answer.binding_generation, answer.role, answer.revision),
            (2, 0, 0)
        );
    }
    for role in [1, 2] {
        let state = api.current(role, &token).await;
        assert!(state.auth_value.is_empty() && state.username.is_empty());
        assert_eq!(
            (
                state.binding_generation,
                state.revision,
                state.verified_at_ms
            ),
            (2, 0, 0)
        );
    }
    denied(
        api.api
            .put_credential(request(put(1, 0, 'd'), &token))
            .await,
        Code::Aborted,
    );
    let mut current = put(1, 0, 'e');
    current.expected_generation = 2;
    api.api
        .put_credential(request(current.clone(), &token))
        .await
        .unwrap();
    f.store.delete("field").await.unwrap();
    denied(
        api.api.get_credential(request(get(1), &token)).await,
        Code::PermissionDenied,
    );
}

#[tokio::test]
async fn unregistered_legacy_device_delete_and_recreation_rejects_delayed_writes() {
    let f = Fixture::start().await;
    f.role("admin").await;
    // 与旧版备份用例相同，未登记铭牌且从未生成普通快照的历史设备才有机会复用 ID。
    f.store
        .run(|db| {
            db.execute(
                "INSERT INTO devices(id,display_name,enabled,token_hash,created_at)
            VALUES('legacy','旧设备',1,?1,1)",
                ["a".repeat(64)],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let mut api = f.private_listener().await;
    let token = api.login().await;
    let mut current = put(1, 0, 'e');
    current.device_id = "legacy".into();
    api.api
        .put_credential(request(current.clone(), &token))
        .await
        .unwrap();
    f.store.delete("legacy").await.unwrap();
    f.store
        .create(
            NewDevice {
                device_id: "legacy".into(),
                device_sn: "SN-new".into(),
                display_name: "替换机".into(),
                region: None,
            },
            vec![],
            "root",
        )
        .await
        .unwrap();
    let empty = api
        .api
        .get_credential(request(
            GetCredentialRequest {
                device_id: "legacy".into(),
                role: 1,
            },
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(empty.auth_value.is_empty());
    assert_eq!((empty.binding_generation, empty.revision), (2, 0));
    denied(
        api.api.put_credential(request(current, &token)).await,
        Code::Aborted,
    );
}

#[tokio::test]
async fn encrypted_value_is_bound_to_verification_time_and_survives_restart() {
    let f = Fixture::start().await;
    let mut api = f.private_listener().await;
    let token = api.login().await;
    let update = put(1, 0, 'a');
    api.api
        .put_credential(request(update.clone(), &token))
        .await
        .unwrap();
    drop(api);
    let mut api = f.private_listener().await;
    assert!(api.current(1, &token).await.auth_value == update.auth_value);
    // 尚无普通快照时，也不能在主密钥不可用期间读取或替换纵密凭据。
    let key = f._dir.path().join("backup-keys/master.key");
    let saved = f._dir.path().join("saved.key");
    std::fs::rename(&key, &saved).unwrap();
    denied(
        api.api.get_credential(request(get(1), &token)).await,
        Code::Unavailable,
    );
    denied(
        api.api
            .put_credential(request(put(1, 1, 'b'), &token))
            .await,
        Code::Unavailable,
    );
    let mut other = f.private_listener().await;
    denied(
        other.api.get_credential(request(get(1), &token)).await,
        Code::Unavailable,
    );
    assert!(!key.exists());
    drop(other);
    std::fs::rename(&saved, &key).unwrap();
    assert_eq!(api.current(1, &token).await.revision, 1);
    let body = f
        .store
        .run(|db| {
            let body: Vec<u8> = db
                .query_row(
                    "SELECT sealed FROM vertical_credentials WHERE device_id='field' AND role=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE vertical_credentials SET verified_at_ms=verified_at_ms+1",
                [],
            )
            .unwrap();
            Ok(body)
        })
        .await
        .unwrap();
    for marker in [update.username, update.auth_value] {
        assert!(
            !body
                .windows(marker.len())
                .any(|item| item == marker.as_bytes())
        );
    }
    denied(
        api.api.get_credential(request(get(1), &token)).await,
        Code::DataLoss,
    );
}

#[tokio::test]
async fn malformed_credentials_do_not_consume_versions_or_an_operation_id() {
    let f = Fixture::start().await;
    let mut api = f.private_listener().await;
    let token = api.login().await;
    let good = put(1, 0, 'a');
    for bad in [
        PutCredentialRequest {
            username: "secure".into(),
            ..good.clone()
        },
        PutCredentialRequest {
            role: 2,
            ..good.clone()
        },
        PutCredentialRequest {
            username: "Admin".into(),
            ..good.clone()
        },
        PutCredentialRequest {
            role: 0,
            ..good.clone()
        },
        PutCredentialRequest {
            auth_value: "a".repeat(64),
            ..good.clone()
        },
        PutCredentialRequest {
            auth_value: "A".repeat(63),
            ..good.clone()
        },
        PutCredentialRequest {
            confirmed_at_ms: 0,
            ..good.clone()
        },
        PutCredentialRequest {
            username: "bad\nname".into(),
            ..good.clone()
        },
        PutCredentialRequest {
            request_id: "x".into(),
            ..good.clone()
        },
    ] {
        denied(
            api.api.put_credential(request(bad, &token)).await,
            Code::InvalidArgument,
        );
    }
    for role in [1, 2] {
        assert_eq!(api.current(role, &token).await.revision, 0);
    }
    let (mut first, mut second) = (api.api.clone(), api.api.clone());
    let (a, b) = tokio::join!(
        first.put_credential(request(good, &token)),
        second.put_credential(request(put(1, 0, 'b'), &token))
    );
    assert_eq!(a.is_ok() as usize + b.is_ok() as usize, 1);
    assert_eq!(a.err().or_else(|| b.err()).unwrap().code(), Code::Aborted);
    assert_eq!(api.current(1, &token).await.revision, 1);
}
