//! 先重新授权再查询回执。代次、当前值和写回执在同一个设备库事务内变更。
use super::{Actor, Change, CredentialReceipt, CredentialState, Keys, Operation};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use subtle::ConstantTimeEq;
use tonic::Status;

fn unavailable(_: rusqlite::Error) -> Status {
    Status::unavailable("纵密凭据存储暂不可用")
}

pub(in crate::backup) fn initialize(db: &Connection) -> Result<(), Status> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS vertical_generations(
            device_id TEXT PRIMARY KEY, generation INTEGER NOT NULL CHECK(generation>=1));
         CREATE TABLE IF NOT EXISTS vertical_credentials(
            device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
            role INTEGER NOT NULL CHECK(role IN (1,2)),
            revision INTEGER NOT NULL CHECK(revision>0),
            verified_at_ms INTEGER NOT NULL, sealed BLOB,
            PRIMARY KEY(device_id,role),
            CHECK((sealed IS NULL AND verified_at_ms=0) OR
                  (sealed IS NOT NULL AND verified_at_ms>0 AND length(sealed) BETWEEN 93 AND 124)));
         CREATE TABLE IF NOT EXISTS vertical_receipts(
            device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
            request_id TEXT NOT NULL, mac BLOB NOT NULL CHECK(length(mac)=32),
            PRIMARY KEY(device_id,request_id));
         CREATE TRIGGER IF NOT EXISTS vertical_revoke_on_delete AFTER DELETE ON devices
         BEGIN
            DELETE FROM vertical_credentials WHERE device_id=OLD.id;
            DELETE FROM vertical_receipts WHERE device_id=OLD.id;
            INSERT INTO vertical_generations(device_id,generation) VALUES (OLD.id,2)
                ON CONFLICT(device_id) DO UPDATE SET generation=generation+1;
         END;",
    )
    .map_err(unavailable)
}

fn access(db: &Connection, actor: &Actor, device: &str) -> Result<(), Status> {
    let granted: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM devices d
             WHERE d.id=?1 AND d.enabled=1 AND (?2 OR EXISTS(
                SELECT 1 FROM grants g WHERE g.device_id=d.id AND g.account_id=?3
                AND g.confirmed=1 AND g.allow_ssh=1)))",
            params![device, actor.admin, actor.id],
            |row| row.get(0),
        )
        .map_err(unavailable)?;
    if actor.direct || !granted {
        return Err(Status::permission_denied("设备不可用或缺少纵密维护权限"));
    }
    Ok(())
}

fn current(db: &Connection, device: &str, role: u32) -> Result<CredentialState, Status> {
    db.query_row(
        "SELECT COALESCE((SELECT generation FROM vertical_generations WHERE device_id=?1),1),
                COALESCE((SELECT revision FROM vertical_credentials WHERE device_id=?1 AND role=1),0),
                COALESCE((SELECT revision FROM vertical_credentials WHERE device_id=?1 AND role=2),0)",
        [device],
        |row| {
            let administrator_revision = row.get(1)?;
            let operator_revision = row.get(2)?;
            Ok(CredentialState {
                device_id: device.into(),
                role,
                binding_generation: row.get(0)?,
                revision: match role {
                    1 => administrator_revision,
                    2 => operator_revision,
                    _ => 0,
                },
                administrator_revision,
                operator_revision,
                ..Default::default()
            })
        },
    )
    .map_err(unavailable)
}

