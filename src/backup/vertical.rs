//! 仅解析 v2 快照的附加字段。DSP 业务分区由 protobuf 跳过，不进入上位机响应。
use super::vault::Vault;
use crate::remote::proto::{BackupRecord, RestoreSupplementRequest};
use base64::{Engine, engine::general_purpose::STANDARD};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::Ipv4Addr};
use tonic::Status;
use zeroize::{Zeroize, Zeroizing};

const LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone, PartialEq, Message)]
struct Image {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(bytes = "vec", tag = "3")]
    vertical_json: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Section {
    version: u32,
    address_state: String,
    addresses: Vec<Ipv4Addr>,
    device_state: String,
    tables: Tables,
    certificates: Vec<Certificate>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Tables {
    Ready {
        network: String,
        routes: String,
        tunnels: String,
        policies: String,
    },
    Empty {},
}

impl Drop for Tables {
    fn drop(&mut self) {
        if let Self::Ready {
            network,
            routes,
            tunnels,
            policies,
        } = self
        {
            for value in [network, routes, tunnels, policies] {
                value.zeroize();
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Certificate {
    name: String,
    data: String,
}

impl Drop for Certificate {
    fn drop(&mut self) {
        self.name.zeroize();
        self.data.zeroize();
    }
}

#[derive(Serialize)]
struct Supplement {
    source: Section,
    target: Section,
}

fn invalid() -> Status {
    Status::invalid_argument("备份的附加配置、文件或读取状态不符合协议")
}

pub(super) fn valid_states(version: u32, address: &str, device: &str) -> bool {
    match version {
        1 => address.is_empty() && device.is_empty(),
        2 => {
            matches!(address, "ready" | "missing" | "error")
                && matches!(
                    device,
                    "ready"
                        | "unconfigured"
                        | "unauthorized"
                        | "unavailable"
                        | "busy"
                        | "error"
                        | "stale"
                )
        }
        _ => false,
    }
}

fn check_file(text: &str) -> Result<(), Status> {
    const MAX_FILE: usize = 4 * 1024 * 1024;
    if text.len() > MAX_FILE.div_ceil(3) * 4 {
        return Err(invalid());
    }
    let bytes = Zeroizing::new(STANDARD.decode(text).map_err(|_| invalid())?);
    if bytes.len() > MAX_FILE
        || [b"PRIVATE KEY".as_slice(), b"CERTIFICATE REQUEST".as_slice()]
            .iter()
            .any(|marker| bytes.windows(marker.len()).any(|w| w == *marker))
    {
        return Err(invalid());
    }
    Ok(())
}

impl Section {
    fn parse(record: &BackupRecord, bytes: &[u8]) -> Result<Self, Status> {
        let image = Image::decode(bytes).map_err(|_| invalid())?;
        let json = Zeroizing::new(image.vertical_json);
        if image.version != 2 || record.schema_version != 2 || json.len() > LIMIT {
            return Err(invalid());
        }
        let item: Self = serde_json::from_slice(&json).map_err(|_| invalid())?;
        if item.version != 1
            || !valid_states(image.version, &item.address_state, &item.device_state)
            || item.address_state != record.address_state
            || item.device_state != record.device_state
            || item.certificates.len() > 1024
            || item.addresses.len() != if item.address_state == "ready" { 6 } else { 0 }
        {
            return Err(invalid());
        }
        match (&item.tables, item.device_state.as_str()) {
            (
                Tables::Ready {
                    network,
                    routes,
                    tunnels,
                    policies,
                },
                "ready",
            ) => {
                for file in [network, routes, tunnels, policies] {
                    check_file(file)?;
                }
            }
            (Tables::Empty {}, state) if state != "ready" && item.certificates.is_empty() => {}
            _ => return Err(invalid()),
        }
        let mut names = HashSet::new();
        for cert in &item.certificates {
            let name = cert.name.to_ascii_lowercase();
            if name.len() > 122
                || name.contains("..")
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
                || ![".cer", ".pem", ".crt"]
                    .iter()
                    .any(|ext| name.ends_with(ext))
                || !names.insert(name)
                || cert.data.is_empty()
            {
                return Err(invalid());
            }
            check_file(&cert.data)?;
        }
        Ok(item)
    }

    fn selected(
        vault: &Vault,
        record: &BackupRecord,
        selection: &RestoreSupplementRequest,
    ) -> Result<Self, Status> {
        let mut item = Self::parse(record, &vault.read(record)?)
            .map_err(|_| Status::data_loss("备份附加配置与索引不符"))?;
        if !selection.include_dispatch {
            item.addresses.clear();
        }
        if !selection.include_vertical {
            item.tables = Tables::Empty {};
            item.certificates.clear();
        }
        Ok(item)
    }
}

pub(super) fn validate(record: &BackupRecord, bytes: &[u8]) -> Result<(), Status> {
    if record.schema_version == 2 {
        Section::parse(record, bytes)?;
    } else if let Ok(image) = Image::decode(bytes) {
        // 旧版本允许不透明业务载荷。识别出新版快照时，不能降级头部绕过状态校验。
        let json = Zeroizing::new(image.vertical_json);
        if image.version > 1 || !json.is_empty() {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn supplement(
    vault: &Vault,
    source: &BackupRecord,
    target: &BackupRecord,
    selection: &RestoreSupplementRequest,
) -> Result<Zeroizing<Vec<u8>>, Status> {
    // 顺序读取两份快照，及时释放业务正文，仅保留勾选范围。
    let selected = Supplement {
        source: Section::selected(vault, source, selection)?,
        target: Section::selected(vault, target, selection)?,
    };
    let mut body = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *body, &selected)
        .map_err(|_| Status::internal("附加配置无法编码"))?;
    if body.len() > 2 * LIMIT + 1024 {
        return Err(Status::resource_exhausted("恢复附加配置超出上限"));
    }
    Ok(body)
}
