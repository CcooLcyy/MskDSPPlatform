//! 运行期设备连接及一次性隧道票据；所有数据会话随控制连接结束。
use super::{
    field::FieldSession,
    proto::{PlatformMessage, TunnelFrame},
};
use std::{collections::HashMap, pin::Pin, sync::Arc, time::Instant};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic::Status;
use zeroize::Zeroizing;

pub type FrameSender = mpsc::Sender<Result<TunnelFrame, Status>>;
pub(super) const MAX_DEVICES: usize = 10_000;
pub(super) type Incoming<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

pub(super) enum PeerAuth {
    Device(Zeroizing<String>),
    Relay(Arc<FieldSession>),
}
impl PeerAuth {
    pub(super) fn accepts(&self, live: &LiveDevice) -> bool {
        match (self, &live.field) {
            (Self::Device(_), None) => true,
            (Self::Relay(session), Some(current)) => Arc::ptr_eq(session, current),
            _ => false,
        }
    }
}
pub struct Peer {
    pub(super) inbound: Incoming<TunnelFrame>,
    pub outbound: FrameSender,
    pub(super) auth: PeerAuth,
}
#[derive(Clone)]
pub struct LiveDevice {
    pub connection_id: String,
    pub services: Vec<String>,
    pub agent_version: String,
    pub outbound: mpsc::Sender<Result<PlatformMessage, Status>>,
    pub cancel: CancellationToken,
    pub(super) field: Option<Arc<FieldSession>>,
}
impl LiveDevice {
    pub(super) fn allow_maintenance(&self) -> bool {
        self.field.as_ref().is_none_or(|field| field.allow_ssh())
    }
}
pub struct Pending {
    pub device_id: String,
    pub connection_id: String,
    pub service: String,
    pub ticket: String,
    pub created: Instant,
    pub attach: Option<oneshot::Sender<Result<Peer, Status>>>,
}
#[derive(Default)]
pub struct Registry {
    pub devices: HashMap<String, LiveDevice>,
    pub tunnels: HashMap<String, Pending>,
}
impl Registry {
    fn evict(&mut self, id: &str) {
        if let Some(old) = self.devices.remove(id) {
            old.cancel.cancel();
            self.tunnels
                .retain(|_, pending| pending.connection_id != old.connection_id);
        }
    }
}
#[derive(Clone, Default)]
pub struct Hub(pub Arc<Mutex<Registry>>);
impl Hub {
    // 只在身份验证完成后调用。同一把锁覆盖优先级判定、旧票据作废和新连接登记。
    pub(super) async fn register(
        &self,
        id: &str,
        live: LiveDevice,
        confirmation: PlatformMessage,
    ) -> Result<(), Status> {
        let mut registry = self.0.lock().await;
        if let Some(old) = registry.devices.get(id) {
            if live.field.is_some() || old.field.is_none() {
                return Err(Status::already_exists("设备已经在线"));
            }
        } else if registry.devices.len() >= MAX_DEVICES {
            return Err(Status::resource_exhausted("在线设备数已达上限"));
        }
        // 原通道的 Welcome 和中继的登记确认都必须排在此连接的第一条隧道通知前。
        live.outbound
            .try_send(Ok(confirmation))
            .map_err(|_| Status::cancelled("设备接入申请已取消"))?;
        if registry.devices.contains_key(id) {
            tracing::info!(device_id = id, "原远程连接已恢复，结束现场中继");
            registry.evict(id);
        }
        registry.devices.insert(id.to_owned(), live);
        Ok(())
    }

    pub async fn snapshot(&self, id: &str) -> Option<LiveDevice> {
        self.0.lock().await.devices.get(id).cloned()
    }
    pub async fn disconnect(&self, id: &str) {
        self.0.lock().await.evict(id);
    }
    pub async fn remove_device(&self, id: &str, connection: &str) {
        let mut registry = self.0.lock().await;
        if registry
            .devices
            .get(id)
            .is_some_and(|d| d.connection_id == connection)
        {
            registry.evict(id);
        }
    }
    pub async fn failure(&self, id: &str, connection: &str, tunnel: &str) {
        let mut registry = self.0.lock().await;
        if let Some(pending) = registry.tunnels.get_mut(tunnel) {
            if pending.device_id == id && pending.connection_id == connection {
                if let Some(sender) = pending.attach.take() {
                    let _ = sender.send(Err(Status::unavailable("下位机无法连接指定本机服务")));
                }
            }
        }
    }
}
