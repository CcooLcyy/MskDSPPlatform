//! 版本对象先以密文同步写入独占文件，数据库提交后才对外可见。
use super::{MAX_BYTES, crypto, hex};
use crate::remote::proto::BackupRecord;
use prost::Message;
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;
use tonic::Status;
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

#[cfg(test)]
mod tests;

pub(super) struct Vault {
    directory: PathBuf,
    key_path: PathBuf,
    master: Zeroizing<[u8; 32]>,
}

pub(super) struct Staged(Option<PathBuf>);

impl Staged {
    pub(super) fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            if fs::remove_file(path).is_err() {
                tracing::warn!("未提交的备份密文清理失败");
            }
        }
    }
}

fn storage(_: std::io::Error) -> Status {
    Status::unavailable("配置备份文件不可用，请检查路径、权限和磁盘空间")
}

fn sync_directory(path: &Path) -> Result<(), Status> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(storage)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn directory(path: &Path) -> Result<(), Status> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(storage(e)),
    }
    let meta = fs::symlink_metadata(path).map_err(storage)?;
    if !meta.is_dir() {
        return Err(Status::unavailable("配置备份目录无效"));
    }
    #[cfg(unix)]
    if meta.mode() & 0o077 != 0 {
        return Err(Status::unavailable("配置备份目录权限过宽"));
    }
    Ok(())
}

fn private_file(path: &Path, size: u64) -> Result<File, Status> {
    let meta = fs::symlink_metadata(path).map_err(storage)?;
    if !meta.is_file() || meta.len() != size {
        return Err(Status::data_loss("配置备份文件类型或长度异常"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let file = options.open(path).map_err(storage)?;
    let meta = file.metadata().map_err(storage)?;
    if !meta.is_file() || meta.len() != size {
        return Err(Status::data_loss("配置备份文件读取时已变化"));
    }
    #[cfg(unix)]
    if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(Status::unavailable("配置备份文件权限或链接数异常"));
    }
    Ok(file)
}

fn local_key(root: &Path, allow_creation: bool) -> Result<PathBuf, Status> {
    let dir = root.join("backup-keys");
    directory(&dir)?;
    let path = dir.join("master.key");
    match fs::symlink_metadata(&path) {
        Ok(_) => return Ok(path),
        Err(e) if e.kind() == ErrorKind::NotFound && allow_creation => {}
        Err(_) => return Err(Status::unavailable("请恢复已有配置备份的主密钥")),
    }
    let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(storage)?;
    let key = Zeroizing::new(crypto::random::<32>()?);
    temp.write_all(&key[..]).map_err(storage)?;
    temp.as_file().sync_all().map_err(storage)?;
    match temp.persist_noclobber(&path) {
        Ok(_) => sync_directory(&dir)?,
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(storage(e.error)),
    }
    tracing::info!("已初始化配置备份主密钥，请单独安全托管并保留灾备副本");
    Ok(path)
}

impl Vault {
    pub(super) fn open(
        root: &Path,
        managed: Option<&Path>,
        expected: Option<&[u8]>,
    ) -> Result<Self, Status> {
        let path = root.join("backups");
        directory(&path)?;
        if expected.is_none() && fs::read_dir(&path).map_err(storage)?.next().is_some() {
            return Err(Status::unavailable("已有密文但缺少配置备份索引"));
        }
        let key_path = match managed {
            Some(path) => path.to_owned(),
            None => local_key(root, expected.is_none())?,
        };
        let mut master = Zeroizing::new([0; 32]);
        private_file(&key_path, 32)?
            .read_exact(&mut master[..])
            .map_err(storage)?;
        let vault = Self {
            directory: path,
            key_path,
            master,
        };
        if let Some(tag) = expected {
            if !bool::from(vault.verifier().as_slice().ct_eq(tag)) {
                return Err(Status::unavailable("配置备份主密钥与现有索引不匹配"));
            }
        }
        Ok(vault)
    }

    pub(super) fn verifier(&self) -> Vec<u8> {
        crypto::sign(&self.master[..], b"mskdsp/config-backup/master/v1")
            .as_ref()
            .to_vec()
    }

    pub(super) fn credential_keys(&self) -> Result<super::credentials::Keys, Status> {
        self.verify_key()?;
        super::credentials::Keys::derive(&self.master[..])
    }

    // 运行期间外管挂载丢失或被替换，也不能继续写入下次启动无法解开的版本。
    fn verify_key(&self) -> Result<(), Status> {
        let mut key = Zeroizing::new([0; 32]);
        private_file(&self.key_path, 32)?
            .read_exact(&mut key[..])
            .map_err(storage)?;
        if !bool::from(self.master[..].ct_eq(&key[..])) {
            return Err(Status::unavailable("配置备份主密钥发生变化，请恢复原密钥"));
        }
        Ok(())
    }

    fn path(&self, record: &BackupRecord) -> Result<PathBuf, Status> {
        if !hex(&record.snapshot_id, 32) || !(1..=MAX_BYTES).contains(&record.byte_count) {
            return Err(Status::data_loss("配置备份版本索引异常"));
        }
        Ok(self.directory.join(format!("{}.bin", record.snapshot_id)))
    }

    pub(super) fn stage(
        &self,
        record: &BackupRecord,
        body: &mut Vec<u8>,
    ) -> Result<Staged, Status> {
        self.verify_key()?;
        let path = self.path(record)?;
        let nonce = crypto::random::<12>()?;
        crypto::seal(&self.master[..], nonce, &record.encode_to_vec(), body)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path).map_err(storage)?;
        let staged = Staged(Some(path));
        file.write_all(&nonce).map_err(storage)?;
        file.write_all(body).map_err(storage)?;
        file.sync_all().map_err(storage)?;
        sync_directory(&self.directory)?;
        Ok(staged)
    }

    pub(super) fn file(&self, record: &BackupRecord) -> Result<File, Status> {
        self.verify_key()?;
        let path = self.path(record)?;
        private_file(&path, 12 + record.byte_count + crypto::TAG as u64)
    }

    pub(super) fn read(&self, record: &BackupRecord) -> Result<Zeroizing<Vec<u8>>, Status> {
        let mut file = self.file(record)?;
        let mut nonce = [0; 12];
        file.read_exact(&mut nonce).map_err(storage)?;
        let len = record.byte_count as usize + crypto::TAG;
        let mut body = Zeroizing::new(Vec::new());
        body.try_reserve_exact(len)
            .map_err(|_| Status::resource_exhausted("无法分配配置恢复缓存"))?;
        body.resize(len, 0);
        file.read_exact(&mut body).map_err(storage)?;
        crypto::open(
            &self.master[..],
            &nonce,
            &record.encode_to_vec(),
            &mut body,
            &record.sha256,
        )?;
        Ok(body)
    }
}
