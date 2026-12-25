//! 每条控制流或隧道按方向单独计数，随机数和密钥都不经日志或持久化。
use super::RelayPacket;
use prost::Message;
use ring::{aead, hmac};
use tokio_util::sync::CancellationToken;
use tonic::Status;

pub(super) struct FrameCipher {
    key: aead::LessSafeKey,
    sequence: u64,
}

impl FrameCipher {
    pub(super) fn new(
        verifier: &str,
        device_id: &str,
        direction: &str,
        tunnel_id: &str,
        d: &[u8; 32],
        p: &[u8; 32],
    ) -> Result<Self, Status> {
        let label = format!("mskdsp.field-relay.v1\n{device_id}\n{direction}\n{tunnel_id}\n");
        let key = hmac::Key::new(hmac::HMAC_SHA256, verifier.as_bytes());
        let mut context = hmac::Context::with_key(&key);
        context.update(label.as_bytes());
        context.update(d);
        context.update(p);
        let raw = aead::UnboundKey::new(&aead::AES_256_GCM, context.sign().as_ref())
            .map_err(|_| Status::internal("初始化中继帧保护失败"))?;
        Ok(Self {
            key: aead::LessSafeKey::new(raw),
            sequence: 0,
        })
    }

    fn nonce(&mut self) -> Result<aead::Nonce, Status> {
        if self.sequence >= 1_u64 << 32 {
            return Err(Status::resource_exhausted("中继帧序号已用尽"));
        }
        let mut iv = [0u8; 12];
        iv[4..].copy_from_slice(&self.sequence.to_be_bytes());
        self.sequence += 1;
        Ok(aead::Nonce::assume_unique_for_key(iv))
    }

    // 原通道抢占或现场下线后，不再发送队列内尚未交付的旧通知和业务帧。
    pub(super) fn send_active(
        &mut self,
        message: impl Message,
        cancel: &CancellationToken,
    ) -> Result<RelayPacket, Status> {
        if cancel.is_cancelled() {
            return Err(Status::unavailable("现场中继已断开"));
        }
        self.seal(message)
    }

    pub(super) fn seal(&mut self, message: impl Message) -> Result<RelayPacket, Status> {
        let nonce = self.nonce()?;
        let mut sealed = message.encode_to_vec();
        self.key
            .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut sealed)
            .map_err(|_| Status::internal("中继帧加密失败"))?;
        Ok(RelayPacket {
            sealed,
            ..Default::default()
        })
    }

    // 只接受裸密文，附着首帧的外部路由字段必须由调用方核验并取走。
    pub(super) fn open<T: Message + Default>(
        &mut self,
        mut packet: RelayPacket,
    ) -> Result<T, Status> {
        if !packet.device_id.is_empty() || !packet.nonce.is_empty() || !packet.tunnel_id.is_empty()
        {
            return Err(Status::invalid_argument("中继密文帧不能附带路由字段"));
        }
        let nonce = self.nonce()?;
        let plain = self
            .key
            .open_in_place(nonce, aead::Aad::empty(), &mut packet.sealed)
            .map_err(|_| Status::permission_denied("中继设备身份或帧认证失败"))?;
        T::decode(&*plain).map_err(|_| Status::invalid_argument("中继消息格式不正确"))
    }
}

#[cfg(test)]
#[path = "crypto_tests.rs"]
mod tests;
