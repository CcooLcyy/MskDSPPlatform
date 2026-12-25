//! 现场上位机只负责转交受保护的消息。设备身份、控制流仲裁和隧道授权均由平台校验。
use super::{
    grpc::{
        Output, QUEUE, RemoteService, bearer, checked_hello, client, first, heartbeat_ack, welcome,
    },
    hub::{LiveDevice, PeerAuth},
    proto::*,
    response::ResponseStream,
    store::valid_service,
};
use crypto::FrameCipher;
use identity::Identity;
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;
use zeroize::Zeroizing;

mod crypto;
mod identity;

pub(super) struct FieldSession {
    device_id: String,
    login: Zeroizing<String>,
    identity: Identity,
    maintenance: AtomicBool,
    cancel: CancellationToken,
    d: [u8; 32],
    p: [u8; 32],
}

impl FieldSession {
    fn ciphers(&self, tunnel: &str) -> Result<(FrameCipher, FrameCipher), Status> {
        let make = |direction: &str| {
            FrameCipher::new(
                &self.identity.verifier,
                &self.device_id,
                direction,
                tunnel,
                &self.d,
                &self.p,
            )
        };
        Ok((make("dsp")?, make("platform")?))
    }

    async fn monitor(&self, remote: &RemoteService) -> Result<(), Status> {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            self.check(remote, None).await?;
        }
    }
}

impl RemoteService {
    async fn field_control(
        &self,
        session: &Arc<FieldSession>,
        connection: &str,
        mut inbound: Streaming<RelayPacket>,
        mut decoder: FrameCipher,
        outbound: mpsc::Sender<Result<PlatformMessage, Status>>,
        handshake: OwnedSemaphorePermit,
    ) -> Result<(), Status> {
        let id = session.device_id.as_str();
        let auth = async {
            let hello = decoder.open::<DeviceMessage>(first(&mut inbound).await?)?;
            let Some(device_message::Payload::Hello(hello)) = hello.payload else {
                return Err(Status::invalid_argument(
                    "中继设备首个受保护消息必须为 Hello",
                ));
            };
            let hello = checked_hello(id, hello)?;
            // 等待设备证明期间可能已经轮换凭据或撤销了现场登录权限。
            session.check(self, None).await?;
            Ok::<_, Status>(hello)
        };
        let (agent_version, services) = tokio::select! {
            _ = outbound.closed() => return Ok(()),
            result = auth => result?,
        };
        let cancel = &session.cancel;
        self.hub
            .register(
                id,
                LiveDevice {
                    connection_id: connection.to_owned(),
                    services,
                    agent_version,
                    outbound: outbound.clone(),
                    cancel: cancel.clone(),
                    field: Some(session.clone()),
                },
                heartbeat_ack(),
            )
            .await?;
        drop(handshake);
        tracing::info!(device_id=id, account_id=%session.identity.account_id,
            connection_id=connection, "设备身份已核验，现场中继已接入");
        let mut messages = inbound.map(move |packet| decoder.open::<DeviceMessage>(packet?));
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Status::unavailable("现场中继已被原连接取代或由管理端断开")),
            result = session.monitor(self) => result,
            result = self.receive_control(id, connection, &mut messages, &outbound, cancel) => result,
        };
        self.hub.remove_device(id, connection).await;
        result
    }
}

#[tonic::async_trait]
impl field_relay_service_server::FieldRelayService for RemoteService {
    type ConnectRelayStream = Output<RelayPacket>;
    type AttachRelayStream = Output<RelayPacket>;

