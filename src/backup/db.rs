//! 复用设备库连接和事务，同一条授权读取同时约束设备、登录账号和模块访问权。
use super::{
    Actor, Backup, hex,
    vault::{Staged, Vault},
};
use crate::remote::{
    proto::{
        BackupDevice, BackupDeviceList, BackupDeviceQuery, BackupList, BackupQuery, BackupRecord,
    },
    store::{DeviceStore, valid_service},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::path::Path;
use subtle::ConstantTimeEq;
use tonic::Status;
use zeroize::Zeroizing;

pub(super) struct Identity {
    pub(super) sn: String,
    pub(super) name: String,
    pub(super) verifier: Zeroizing<String>,
}

impl Identity {
    pub(super) fn render(&self, mut record: BackupRecord) -> BackupRecord {
        record.display_name.clone_from(&self.name);
        record.device_sn.clone_from(&self.sn);
        record
    }
}

fn unavailable(_: rusqlite::Error) -> Status {
    Status::unavailable("配置备份索引暂不可用")
}

pub(super) async fn run<T: Send + 'static>(
    devices: &DeviceStore,
    op: impl FnOnce(&mut Connection) -> Result<T, Status> + Send + 'static,
) -> Result<T, Status> {
    devices
        .run(move |db| Ok(op(db)))
        .await
        .map_err(crate::remote::grpc::storage)?
}

pub(super) fn initialize(
    db: &mut Connection,
    root: &Path,
    managed: Option<&Path>,
) -> Result<Vault, Status> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(unavailable)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS config_backup_key(
            id INTEGER PRIMARY KEY CHECK(id=1), verifier BLOB NOT NULL);
         CREATE TABLE IF NOT EXISTS config_backups(
            seq INTEGER PRIMARY KEY, snapshot_id TEXT NOT NULL UNIQUE,
            device_id TEXT NOT NULL, device_sn TEXT NOT NULL, display_name TEXT NOT NULL,
            sha256 TEXT NOT NULL, byte_count INTEGER NOT NULL, section_count INTEGER NOT NULL,
            schema_version INTEGER NOT NULL, created_at_ms INTEGER NOT NULL,
            via TEXT NOT NULL, actor TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS backups_by_device ON config_backups(device_id,seq DESC);",
    )
    .map_err(unavailable)?;
    // 旧密文的认证数据是原始 BackupRecord。新增字符串缺省为空，protobuf 跳过空值，
    // 升级后仍以相同字节验证旧版本，无需改写历史密文。
    for field in ["address_state", "device_state"] {
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('config_backups') WHERE name=?1)",
                [field],
                |row| row.get(0),
            )
            .map_err(unavailable)?;
        if !exists {
            tx.execute_batch(&format!(
                "ALTER TABLE config_backups ADD COLUMN {field} TEXT NOT NULL DEFAULT '';"
            ))
            .map_err(unavailable)?;
        }
    }
    super::credentials::initialize(&tx)?;
    let key_sql = "SELECT verifier FROM config_backup_key WHERE id=1";
    let expected: Option<Vec<u8>> = tx
        .query_row(key_sql, [], |r| r.get(0))
        .optional()
        .map_err(unavailable)?;
    let any_sql = "SELECT EXISTS(SELECT 1 FROM config_backups)
                          OR EXISTS(SELECT 1 FROM device_backup_ids)
                          OR EXISTS(SELECT 1 FROM vertical_credentials)
                          OR EXISTS(SELECT 1 FROM vertical_receipts)";
    let existing = tx.query_row(any_sql, [], |r| r.get::<_, bool>(0));
    let existing = existing.map_err(unavailable)?;
    if existing && (expected.is_none() || !root.join("backups").is_dir()) {
        return Err(Status::unavailable("请恢复配置备份的密钥记录和密文目录"));
    }
    let vault = Vault::open(root, managed, expected.as_deref())?;
    if expected.is_none() {
        tx.execute(
            "INSERT INTO config_backup_key(id,verifier) VALUES(1,?1)",
            [vault.verifier()],
        )
        .map_err(unavailable)?;
    }
    tx.commit().map_err(unavailable)?;
    Ok(vault)
}

