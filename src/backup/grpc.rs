use super::{
    Backup, Credential, IDLE, MAX_BYTES, MAX_FRAME, MAX_HEADER, TOTAL, crypto, db, hex, vertical,
};
use crate::remote::proto::{backup_service_server::BackupService, *};
use prost::Message;
use std::time::Duration;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use zeroize::Zeroizing;

fn header(first: &BackupFrame) -> Result<BackupHeader, Status> {
    if !first.data.is_empty() || !(1..=MAX_HEADER).contains(&first.header.len()) {
        return Err(Status::invalid_argument("备份首帧只能携带有效头部"));
    }
    let head = BackupHeader::decode(first.header.as_slice())
        .map_err(|_| Status::invalid_argument("配置备份头部无法解析"))?;
    if head.purpose != "upload"
        || !vertical::valid_states(head.schema_version, &head.address_state, &head.device_state)
        || !hex(&head.sha256, 64)
        || !(1..=MAX_BYTES).contains(&head.byte_count)
        || head.nonce.len() != 12
        || (!head.base_id.is_empty() && !hex(&head.base_id, 32))
        || head.restore.is_some()
        || !head.source_sn.is_empty()
        || !head.target_sn.is_empty()
    {
        return Err(Status::invalid_argument("配置备份上传头部无效"));
    }
    Ok(head)
}

async fn receive(
    input: &mut Streaming<BackupFrame>,
    size: usize,
) -> Result<Zeroizing<Vec<u8>>, Status> {
    let mut bytes = Zeroizing::new(Vec::new());
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Status::resource_exhausted("无法分配配置备份缓存"))?;
    while let Some(frame) = timeout(IDLE, input.message())
        .await
        .map_err(|_| Status::deadline_exceeded("配置备份数据接收超时"))??
    {
        if !frame.header.is_empty()
            || !(1..=MAX_FRAME).contains(&frame.data.len())
            || bytes.len() + frame.data.len() > size
        {
            return Err(Status::invalid_argument("配置备份数据帧无效"));
        }
        bytes.extend_from_slice(&frame.data);
    }
    if bytes.len() != size {
        return Err(Status::invalid_argument("配置备份数据不完整"));
    }
    Ok(bytes)
}

#[tonic::async_trait]
impl BackupService for Backup {
    async fn get_backup_head(
        &self,
        request: Request<BackupTarget>,
    ) -> Result<Response<BackupHead>, Status> {
        let credential = Credential::read(&request, true)?;
        let actor = self.actor(&credential).await?;
        let id = request.into_inner().device_id;
        let vault = self.vault()?;
        let latest = db::run(&self.devices, move |db| {
            let identity = db::access(db, &actor, &id)?;
            let latest = db::lookup(db, &id, None)?;
            if let Some(record) = &latest {
                vault.file(record)?;
            }
            Ok(latest.map(|record| identity.render(record)))
        })
        .await?;
        Ok(Response::new(BackupHead { latest }))
    }

    async fn upload_backup(
        &self,
        request: Request<Streaming<BackupFrame>>,
    ) -> Result<Response<BackupRecord>, Status> {
        let credential = Credential::read(&request, true)?;
        let actor = self.actor(&credential).await?;
        let mut input = request.into_inner();
        let first = timeout(Duration::from_secs(10), input.message())
            .await
            .map_err(|_| Status::deadline_exceeded("配置备份首帧接收超时"))??
            .ok_or_else(|| Status::invalid_argument("缺少配置备份头部"))?;
        let head = header(&first)?;
        let id = head.device_id.clone();
        let lookup = db::run(&self.devices, move |db| db::access(db, &actor, &id));
        let identity = lookup.await?;
        let slot = self.slot()?;
        let size = head.byte_count as usize + crypto::TAG;
        let mut body = timeout(TOTAL, receive(&mut input, size))
            .await
            .map_err(|_| Status::deadline_exceeded("配置备份上传超时"))??;
        let via = if credential.direct { "direct" } else { "relay" };
        let record = BackupRecord {
            snapshot_id: uuid::Uuid::new_v4().simple().to_string(),
            device_id: head.device_id,
            device_sn: identity.sn.clone(),
            display_name: identity.name.clone(),
            sha256: head.sha256,
            byte_count: head.byte_count,
            section_count: head.section_count,
            schema_version: head.schema_version,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            via: via.into(),
            retired: false,
            address_state: head.address_state,
            device_state: head.device_state,
        };
        let vault = self.vault()?;
        // 限额随大块内存进入阻塞任务，取消 RPC 时不能提前释放正在使用的名额。
        let (identity, record, staged) = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let key = crypto::derive(&identity.verifier, "upload", &record.device_id);
            crypto::open(
                &key[..],
                &head.nonce,
                &first.header,
                &mut body,
                &record.sha256,
            )?;
            vertical::validate(&record, &body)?;
            let staged = vault.stage(&record, &mut body)?;
            Ok::<_, Status>((identity, record, staged))
        })
        .await
        .map_err(|_| Status::unavailable("配置备份保存任务失败"))??;
        let actor = self.actor(&credential).await?;
        let receipt = self
            .commit(actor, identity, head.base_id, record, staged)
            .await?;
        Ok(Response::new(receipt))
    }

    async fn list_backups(
        &self,
        request: Request<BackupQuery>,
    ) -> Result<Response<BackupList>, Status> {
        let credential = Credential::read(&request, false)?;
        let actor = self.actor(&credential).await?;
        let query = request.into_inner();
        let lookup = db::run(&self.devices, move |db| db::list(db, &actor, &query));
        let list = lookup.await?;
        Ok(Response::new(list))
    }

    async fn list_backup_devices(
        &self,
        request: Request<BackupDeviceQuery>,
    ) -> Result<Response<BackupDeviceList>, Status> {
        let credential = Credential::read(&request, false)?;
        let actor = self.actor(&credential).await?;
        let query = request.into_inner();
        let lookup = db::run(&self.devices, move |db| db::sources(db, &actor, &query));
        let list = lookup.await?;
        Ok(Response::new(list))
    }

    type PrepareRestoreStream = ReceiverStream<Result<BackupFrame, Status>>;

    async fn prepare_restore(
        &self,
        request: Request<RestoreSelection>,
    ) -> Result<Response<Self::PrepareRestoreStream>, Status> {
        let credential = Credential::read(&request, false)?;
        let stream = self.prepare(credential, request.into_inner()).await?;
        Ok(Response::new(stream))
    }

    type GetRestoreSupplementStream = ReceiverStream<Result<BackupFrame, Status>>;

    async fn get_restore_supplement(
        &self,
        request: Request<RestoreSupplementRequest>,
    ) -> Result<Response<Self::GetRestoreSupplementStream>, Status> {
        let credential = Credential::read(&request, false)?;
        let stream = self.supplement(credential, request.into_inner()).await?;
        Ok(Response::new(stream))
    }

    async fn authorize_restore(
        &self,
        request: Request<RestoreConfirmation>,
    ) -> Result<Response<RestorePermit>, Status> {
        let credential = Credential::read(&request, false)?;
        let permit = self.authorize(credential, request.into_inner()).await?;
        Ok(Response::new(permit))
    }
}
