//! 平台远程访问入口；控制流与各隧道独立，业务字节不解析、不记录。
use super::{
    hub::{FrameSender, Hub, Incoming, LiveDevice, MAX_DEVICES, Peer, PeerAuth, Pending},
    proto::*,
    relay::{self, send},
    response::ResponseStream,
    store::{DeviceStore, Grant, StoreError, uses_ssh_permission, valid_service},
};
use crate::{
    accounts::AccountRecord,
    client_auth::{ClientAuth, ClientAuthError},
};
use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;
use zeroize::Zeroizing;
pub(super) const QUEUE: usize = 8;
const FIRST: Duration = Duration::from_secs(10);
const ATTACH: Duration = Duration::from_secs(15);
const DEVICE_HEARTBEAT_INTERVAL_SECONDS: u32 = 5;
const DEVICE_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TUNNELS_PER_DEVICE: usize = 64;
pub(super) type Output<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[cfg(test)]
#[path = "grpc_heartbeat_tests.rs"]
mod heartbeat_tests;
#[derive(Clone)]
pub struct RemoteService {
    pub store: DeviceStore,
    pub clients: ClientAuth,
    pub hub: Hub,
    pub(super) relay_handshakes: Arc<Semaphore>,
    #[cfg(test)]
    pub(super) wait_for_open_frame_without_deadline: bool,
}
impl RemoteService {
    pub fn new(store: DeviceStore, clients: ClientAuth, hub: Hub) -> Self {
        Self {
            store,
            clients,
            hub,
            relay_handshakes: Arc::new(Semaphore::new(MAX_DEVICES)),
            #[cfg(test)]
            wait_for_open_frame_without_deadline: false,
        }
    }

    pub(super) async fn first_open_frame(
        &self,
        input: &mut Streaming<TunnelFrame>,
    ) -> Result<TunnelFrame, Status> {
        // 撤权回归由测试外层期限约束，避免 SQLite 提交消耗生产首帧等待预算。
        #[cfg(test)]
        if self.wait_for_open_frame_without_deadline {
            return input
                .message()
                .await?
                .ok_or_else(|| Status::invalid_argument("必须提供首帧消息"));
        }
        first(input).await
    }
}
pub(crate) fn storage(error: StoreError) -> Status {
    match error {
        StoreError::Storage => Status::unavailable("设备存储暂不可用"),
        StoreError::Invalid(message) => Status::invalid_argument(message),
        _ => Status::permission_denied("设备凭据或访问授权无效"),
    }
}
pub(crate) fn client(error: ClientAuthError) -> Status {
    match error {
        ClientAuthError::Storage => Status::unavailable("账号存储暂不可用"),
        _ => Status::unauthenticated("上位机登录状态无效"),
    }
}
fn device_heartbeat_timeout(id: &str) -> Status {
    tracing::warn!(
        device_id = id,
        timeout_seconds = DEVICE_HEARTBEAT_TIMEOUT.as_secs(),
        "设备控制连接心跳超时，正在清理在线状态"
    );
    Status::deadline_exceeded("设备心跳超时")
}
pub(crate) fn bearer<T>(request: &Request<T>) -> Result<String, &'static str> {
    let values: Vec<_> = request.metadata().get_all("authorization").iter().collect();
    if values.len() != 1 {
        return Err("必须提供唯一的访问凭据");
    }
    values[0]
        .to_str()
        .ok()
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty() && v.len() <= 512 && !v.chars().any(char::is_whitespace))
        .map(str::to_owned)
        .ok_or("访问凭据格式不正确")
}
pub(super) async fn first<T: prost::Message + Default>(
    input: &mut Streaming<T>,
) -> Result<T, Status> {
    tokio::time::timeout(FIRST, input.message())
        .await
        .map_err(|_| Status::deadline_exceeded("首帧等待超时"))??
        .ok_or_else(|| Status::invalid_argument("必须提供首帧消息"))
}
fn services(input: Vec<String>) -> Result<Vec<String>, &'static str> {
    if input.len() > 256 || input.iter().any(|s| !valid_service(s)) {
        return Err("设备服务标识无效或超过 256 项");
    }
    let mut input = input;
    input.sort();
    input.dedup();
    Ok(input)
}
pub(super) fn checked_hello(id: &str, hello: DeviceHello) -> Result<(String, Vec<String>), Status> {
    if hello.device_id != id {
        return Err(Status::permission_denied("设备身份与凭据不匹配"));
    }
    if hello.agent_version.len() > 128 || hello.agent_version.chars().any(char::is_control) {
        return Err(Status::invalid_argument("设备版本标识无效"));
    }
    let names = services(hello.services).map_err(Status::invalid_argument)?;
    Ok((hello.agent_version, names))
}

