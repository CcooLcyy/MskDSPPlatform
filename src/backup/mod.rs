//! 平台端设备配置备份。业务模块仍由下位机独立负责快照生成、预演和应用。
use crate::client_auth::ClientAuth;
use crate::remote::grpc as auth;
use crate::remote::proto::backup_service_server::BackupServiceServer;
use crate::remote::store::DeviceStore;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::{Request, Status};
use vault::Vault;
use zeroize::Zeroizing;

pub(crate) mod credentials;
mod crypto;
mod db;
mod grpc;
mod restore;
mod vault;
mod vertical;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HEADER: usize = 4096;
const MAX_FRAME: usize = 256 * 1024;
const IDLE: Duration = Duration::from_secs(30);
const TOTAL: Duration = Duration::from_secs(600);

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Credential {
    token: Zeroizing<String>,
    direct: bool,
}

impl Credential {
    fn read<T>(request: &Request<T>, allow_direct: bool) -> Result<Self, Status> {
        let modes = request.metadata().get_all("x-mskdsp-backup-mode");
        let mut values = modes.iter();
        let direct = match (values.next(), values.next()) {
            (None, None) => false,
            (Some(mode), None) if mode.as_bytes() == b"direct" => true,
            _ => return Err(Status::invalid_argument("配置备份认证通道无效")),
        };
        if direct && !allow_direct {
            return Err(Status::permission_denied("只有上位机账号可执行此操作"));
        }
        let token = auth::bearer(request).map_err(Status::unauthenticated)?;
        Ok(Self {
            token: Zeroizing::new(token),
            direct,
        })
    }
}

struct Actor {
    id: String,
    session: Zeroizing<String>,
    admin: bool,
    direct: bool,
}

impl Actor {
    fn matches(&self, digest: &str) -> bool {
        bool::from(self.session.as_bytes().ct_eq(digest.as_bytes()))
    }
}

#[derive(Clone)]
pub(crate) struct Backup {
    devices: DeviceStore,
    clients: ClientAuth,
    vault: Option<Arc<Vault>>,
    slots: Arc<Semaphore>,
    previews: Arc<Mutex<HashMap<String, restore::Pending>>>,
}

impl Backup {
    pub(crate) async fn open(
        root: &Path,
        managed: Option<PathBuf>,
        devices: DeviceStore,
        clients: ClientAuth,
    ) -> Self {
        let root = root.to_owned();
        let result = db::run(&devices, move |db| {
            db::initialize(db, &root, managed.as_deref())
        })
        .await;
        let vault = match result {
            Ok(vault) => Some(Arc::new(vault)),
            Err(status) => {
                let reason = status.message();
                tracing::error!(reason, "配置备份初始化失败，其他服务继续运行");
                None
            }
        };
        Self {
            devices,
            clients,
            vault,
            slots: Arc::new(Semaphore::new(2)),
            previews: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn server(self) -> BackupServiceServer<Self> {
        BackupServiceServer::new(self).max_decoding_message_size(MAX_FRAME + MAX_HEADER + 64)
    }

    fn vault(&self) -> Result<Arc<Vault>, Status> {
        self.vault
            .clone()
            .ok_or_else(|| Status::unavailable("配置备份存储未就绪"))
    }

    fn slot(&self) -> Result<OwnedSemaphorePermit, Status> {
        self.slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("配置备份繁忙，请稍后重试"))
    }

    async fn actor(&self, credential: &Credential) -> Result<Actor, Status> {
        self.vault()?;
        let token = &credential.token;
        let (id, admin) = if credential.direct {
            let device = self.devices.authenticate(token).await;
            let device = device.map_err(auth::storage)?;
            (device.device_id, false)
        } else {
            let user = self.clients.authenticate(token).await;
            let user = user.map_err(auth::client)?;
            (user.account.id, user.account.role == "admin")
        };
        Ok(Actor {
            id,
            session: Zeroizing::new(crypto::digest(token.as_bytes())),
            admin,
            direct: credential.direct,
        })
    }
}