    async fn connect_relay(
        &self,
        request: Request<Streaming<RelayPacket>>,
    ) -> Result<Response<Self::ConnectRelayStream>, Status> {
        let login = Zeroizing::new(bearer(&request).map_err(Status::unauthenticated)?);
        self.clients.authenticate(&login).await.map_err(client)?;
        let mut inbound = request.into_inner();
        let request = first(&mut inbound).await?;
        if !valid_service(&request.device_id)
            || !request.tunnel_id.is_empty()
            || !request.sealed.is_empty()
        {
            return Err(Status::invalid_argument(
                "中继申请须仅包含设备标识和设备随机数",
            ));
        }
        let d: [u8; 32] = request
            .nonce
            .try_into()
            .map_err(|_| Status::invalid_argument("设备随机数长度必须为 32 字节"))?;
        let identity = Identity::load(self, &login, &request.device_id).await?;
        if self.hub.snapshot(&request.device_id).await.is_some() {
            return Err(Status::already_exists("设备已经在线"));
        }
        // 挑战发出后尚未收到设备证明的任务单独限额，不占用在线名额。
        let handshake = self
            .relay_handshakes
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("等待设备验证的中继连接已达上限"))?;
        let mut p = [0u8; 32];
        SystemRandom::new()
            .fill(&mut p)
            .map_err(|_| Status::unavailable("生成平台中继随机数失败"))?;
        let session = Arc::new(FieldSession {
            device_id: request.device_id,
            login,
            maintenance: AtomicBool::new(identity.allow_ssh),
            cancel: CancellationToken::new(),
            identity,
            d,
            p,
        });
        let connection = Uuid::new_v4().to_string();
        let (decoder, mut encoder) = session.ciphers("")?;
        let mut greeting = encoder.seal(welcome(&connection))?;
        greeting.device_id = session.device_id.clone();
        greeting.nonce = session.p.to_vec();
        let (tx, rx) = mpsc::channel(QUEUE);
        let (finish, terminal) = oneshot::channel();
        let service = self.clone();
        let cancel = session.cancel.clone();
        tokio::spawn(async move {
            let result = service
                .field_control(&session, &connection, inbound, decoder, tx, handshake)
                .await;
            tracing::info!(device_id=%session.device_id, account_id=%session.identity.account_id,
                connection_id=%connection, code=?result.as_ref().err().map(Status::code),
                "现场中继控制流结束");
            let _ = finish.send(result.err());
        });
        // Welcome 是平台控制流序号 0，后续登记确认和通知沿用同一方向计数器。
        let stream = ResponseStream::new(rx, terminal)
            .map(move |message| encoder.send_active(message?, &cancel));
        Ok(Response::new(Box::pin(
            tokio_stream::once(Ok(greeting)).chain(stream),
        )))
    }

    async fn attach_relay(
        &self,
        request: Request<Streaming<RelayPacket>>,
    ) -> Result<Response<Self::AttachRelayStream>, Status> {
        let login = Zeroizing::new(bearer(&request).map_err(Status::unauthenticated)?);
        self.clients.authenticate(&login).await.map_err(client)?;
        let mut inbound = request.into_inner();
        let RelayPacket {
            device_id,
            nonce,
            tunnel_id,
            sealed,
        } = first(&mut inbound).await?;
        if !valid_service(&device_id) || !valid_service(&tunnel_id) || nonce.len() != 32 {
            return Err(Status::invalid_argument(
                "中继附着首帧缺少有效的设备、隧道或平台随机数",
            ));
        }
        let denied = || Status::permission_denied("中继会话或隧道票据无效");
        let session = {
            let registry = self.hub.0.lock().await;
            let live = registry.devices.get(&device_id).ok_or_else(denied)?;
            let field = live.field.as_ref().ok_or_else(denied)?;
            let pending = registry.tunnels.get(&tunnel_id).ok_or_else(denied)?;
            if pending.device_id != device_id
                || pending.connection_id != live.connection_id
                || pending.attach.is_none()
                || nonce.as_slice() != field.p.as_slice()
                || !bool::from(field.login.as_bytes().ct_eq(login.as_bytes()))
            {
                return Err(denied());
            }
            field.clone()
        };
        let (mut decoder, mut encoder) = session.ciphers(&tunnel_id)?;
        let first = decoder.open::<TunnelFrame>(RelayPacket {
            sealed,
            ..Default::default()
        })?;
        let Some(tunnel_frame::Payload::Attach(attach)) = first.payload else {
            return Err(Status::invalid_argument("首个中继隧道消息必须为 attach"));
        };
        if attach.tunnel_id != tunnel_id {
            return Err(denied());
        }
        session.check(self, None).await?;
        let cancel = session.cancel.clone();
        let frames = inbound.map(move |packet| decoder.open::<TunnelFrame>(packet?));
        let outbound = self
            .attach_peer(
                &device_id,
                PeerAuth::Relay(session),
                attach,
                Box::pin(frames),
            )
            .await?;
        let packets = outbound.map(move |frame| encoder.send_active(frame?, &cancel));
        Ok(Response::new(Box::pin(packets)))
    }
}