fn denied() -> Status {
    Status::permission_denied("设备不可用或缺少模块访问权限")
}

pub(super) fn access(db: &Connection, actor: &Actor, id: &str) -> Result<Identity, Status> {
    if !valid_service(id) {
        return Err(Status::invalid_argument("设备标识无效"));
    }
    if actor.direct && actor.id != id {
        return Err(denied());
    }
    let identity = db
        .query_row(
            "SELECT COALESCE(n.device_sn,''),d.display_name,d.token_hash
             FROM devices d LEFT JOIN device_nameplates n ON n.device_id=d.id
             WHERE d.id=?1 AND d.enabled=1 AND (?2 OR EXISTS(
               SELECT 1 FROM grants g WHERE g.device_id=d.id AND g.account_id=?3
               AND g.confirmed=1 AND g.allow_grpc=1))",
            params![id, actor.admin || actor.direct, actor.id],
            |r| {
                Ok(Identity {
                    sn: r.get(0)?,
                    name: r.get(1)?,
                    verifier: Zeroizing::new(r.get(2)?),
                })
            },
        )
        .optional()
        .map_err(unavailable)?
        .ok_or_else(denied)?;
    if !hex(&identity.verifier, 64) || (actor.direct && !actor.matches(&identity.verifier)) {
        return Err(denied());
    }
    Ok(identity)
}

