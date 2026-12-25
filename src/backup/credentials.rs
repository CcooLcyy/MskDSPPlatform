//! 独立的纵密凭据接口。只在 TLS 反代专用的回环入口安装，绝不进入快照与恢复流程。
use super::{Actor, Backup, Credential, crypto, db, hex};
use crate::remote::store::valid_service;
use prost::Message;
use ring::{hkdf, hmac};
use tonic::{Request, Response, Status};
use zeroize::{Zeroize, Zeroizing};

pub(crate) mod proto {
    tonic::include_proto!("mskdsp.platform.vertical.v1");
}

mod store;
pub(super) use store::initialize;

use proto::{
    CredentialReceipt, CredentialState, GetCredentialRequest, InvalidateCredentialRequest,
    PutCredentialRequest, ResetBindingRequest,
    vertical_credential_service_server::{
        VerticalCredentialService, VerticalCredentialServiceServer,
    },
};

pub(crate) struct Credentials(Backup);

impl Backup {
    pub(crate) fn credential_server(mut self) -> VerticalCredentialServiceServer<Credentials> {
        self.clients = self.clients.for_agent_entry(true);
        VerticalCredentialServiceServer::new(Credentials(self))
            .max_decoding_message_size(4096)
            .max_encoding_message_size(4096)
    }
}

pub(super) struct Keys {
    data: Zeroizing<[u8; 32]>,
    receipt: Zeroizing<[u8; 32]>,
}

impl Keys {
    pub(super) fn derive(master: &[u8]) -> Result<Self, Status> {
        let prk =
            hkdf::Salt::new(hkdf::HKDF_SHA256, b"mskdsp/vertical-credentials/v1").extract(master);
        let key = |purpose: &[u8]| -> Result<_, Status> {
            let mut value = Zeroizing::new([0; 32]);
            let info = [purpose];
            prk.expand(&info, hkdf::HKDF_SHA256)
                .and_then(|okm| okm.fill(&mut value[..]))
                .map_err(|_| Status::unavailable("纵密凭据密钥不可用"))?;
            Ok(value)
        };
        Ok(Self {
            data: key(b"current-value")?,
            receipt: key(b"receipt")?,
        })
    }

    // 只绑定本角色的版本，另一角色独立更新不影响本角色的解密。
    fn aad(state: &CredentialState) -> Vec<u8> {
        CredentialState {
            device_id: state.device_id.clone(),
            role: state.role,
            binding_generation: state.binding_generation,
            revision: state.revision,
            verified_at_ms: state.verified_at_ms,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn seal(&self, state: &CredentialState, put: &PutCredentialRequest) -> Result<Vec<u8>, Status> {
        let nonce = crypto::random::<12>()?;
        // 认证值定长，后接账号。预留认证标签的容量，避免加密时重新分配明文。
        let mut body = Zeroizing::new(Vec::with_capacity(64 + put.username.len() + crypto::TAG));
        body.extend_from_slice(put.auth_value.as_bytes());
        body.extend_from_slice(put.username.as_bytes());
        crypto::seal(&self.data[..], nonce, &Self::aad(state), &mut body)?;
        Ok([&nonce[..], &body[..]].concat())
    }

    fn open(&self, state: &mut CredentialState, sealed: &[u8]) -> Result<(), Status> {
        let corrupt = || Status::data_loss("纵密凭据记录无效");
        if !(12 + 64 + 1 + crypto::TAG..=12 + 64 + 32 + crypto::TAG).contains(&sealed.len())
            || state.verified_at_ms <= 0
        {
            return Err(corrupt());
        }
        let (nonce, encrypted) = sealed.split_at(12);
        let mut body = Zeroizing::new(encrypted.to_vec());
        crypto::open_authenticated(&self.data[..], nonce, &Self::aad(state), &mut body)?;
        let (auth_value, username) = body.split_at(64);
        let username = std::str::from_utf8(username).map_err(|_| corrupt())?;
        let auth_value = std::str::from_utf8(auth_value).map_err(|_| corrupt())?;
        if !valid_secret(state.role, username, auth_value) {
            return Err(corrupt());
        }
        state.username = username.into();
        state.auth_value = auth_value.into();
        Ok(())
    }
}

// 模拟旧版写入的合法密文。即使密文完整，也不得向客户端返回角色不匹配的账号。
#[test]
fn reading_a_mismatched_account_never_returns_a_credential() {
    let keys = Keys::derive(&[7; 32]).unwrap();
    for (role, username) in [(1, "secure"), (2, "admin")] {
        let mut state = CredentialState {
            device_id: "fixture".into(),
            role,
            binding_generation: 1,
            revision: 1,
            verified_at_ms: 1,
            ..Default::default()
        };
        let old = PutCredentialRequest {
            role,
            username: username.into(),
            auth_value: "AB".repeat(32),
            ..Default::default()
        };
        let sealed = keys.seal(&state, &old).unwrap();
        let error = keys.open(&mut state, &sealed).unwrap_err();
        assert_eq!(error.code(), tonic::Code::DataLoss);
        assert!(state.username.is_empty() && state.auth_value.is_empty());
    }
}

fn valid_secret(role: u32, username: &str, auth_value: &str) -> bool {
    matches!((role, username), (1, "admin") | (2, "secure"))
        && auth_value.len() == 64
        && auth_value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

enum Change {
    Put(PutCredentialRequest),
    Invalidate(InvalidateCredentialRequest),
    Reset(ResetBindingRequest),
}

impl Drop for Change {
    fn drop(&mut self) {
        if let Self::Put(value) = self {
            value.auth_value.zeroize();
            value.username.zeroize();
        }
    }
}

struct Operation<'a> {
    device: &'a str,
    role: u32,
    generation: u64,
    revision: u64,
    request_id: &'a str,
    action: &'static str,
}

impl Change {
    fn operation(&self) -> Result<Operation<'_>, Status> {
        let invalid = || Status::invalid_argument("纵密凭据请求参数无效");
        let (device, role, generation, revision, request_id, action) = match self {
            Self::Put(v) => {
                if v.confirmed_at_ms <= 0 || !valid_secret(v.role, &v.username, &v.auth_value) {
                    return Err(invalid());
                }
                (
                    &v.device_id,
                    v.role,
                    v.expected_generation,
                    v.expected_revision,
                    &v.request_id,
                    "put",
                )
            }
            Self::Invalidate(v) => (
                &v.device_id,
                v.role,
                v.expected_generation,
                v.expected_revision,
                &v.request_id,
                "invalidate",
            ),
            Self::Reset(v) => (
                &v.device_id,
                0,
                v.expected_generation,
                0,
                &v.request_id,
                "reset",
            ),
        };
        if !valid_service(device)
            || (!matches!(self, Self::Reset(_)) && !matches!(role, 1 | 2))
            || generation == 0
            || !hex(request_id, 32)
        {
            return Err(invalid());
        }
        Ok(Operation {
            device,
            role,
            generation,
            revision,
            request_id,
            action,
        })
    }

    // 绑定操作者、操作类型和原请求全部字段，包含延迟提交时的原确认时间。
    fn mac(&self, keys: &Keys, actor: &Actor, action: &str) -> hmac::Tag {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &keys.receipt[..]);
        let mut ctx = hmac::Context::with_key(&key);
        ctx.update(action.as_bytes());
        ctx.update(&(actor.id.len() as u64).to_be_bytes());
        ctx.update(actor.id.as_bytes());
        let bytes = Zeroizing::new(match self {
            Self::Put(v) => v.encode_to_vec(),
            Self::Invalidate(v) => v.encode_to_vec(),
            Self::Reset(v) => v.encode_to_vec(),
        });
        ctx.update(&bytes);
        ctx.sign()
    }
}

