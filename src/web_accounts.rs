use crate::auth::hash_password;
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::error;
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 1;
const COLUMNS: &str = "id, username, enabled, can_create_device, revision, auth_version";

#[derive(Debug, thiserror::Error)]
pub enum WebAccountError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Web 账号不存在")]
    NotFound,
    #[error("Web 账号已被其他操作更新，请刷新后重试")]
    Conflict,
    #[error("Web 用户名已存在")]
    DuplicateUsername,
    #[error("Web 账号存储暂不可用")]
    Storage,
}

#[derive(Clone, Debug, Serialize)]
pub struct WebAccount {
    pub id: String,
    pub username: String,
    pub enabled: bool,
    pub can_create_device: bool,
    pub revision: i64,
    #[serde(skip_serializing)]
    pub auth_version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewWebAccount {
    pub username: String,
    pub password: String,
    pub can_create_device: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAccountUpdate {
    pub revision: i64,
    pub enabled: bool,
    pub can_create_device: bool,
}

#[derive(Clone)]
pub struct WebAccountStore(Arc<Mutex<Connection>>);

impl WebAccountStore {
    pub async fn open(path: PathBuf) -> Result<Self, WebAccountError> {
        tokio::task::spawn_blocking(move || {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => {}
                Ok(_) => return Err(storage_error("数据库路径必须是普通文件")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage_error(error)),
            }
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(storage_error)?;
            }
            let mut connection = Connection::open(path).map_err(storage_error)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(storage_error)?;
            let check: String = connection
                .query_row("PRAGMA quick_check", [], |row| row.get(0))
                .map_err(storage_error)?;
            if check != "ok" {
                return Err(storage_error("数据库完整性检查失败"));
            }

            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            let version: i64 = transaction
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(storage_error)?;
            match version {
                0 => {
                    let has_schema: bool = transaction
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(storage_error)?;
                    if has_schema {
                        return Err(storage_error("数据库缺少有效版本信息"));
                    }
                    transaction
                        .execute_batch(
                            "CREATE TABLE web_accounts (
                                id TEXT PRIMARY KEY NOT NULL,
                                username TEXT NOT NULL UNIQUE,
                                password_hash TEXT NOT NULL,
                                enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
                                can_create_device INTEGER NOT NULL CHECK (can_create_device IN (0, 1)),
                                revision INTEGER NOT NULL CHECK (revision > 0),
                                auth_version INTEGER NOT NULL CHECK (auth_version > 0)
                            );",
                        )
                        .map_err(storage_error)?;
                    transaction
                        .pragma_update(None, "user_version", SCHEMA_VERSION)
                        .map_err(storage_error)?;
                }
                SCHEMA_VERSION => {}
                _ => return Err(storage_error("数据库版本不受支持")),
            }
            transaction
                .prepare(&format!(
                    "SELECT {COLUMNS}, password_hash FROM web_accounts LIMIT 0"
                ))
                .map_err(storage_error)?;
            transaction.commit().map_err(storage_error)?;
            connection
                .pragma_update(None, "journal_mode", "WAL")
                .map_err(storage_error)?;
            Ok(Self(Arc::new(Mutex::new(connection))))
        })
        .await
        .map_err(storage_error)?
    }

    async fn blocking<T, F>(&self, operation: F) -> Result<T, WebAccountError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, WebAccountError> + Send + 'static,
    {
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = connection.lock().map_err(storage_error)?;
            operation(&mut connection)
        })
        .await
        .map_err(storage_error)?
    }

    pub async fn create(
        &self,
        input: NewWebAccount,
        administrator_username: &str,
    ) -> Result<WebAccount, WebAccountError> {
        let Some(username) = normalize_username(&input.username) else {
            return Err(WebAccountError::Invalid(
                "用户名必须为 3～64 个字符，只能包含英文字母、数字、下划线、短横线或点",
            ));
        };
        if username == "root" || username.eq_ignore_ascii_case(administrator_username) {
            return Err(WebAccountError::Invalid("该用户名为平台管理员保留名称"));
        }
        let NewWebAccount {
            password,
            can_create_device,
            ..
        } = input;
        if !(8..=128).contains(&password.len()) || password.trim().is_empty() {
            return Err(WebAccountError::Invalid(
                "密码必须为 8～128 字节，且不能全部为空白",
            ));
        }

        let password_hash = tokio::task::spawn_blocking(move || hash_password(&password))
            .await
            .map_err(storage_error)?
            .map_err(storage_error)?;
        let account = WebAccount {
            id: Uuid::new_v4().to_string(),
            username,
            enabled: true,
            can_create_device,
            revision: 1,
            auth_version: 1,
        };
        self.blocking(move |connection| {
            let count = connection
                .execute(
                    "INSERT INTO web_accounts
                        (id, username, password_hash, enabled, can_create_device, revision, auth_version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(username) DO NOTHING",
                    params![
                        account.id,
                        account.username,
                        password_hash,
                        account.enabled,
                        account.can_create_device,
                        account.revision,
                        account.auth_version,
                    ],
                )
                .map_err(storage_error)?;
            if count == 0 {
                return Err(WebAccountError::DuplicateUsername);
            }
            Ok(account)
        })
        .await
    }

    pub async fn list(&self) -> Result<Vec<WebAccount>, WebAccountError> {
        self.blocking(|connection| {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM web_accounts ORDER BY username"
                ))
                .map_err(storage_error)?;
            statement
                .query_map([], read_account)
                .map_err(storage_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(storage_error)
        })
        .await
    }

    pub async fn get(&self, id: &str) -> Result<Option<WebAccount>, WebAccountError> {
        let id = id.to_owned();
        self.blocking(move |connection| get_account(connection, &id))
            .await
    }

    pub async fn update(
        &self,
        id: &str,
        input: WebAccountUpdate,
    ) -> Result<WebAccount, WebAccountError> {
        let id = id.to_owned();
        self.blocking(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            // 停用和重新启用都更新会话版本，权限变更由当前账号记录决定。
            let count = transaction
                .execute(
                    "UPDATE web_accounts
                     SET enabled=?1, can_create_device=?2, revision=revision+1,
                         auth_version=auth_version+(enabled != ?1)
                     WHERE id=?3 AND revision=?4",
                    params![input.enabled, input.can_create_device, id, input.revision],
                )
                .map_err(storage_error)?;
            let account = get_account(&transaction, &id)?.ok_or(WebAccountError::NotFound)?;
            if count == 0 {
                return Err(WebAccountError::Conflict);
            }
            transaction.commit().map_err(storage_error)?;
            Ok(account)
        })
        .await
    }

    pub async fn verify(
        &self,
        username: &str,
        password: String,
        fallback_hash: String,
    ) -> Result<Option<WebAccount>, WebAccountError> {
        let username = normalize_username(username)
            .filter(|username| username != "root")
            .unwrap_or_default();
        let credentials = self
            .blocking(move |connection| {
                connection
                    .query_row(
                        &format!(
                            "SELECT {COLUMNS}, password_hash FROM web_accounts WHERE username=?1"
                        ),
                        [username],
                        |row| Ok((read_account(row)?, row.get::<_, String>(6)?)),
                    )
                    .optional()
                    .map_err(storage_error)
            })
            .await?;

        // 密码校验在数据库锁外执行，避免阻塞已登录请求读取账号状态。
        tokio::task::spawn_blocking(move || {
            let hash = credentials
                .as_ref()
                .map_or(fallback_hash.as_str(), |(_, hash)| hash.as_str());
            let parsed = PasswordHash::new(hash).map_err(storage_error)?;
            let valid = Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok();
            Ok(credentials
                .map(|(account, _)| account)
                .filter(|account| valid && account.enabled))
        })
        .await
        .map_err(storage_error)?
    }
}

fn normalize_username(username: &str) -> Option<String> {
    let username = username.trim();
    ((3..=64).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte)))
    .then(|| username.to_ascii_lowercase())
}

fn get_account(connection: &Connection, id: &str) -> Result<Option<WebAccount>, WebAccountError> {
    connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM web_accounts WHERE id=?1"),
            [id],
            read_account,
        )
        .optional()
        .map_err(storage_error)
}

fn read_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<WebAccount> {
    Ok(WebAccount {
        id: row.get(0)?,
        username: row.get(1)?,
        enabled: row.get(2)?,
        can_create_device: row.get(3)?,
        revision: row.get(4)?,
        auth_version: row.get(5)?,
    })
}

fn storage_error(_error: impl std::fmt::Display) -> WebAccountError {
    error!("Web 账号存储操作失败");
    WebAccountError::Storage
}
