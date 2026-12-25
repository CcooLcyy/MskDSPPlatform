//! 上传、恢复、许可和按需获取附加配置分别派生密钥。平台存储只使用独立的主密钥。
use ring::{
    aead, hmac,
    rand::{SecureRandom, SystemRandom},
};
use sha2::{Digest, Sha256};
use tonic::Status;
use zeroize::Zeroizing;

pub(super) const TAG: usize = 16;

pub(super) fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub(super) fn random<const N: usize>() -> Result<[u8; N], Status> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Status::unavailable("生成备份随机数失败"))?;
    Ok(bytes)
}

pub(super) fn sign(key: &[u8], bytes: &[u8]) -> hmac::Tag {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&key, bytes)
}

pub(super) fn derive(verifier: &str, purpose: &str, id: &str) -> Zeroizing<[u8; 32]> {
    let label = format!("mskdsp/config-backup/v1/{purpose}/{id}");
    let mut value = Zeroizing::new([0; 32]);
    value.copy_from_slice(sign(verifier.as_bytes(), label.as_bytes()).as_ref());
    value
}

fn cipher(key: &[u8]) -> Result<aead::LessSafeKey, Status> {
    let key = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|_| Status::unavailable("配置备份加密密钥无效"))?;
    Ok(aead::LessSafeKey::new(key))
}

pub(super) fn seal(
    key: &[u8],
    nonce: [u8; 12],
    aad: &[u8],
    body: &mut Vec<u8>,
) -> Result<(), Status> {
    let nonce = aead::Nonce::assume_unique_for_key(nonce);
    cipher(key)?
        .seal_in_place_append_tag(nonce, aead::Aad::from(aad), body)
        .map_err(|_| Status::unavailable("配置备份加密失败"))
}

pub(super) fn open(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    body: &mut Vec<u8>,
    expected: &str,
) -> Result<(), Status> {
    open_authenticated(key, nonce, aad, body)?;
    if digest(body) != expected {
        return Err(Status::data_loss("配置备份摘要不匹配"));
    }
    Ok(())
}

// 凭据不保存可离线比对的公开摘要，只接受已通过 AEAD 认证的内容。
pub(super) fn open_authenticated(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    body: &mut Vec<u8>,
) -> Result<(), Status> {
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce)
        .map_err(|_| Status::invalid_argument("配置备份随机数长度无效"))?;
    let plain = cipher(key)?
        .open_in_place(nonce, aead::Aad::from(aad), body)
        .map_err(|_| Status::data_loss("配置备份密文认证失败"))?;
    let len = plain.len();
    body.truncate(len);
    Ok(())
}