pub(super) fn read(
    db: &mut Connection,
    actor: &Actor,
    keys: &Keys,
    device: &str,
    role: u32,
) -> Result<CredentialState, Status> {
    let tx = db.transaction().map_err(unavailable)?;
    access(&tx, actor, device)?;
    let mut state = current(&tx, device, role)?;
    if state.revision != 0 {
        let (time, sealed): (i64, Option<Vec<u8>>) = tx
            .query_row(
                "SELECT verified_at_ms,sealed FROM vertical_credentials
                 WHERE device_id=?1 AND role=?2",
                params![device, role],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(unavailable)?;
        if let Some(sealed) = sealed {
            state.verified_at_ms = time;
            keys.open(&mut state, &sealed)?;
        }
    }
    Ok(state)
}

fn next(value: u64) -> Result<u64, Status> {
    if value >= i64::MAX as u64 {
        return Err(Status::out_of_range("纵密凭据版本超限"));
    }
    Ok(value + 1)
}

// 回执只存带密钥的请求校验值，核验后可由原始请求推导当次结果，不存旧账号或旧密文。
fn receipt(op: &Operation<'_>) -> Result<CredentialReceipt, Status> {
    let (binding_generation, revision) = if op.role == 0 {
        (next(op.generation)?, 0)
    } else {
        (op.generation, next(op.revision)?)
    };
    Ok(CredentialReceipt {
        device_id: op.device.into(),
        role: op.role,
        binding_generation,
        revision,
        request_id: op.request_id.into(),
    })
}

fn stale() -> Status {
    Status::aborted("纵密绑定或凭据版本已更新，请重新读取后确认")
}

pub(super) fn write(
    db: &mut Connection,
    actor: &Actor,
    keys: &Keys,
    op: &Operation<'_>,
    change: &Change,
) -> Result<CredentialReceipt, Status> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(unavailable)?;
    access(&tx, actor, op.device)?;
    let mac = change.mac(keys, actor, op.action);
    let existing: Option<Vec<u8>> = tx
        .query_row(
            "SELECT mac FROM vertical_receipts WHERE device_id=?1 AND request_id=?2",
            params![op.device, op.request_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(unavailable)?;
    if let Some(existing) = existing {
        if !bool::from(existing.as_slice().ct_eq(mac.as_ref())) {
            return Err(Status::already_exists("纵密请求标识已被使用"));
        }
        return receipt(op);
    }

    let mut state = current(&tx, op.device, op.role)?;
    if state.binding_generation != op.generation || state.revision != op.revision {
        return Err(stale());
    }
    let result = receipt(op)?;
    match change {
        Change::Reset(reset) => {
            if state.administrator_revision != reset.expected_administrator_revision
                || state.operator_revision != reset.expected_operator_revision
            {
                return Err(stale());
            }
            tx.execute(
                "DELETE FROM vertical_credentials WHERE device_id=?1",
                [op.device],
            )
            .map_err(unavailable)?;
            tx.execute(
                "INSERT INTO vertical_generations(device_id,generation) VALUES(?1,?2)
                 ON CONFLICT(device_id) DO UPDATE SET generation=excluded.generation",
                params![op.device, result.binding_generation],
            )
            .map_err(unavailable)?;
        }
        Change::Invalidate(_) => {
            let affected = tx
                .execute(
                    "UPDATE vertical_credentials SET revision=?3,verified_at_ms=0,sealed=NULL
                     WHERE device_id=?1 AND role=?2 AND sealed IS NOT NULL",
                    params![op.device, op.role, result.revision],
                )
                .map_err(unavailable)?;
            if affected != 1 {
                return Err(Status::failed_precondition("当前角色未保存有效凭据"));
            }
        }
        Change::Put(put) => {
            state.revision = result.revision;
            state.verified_at_ms = put
                .confirmed_at_ms
                .min(chrono::Utc::now().timestamp_millis());
            let sealed = keys.seal(&state, put)?;
            tx.execute(
                "INSERT INTO vertical_credentials(device_id,role,revision,verified_at_ms,sealed)
                 VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(device_id,role) DO UPDATE SET
                   revision=excluded.revision,verified_at_ms=excluded.verified_at_ms,sealed=excluded.sealed",
                params![op.device, op.role, result.revision, state.verified_at_ms, sealed],
            )
            .map_err(unavailable)?;
        }
    }
    tx.execute(
        "INSERT INTO vertical_receipts(device_id,request_id,mac) VALUES(?1,?2,?3)",
        params![op.device, op.request_id, mac.as_ref()],
    )
    .map_err(unavailable)?;
    tx.commit().map_err(unavailable)?;
    Ok(result)
}
