//! 现场账号和设备在同一会话期间持续受原设备备案、角色和授权约束。
use super::{FieldSession, RemoteService};
use crate::remote::{
    grpc::{client, storage},
    store::{StoreError, uses_ssh_permission},
};
use rusqlite::{OptionalExtension, params};
use std::sync::atomic::Ordering;
use subtle::ConstantTimeEq;
use tonic::Status;
use zeroize::Zeroizing;

pub(super) struct Identity {
    pub(super) account_id: String,
    pub(super) verifier: Zeroizing<String>,
    pub(super) allow_ssh: bool,
}

impl Identity {
    pub(super) async fn load(
        remote: &RemoteService,
        token: &str,
        id: &str,
    ) -> Result<Self, Status> {
        let account = remote
            .clients
            .authenticate(token)
            .await
            .map_err(client)?
            .account;
        let admin = match account.role.as_str() {
            "admin" => true,
            "operator" => false,
            _ => return Err(Status::permission_denied("现场账号角色无效")),
        };
        let id = id.to_owned();
        let account_id = account.id.clone();
        // 一次查询取得当前设备凭据与现场账号的已确认授权，不接收请求中声称的角色。
        let row = remote
            .store
            .run(move |db| {
                db.query_row(
                    "SELECT d.enabled,d.token_hash,COALESCE(g.allow_grpc,0),COALESCE(g.allow_ssh,0)
                     FROM devices d LEFT JOIN grants g ON d.id=g.device_id
                       AND g.account_id=?2 AND g.confirmed=1 WHERE d.id=?1",
                    params![id, account_id],
                    |r| {
                        Ok((
                            r.get::<_, bool>(0)?,
                            Zeroizing::new(r.get::<_, String>(1)?),
                            r.get::<_, bool>(2)?,
                            r.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| StoreError::Storage)
            })
            .await
            .map_err(storage)?;
        let denied = || Status::permission_denied("现场账号无此设备的模块访问权限");
        let Some((enabled, verifier, grpc, ssh)) = row else {
            // 普通账号不可借设备 ID 探测未授权设备的备案和启用状态。
            return Err(if admin {
                Status::not_found("设备未备案")
            } else {
                denied()
            });
        };
        if !admin && !grpc {
            return Err(denied());
        }
        if !enabled {
            return Err(Status::failed_precondition("设备已被平台禁用"));
        }
        if verifier.len() != 64
            || !verifier
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(Status::unavailable("设备备案凭据不可用"));
        }
        Ok(Self {
            account_id: account.id,
            verifier,
            allow_ssh: admin || ssh,
        })
    }
}

impl FieldSession {
    pub(in crate::remote) fn allow_ssh(&self) -> bool {
        self.maintenance.load(Ordering::Acquire)
    }

    pub(in crate::remote) async fn check(
        &self,
        remote: &RemoteService,
        service: Option<&str>,
    ) -> Result<(), Status> {
        let current = Identity::load(remote, &self.login, &self.device_id).await?;
        if current.account_id != self.identity.account_id
            || !bool::from(
                current
                    .verifier
                    .as_bytes()
                    .ct_eq(self.identity.verifier.as_bytes()),
            )
        {
            return Err(Status::permission_denied("中继账号或设备凭据已经变更"));
        }
        self.maintenance.store(current.allow_ssh, Ordering::Release);
        if service.is_some_and(uses_ssh_permission) && !current.allow_ssh {
            return Err(Status::permission_denied("现场账号无此设备的维护权限"));
        }
        Ok(())
    }
}
