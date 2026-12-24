//! 附加恢复沿用原预演，来源和目标都必须允许维护，明文只在后端内存中使用。
use super::{Pending, context, current_backup, stale, stream};
use crate::backup::{Actor, Backup, Credential, TOTAL, crypto, db, vertical};
use crate::remote::proto::{
    BackupFrame, BackupRecord, RestoreConfirmation, RestoreSupplementRequest,
};
use prost::Message;
use rusqlite::Connection;
use std::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

#[derive(PartialEq)]
pub(super) struct Binding {
    dispatch: bool,
    vertical: bool,
    target_snapshot: String,
    sent: bool,
}

impl Binding {
    fn checked(
        db: &Connection,
        actor: &Actor,
        source: &BackupRecord,
        target: &BackupRecord,
        dispatch: bool,
        vertical: bool,
    ) -> Result<Self, Status> {
        db::maintenance(db, actor, &source.device_id)?;
        db::maintenance(db, actor, &target.device_id)?;
        for record in [source, target] {
            if record.schema_version != 2 {
                return Err(Status::failed_precondition(
                    "附加恢复要求双方均为第二版快照",
                ));
            }
            if dispatch && !matches!(record.address_state.as_str(), "ready" | "missing") {
                return Err(Status::failed_precondition("调度专网地址未成功读取"));
            }
            if vertical && record.device_state != "ready" {
                return Err(Status::failed_precondition("纵密配置未成功读取，不能覆盖"));
            }
        }
        Ok(Self {
            dispatch,
            vertical,
            target_snapshot: target.snapshot_id.clone(),
            sent: false,
        })
    }
}

impl Pending {
    pub(super) fn verify_scope(
        &self,
        db: &Connection,
        actor: &Actor,
        confirmation: &RestoreConfirmation,
        source: &BackupRecord,
        target: &BackupRecord,
    ) -> Result<(), Status> {
        let dispatch = confirmation.include_dispatch;
        let vertical = confirmation.include_vertical;
        if confirmation.include_network
            && (source.schema_version != 1 || target.schema_version != 1 || dispatch || vertical)
        {
            return Err(Status::failed_precondition(
                "新版恢复禁止使用旧网络覆盖选项",
            ));
        }
        if !dispatch && !vertical {
            return if self.supplement.is_none() {
                Ok(())
            } else {
                Err(stale())
            };
        }
        let mut expected = Binding::checked(db, actor, source, target, dispatch, vertical)?;
        expected.sent = true;
        if self.supplement.as_ref() != Some(&expected) {
            return Err(stale());
        }
        Ok(())
    }
}

impl Backup {
    // 读取密文前锁定范围，发送前再次复核。途中失败需重新预演，不能改成另一种确认。
    fn selected_pair(
        &self,
        db: &Connection,
        actor: &Actor,
        request: &RestoreSupplementRequest,
        reserved: Option<Instant>,
    ) -> Result<(BackupRecord, BackupRecord, Instant), Status> {
        let choice = request.selection.as_ref().ok_or_else(stale)?;
        let ctx = context(db, actor, choice)?;
        let mut previews = self.previews.lock().map_err(|_| stale())?;
        let pending = previews.get_mut(&choice.request_id).ok_or_else(stale)?;
        if !pending.valid(actor, choice, &ctx) {
            return Err(stale());
        }
        let target = current_backup(db, choice)?;
        let binding = Binding::checked(
            db,
            actor,
            &ctx.source,
            &target,
            request.include_dispatch,
            request.include_vertical,
        )?;
        if let Some(created) = reserved {
            if created != pending.created || pending.supplement.as_ref() != Some(&binding) {
                return Err(stale());
            }
        } else if pending.supplement.is_none() {
            pending.supplement = Some(binding);
        } else {
            return Err(stale());
        }
        Ok((ctx.source, target, pending.created))
    }

    pub(in crate::backup) async fn supplement(
        &self,
        credential: Credential,
        request: RestoreSupplementRequest,
    ) -> Result<ReceiverStream<Result<BackupFrame, Status>>, Status> {
        if !request.include_dispatch && !request.include_vertical {
            return Err(Status::invalid_argument("请选择需要恢复的附加配置"));
        }
        let actor = self.actor(&credential).await?;
        let slot = self.slot()?;
        let vault = self.vault()?;
        let id = request
            .selection
            .as_ref()
            .ok_or_else(stale)?
            .request_id
            .clone();
        let key = crypto::derive(&actor.session, "supplement", &id);
        let (source, target, created) = db::run(&self.devices, {
            let request = request.clone();
            let service = self.clone();
            move |db| service.selected_pair(db, &actor, &request, None)
        })
        .await?;
        let nonce = crypto::random::<12>()?;
        let (body, slot) = tokio::task::spawn_blocking({
            let request = request.clone();
            move || {
                let mut body = vertical::supplement(&vault, &source, &target, &request)?;
                crypto::seal(&key[..], nonce, &request.encode_to_vec(), &mut body)?;
                Ok::<_, Status>((body, slot))
            }
        })
        .await
        .map_err(|_| Status::unavailable("准备恢复附加配置任务失败"))??;
        let actor = self.actor(&credential).await?;
        let service = self.clone();
        db::run(&self.devices, move |db| {
            service.selected_pair(db, &actor, &request, Some(created))?;
            Ok(())
        })
        .await?;
        let service = self.clone();
        Ok(stream(slot, created, nonce.to_vec(), body, move || {
            let mut previews = service.previews.lock().map_err(|_| stale())?;
            let pending = previews.get_mut(&id).ok_or_else(stale)?;
            if pending.used || pending.created != created || created.elapsed() >= TOTAL {
                return Err(stale());
            }
            let binding = pending.supplement.as_mut().ok_or_else(stale)?;
            binding.sent = true;
            tracing::info!(
                source_id = %pending.choice.source_device_id,
                target_id = %pending.choice.target_device_id,
                include_dispatch = binding.dispatch,
                include_vertical = binding.vertical,
                "已按预演范围发送附加恢复配置"
            );
            Ok(())
        }))
    }
}
