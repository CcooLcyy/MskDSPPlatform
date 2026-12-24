//! 整份配置仅为目标设备重封装。预演、附加范围与一次性许可绑定同一会话和设备凭据。
use super::{Actor, Backup, Credential, IDLE, MAX_FRAME, MAX_HEADER, TOTAL, crypto, db, hex};
use crate::remote::{proto::*, store::valid_service};
use prost::Message;
use rusqlite::Connection;
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use zeroize::Zeroizing;

mod supplement;

pub(super) struct Pending {
    choice: RestoreSelection,
    session: Zeroizing<String>,
    source_sn: String,
    target_sn: String,
    target_key_tag: String,
    created: Instant,
    used: bool,
    supplement: Option<supplement::Binding>,
}

struct Context {
    source: BackupRecord,
    source_sn: String,
    target: db::Identity,
}

fn stale() -> Status {
    Status::failed_precondition("恢复预演已失效，请重新预演并确认")
}

fn current_backup(db: &Connection, choice: &RestoreSelection) -> Result<BackupRecord, Status> {
    db::lookup(db, &choice.target_device_id, None)?
        .filter(|record| record.sha256 == choice.current_sha256)
        .ok_or_else(|| Status::failed_precondition("请先完整备份目标设备当前配置"))
}

fn context(db: &Connection, actor: &Actor, choice: &RestoreSelection) -> Result<Context, Status> {
    if !valid_service(&choice.source_device_id)
        || !valid_service(&choice.target_device_id)
        || !hex(&choice.request_id, 32)
        || !hex(&choice.snapshot_id, 32)
        || !hex(&choice.current_sha256, 64)
    {
        return Err(Status::invalid_argument("恢复设备、版本、摘要或挑战无效"));
    }
    let source_sn = db::source_sn(db, actor, &choice.source_device_id)?;
    let target = db::access(db, actor, &choice.target_device_id)?;
    if source_sn.is_empty() || target.sn.is_empty() {
        return Err(Status::failed_precondition("恢复前请补录双方设备铭牌编号"));
    }
    let source = db::lookup(db, &choice.source_device_id, Some(&choice.snapshot_id))?
        .ok_or_else(|| Status::not_found("未找到源设备的指定备份版本"))?;
    Ok(Context {
        source,
        source_sn,
        target,
    })
}

impl Pending {
    fn valid(&self, actor: &Actor, choice: &RestoreSelection, ctx: &Context) -> bool {
        !self.used
            && self.created.elapsed() < TOTAL
            && &self.choice == choice
            && actor.matches(&self.session)
            && self.source_sn == ctx.source_sn
            && self.target_sn == ctx.target.sn
            && self.target_key_tag == crypto::digest(ctx.target.verifier.as_bytes())
    }
}

type Sender = mpsc::Sender<Result<BackupFrame, Status>>;

async fn send(tx: &Sender, frame: BackupFrame) -> Result<(), Status> {
    tx.send_timeout(Ok(frame), IDLE)
        .await
        .map_err(|_| Status::deadline_exceeded("恢复密文发送中断或超时"))
}

async fn transmit(tx: &Sender, header: Vec<u8>, body: &[u8]) -> Result<(), Status> {
    send(
        tx,
        BackupFrame {
            header,
            data: vec![],
        },
    )
    .await?;
    for bytes in body.chunks(MAX_FRAME) {
        send(
            tx,
            BackupFrame {
                header: vec![],
                data: bytes.to_vec(),
            },
        )
        .await?;
    }
    Ok(())
}

// 传输完成之前不能签发恢复许可。大块内存和信号量一同交给传输任务。
fn stream(
    slot: OwnedSemaphorePermit,
    created: Instant,
    header: Vec<u8>,
    body: Zeroizing<Vec<u8>>,
    complete: impl FnOnce() -> Result<(), Status> + Send + 'static,
) -> ReceiverStream<Result<BackupFrame, Status>> {
    let (tx, rx) = mpsc::channel(2);
    tokio::spawn(async move {
        let _slot = slot;
        let remaining = TOTAL.saturating_sub(created.elapsed());
        let transfer = tokio::time::timeout(remaining, transmit(&tx, header, &body)).await;
        let result = match transfer {
            Ok(Ok(())) => complete(),
            Ok(Err(status)) => Err(status),
            Err(_) => Err(Status::deadline_exceeded("配置恢复传输超时")),
        };
        if let Err(status) = result {
            let _ = tx.send_timeout(Err(status), IDLE).await;
        }
    });
    ReceiverStream::new(rx)
}

impl Backup {
    fn remember(&self, pending: Pending) -> Result<(), Status> {
        let mut previews = self.previews.lock().map_err(|_| stale())?;
        previews.retain(|_, item| item.created.elapsed() < TOTAL);
        if pending.created.elapsed() >= TOTAL || previews.contains_key(&pending.choice.request_id) {
            return Err(stale());
        }
        if previews.len() >= 1024 {
            return Err(Status::resource_exhausted("当前配置预演过多，请稍后重试"));
        }
        previews.insert(pending.choice.request_id.clone(), pending);
        Ok(())
    }

