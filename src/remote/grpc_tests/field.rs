//! 用独立的 DSP 侧编解码构造真实 gRPC 流，复用原上位机客户端和设备身份。
use super::*;
use prost::Message;
use ring::{aead, hmac};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::timeout;
use tonic::Status;

const D: [u8; 32] = [0x11; 32];
const WAIT: Duration = Duration::from_secs(5);

struct Endpoint {
    key: aead::LessSafeKey,
    sequence: u64,
}
impl Endpoint {
    fn new(token: &str, p: &[u8], tunnel: &str, direction: &str) -> Self {
        let verifier = format!("{:x}", Sha256::digest(token.as_bytes()));
        let mut input = [
            b"mskdsp.field-relay.v1".as_slice(),
            b"field",
            direction.as_bytes(),
            tunnel.as_bytes(),
            &D,
        ]
        .join(&b'\n');
        input.extend_from_slice(p);
        let key = hmac::Key::new(hmac::HMAC_SHA256, verifier.as_bytes());
        let key = hmac::sign(&key, &input);
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, key.as_ref()).unwrap();
        Self {
            key: aead::LessSafeKey::new(key),
            sequence: 0,
        }
    }

    fn nonce(&mut self) -> aead::Nonce {
        let bytes = u128::from(self.sequence).to_be_bytes();
        self.sequence += 1;
        aead::Nonce::assume_unique_for_key(bytes[4..].try_into().unwrap())
    }

    fn encode(&mut self, message: impl Message) -> RelayPacket {
        let mut sealed = message.encode_to_vec();
        let nonce = self.nonce();
        self.key
            .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut sealed)
            .unwrap();
        RelayPacket {
            sealed,
            ..Default::default()
        }
    }

    fn decode<T: Message + Default>(&mut self, mut packet: RelayPacket) -> T {
        let nonce = self.nonce();
        let bytes = self
            .key
            .open_in_place(nonce, aead::Aad::empty(), &mut packet.sealed)
            .unwrap();
        T::decode(&*bytes).unwrap()
    }
}

struct Link {
    tx: mpsc::Sender<RelayPacket>,
    rx: Streaming<RelayPacket>,
    dsp: Endpoint,
    platform: Endpoint,
}
impl Link {
    async fn send(&mut self, msg: impl Message) {
        self.tx.send(self.dsp.encode(msg)).await.unwrap();
    }

    async fn read<T: Message + Default>(&mut self) -> T {
        let packet = timeout(WAIT, self.rx.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            packet.device_id.is_empty() && packet.nonce.is_empty() && packet.tunnel_id.is_empty()
        );
        self.platform.decode(packet)
    }

    async fn ack(&mut self) {
        assert!(matches!(
            self.read::<PlatformMessage>().await.payload,
            Some(platform_message::Payload::HeartbeatAck(_))
        ));
    }

    async fn next_tunnel(&mut self) -> TunnelRequest {
        let Some(platform_message::Payload::OpenTunnel(open)) =
            self.read::<PlatformMessage>().await.payload
        else {
            panic!("应收到已认证的隧道通知")
        };
        open
    }

    async fn ready(&mut self) {
        assert!(matches!(
            self.read::<TunnelFrame>().await.payload,
            Some(tunnel_frame::Payload::Ready(_))
        ));
    }
}

async fn start(
    f: &mut Fixture,
    user: &str,
    id: &str,
) -> Result<(mpsc::Sender<RelayPacket>, Streaming<RelayPacket>), Status> {
    let (tx, rx) = mpsc::channel(8);
    tx.send(RelayPacket {
        device_id: id.into(),
        nonce: D.to_vec(),
        ..Default::default()
    })
    .await
    .unwrap();
    let stream = f
        .field
        .connect_relay(request(ReceiverStream::new(rx), user))
        .await?;
    Ok((tx, stream.into_inner()))
}

