use super::*;

fn record() -> BackupRecord {
    BackupRecord {
        snapshot_id: "a".repeat(32),
        device_id: "target".into(),
        sha256: crypto::digest(b"payload"),
        byte_count: 7,
        schema_version: 1,
        ..Default::default()
    }
}

#[test]
fn lost_wrong_or_missing_managed_key_does_not_regenerate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let vault = Vault::open(root, None, None).unwrap();
    let tag = vault.verifier();
    let path = root.join("backup-keys/master.key");
    assert_eq!(fs::metadata(&path).unwrap().len(), 32);
    assert!(Vault::open(root, Some(&path), Some(&tag)).is_ok());
    fs::write(&path, [8; 32]).unwrap();
    assert!(Vault::open(root, None, Some(&tag)).is_err());
    let mut plain = b"payload".to_vec();
    assert!(vault.stage(&record(), &mut plain).is_err());
    fs::remove_file(&path).unwrap();
    assert!(Vault::open(root, None, Some(&tag)).is_err());
    assert!(Vault::open(root, Some(&path), None).is_err());
    assert!(vault.stage(&record(), &mut plain).is_err());
    assert!(!path.exists());
}

#[test]
fn stored_ciphertext_binds_version_and_device_and_rejects_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let vault = Vault::open(dir.path(), None, None).unwrap();
    let mut record = record();
    let mut body = b"payload".to_vec();
    let staged = vault.stage(&record, &mut body).unwrap();
    let restarted = Vault::open(dir.path(), None, Some(&vault.verifier())).unwrap();
    assert_eq!(restarted.read(&record).unwrap().as_slice(), b"payload");
    record.device_id = "different".into();
    assert!(restarted.read(&record).is_err());
    record.device_id = "target".into();
    let path = vault.path(&record).unwrap();
    let mut corrupt = fs::read(&path).unwrap();
    corrupt[12] ^= 1;
    fs::write(&path, corrupt).unwrap();
    assert!(restarted.read(&record).is_err());
    drop(staged);
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn private_permissions_and_no_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let vault = Vault::open(root, None, None).unwrap();
    let tag = vault.verifier();
    let key = root.join("backup-keys/master.key");
    for path in [key.clone(), root.join("backups"), root.join("backup-keys")] {
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
    let link = root.join("link");
    symlink(&key, &link).unwrap();
    assert!(Vault::open(root, Some(&link), Some(&tag)).is_err());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Vault::open(root, None, Some(&tag)).is_err());
}