    pub(super) async fn prepare(
        &self,
        credential: Credential,
        choice: RestoreSelection,
    ) -> Result<ReceiverStream<Result<BackupFrame, Status>>, Status> {
        let created = Instant::now();
        let actor = self.actor(&credential).await?;
        let ctx = db::run(&self.devices, {
            let choice = choice.clone();
            move |db| context(db, &actor, &choice)
        })
        .await?;
        let slot = self.slot()?;
        let vault = self.vault()?;
        let nonce = crypto::random::<12>()?;
        let header = BackupHeader {
            purpose: "restore".into(),
            device_id: choice.target_device_id.clone(),
            nonce: nonce.to_vec(),
            sha256: ctx.source.sha256.clone(),
            byte_count: ctx.source.byte_count,
            section_count: ctx.source.section_count,
            schema_version: ctx.source.schema_version,
            base_id: String::new(),
            restore: Some(choice.clone()),
            source_sn: ctx.source_sn.clone(),
            target_sn: ctx.target.sn.clone(),
            address_state: ctx.source.address_state.clone(),
            device_state: ctx.source.device_state.clone(),
        }
        .encode_to_vec();
        if header.len() > MAX_HEADER {
            return Err(Status::data_loss("恢复头部超出长度限制"));
        }
        let key = crypto::derive(&ctx.target.verifier, "restore", &choice.target_device_id);
        let (header, body, slot) = tokio::task::spawn_blocking(move || {
            let mut body = vault.read(&ctx.source)?;
            crypto::seal(&key[..], nonce, &header, &mut body)?;
            Ok::<_, Status>((header, body, slot))
        })
        .await
        .map_err(|_| Status::unavailable("准备恢复密文任务失败"))??;
        let actor = self.actor(&credential).await?;
        let pending = Pending {
            choice,
            session: actor.session.clone(),
            source_sn: ctx.source_sn,
            target_sn: ctx.target.sn,
            target_key_tag: crypto::digest(ctx.target.verifier.as_bytes()),
            created,
            used: false,
            supplement: None,
        };
        let pending = db::run(&self.devices, move |db| {
            let current = context(db, &actor, &pending.choice)?;
            if !pending.valid(&actor, &pending.choice, &current) {
                return Err(stale());
            }
            Ok(pending)
        })
        .await?;
        let service = self.clone();
        Ok(stream(slot, created, header, body, move || {
            service.remember(pending)
        }))
    }

    fn check(
        &self,
        db: &Connection,
        actor: &Actor,
        confirmation: &RestoreConfirmation,
    ) -> Result<(Context, BackupRecord), Status> {
        let choice = confirmation.selection.as_ref().ok_or_else(stale)?;
        let ctx = context(db, actor, choice)?;
        let previews = self.previews.lock().map_err(|_| stale())?;
        let preview = previews.get(&choice.request_id).ok_or_else(stale)?;
        if !preview.valid(actor, choice, &ctx)
            || confirmation.source_sn != ctx.source_sn
            || confirmation.target_sn != ctx.target.sn
        {
            return Err(stale());
        }
        let current = current_backup(db, choice)?;
        preview.verify_scope(db, actor, confirmation, &ctx.source, &current)?;
        Ok((ctx, current))
    }

    pub(super) async fn authorize(
        &self,
        credential: Credential,
        confirmation: RestoreConfirmation,
    ) -> Result<RestorePermit, Status> {
        let choice = confirmation.selection.as_ref().ok_or_else(stale)?;
        let replacement = choice.source_device_id != choice.target_device_id;
        if !confirmation.confirmed || (replacement && !confirmation.confirm_replacement) {
            return Err(Status::failed_precondition("请明确确认配置恢复及换机操作"));
        }
        let actor = self.actor(&credential).await?;
        let service = self.clone();
        let current = db::run(&self.devices, {
            let confirmation = confirmation.clone();
            move |db| {
                let (_, current) = service.check(db, &actor, &confirmation)?;
                Ok(current)
            }
        })
        .await?;
        let slot = self.slot()?;
        let vault = self.vault()?;
        // 防止只剩索引、密文已损坏的目标机安全副本放行恢复。
        let checked_id = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            vault.read(&current)?;
            Ok::<_, Status>(current.snapshot_id)
        })
        .await
        .map_err(|_| Status::unavailable("校验目标设备当前备份任务失败"))??;
        let actor = self.actor(&credential).await?;
        let service = self.clone();
        db::run(&self.devices, move |db| {
            let (ctx, current) = service.check(db, &actor, &confirmation)?;
            if current.snapshot_id != checked_id {
                return Err(stale());
            }
            let choice = confirmation.selection.as_ref().ok_or_else(stale)?;
            let mut previews = service.previews.lock().map_err(|_| stale())?;
            let preview = previews.get_mut(&choice.request_id).ok_or_else(stale)?;
            if !preview.valid(&actor, choice, &ctx) {
                return Err(stale());
            }
            preview.used = true;
            let key = crypto::derive(&ctx.target.verifier, "permit", &choice.target_device_id);
            let bytes = confirmation.encode_to_vec();
            let mac = crypto::sign(&key[..], &bytes).as_ref().to_vec();
            tracing::info!(
                actor = %actor.id,
                source_id = %choice.source_device_id,
                snapshot_id = %choice.snapshot_id,
                target_id = %choice.target_device_id,
                include_network = confirmation.include_network,
                include_dispatch = confirmation.include_dispatch,
                include_vertical = confirmation.include_vertical,
                replacement,
                "已签发设备配置恢复许可"
            );
            Ok(RestorePermit {
                confirmation: bytes,
                mac,
            })
        })
        .await
    }
}