pub(super) fn welcome(connection: &str) -> PlatformMessage {
    PlatformMessage {
        payload: Some(platform_message::Payload::Welcome(DeviceWelcome {
            connection_id: connection.to_owned(),
            heartbeat_interval_seconds: DEVICE_HEARTBEAT_INTERVAL_SECONDS,
        })),
    }
}

pub(super) fn heartbeat_ack() -> PlatformMessage {
    PlatformMessage {
        payload: Some(platform_message::Payload::HeartbeatAck(
            DeviceHeartbeatAck {},
        )),
    }
}
#[tonic::async_trait]
impl device_access_service_server::DeviceAccessService for RemoteService {
    type ConnectDeviceStream = Output<PlatformMessage>;
    type AttachTunnelStream = Output<TunnelFrame>;
    async fn connect_device(
        &self,
        request: Request<Streaming<DeviceMessage>>,
    ) -> Result<Response<Self::ConnectDeviceStream>, Status> {
        let token = bearer(&request).map_err(Status::unauthenticated)?;
        let identity = self.store.authenticate(&token).await.map_err(|e| match e {
            StoreError::Storage => storage(e),
            _ => Status::unauthenticated("设备凭据无效"),
        })?;
        let mut inbound = request.into_inner();
        let hello = match first(&mut inbound).await?.payload {
            Some(device_message::Payload::Hello(hello)) => hello,
            _ => return Err(Status::invalid_argument("设备第一帧必须为 Hello")),
        };
        // 首帧等待期间凭据可能已被轮换或禁用，注册前再次验证。
        self.store.authenticate(&token).await.map_err(storage)?;
        let (agent_version, services) = checked_hello(&identity.device_id, hello)?;
        let (tx, rx) = mpsc::channel(QUEUE);
        let (finish, terminal) = oneshot::channel();
        let cancel = CancellationToken::new();
        let connection_id = Uuid::new_v4().to_string();
        self.hub
            .register(
                &identity.device_id,
                LiveDevice {
                    connection_id: connection_id.clone(),
                    services,
                    agent_version,
                    outbound: tx.clone(),
                    cancel: cancel.clone(),
                    field: None,
                },
                welcome(&connection_id),
            )
            .await?;
        let service = self.clone();
        tokio::spawn(async move {
            tracing::info!(device_id=%identity.device_id,%connection_id,"设备控制连接已建立");
            let result = tokio::select! {
             result=service.receive_control(&identity.device_id,&connection_id,&mut inbound,&tx,&cancel)=>result,
             error=service.monitor_device(&token)=>Err(error),
            };
            service
                .hub
                .remove_device(&identity.device_id, &connection_id)
                .await;
            if let Err(error) = &result {
                tracing::info!(device_id=%identity.device_id,code=?error.code(),"设备控制连接结束");
            }
            let _ = finish.send(result.err());
        });
        Ok(Response::new(Box::pin(ResponseStream::new(rx, terminal))))
    }
    async fn attach_tunnel(
        &self,
        request: Request<Streaming<TunnelFrame>>,
    ) -> Result<Response<Self::AttachTunnelStream>, Status> {
        let token = bearer(&request).map_err(Status::unauthenticated)?;
        let identity = self.store.authenticate(&token).await.map_err(|e| match e {
            StoreError::Storage => storage(e),
            _ => Status::unauthenticated("设备凭据无效"),
        })?;
        let mut inbound = request.into_inner();
        let attach = match first(&mut inbound).await?.payload {
            Some(tunnel_frame::Payload::Attach(attach)) => attach,
            _ => return Err(Status::invalid_argument("隧道第一帧必须为 attach")),
        };
        self.store.authenticate(&token).await.map_err(storage)?;
        let rx = self
            .attach_peer(
                &identity.device_id,
                PeerAuth::Device(Zeroizing::new(token)),
                attach,
                Box::pin(inbound),
            )
            .await?;
        Ok(Response::new(Box::pin(rx)))
    }
}

