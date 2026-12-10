use super::{
    StoreError, array, decimal, integer, invalid, javascript_whitespace, object, text,
    validate_template_size,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

// 长度字节最多 255，PCD 的数据域还包含五字节 DI。
const MAX_DATA_LEN: u64 = 250;
const MAX_POINTS: usize = 10_000;
const FIELDS: &[&str] = &[
    "schema_version",
    "protocol",
    "protocol_variant",
    "name",
    "manufacturer",
    "models",
    "protocol_version",
    "points",
    "blocks",
];
const POINT_FIELDS: &[&str] = &["tag", "data_len", "data_type", "access"];
const OPTIONAL_POINT_FIELDS: &[&str] = &[
    "scale_decimal",
    "offset_decimal",
    "deadband_decimal",
    "unit",
    "note",
    "byte_index",
    "bit_index",
];

fn di(value: &Value, label: &str) -> Result<u32, StoreError> {
    let value = value
        .as_str()
        .filter(|value| value.len() == 8 && value.bytes().all(|digit| digit.is_ascii_hexdigit()))
        .ok_or_else(|| invalid(format!("{label}必须为 8 位十六进制文本")))?;
    u32::from_str_radix(value, 16).map_err(|_| invalid(format!("{label}不合法")))
}

type BitPosition = (u64, u64);

struct PointDefinition<'a> {
    fields: &'a Map<String, Value>,
    tag: &'a str,
    length: u64,
    bit: Option<BitPosition>,
}

fn point(raw: &Value, block_item: bool) -> Result<PointDefinition<'_>, StoreError> {
    let mut required = POINT_FIELDS.to_vec();
    let mut optional = OPTIONAL_POINT_FIELDS.to_vec();
    if block_item {
        optional.push("trim_right_space");
    } else {
        required.push("di");
    }
    let fields = object(raw, &required, &optional, "PCD 点位")?;
    let tag = text(&fields["tag"], "点位标签", false, 256)?;
    if tag != tag.trim_matches(javascript_whitespace) {
        return Err(invalid(format!("点位 {tag} 的标签首尾不能包含空白")));
    }
    let kind = fields["data_type"].as_str().unwrap_or_default();
    let access = fields["access"].as_str().unwrap_or_default();
    if !matches!(access, "read" | "write" | "readwrite") || block_item && access != "read" {
        return Err(invalid(format!(
            "点位 {tag} 的访问属性无效，块子项仅支持只读"
        )));
    }
    let length = integer(&fields["data_len"], 1, MAX_DATA_LEN, "数据长度")?;
    let bit_index = fields
        .get("bit_index")
        .map(|value| integer(value, 0, 7, "位索引"))
        .transpose()?;
    let byte_index = fields
        .get("byte_index")
        .map(|value| integer(value, 0, length - 1, "字节索引"))
        .transpose()?;
    let bit = match (kind, access, byte_index, bit_index) {
        ("BOOL", "read", byte, Some(bit)) => Some((byte.unwrap_or(0), bit)),
        (_, _, None, None) => None,
        _ => {
            return Err(invalid(format!(
                "点位 {tag} 仅支持在只读 BOOL 点位配置位索引"
            )));
        }
    };
    let valid_length = match kind {
        "BOOL" => bit.is_some() || length == 1,
        "UINT16" => length == 2,
        "UINT32" | "FLOAT" => length == 4,
        "BCD" | "STRING" => true,
        _ => false,
    };
    if !valid_length {
        return Err(invalid(format!("点位 {tag} 的数据类型和长度不匹配")));
    }
    if let Some(value) = fields.get("trim_right_space") {
        if kind != "STRING" || !value.is_boolean() {
            return Err(invalid(format!(
                "点位 {tag} 仅支持在字符串块子项设置尾空格处理"
            )));
        }
    }
    for (field, label) in [
        ("scale_decimal", "倍率"),
        ("offset_decimal", "偏移"),
        ("deadband_decimal", "死区"),
    ] {
        if let Some(value) = fields.get(field) {
            decimal(value, &format!("点位 {tag} 的{label}"))?;
        }
    }
    if let Some(unit) = fields.get("unit") {
        text(unit, "点位单位", true, 64)?;
    }
    if let Some(note) = fields.get("note") {
        text(note, "点位说明", true, 4096)?;
    }
    Ok(PointDefinition {
        fields,
        tag,
        length,
        bit,
    })
}

pub(super) fn validate(template: &Value) -> Result<(), StoreError> {
    validate_template_size(template)?;
    let fields = object(template, FIELDS, &["notes"], "PCD 模板")?;
    integer(&fields["schema_version"], 1, 1, "模板版本")?;
    if fields["protocol"].as_str() != Some("DLT645")
        || fields["protocol_variant"].as_str() != Some("PCD")
    {
        return Err(invalid("模板协议必须为 DLT645 PCD"));
    }
    text(&fields["name"], "模板名称", false, 256)?;
    text(&fields["manufacturer"], "厂家", true, 256)?;
    text(&fields["protocol_version"], "协议版本", true, 256)?;
    for model in array(&fields["models"], "型号", 100)? {
        text(model, "型号", false, 256)?;
    }
    if let Some(notes) = fields.get("notes") {
        for note in array(notes, "适用说明", 100)? {
            text(note, "适用说明", false, 4096)?;
        }
    }

    let mut tags = HashSet::new();
    let mut point_addresses: HashMap<u32, (u64, HashSet<Option<BitPosition>>)> = HashMap::new();
    for raw in array(&fields["points"], "单点", MAX_POINTS)? {
        let definition = point(raw, false)?;
        if !tags.insert(definition.tag) {
            return Err(invalid(format!("标签 {} 重复", definition.tag)));
        }
        let address = di(&definition.fields["di"], "单点 DI")?;
        let (length, bits) = point_addresses
            .entry(address)
            .or_insert_with(|| (definition.length, HashSet::new()));
        let invalid_shared_di = !bits.is_empty()
            && (*length != definition.length || definition.bit.is_none() || bits.contains(&None));
        if invalid_shared_di || !bits.insert(definition.bit) {
            return Err(invalid(format!("单点 DI {address:08X} 的长度或位位置冲突")));
        }
    }

    let mut block_addresses = HashSet::new();
    for raw in array(&fields["blocks"], "数据块", MAX_POINTS)? {
        let block = object(
            raw,
            &["name", "block_di", "block_data_len", "items"],
            &[],
            "数据块",
        )?;
        let name = text(&block["name"], "数据块名称", false, 256)?;
        let address = di(&block["block_di"], "数据块 DI")?;
        if point_addresses.contains_key(&address) || !block_addresses.insert(address) {
            return Err(invalid(format!("数据块 {name} 的 DI {address:08X} 重复")));
        }
        let length = integer(&block["block_data_len"], 1, MAX_DATA_LEN, "数据块长度")?;
        let mut item_length = 0;
        for raw in array(&block["items"], "块子项", MAX_DATA_LEN as usize)? {
            let definition = point(raw, true)?;
            if !tags.insert(definition.tag) {
                return Err(invalid(format!("标签 {} 重复", definition.tag)));
            }
            item_length += definition.length;
        }
        if item_length != length {
            return Err(invalid(format!("数据块 {name} 的长度与子项长度之和不符")));
        }
        if tags.len() > MAX_POINTS {
            return Err(invalid("模板单点与数据块子项合计不能超过 10000 点"));
        }
    }
    if tags.is_empty() {
        return Err(invalid("模板至少需要一个单点或数据块"));
    }
    Ok(())
}