struct Session {
    control: Link,
    p: Vec<u8>,
}
impl Session {
    async fn begin(f: &mut Fixture, user: &str) -> Self {
        let (tx, mut rx) = start(f, user, "field").await.unwrap();
        let packet = timeout(WAIT, rx.message()).await.unwrap().unwrap().unwrap();
        assert_eq!(packet.device_id, "field");
        assert_eq!(packet.nonce.len(), 32);
        assert!(packet.tunnel_id.is_empty());
        let p = packet.nonce.clone();
        let mut platform = Endpoint::new(&f.token, &p, "", "platform");
        let Some(platform_message::Payload::Welcome(welcome)) =
            platform.decode::<PlatformMessage>(packet).payload
        else {
            panic!("中继握手必须先返回 Welcome")
        };
        assert!(!welcome.connection_id.is_empty());
        assert_eq!(welcome.heartbeat_interval_seconds, 5);
        Self {
            control: Link {
                tx,
                rx,
                dsp: Endpoint::new(&f.token, &p, "", "dsp"),
                platform,
            },
            p,
        }
    }

    async fn online(f: &mut Fixture, user: &str) -> Self {
        let mut s = Self::begin(f, user).await;
        s.control.send(hello()).await;
        s.control.ack().await;
        s
    }

    async fn attach(
        &self,
        f: &mut Fixture,
        ticket: &TunnelRequest,
        user: &str,
    ) -> Result<Link, Status> {
        let (tx, rx) = mpsc::channel(8);
        let mut dsp = Endpoint::new(&f.token, &self.p, &ticket.tunnel_id, "dsp");
        let mut packet = dsp.encode(frame(tunnel_frame::Payload::Attach(TunnelAttach {
            tunnel_id: ticket.tunnel_id.clone(),
            attach_token: ticket.attach_token.clone(),
        })));
        packet.device_id = "field".into();
        packet.nonce = self.p.clone();
        packet.tunnel_id = ticket.tunnel_id.clone();
        tx.send(packet).await.unwrap();
        let out = f
            .field
            .attach_relay(request(ReceiverStream::new(rx), user))
            .await?;
        Ok(Link {
            tx,
            rx: out.into_inner(),
            dsp,
            platform: Endpoint::new(&f.token, &self.p, &ticket.tunnel_id, "platform"),
        })
    }

    async fn assert_denied(&self, f: &mut Fixture, ticket: &TunnelRequest, user: &str) {
        let Err(error) = self.attach(f, ticket, user).await else {
            panic!("错误会话或失效票据不得附着")
        };
        assert_eq!(error.code(), Code::PermissionDenied);
    }
}

fn hello() -> DeviceMessage {
    DeviceMessage {
        payload: Some(device_message::Payload::Hello(DeviceHello {
            device_id: "field".into(),
            agent_version: "dsp-test".into(),
            services: vec![
                "ModuleManager".into(),
                "ssh".into(),
                "vertical-security".into(),
            ],
        })),
    }
}

async fn listed(f: &mut Fixture) -> Device {
    let mut devices = f
        .upper
        .list_devices(request(ListDevicesRequest {}, &f.user))
        .await
        .unwrap()
        .into_inner()
        .devices;
    assert_eq!(devices.len(), 1);
    devices.pop().unwrap()
}

async fn login_field(f: &Fixture) -> String {
    f.auth
        .login("onsite", "onsite-password-123")
        .await
        .unwrap()
        .access_token
}

fn grant(id: &str, allow_grpc: bool, allow_ssh: bool) -> Grant {
    Grant {
        account_id: id.into(),
        allow_grpc,
        allow_ssh,
    }
}

async fn grant_field(f: &mut Fixture, field_ssh: bool, office_ssh: bool) -> (String, String) {
    let account = f
        .accounts
        .create(NewAccount {
            role: "operator".into(),
            username: "onsite".into(),
            password: "onsite-password-123".into(),
            display_name: "现场人员".into(),
        })
        .await
        .unwrap();
    let user = login_field(f).await;
    f.store
        .set_grants(
            "field",
            vec![
                grant(&account.id, true, field_ssh),
                grant(&f.account, true, office_ssh),
            ],
        )
        .await
        .unwrap();
    (user, account.id)
}

async fn office_ready(office: &mut Streaming<TunnelFrame>) {
    let ready = timeout(WAIT, office.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        ready.payload,
        Some(tunnel_frame::Payload::Ready(_))
    ));
}