impl RemoteService {
    pub(super) async fn attach_peer(
        &self,
        device_id: &str,
        auth: PeerAuth,
        attach: TunnelAttach,
        inbound: Incoming<TunnelFrame>,
    ) -> Result<ReceiverStream<Result<TunnelFrame, Status>>, Status> {
        let mut registry = self.hub.0.lock().await;
        let live = registry
            .devices
            .get(device_id)
            .filter(|live| auth.accepts(live) && !live.cancel.is_cancelled())
            .cloned()
            .ok_or_else(|| Status::permission_denied("设备控制连接已失效"))?;
        let pending = registry
            .tunnels
            .get_mut(&attach.tunnel_id)
            .ok_or_else(|| Status::permission_denied("隧道票据无效"))?;
        if pending.device_id != device_id
            || pending.connection_id != live.connection_id
            || (uses_ssh_permission(&pending.service) && !live.allow_maintenance())
            || !live.services.contains(&pending.service)
            || pending.created.elapsed() > ATTACH
            || pending
                .ticket
                .as_bytes()
                .ct_eq(attach.attach_token.as_bytes())
                .unwrap_u8()
                != 1
        {
            return Err(Status::permission_denied("隧道票据无效"));
        }
        let sender = pending
            .attach
            .take()
            .ok_or_else(|| Status::permission_denied("隧道票据已消费"))?;
        let (tx, rx) = mpsc::channel(QUEUE);
        sender
            .send(Ok(Peer {
                inbound,
                outbound: tx,
                auth,
            }))
            .map_err(|_| Status::cancelled("上位机已取消隧道"))?;
        Ok(ReceiverStream::new(rx))
    }
}
#[tonic::async_trait]
impl remote_access_service_server::RemoteAccessService for RemoteService {
    type OpenTunnelStream = Output<TunnelFrame>;
    async fn list_devices(
        &self,
        request: Request<ListDevicesRequest>,
    ) -> Result<Response<ListDevicesResponse>, Status> {
        let token = bearer(&request).map_err(Status::unauthenticated)?;
        let user = self.clients.authenticate(&token).await.map_err(client)?;
        let records = match user.account.role.as_str() {
            "admin" => self
                .store
                .list()
                .await
                .map_err(storage)?
                .into_iter()
                .filter(|device| device.enabled)
                .map(|device| {
                    (
                        device,
                        Grant {
                            account_id: user.account.id.clone(),
                            allow_grpc: true,
                            allow_ssh: true,
                        },
                    )
                })
                .collect(),
            "operator" => self
                .store
                .for_account(&user.account.id)
                .await
                .map_err(storage)?,
            _ => return Err(Status::permission_denied("上位机账号角色无效")),
        };
        let mut devices = Vec::with_capacity(records.len());
        for (record, grant) in records {
            let live = self.hub.snapshot(&record.device_id).await;
            let allow_ssh =
                grant.allow_ssh && live.as_ref().is_none_or(LiveDevice::allow_maintenance);
            let names = live
                .as_ref()
                .map(|d| {
                    d.services
                        .iter()
                        .filter(|s| {
                            if uses_ssh_permission(s) {
                                allow_ssh
                            } else {
                                grant.allow_grpc
                            }
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            devices.push(Device {
                device_id: record.device_id,
                device_sn: record.device_sn,
                display_name: record.display_name,
                online: live.is_some(),
                allow_grpc: grant.allow_grpc,
                allow_ssh,
                services: names,
                via_relay: live.as_ref().is_some_and(|d| d.field.is_some()),
                agent_version: live.map(|d| d.agent_version).unwrap_or_default(),
            });
        }
        Ok(Response::new(ListDevicesResponse { devices }))
    }
    async fn open_tunnel(
        &self,
        request: Request<Streaming<TunnelFrame>>,
    ) -> Result<Response<Self::OpenTunnelStream>, Status> {
        let token = bearer(&request).map_err(Status::unauthenticated)?;
        let user = self.clients.authenticate(&token).await.map_err(client)?;
        let mut inbound = request.into_inner();
        let open = match self.first_open_frame(&mut inbound).await?.payload {
            Some(tunnel_frame::Payload::Open(open)) => open,
            _ => return Err(Status::invalid_argument("隧道第一帧必须为 open")),
        };
        if !valid_service(&open.service) {
            return Err(Status::invalid_argument("服务名称必须为逻辑标识"));
        }
        // 首帧等待期间可能发生降级、退出或停用，查询设备状态前重新鉴权。
        let account = self
            .authorized(&open, &user.account.id, &token, None)
            .await?;
        tracing::info!(account_id=%account.id,role=%account.role,device_id=%open.device_id,service=%open.service,"上位机设备访问授权已通过");
        if open.service == "vertical-security" {
            tracing::info!(device_id=%open.device_id, "固定纵密通路已通过维护权限校验，准备转发管理连接");
        }
        // 对现场账号做独立检查。等待数据库期间发生换路时，禁止把本次请求交给新连接。
        let selected = self
            .hub
            .snapshot(&open.device_id)
            .await
            .ok_or_else(|| Status::unavailable("设备当前离线"))?;
        if let Some(field) = &selected.field {
            field.check(self, Some(&open.service)).await?;
        }
        let id = Uuid::new_v4().to_string();
        let ticket = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let (attach_tx, attach_rx) = oneshot::channel();
        let created = Instant::now();
        let deadline = tokio::time::Instant::now() + ATTACH;
        let live = {
            let mut registry = self.hub.0.lock().await;
            let live = registry
                .devices
                .get(&open.device_id)
                .filter(|live| live.connection_id == selected.connection_id)
                .cloned()
                .ok_or_else(|| Status::unavailable("设备已离线或接入通道已更换"))?;
            if !live.services.contains(&open.service) {
                return Err(Status::not_found("设备未开放指定服务"));
            }
            if registry
                .tunnels
                .values()
                .filter(|t| t.device_id == open.device_id)
                .count()
                >= MAX_TUNNELS_PER_DEVICE
                || registry.tunnels.len() >= 4096
            {
                return Err(Status::resource_exhausted("隧道数量已达上限"));
            }
            registry.tunnels.insert(
                id.clone(),
                Pending {
                    device_id: open.device_id.clone(),
                    connection_id: live.connection_id.clone(),
                    service: open.service.clone(),
                    ticket: ticket.clone(),
                    created,
                    attach: Some(attach_tx),
                },
            );
            live
        };
        let (tx, rx) = mpsc::channel(QUEUE);
        let (finish, terminal) = oneshot::channel();
        let service = self.clone();
        tokio::spawn(async move {
            tracing::info!(device_id=%open.device_id,service=%open.service,tunnel_id=%id,"正在建立远程隧道");
            let work = async {
                let (upper, peer) = tokio::time::timeout_at(
                    deadline,
                    service.establish(&open, &id, &ticket, inbound, &tx, &live, attach_rx),
                )
                .await
                .map_err(|_| Status::deadline_exceeded("设备建立隧道超时"))??;
                let device_token = match &peer.auth {
                    PeerAuth::Device(value) => Some(value.as_str()),
                    PeerAuth::Relay(field) => {
                        field.check(&service, Some(&open.service)).await?;
                        None
                    }
                };
                service
                    .authorized(&open, &user.account.id, &token, device_token)
                    .await?;
                if live.cancel.is_cancelled() {
                    return Err(Status::unavailable("设备控制连接已断开"));
                }
                relay::run(&id, upper, &tx, peer, &live.cancel).await
            };
            let result = tokio::select! {
                biased;
                _ = live.cancel.cancelled() => Err(Status::unavailable("设备控制连接已断开")),
                result = work => result,
                error = service.monitor_user(&open, &user.account.id, &token, &live) => Err(error),
            };
            service.hub.0.lock().await.tunnels.remove(&id);
            if let Err(error) = &result {
                tracing::info!(device_id=%open.device_id,tunnel_id=%id,code=?error.code(),"远程隧道已关闭");
            } else {
                tracing::info!(device_id=%open.device_id,tunnel_id=%id,"远程隧道正常结束");
            }
            let _ = finish.send(result.err());
        });
        Ok(Response::new(Box::pin(ResponseStream::new(rx, terminal))))
    }
}
impl RemoteService {
    async fn monitor_device(&self, token: &str) -> Status {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(error) = self.store.authenticate(token).await {
                return storage(error);
            }
        }
    }
    async fn monitor_user(
        &self,
        open: &TunnelOpen,
        account: &str,
        token: &str,
        live: &LiveDevice,
    ) -> Status {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(error) = self.authorized(open, account, token, None).await {
                return error;
            }
            // 现场模块权限由控制流持续检查；只撤销维护权时保留普通模块通道。
            if uses_ssh_permission(&open.service) {
                if let Some(field) = &live.field {
                    if let Err(error) = field.check(self, Some(&open.service)).await {
                        return error;
                    }
                }
            }
        }
    }
    pub(super) async fn receive_control(
        &self,
        id: &str,
        connection: &str,
        inbound: &mut (impl Stream<Item = Result<DeviceMessage, Status>> + Unpin),
        outbound: &mpsc::Sender<Result<PlatformMessage, Status>>,
        cancel: &CancellationToken,
    ) -> Result<(), Status> {
        let heartbeat = tokio::time::sleep(DEVICE_HEARTBEAT_TIMEOUT);
        tokio::pin!(heartbeat);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Status::permission_denied("设备已由管理端断开")),
                _ = outbound.closed() => return Ok(()),
                _ = &mut heartbeat => return Err(device_heartbeat_timeout(id)),
                message = inbound.next() => {
                    let Some(message) = message.transpose()? else { return Ok(()) };
                    match message.payload {
                        Some(device_message::Payload::Heartbeat(beat)) => {
                            let names = services(beat.services).map_err(Status::invalid_argument)?;
                            if let Some(live) = self.hub.0.lock().await.devices.get_mut(id) {
                                if live.connection_id == connection { live.services = names; }
                            }
                            heartbeat.as_mut().reset(tokio::time::Instant::now() + DEVICE_HEARTBEAT_TIMEOUT);
                            // 控制响应背压不能把设备失联判定拖长到通用写入期限。
                            tokio::time::timeout_at(heartbeat.deadline(), send(outbound, heartbeat_ack(), cancel))
                                .await.map_err(|_| device_heartbeat_timeout(id))??;
                        }
                        Some(device_message::Payload::Goodbye(_)) => return Ok(()),
                        Some(device_message::Payload::TunnelFailure(failure)) => {
                            self.hub.failure(id, connection, &failure.tunnel_id).await;
                        }
                        _ => return Err(Status::invalid_argument("设备控制消息格式不正确")),
                    }
                }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    async fn establish(
        &self,
        open: &TunnelOpen,
        id: &str,
        ticket: &str,
        mut upper: Streaming<TunnelFrame>,
        outbound: &FrameSender,
        live: &LiveDevice,
        attached: oneshot::Receiver<Result<Peer, Status>>,
    ) -> Result<(Streaming<TunnelFrame>, Peer), Status> {
        let attachment = async {
            send(
                &live.outbound,
                PlatformMessage {
                    payload: Some(platform_message::Payload::OpenTunnel(TunnelRequest {
                        tunnel_id: id.to_owned(),
                        service: open.service.clone(),
                        attach_token: ticket.to_owned(),
                    })),
                },
                &live.cancel,
            )
            .await?;
            attached
                .await
                .map_err(|_| Status::unavailable("设备隧道建立失败"))?
        };
        let peer = tokio::select! {
            message = upper.message() => {
                return match message {
                    Err(error) => Err(error),
                    Ok(None) => Err(Status::cancelled("上位机已取消隧道")),
                    Ok(Some(_)) => Err(Status::invalid_argument("隧道 ready 之前不允许发送数据")),
                };
            }
            _ = outbound.closed() => return Err(Status::cancelled("上位机已取消隧道")),
            _ = live.cancel.cancelled() => return Err(Status::unavailable("设备控制连接已断开")),
            result = attachment => result?,
        };
        Ok((upper, peer))
    }
    async fn authorized(
        &self,
        open: &TunnelOpen,
        account: &str,
        token: &str,
        device_token: Option<&str>,
    ) -> Result<AccountRecord, Status> {
        let user = self.clients.authenticate(token).await.map_err(|e| {
            if matches!(e, ClientAuthError::Storage) {
                client(e)
            } else {
                Status::permission_denied("上位机会话授权已失效")
            }
        })?;
        if user.account.id != account {
            return Err(Status::permission_denied("上位机会话身份已变化"));
        }
        // 每次从有效会话读取最新角色，降级后立即恢复逐台授权检查。
        self.authorize_device(open, &user.account).await?;
        if let Some(token) = device_token {
            let device = self.store.authenticate(token).await.map_err(storage)?;
            if device.device_id != open.device_id {
                return Err(Status::permission_denied("设备凭据已失效"));
            }
        }
        Ok(user.account)
    }

    async fn authorize_device(
        &self,
        open: &TunnelOpen,
        account: &AccountRecord,
    ) -> Result<(), Status> {
        let result = match account.role.as_str() {
            "admin" => self.store.get(&open.device_id).await.and_then(|device| {
                if device.enabled {
                    Ok(())
                } else {
                    Err(StoreError::Denied)
                }
            }),
            "operator" => {
                self.store
                    .authorize(&open.device_id, &account.id, &open.service)
                    .await
            }
            _ => Err(StoreError::Denied),
        };
        result.map_err(|error| {
            tracing::warn!(account_id=%account.id,role=%account.role,device_id=%open.device_id,service=%open.service,"上位机设备访问授权被拒绝");
            storage(error)
        })
    }
}
