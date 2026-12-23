//! 铭牌登记独立于在线设备和凭据。删除设备后仍占用原 ID 和铭牌编号。
use super::{StoreError, storage};
use rusqlite::{Transaction, params};

pub(super) fn initialize(tx: &Transaction<'_>) -> Result<(), StoreError> {
    // 保留版本二的 devices 表结构。旧版程序创建的设备没有登记行，可由管理员补录。
    // 登记表不随 devices 级联删除，插入触发器也保护回滚到旧程序后的已登记 ID。
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS device_nameplates(
            device_id TEXT PRIMARY KEY NOT NULL,
            device_sn TEXT NOT NULL CHECK(length(CAST(device_sn AS BLOB)) BETWEEN 1 AND 128)
         );
         CREATE UNIQUE INDEX IF NOT EXISTS device_sn_unique ON device_nameplates(device_sn);
         CREATE TRIGGER IF NOT EXISTS protect_registered_device_id
         BEFORE INSERT ON devices
         WHEN EXISTS(SELECT 1 FROM device_nameplates WHERE device_id=NEW.id)
         BEGIN SELECT RAISE(ABORT,'设备标识已登记，不能重复使用'); END;
         CREATE TABLE IF NOT EXISTS device_backup_ids(device_id TEXT PRIMARY KEY NOT NULL);
         CREATE TRIGGER IF NOT EXISTS protect_backed_up_device_id
         BEFORE INSERT ON devices
         WHEN EXISTS(SELECT 1 FROM device_backup_ids WHERE device_id=NEW.id)
         BEGIN SELECT RAISE(ABORT,'已有配置备份，不能重复使用设备标识'); END;
         CREATE TABLE IF NOT EXISTS device_sn_audit(
            id INTEGER PRIMARY KEY,
            device_id TEXT NOT NULL REFERENCES device_nameplates(device_id),
            previous_sn TEXT NOT NULL,
            device_sn TEXT NOT NULL,
            actor TEXT NOT NULL,
            changed_at INTEGER NOT NULL
         );",
    )
    .map_err(storage)?;
    tx.prepare("SELECT device_id,device_sn FROM device_nameplates LIMIT 0")
        .map_err(storage)?;
    tx.prepare(
        "SELECT id,device_id,previous_sn,device_sn,actor,changed_at FROM device_sn_audit LIMIT 0",
    )
    .map_err(storage)?;
    Ok(())
}

pub(super) fn normalize(value: &str) -> Result<String, StoreError> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(StoreError::Invalid(
            "设备铭牌编号必须为 1～128 字节且无控制字符".into(),
        ));
    }
    Ok(value.to_owned())
}

fn registration_error(error: rusqlite::Error) -> StoreError {
    if let rusqlite::Error::SqliteFailure(code, _) = &error {
        if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE {
            return StoreError::SerialConflict;
        }
    }
    storage(error)
}

pub(super) fn write(
    tx: &Transaction<'_>,
    id: &str,
    previous: &str,
    sn: &str,
    actor: &str,
) -> Result<(), StoreError> {
    if previous == sn {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO device_nameplates(device_id,device_sn) VALUES(?1,?2)
         ON CONFLICT(device_id) DO UPDATE SET device_sn=excluded.device_sn",
        params![id, sn],
    )
    .map_err(registration_error)?;
    let now = chrono::Utc::now().timestamp_millis();
    tx.execute(
        "INSERT INTO device_sn_audit(device_id,previous_sn,device_sn,actor,changed_at)
         VALUES(?1,?2,?3,?4,?5)",
        params![id, previous, sn, actor, now],
    )
    .map_err(storage)?;
    Ok(())
}