// 现场与办公室各自登录。中继未验证时不占在线名额，配对后按原接口双向传输和半关闭。
#[tokio::test]
async fn relay_round_trip_binds_account_ticket_nonce_and_dsp() {
    let mut f = Fixture::start().await;
    let (user, _) = grant_field(&mut f, true, true).await;
    let other = login_field(&f).await;
    let mut s = Session::begin(&mut f, &user).await;
    assert!(!listed(&mut f).await.online);
    s.control.send(hello()).await;
    s.control.ack().await;
    let device = listed(&mut f).await;
    assert!(device.online && device.via_relay && device.allow_ssh);
    assert_eq!(device.agent_version, "dsp-test");
    let (tx, mut office) = f.open().await;
    let ticket = s.control.next_tunnel().await;
    // 即使持有设备令牌，原通道接口也不得用中继的有效票据附着。
    let (direct, stream) = mpsc::channel(1);
    direct
        .send(frame(tunnel_frame::Payload::Attach(TunnelAttach {
            tunnel_id: ticket.tunnel_id.clone(),
            attach_token: ticket.attach_token.clone(),
        })))
        .await
        .unwrap();
    let denied = f
        .device
        .attach_tunnel(request(ReceiverStream::new(stream), &f.token))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    s.assert_denied(&mut f, &ticket, &other).await;
    s.p[0] ^= 1;
    s.assert_denied(&mut f, &ticket, &user).await;
    s.p[0] ^= 1;
    let mut dsp = s.attach(&mut f, &ticket, &user).await.unwrap();
    office_ready(&mut office).await;
    dsp.ready().await;
    s.assert_denied(&mut f, &ticket, &user).await;
    let data = frame(tunnel_frame::Payload::Data(vec![0x80; 65536]));
    tx.send(data.clone()).await.unwrap();
    assert_eq!(dsp.read::<TunnelFrame>().await, data);
    let half = frame(tunnel_frame::Payload::HalfClose(TunnelHalfClose {}));
    tx.send(half.clone()).await.unwrap();
    assert_eq!(dsp.read::<TunnelFrame>().await, half);
    let tail = frame(tunnel_frame::Payload::Data(vec![0, 1, 255]));
    dsp.send(tail.clone()).await;
    assert_eq!(office.message().await.unwrap(), Some(tail));
    dsp.send(half.clone()).await;
    assert_eq!(office.message().await.unwrap(), Some(half));
    s.control
        .send(DeviceMessage {
            payload: Some(device_message::Payload::Heartbeat(DeviceHeartbeat {
                services: vec!["DataCenter".into(), "ModuleManager".into()],
            })),
        })
        .await;
    s.control.ack().await;
    assert_eq!(
        listed(&mut f).await.services,
        ["DataCenter", "ModuleManager"]
    );
    drop(s.control.tx);
    assert!(
        timeout(WAIT, s.control.rx.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let offline = listed(&mut f).await;
    assert!(!offline.online && !offline.via_relay);
}

// 原通道恢复时必须收回代理的活动流和待配对票据。迟到的清理不能删除原通道。
#[tokio::test]
async fn direct_preempts_authenticated_relay_without_replaying_pending_tunnels() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    let mut s = Session::online(&mut f, &user).await;
    assert_eq!(
        start(&mut f, &user, "field").await.unwrap_err().code(),
        Code::AlreadyExists
    );
    let (_tx, mut office) = f.open().await;
    let ticket = s.control.next_tunnel().await;
    let mut dsp = s.attach(&mut f, &ticket, &user).await.unwrap();
    office_ready(&mut office).await;
    dsp.ready().await;
    let (_pending_tx, mut pending) = f.open().await;
    let old_ticket = s.control.next_tunnel().await;
    let (direct_tx, mut direct) = f.online().await;
    assert!(
        timeout(WAIT, s.control.rx.message())
            .await
            .unwrap()
            .is_err()
    );
    assert!(timeout(WAIT, office.message()).await.unwrap().is_err());
    assert!(timeout(WAIT, pending.message()).await.unwrap().is_err());
    assert!(!matches!(
        timeout(WAIT, dsp.rx.message()).await.unwrap(),
        Ok(Some(_))
    ));
    s.assert_denied(&mut f, &old_ticket, &user).await;
    assert!(f.hub.0.lock().await.tunnels.is_empty());
    let current = listed(&mut f).await;
    assert!(current.online && !current.via_relay);
    assert_eq!(
        start(&mut f, &user, "field").await.unwrap_err().code(),
        Code::AlreadyExists
    );
    let (_tx, mut office) = f.open_service("ModuleManager").await;
    let (_device_tx, mut device, request) = f.attach(&mut direct).await;
    assert_eq!(request.service, "ModuleManager");
    office_ready(&mut office).await;
    assert!(device.message().await.unwrap().is_some());
    drop(direct_tx);
    assert!(
        timeout(WAIT, direct.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let _next = Session::online(&mut f, &user).await;
    assert!(listed(&mut f).await.via_relay);
}

// 两台电脑同时开始验证，仅一个 Hello 可生效。凭据轮换后即使账号仍有效也要下线。
#[tokio::test]
async fn registration_is_atomic_and_rotation_terminates_the_winner() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    let mut first = Session::begin(&mut f, &user).await;
    let mut other = Session::begin(&mut f, &user).await;
    assert_ne!(first.p, other.p);
    first.control.send(hello()).await;
    first.control.ack().await;
    other.control.send(hello()).await;
    assert_eq!(
        other.control.rx.message().await.unwrap_err().code(),
        Code::AlreadyExists
    );
    assert!(listed(&mut f).await.via_relay);
    f.store.rotate("field").await.unwrap();
    assert!(
        timeout(WAIT, first.control.rx.message())
            .await
            .unwrap()
            .is_err()
    );
    assert!(f.hub.snapshot("field").await.is_none());
}

// 只有维护权限的现场账号不能代接，未备案、未启用、设备凭据错误分别拒绝。
#[tokio::test]
async fn invalid_identity_or_field_authorization_never_registers() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    assert_eq!(
        start(&mut f, "bad", "field").await.unwrap_err().code(),
        Code::Unauthenticated
    );
    f.store
        .set_grants("field", vec![grant(&f.account, false, true)])
        .await
        .unwrap();
    assert_eq!(
        start(&mut f, &user, "field").await.unwrap_err().code(),
        Code::PermissionDenied
    );
    f.role("admin").await;
    assert_eq!(
        start(&mut f, &user, "unknown").await.unwrap_err().code(),
        Code::NotFound
    );
    let mut bad = Session::begin(&mut f, &user).await;
    bad.control.dsp = Endpoint::new("incorrect", &bad.p, "", "dsp");
    bad.control.send(hello()).await;
    assert_eq!(
        bad.control.rx.message().await.unwrap_err().code(),
        Code::PermissionDenied
    );
    assert!(f.hub.snapshot("field").await.is_none());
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
    assert_eq!(
        start(&mut f, &user, "field").await.unwrap_err().code(),
        Code::FailedPrecondition
    );
}

// 现场/办公室各自缺少维护权时均不可借另一端打开维护通道；撤销现场授权须关闭活动流。
#[tokio::test]
async fn both_accounts_must_remain_authorized() {
    for (field_ssh, office_ssh) in [(false, true), (true, false)] {
        let mut f = Fixture::start().await;
        let (user, _) = grant_field(&mut f, field_ssh, office_ssh).await;
        let mut s = Session::online(&mut f, &user).await;
        let device = listed(&mut f).await;
        assert!(device.via_relay && device.allow_grpc && !device.allow_ssh);
        assert_eq!(device.services, ["ModuleManager"]);
        for name in ["ssh", "vertical-security"] {
            let (tx, rx) = mpsc::channel(1);
            tx.send(frame(tunnel_frame::Payload::Open(TunnelOpen {
                device_id: "field".into(),
                service: name.into(),
            })))
            .await
            .unwrap();
            let denied = f
                .upper
                .open_tunnel(request(ReceiverStream::new(rx), &f.user))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), Code::PermissionDenied);
        }
        let (_tx, mut office) = f.open_service("ModuleManager").await;
        let ticket = s.control.next_tunnel().await;
        let mut dsp = s.attach(&mut f, &ticket, &user).await.unwrap();
        office_ready(&mut office).await;
        dsp.ready().await;
        if field_ssh {
            f.auth.logout(&user).await.unwrap();
        } else {
            f.store
                .set_grants("field", vec![grant(&f.account, true, true)])
                .await
                .unwrap();
        }
        assert!(
            timeout(WAIT, s.control.rx.message())
                .await
                .unwrap()
                .is_err()
        );
        assert!(timeout(WAIT, office.message()).await.unwrap().is_err());
        assert!(!listed(&mut f).await.online);
    }
}

