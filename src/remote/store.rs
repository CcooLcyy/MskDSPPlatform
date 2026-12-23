//! 设备身份及账号授权持久化；高熵设备令牌仅保存 SHA256 摘要。
use super::region::validate_region;
pub use super::region::{DeviceRegion, RegionUpdate};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

mod nameplate;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Invalid(String),
    #[error("设备不存在")]
    NotFound,
    #[error("设备标识已存在")]
    Conflict,
    #[error("设备铭牌编号已登记，不能重复使用")]
    SerialConflict,
    #[error("该设备已有配置备份，请先补录设备编号并保存，再删除设备")]
    BackupRegistrationRequired,
    #[error("设备凭据或访问授权无效")]
    Denied,
    #[error("设备存储暂不可用")]
    Storage,
}
#[derive(Clone, Debug, Serialize)]
pub struct DeviceRecord {
    pub device_id: String,
    pub device_sn: String,
    pub display_name: String,
    pub enabled: bool,
    pub created_at: i64,
    pub region: Option<DeviceRegion>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewDevice {
    #[serde(default = "new_device_id")]
    pub device_id: String,
    #[serde(default)]
    pub device_sn: String,
    pub display_name: String,
    pub region: Option<DeviceRegion>,
}
pub struct DeviceUpdate {
    pub device_sn: Option<String>,
    pub display_name: String,
    pub enabled: bool,
    pub region: RegionUpdate,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub account_id: String,
    pub allow_grpc: bool,
    pub allow_ssh: bool,
}
#[derive(Serialize)]
pub struct CreatedDevice {
    #[serde(flatten)]
    pub device: DeviceRecord,
    pub token: String,
}
#[derive(Clone)]
pub struct DeviceStore(Arc<Mutex<Connection>>);
fn storage(error: impl std::fmt::Display) -> StoreError {
    tracing::error!(error=%error,"设备存储操作失败");
    StoreError::Storage
}
/// SSH 和固定纵密服务共用维护授权，模块权限不能放行维护连接。
pub fn uses_ssh_permission(service: &str) -> bool {
    matches!(service, "ssh" | "vertical-security")
}

pub fn valid_service(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'_' | b'-' | b'.'))
}
fn name(value: &str) -> Result<String, StoreError> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(StoreError::Invalid(
            "设备名称必须为 1～128 字节且无控制字符".into(),
        ));
    }
    Ok(value.to_owned())
}
fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
// 省略标识时由平台分配，与可修改的展示名称保持独立。
pub(super) fn new_device_id() -> String {
    format!("device-{}", Uuid::new_v4().simple())
}
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DeviceRecord> {
    let region = match r.get::<_, Option<String>>(4)? {
        Some(province) => Some(DeviceRegion {
            province,
            city: r.get(5)?,
            district: r.get(6)?,
        }),
        None => None,
    };
    Ok(DeviceRecord {
        device_id: r.get(0)?,
        device_sn: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        display_name: r.get(1)?,
        enabled: r.get(2)?,
        created_at: r.get(3)?,
        region,
    })
}
fn get(db: &Connection, id: &str) -> Result<DeviceRecord, StoreError> {
    db.query_row(
        "SELECT d.id,d.display_name,d.enabled,d.created_at,r.province,r.city,r.district,n.device_sn
         FROM devices d LEFT JOIN device_regions r ON r.device_id=d.id
         LEFT JOIN device_nameplates n ON n.device_id=d.id WHERE d.id=?1",
        [id],
        row,
    )
    .optional()
    .map_err(storage)?
    .ok_or(StoreError::NotFound)
}
fn write_region(
    db: &Connection,
    id: &str,
    region: Option<&DeviceRegion>,
) -> Result<(), StoreError> {
    match region {
        Some(region) => db.execute(
            "INSERT INTO device_regions(device_id,province,city,district) VALUES(?1,?2,?3,?4)
             ON CONFLICT(device_id) DO UPDATE
             SET province=excluded.province,city=excluded.city,district=excluded.district",
            params![id, region.province, region.city, region.district],
        ),
        None => db.execute("DELETE FROM device_regions WHERE device_id=?1", [id]),
    }
    .map_err(storage)?;
    Ok(())
}
fn validate_grants(grants: &[Grant]) -> Result<(), StoreError> {
    let mut ids = HashSet::new();
    if grants.len() > 1024
        || grants.iter().any(|g| {
            g.account_id.is_empty() || g.account_id.len() > 128 || !ids.insert(g.account_id.clone())
        })
    {
        return Err(StoreError::Invalid(
            "授权账号无效、重复或超过 1024 个".into(),
        ));
    }
    Ok(())
}
impl DeviceStore {
    pub async fn open(path: PathBuf) -> Result<Self, StoreError> {
        tokio::task::spawn_blocking(move || {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
                Ok(_) => return Err(StoreError::Storage),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(storage(e)),
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(storage)?;
            }
            let mut db = Connection::open(path).map_err(storage)?;
            db.busy_timeout(Duration::from_secs(5)).map_err(storage)?;
            let check: String = db
                .query_row("PRAGMA quick_check", [], |r| r.get(0))
                .map_err(storage)?;
            if check != "ok" {
                return Err(StoreError::Storage);
            }
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let version: i64 = tx
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(storage)?;
            let pending_grant_count = match version {
                0 => {
                    let count: i64 = tx
                        .query_row(
                            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(storage)?;
                    if count != 0 {
                        return Err(StoreError::Storage);
                    }
                    tx.execute_batch(
                        "CREATE TABLE devices(id TEXT PRIMARY KEY NOT NULL,display_name TEXT NOT NULL,enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),token_hash TEXT NOT NULL UNIQUE,created_at INTEGER NOT NULL);
                         CREATE TABLE grants(device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,account_id TEXT NOT NULL,allow_grpc INTEGER NOT NULL CHECK(allow_grpc IN (0,1)),allow_ssh INTEGER NOT NULL CHECK(allow_ssh IN (0,1)),confirmed INTEGER NOT NULL CHECK(confirmed IN (0,1)),PRIMARY KEY(device_id,account_id));
                         PRAGMA user_version=2;",
                    )
                    .map_err(storage)?;
                    None
                }
                1 => {
                    // 先校验旧表，失败时事务回滚，不能留下部分升级。
                    tx.prepare("SELECT id,display_name,enabled,token_hash,created_at FROM devices LIMIT 0").map_err(storage)?;
                    tx.prepare("SELECT device_id,account_id,allow_grpc,allow_ssh FROM grants LIMIT 0").map_err(storage)?;
                    let pending: i64 = tx
                        .query_row("SELECT count(*) FROM grants", [], |r| r.get(0))
                        .map_err(storage)?;
                    // 旧记录没有分配来源，保留待确认，不直接沿用历史默认授权。
                    tx.execute_batch(
                        "ALTER TABLE grants ADD COLUMN confirmed INTEGER NOT NULL DEFAULT 0 CHECK(confirmed IN (0,1));
                         PRAGMA user_version=2;",
                    )
                    .map_err(storage)?;
                    Some(pending)
                }
                2 => None,
                _ => return Err(StoreError::Storage),
            };
            tx.prepare("SELECT id,display_name,enabled,token_hash,created_at FROM devices LIMIT 0").map_err(storage)?;
            tx.prepare("SELECT device_id,account_id,allow_grpc,allow_ssh,confirmed FROM grants LIMIT 0").map_err(storage)?;
            // 地区是独立扩展表，旧版本程序回滚后仍可读写版本二数据库。
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS device_regions(
                    device_id TEXT PRIMARY KEY NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
                    province TEXT NOT NULL,
                    city TEXT NOT NULL,
                    district TEXT
                );",
            )
            .map_err(storage)?;
            tx.prepare("SELECT device_id,province,city,district FROM device_regions LIMIT 0")
                .map_err(storage)?;
            nameplate::initialize(&tx)?;
            tx.commit().map_err(storage)?;
            if let Some(pending) = pending_grant_count {
                tracing::warn!(pending_grant_count=pending,"设备授权已升级，历史授权已保留待管理员重新确认");
            }
            db.pragma_update(None, "foreign_keys", "ON").map_err(storage)?;
            db.pragma_update(None, "journal_mode", "WAL").map_err(storage)?;
            Ok(Self(Arc::new(Mutex::new(db))))
        })
        .await
        .map_err(storage)?
    }
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = db.lock().map_err(storage)?;
            op(&mut db)
        })
        .await
        .map_err(storage)?
    }
    pub async fn create(
        &self,
        input: NewDevice,
        grants: Vec<Grant>,
        actor: &str,
    ) -> Result<CreatedDevice, StoreError> {
        validate_grants(&grants)?;
        if !valid_service(&input.device_id) {
            return Err(StoreError::Invalid(
                "设备标识只允许 1～128 位字母、数字、点、横线或下划线".into(),
            ));
        }
        if let Some(region) = &input.region {
            validate_region(region)?;
        }
        let display = name(&input.display_name)?;
        let sn = nameplate::normalize(&input.device_sn)?;
        let id = input.device_id;
        let actor = actor.to_owned();
        let token = token();
        let hashed = digest(&token);
        self.run(move |db| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let count: i64 = tx
                .query_row("SELECT count(*) FROM devices", [], |r| r.get(0))
                .map_err(storage)?;
            if count >= 10_000 {
                return Err(StoreError::Invalid("设备数量已达到上限".into()));
            }
            let reserved: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM devices WHERE id=?1)
                         OR EXISTS(SELECT 1 FROM device_nameplates WHERE device_id=?1)
                         OR EXISTS(SELECT 1 FROM device_backup_ids WHERE device_id=?1)",
                    [&id],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if reserved {
                return Err(StoreError::Conflict);
            }
            let created_at = chrono::Utc::now().timestamp_millis();
            tx.execute(
                "INSERT INTO devices(id,display_name,enabled,token_hash,created_at)
                 VALUES(?1,?2,1,?3,?4)",
                params![id, display, hashed, created_at],
            )
            .map_err(storage)?;
            nameplate::write(&tx, &id, "", &sn, &actor)?;
            if let Some(region) = &input.region {
                write_region(&tx, &id, Some(region))?;
            }
            for grant in grants {
                tx.execute(
                    "INSERT INTO grants(device_id,account_id,allow_grpc,allow_ssh,confirmed)
                     VALUES(?1,?2,?3,?4,1)",
                    params![id, grant.account_id, grant.allow_grpc, grant.allow_ssh],
                )
                .map_err(storage)?;
            }
            let device = get(&tx, &id)?;
            tx.commit().map_err(storage)?;
            tracing::info!(actor=%actor,device_id=%device.device_id,"已创建设备身份并登记铭牌");
            Ok(CreatedDevice { device, token })
        })
        .await
    }
    pub async fn get(&self, id: &str) -> Result<DeviceRecord, StoreError> {
        let id = id.to_owned();
        self.run(move |db| get(db, &id)).await
    }
    pub async fn list(&self) -> Result<Vec<DeviceRecord>, StoreError> {
        self.run(|db| {
            let mut query = db
                .prepare(
                    "SELECT d.id,d.display_name,d.enabled,d.created_at,r.province,r.city,r.district,n.device_sn
                     FROM devices d LEFT JOIN device_regions r ON r.device_id=d.id
                     LEFT JOIN device_nameplates n ON n.device_id=d.id
                     ORDER BY d.created_at DESC,d.id",
                )
                .map_err(storage)?;
            query
                .query_map([], row)
                .map_err(storage)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(storage)
        })
        .await
    }
    pub async fn update(
        &self,
        id: &str,
        input: DeviceUpdate,
        actor: &str,
    ) -> Result<DeviceRecord, StoreError> {
        self.update_with_grants(id, input, None, actor).await
    }
    /// 设备信息、铭牌及其审计、地区和授权替换在同一事务提交。
    pub async fn update_with_grants(
        &self,
        id: &str,
        input: DeviceUpdate,
        grants: Option<Vec<Grant>>,
        actor: &str,
    ) -> Result<DeviceRecord, StoreError> {
        if let Some(grants) = &grants {
            validate_grants(grants)?;
        }
        if let RegionUpdate::Set(Some(region)) = &input.region {
            validate_region(region)?;
        }
        let id = id.to_owned();
        let display = name(&input.display_name)?;
        let sn = input
            .device_sn
            .as_deref()
            .map(nameplate::normalize)
            .transpose()?;
        let actor = actor.to_owned();
        self.run(move |db| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let previous = get(&tx, &id)?;
            tx.execute(
                "UPDATE devices SET display_name=?1,enabled=?2 WHERE id=?3",
                params![display, input.enabled, id],
            )
            .map_err(storage)?;
            if let Some(sn) = sn {
                nameplate::write(&tx, &id, &previous.device_sn, &sn, &actor)?;
            }
            if let RegionUpdate::Set(region) = &input.region {
                write_region(&tx, &id, region.as_ref())?;
            }
            if let Some(grants) = grants {
                tx.execute("DELETE FROM grants WHERE device_id=?1", [&id])
                    .map_err(storage)?;
                for grant in grants {
                    tx.execute(
                        "INSERT INTO grants(device_id,account_id,allow_grpc,allow_ssh,confirmed)VALUES(?1,?2,?3,?4,1)",
                        params![id, grant.account_id, grant.allow_grpc, grant.allow_ssh],
                    )
                    .map_err(storage)?;
                }
            }
            let device = get(&tx, &id)?;
            tx.commit().map_err(storage)?;
            if previous.device_sn != device.device_sn {
                tracing::info!(actor=%actor,device_id=%id,"管理员已更新设备铭牌登记");
            }
            Ok(device)
        })
        .await
    }
    pub async fn set_regions(
        &self,
        device_ids: Vec<String>,
        region: Option<DeviceRegion>,
    ) -> Result<(), StoreError> {
        let valid_ids = || {
            let mut ids = HashSet::new();
            device_ids
                .iter()
                .all(|id| valid_service(id) && ids.insert(id))
        };
        if device_ids.is_empty() || device_ids.len() > 1000 || !valid_ids() {
            return Err(StoreError::Invalid(
                "请选择 1～1000 台设备，设备标识必须有效且不重复".into(),
            ));
        }
        if let Some(region) = &region {
            validate_region(region)?;
        }
        self.run(move |db| {
            let tx = db.transaction().map_err(storage)?;
            for id in device_ids {
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM devices WHERE id=?1)",
                        [&id],
                        |r| r.get(0),
                    )
                    .map_err(storage)?;
                if !exists {
                    return Err(StoreError::NotFound);
                }
                write_region(&tx, &id, region.as_ref())?;
            }
            tx.commit().map_err(storage)
        })
        .await
    }
    pub async fn rotate(&self, id: &str) -> Result<CreatedDevice, StoreError> {
        let id = id.to_owned();
        let token = token();
        let hashed = digest(&token);
        self.run(move |db| {
            let device = get(db, &id)?;
            db.execute(
                "UPDATE devices SET token_hash=?1 WHERE id=?2",
                params![hashed, id],
            )
            .map_err(storage)?;
            Ok(CreatedDevice { device, token })
        })
        .await
    }
    pub async fn delete(&self, id: &str) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.run(move |db| {
            // 首次备份与删除必须串行，防止归档后再也无法补录恢复所需的铭牌。
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let needs_registration: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM devices d
                     JOIN device_backup_ids b ON b.device_id=d.id
                     LEFT JOIN device_nameplates n ON n.device_id=d.id
                     WHERE d.id=?1 AND n.device_id IS NULL)",
                    [&id],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if needs_registration {
                return Err(StoreError::BackupRegistrationRequired);
            }
            if tx
                .execute("DELETE FROM devices WHERE id=?1", [id])
                .map_err(storage)?
                == 0
            {
                return Err(StoreError::NotFound);
            }
            tx.commit().map_err(storage)
        })
        .await
    }
    pub async fn authenticate(&self, token: &str) -> Result<DeviceRecord, StoreError> {
        if token.len() != 64 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(StoreError::Denied);
        }
        let hashed = digest(token);
        self.run(move |db| {
            db.query_row(
                "SELECT d.id,d.display_name,d.enabled,d.created_at,r.province,r.city,r.district,n.device_sn
                 FROM devices d LEFT JOIN device_regions r ON r.device_id=d.id
                 LEFT JOIN device_nameplates n ON n.device_id=d.id
                 WHERE d.token_hash=?1 AND d.enabled=1",
                [hashed],
                row,
            )
            .optional()
            .map_err(storage)?
            .ok_or(StoreError::Denied)
        })
        .await
    }
    pub async fn grants(&self, id: &str) -> Result<Vec<Grant>, StoreError> {
        let id = id.to_owned();
        self.run(move|db|{get(db,&id)?;let mut q=db.prepare("SELECT account_id,allow_grpc,allow_ssh FROM grants WHERE device_id=?1 AND confirmed=1 ORDER BY account_id").map_err(storage)?;q.query_map([id],|r|Ok(Grant{account_id:r.get(0)?,allow_grpc:r.get(1)?,allow_ssh:r.get(2)?})).map_err(storage)?.collect::<Result<Vec<_>,_>>().map_err(storage)}).await
    }
    pub async fn set_grants(&self, id: &str, grants: Vec<Grant>) -> Result<(), StoreError> {
        validate_grants(&grants)?;
        let id = id.to_owned();
        self.run(move|db|{let tx=db.transaction().map_err(storage)?;get(&tx,&id)?;tx.execute("DELETE FROM grants WHERE device_id=?1",[&id]).map_err(storage)?;for grant in grants{tx.execute("INSERT INTO grants(device_id,account_id,allow_grpc,allow_ssh,confirmed)VALUES(?1,?2,?3,?4,1)",params![id,grant.account_id,grant.allow_grpc,grant.allow_ssh]).map_err(storage)?;}tx.commit().map_err(storage)?;Ok(())}).await
    }
    pub async fn for_account(
        &self,
        account: &str,
    ) -> Result<Vec<(DeviceRecord, Grant)>, StoreError> {
        let account = account.to_owned();
        self.run(move |db| {
            let mut query = db
                .prepare(
                    "SELECT d.id,d.display_name,d.enabled,d.created_at,r.province,r.city,r.district,
                            n.device_sn,g.allow_grpc,g.allow_ssh
                     FROM devices d JOIN grants g ON d.id=g.device_id
                     LEFT JOIN device_regions r ON r.device_id=d.id
                     LEFT JOIN device_nameplates n ON n.device_id=d.id
                     WHERE g.account_id=?1 AND g.confirmed=1 AND d.enabled=1
                       AND (g.allow_grpc=1 OR g.allow_ssh=1)
                     ORDER BY d.display_name,d.id",
                )
                .map_err(storage)?;
            query
                .query_map([&account], |r| {
                    Ok((
                        row(r)?,
                        Grant {
                            account_id: account.clone(),
                            allow_grpc: r.get(8)?,
                            allow_ssh: r.get(9)?,
                        },
                    ))
                })
                .map_err(storage)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(storage)
        })
        .await
    }
    pub async fn authorize(
        &self,
        id: &str,
        account: &str,
        service: &str,
    ) -> Result<(), StoreError> {
        let id = id.to_owned();
        let account = account.to_owned();
        let ssh = uses_ssh_permission(service);
        self.run(move|db|{let allowed:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM devices d JOIN grants g ON d.id=g.device_id WHERE d.id=?1 AND d.enabled=1 AND g.account_id=?2 AND g.confirmed=1 AND ((?3=1 AND g.allow_ssh=1) OR (?3=0 AND g.allow_grpc=1)))",params![id,account,ssh],|r|r.get(0)).map_err(storage)?;if allowed{Ok(())}else{Err(StoreError::Denied)}}).await
    }
}