impl Credentials {
    async fn write(
        &self,
        credential: Credential,
        change: Change,
    ) -> Result<Response<CredentialReceipt>, Status> {
        let actor = self.0.actor(&credential).await?;
        let vault = self.0.vault()?;
        db::run(&self.0.devices, move |db| {
            let op = change.operation()?;
            let result = vault
                .credential_keys()
                .and_then(|keys| store::write(db, &actor, &keys, &op, &change));
            match &result {
                Ok(receipt) => tracing::info!(
                    account_id = %actor.id, device_id = op.device, role = op.role,
                    action = op.action, generation = receipt.binding_generation,
                    revision = receipt.revision, "纵密凭据变更已受理"
                ),
                Err(status) => tracing::warn!(
                    account_id = %actor.id, device_id = op.device, role = op.role,
                    action = op.action, code = ?status.code(), "纵密凭据变更未完成"
                ),
            }
            result
        })
        .await
        .map(Response::new)
    }
}

#[tonic::async_trait]
impl VerticalCredentialService for Credentials {
    async fn get_credential(
        &self,
        req: Request<GetCredentialRequest>,
    ) -> Result<Response<CredentialState>, Status> {
        let actor = self.0.actor(&Credential::read(&req, false)?).await?;
        let GetCredentialRequest { device_id, role } = req.into_inner();
        if !valid_service(&device_id) || !matches!(role, 1 | 2) {
            return Err(Status::invalid_argument("设备标识或纵密角色无效"));
        }
        let vault = self.0.vault()?;
        db::run(&self.0.devices, move |db| {
            let result = vault
                .credential_keys()
                .and_then(|keys| store::read(db, &actor, &keys, &device_id, role));
            match &result {
                Ok(state) => tracing::info!(
                    account_id = %actor.id, device_id = %device_id, role,
                    generation = state.binding_generation, revision = state.revision,
                    "纵密凭据读取完成"
                ),
                Err(status) => tracing::warn!(
                    account_id = %actor.id, device_id = %device_id, role,
                    code = ?status.code(), "纵密凭据读取未完成"
                ),
            }
            result
        })
        .await
        .map(Response::new)
    }

    async fn put_credential(
        &self,
        req: Request<PutCredentialRequest>,
    ) -> Result<Response<CredentialReceipt>, Status> {
        let credential = Credential::read(&req, false);
        let change = Change::Put(req.into_inner());
        self.write(credential?, change).await
    }

    async fn invalidate_credential(
        &self,
        req: Request<InvalidateCredentialRequest>,
    ) -> Result<Response<CredentialReceipt>, Status> {
        self.write(
            Credential::read(&req, false)?,
            Change::Invalidate(req.into_inner()),
        )
        .await
    }

    async fn reset_binding(
        &self,
        req: Request<ResetBindingRequest>,
    ) -> Result<Response<CredentialReceipt>, Status> {
        self.write(
            Credential::read(&req, false)?,
            Change::Reset(req.into_inner()),
        )
        .await
    }
}