// 重放上次有效心跳必须中断控制流，不能靠重发旧包保持在线。
#[tokio::test]
async fn replayed_heartbeat_cannot_extend_relay_lifetime() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    let mut s = Session::online(&mut f, &user).await;
    let beat = s.control.dsp.encode(DeviceMessage {
        payload: Some(device_message::Payload::Heartbeat(DeviceHeartbeat {
            services: vec!["ModuleManager".into()],
        })),
    });
    s.control.tx.send(beat.clone()).await.unwrap();
    s.control.ack().await;
    s.control.tx.send(beat).await.unwrap();
    assert_eq!(
        s.control.rx.message().await.unwrap_err().code(),
        Code::PermissionDenied
    );
    assert!(f.hub.snapshot("field").await.is_none());
}

// 撤销现场维护权限只断维护流。办公室退出后仍有现场控制连接，不能继续操作模块。
#[tokio::test]
async fn revoking_one_side_closes_only_the_affected_streams() {
    let mut f = Fixture::start().await;
    let (user, field_id) = grant_field(&mut f, true, true).await;
    let mut s = Session::online(&mut f, &user).await;
    let (_ssh_tx, mut ssh) = f.open_service("vertical-security").await;
    let ticket = s.control.next_tunnel().await;
    let mut maintenance = s.attach(&mut f, &ticket, &user).await.unwrap();
    office_ready(&mut ssh).await;
    maintenance.ready().await;
    let (tx, mut module) = f.open_service("ModuleManager").await;
    let ticket = s.control.next_tunnel().await;
    let mut manager = s.attach(&mut f, &ticket, &user).await.unwrap();
    office_ready(&mut module).await;
    manager.ready().await;
    let grants = vec![grant(&field_id, true, false), grant(&f.account, true, true)];
    f.store.set_grants("field", grants).await.unwrap();
    let status = timeout(WAIT, ssh.message()).await.unwrap().unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert!(!listed(&mut f).await.allow_ssh);
    let data = frame(tunnel_frame::Payload::Data(vec![0, 255]));
    tx.send(data.clone()).await.unwrap();
    assert_eq!(manager.read::<TunnelFrame>().await, data);
    f.auth.logout(&f.user).await.unwrap();
    let status = timeout(WAIT, module.message()).await.unwrap().unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert!(f.hub.snapshot("field").await.is_some());
}