pub(super) fn source_sn(db: &Connection, actor: &Actor, id: &str) -> Result<String, Status> {
    if actor.admin {
        let archived = db
            .query_row(
                "SELECT COALESCE(n.device_sn,'') FROM device_backup_ids b
                 LEFT JOIN device_nameplates n ON n.device_id=b.device_id WHERE b.device_id=?1
                 AND NOT EXISTS(SELECT 1 FROM devices WHERE id=?1)",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(unavailable)?;
        if let Some(sn) = archived {
            return Ok(sn);
        }
    }
    Ok(access(db, actor, id)?.sn)
}

// 调用方已核对设备及模块权限。附加恢复还要求独立的维护授权，设备凭据不可代替账号。
pub(super) fn maintenance(db: &Connection, actor: &Actor, id: &str) -> Result<(), Status> {
    if !actor.direct && actor.admin {
        return Ok(());
    }
    let granted = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM grants WHERE device_id=?1 AND account_id=?2
             AND confirmed=1 AND allow_grpc=1 AND allow_ssh=1)",
            params![id, actor.id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(unavailable)?;
    if actor.direct || !granted {
        return Err(Status::permission_denied("附加恢复需要双方设备的维护权限"));
    }
    Ok(())
}

const COLUMNS: &str = "b.snapshot_id,b.device_id,b.device_sn,b.display_name,b.sha256,
    b.byte_count,b.section_count,b.schema_version,b.created_at_ms,b.via,
    b.address_state,b.device_state";

fn record(row: &Row<'_>) -> rusqlite::Result<BackupRecord> {
    Ok(BackupRecord {
        snapshot_id: row.get(0)?,
        device_id: row.get(1)?,
        device_sn: row.get(2)?,
        display_name: row.get(3)?,
        sha256: row.get(4)?,
        byte_count: row.get(5)?,
        section_count: row.get(6)?,
        schema_version: row.get(7)?,
        created_at_ms: row.get(8)?,
        via: row.get(9)?,
        retired: false,
        address_state: row.get(10)?,
        device_state: row.get(11)?,
    })
}

// 读取原始不可变的版本元数据供密文认证。补录、改名等展示转换仅在响应时进行。
pub(super) fn lookup(
    db: &Connection,
    id: &str,
    snapshot: Option<&str>,
) -> Result<Option<BackupRecord>, Status> {
    let sql = format!(
        "SELECT {COLUMNS} FROM config_backups b WHERE b.device_id=?1
         AND (?2 IS NULL OR b.snapshot_id=?2) ORDER BY b.seq DESC LIMIT 1"
    );
    db.query_row(&sql, params![id, snapshot], record)
        .optional()
        .map_err(unavailable)
}

// 设备列表和版本历史共用同一组可见性和搜索条件。?1 留给各自的设备 ID 筛选。
const LIST_SCOPE: &str = "LEFT JOIN devices d ON b.device_id=d.id
    LEFT JOIN device_nameplates n ON b.device_id=n.device_id
    WHERE ((d.id IS NULL AND ?2) OR (d.enabled=1 AND (?2 OR EXISTS(
        SELECT 1 FROM grants g WHERE g.device_id=b.device_id AND g.account_id=?3
        AND g.confirmed=1 AND g.allow_grpc=1))))
    AND (?4='' OR instr(lower(b.device_id),lower(?4))
         OR instr(lower(n.device_sn),lower(?4))
         OR instr(lower(COALESCE(d.display_name,b.display_name)),lower(?4)))";

fn page_limit(search: &str, limit: u32) -> Result<u32, Status> {
    if search.len() > 256 {
        return Err(Status::invalid_argument("备份查询关键词过长"));
    }
    Ok(match limit {
        0 => 50,
        n => n.min(100),
    })
}

pub(super) fn sources(
    db: &Connection,
    actor: &Actor,
    query: &BackupDeviceQuery,
) -> Result<BackupDeviceList, Status> {
    if !query.exclude_device_id.is_empty() && !valid_service(&query.exclude_device_id) {
        return Err(Status::invalid_argument("设备标识无效"));
    }
    let limit = page_limit(&query.search, query.limit)?;
    // 每个已备份 ID 经 backups_by_device 索引取最后一次提交。先按设备分页，
    // 再统计当页各机的全部版本，避免扫描每台设备的完整历史或按时间戳猜测先后。
    let sql = format!(
        "WITH page AS (
            SELECT b.seq,b.device_id,COALESCE(n.device_sn,b.device_sn) AS sn,
                   COALESCE(d.display_name,b.display_name) AS name,b.created_at_ms,
                   d.id IS NULL AS retired
            FROM device_backup_ids i
            JOIN config_backups b ON b.seq=(
                SELECT seq FROM config_backups WHERE device_id=i.device_id
                ORDER BY seq DESC LIMIT 1)
            {LIST_SCOPE}
            AND (?1='' OR b.device_id<>?1)
            ORDER BY b.seq DESC LIMIT ?5 OFFSET ?6
         )
         SELECT p.device_id,p.sn,p.name,p.created_at_ms,p.retired,
                (SELECT COUNT(*) FROM config_backups WHERE device_id=p.device_id)
         FROM page p ORDER BY p.seq DESC"
    );
    let mut stmt = db.prepare(&sql).map_err(unavailable)?;
    let rows = stmt
        .query_map(
            params![
                query.exclude_device_id,
                actor.admin,
                actor.id,
                query.search.trim(),
                limit + 1,
                query.offset,
            ],
            |row| {
                Ok(BackupDevice {
                    device_id: row.get(0)?,
                    device_sn: row.get(1)?,
                    display_name: row.get(2)?,
                    last_backup_at_ms: row.get(3)?,
                    retired: row.get(4)?,
                    backup_count: row.get(5)?,
                })
            },
        )
        .map_err(unavailable)?;
    let mut devices = rows.collect::<Result<Vec<_>, _>>().map_err(unavailable)?;
    let has_more = devices.len() > limit as usize;
    devices.truncate(limit as usize);
    Ok(BackupDeviceList { devices, has_more })
}