// 握手等待期间令牌被轮换，原本正确的设备证明也不得登记。
#[tokio::test]
async fn revalidate_after_challenge_before_publishing_online() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    let mut s = Session::begin(&mut f, &user).await;
    f.store.rotate("field").await.unwrap();
    s.control.send(hello()).await;
    let error = timeout(WAIT, s.control.rx.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    assert!(!listed(&mut f).await.online);
}

// 中继数据包认证失败仅终止该隧道，活动控制连接仍能正常响应心跳。
#[tokio::test]
async fn tampered_tunnel_does_not_forward_bytes_or_terminate_control() {
    let mut f = Fixture::start().await;
    let user = f.user.clone();
    let mut s = Session::online(&mut f, &user).await;
    let (_tx, mut office) = f.open_service("ModuleManager").await;
    let ticket = s.control.next_tunnel().await;
    let mut dsp = s.attach(&mut f, &ticket, &user).await.unwrap();
    office_ready(&mut office).await;
    dsp.ready().await;
    let mut data = dsp
        .dsp
        .encode(frame(tunnel_frame::Payload::Data(vec![1, 2])));
    data.sealed[0] ^= 1;
    dsp.tx.send(data).await.unwrap();
    let error = timeout(WAIT, office.message()).await.unwrap().unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    s.control
        .send(DeviceMessage {
            payload: Some(device_message::Payload::Heartbeat(DeviceHeartbeat {
                services: vec!["ModuleManager".into()],
            })),
        })
        .await;
    s.control.ack().await;
}