pub(super) fn list(
    db: &Connection,
    actor: &Actor,
    query: &BackupQuery,
) -> Result<BackupList, Status> {
    if !query.device_id.is_empty() {
        source_sn(db, actor, &query.device_id)?;
    }
    let limit = page_limit(&query.search, query.limit)?;
    let sql = format!(
        "SELECT {COLUMNS},n.device_sn,d.display_name,d.id IS NULL
         FROM config_backups b
         {LIST_SCOPE}
         AND (?1='' OR b.device_id=?1)
         ORDER BY b.seq DESC LIMIT ?5 OFFSET ?6"
    );
    let mut stmt = db.prepare(&sql).map_err(unavailable)?;
    let rows = stmt
        .query_map(
            params![
                query.device_id,
                actor.admin,
                actor.id,
                query.search.trim(),
                limit + 1,
                query.offset,
            ],
            |row| {
                let mut item = record(row)?;
                item.retired = row.get(14)?;
                if let Some(sn) = row.get(12)? {
                    item.device_sn = sn;
                }
                if let Some(name) = row.get(13)? {
                    item.display_name = name;
                }
                Ok(item)
            },
        )
        .map_err(unavailable)?;
    let mut records = rows.collect::<Result<Vec<_>, _>>().map_err(unavailable)?;
    let has_more = records.len() > limit as usize;
    records.truncate(limit as usize);
    Ok(BackupList { records, has_more })
}

impl Backup {
    pub(super) async fn commit(
        &self,
        actor: Actor,
        previous: Identity,
        base: String,
        record: BackupRecord,
        staged: Staged,
    ) -> Result<BackupRecord, Status> {
        let vault = self.vault()?;
        run(&self.devices, move |db| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(unavailable)?;
            let current = access(&tx, &actor, &record.device_id)?;
            let old_key = previous.verifier.as_bytes();
            let same_key = current.verifier.as_bytes().ct_eq(old_key);
            let renamed = current.sn != previous.sn || current.name != previous.name;
            if !bool::from(same_key) || renamed {
                return Err(Status::aborted("设备登记或令牌已变更，请重新备份"));
            }
            let latest = lookup(&tx, &record.device_id, None)?;
            if let Some(last) = &latest {
                if last.sha256 == record.sha256 {
                    if last.schema_version != record.schema_version
                        || last.address_state != record.address_state
                        || last.device_state != record.device_state
                        || last.section_count != record.section_count
                        || last.byte_count != record.byte_count
                    {
                        return Err(Status::invalid_argument("相同摘要的备份元数据不一致"));
                    }
                    vault.file(last)?;
                    return Ok(current.render(last.clone()));
                }
            }
            let head = latest.map(|v| v.snapshot_id).unwrap_or_default();
            if head != base {
                return Err(Status::aborted("备份版本已变化，请重新获取最新版本"));
            }
            tx.execute(
                "INSERT OR IGNORE INTO device_backup_ids(device_id) VALUES(?1)",
                [&record.device_id],
            )
            .map_err(unavailable)?;
            tx.execute(
                "INSERT INTO config_backups(snapshot_id,device_id,device_sn,display_name,
                 sha256,byte_count,section_count,schema_version,created_at_ms,via,actor,
                 address_state,device_state)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    record.snapshot_id,
                    record.device_id,
                    record.device_sn,
                    record.display_name,
                    record.sha256,
                    record.byte_count,
                    record.section_count,
                    record.schema_version,
                    record.created_at_ms,
                    record.via,
                    actor.id,
                    record.address_state,
                    record.device_state,
                ],
            )
            .map_err(unavailable)?;
            tx.commit().map_err(unavailable)?;
            staged.keep();
            tracing::info!(
                device_id = %record.device_id,
                snapshot_id = %record.snapshot_id,
                via = %record.via,
                schema = record.schema_version,
                address_state = %record.address_state,
                device_state = %record.device_state,
                actor = %actor.id,
                "设备配置备份已保存"
            );
            Ok(record)
        })
        .await
    }
}
