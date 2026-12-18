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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Selector {
    Whole,
    Bit { byte: u64, bit: u64 },
    Masked { mask: u64, value: u64 },
}

struct PointDefinition<'a> {
    fields: &'a Map<String, Value>,
    tag: &'a str,
    length: u64,
    selector: Selector,
}

fn point(raw: &Value, block_item: bool) -> Result<PointDefinition<'_>, StoreError> {
    let mut required = POINT_FIELDS.to_vec();
    let mut optional = OPTIONAL_POINT_FIELDS.to_vec();
    if block_item {
        optional.push("trim_right_space");
    } else {
        required.push("di");
        optional.extend(["enum_mask", "enum_value"]);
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
    let selector = match (fields.get("enum_mask"), fields.get("enum_value")) {
        (Some(mask), Some(value)) => {
            if kind != "BOOL" || access != "read" || length != 2 {
                return Err(invalid(format!(
                    "点位 {tag} 仅支持在 2 字节只读 BOOL 单点配置掩码枚举"
                )));
            }
            if byte_index.is_some() || bit_index.is_some() {
                return Err(invalid(format!(
                    "点位 {tag} 的掩码枚举不能与字节或位索引同时配置"
                )));
            }
            let mask = integer(mask, 1, 65535, "枚举掩码")?;
            let value = integer(value, 0, 65535, "枚举相等值")?;
            if value & !mask != 0 {
                return Err(invalid(format!("点位 {tag} 的枚举值超出掩码范围")));
            }
            Selector::Masked { mask, value }
        }
        (None, None) => match (kind, access, byte_index, bit_index) {
            ("BOOL", "read", byte, Some(bit)) => Selector::Bit {
                byte: byte.unwrap_or(0),
                bit,
            },
            (_, _, None, None) => Selector::Whole,
            _ => {
                return Err(invalid(format!(
                    "点位 {tag} 仅支持在只读 BOOL 点位配置位索引"
                )));
            }
        },
        _ => {
            return Err(invalid(format!(
                "点位 {tag} 必须同时配置枚举掩码和枚举相等值"
            )));
        }
    };
    let valid_length = match kind {
        "BOOL" => selector != Selector::Whole || length == 1,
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
        selector,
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
    let mut point_addresses: HashMap<u32, (u64, HashSet<Selector>)> = HashMap::new();
    for raw in array(&fields["points"], "单点", MAX_POINTS)? {
        let definition = point(raw, false)?;
        if !tags.insert(definition.tag) {
            return Err(invalid(format!("标签 {} 重复", definition.tag)));
        }
        let address = di(&definition.fields["di"], "单点 DI")?;
        let (length, selectors) = point_addresses
            .entry(address)
            .or_insert_with(|| (definition.length, HashSet::new()));
        let invalid_shared_di = !selectors.is_empty()
            && (*length != definition.length
                || definition.selector == Selector::Whole
                || selectors.contains(&Selector::Whole));
        if invalid_shared_di || !selectors.insert(definition.selector) {
            return Err(invalid(format!(
                "单点 DI {address:08X} 的长度、位位置或枚举条件冲突"
            )));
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template(points: Value) -> Value {
        json!({
            "schema_version": 1, "protocol": "DLT645", "protocol_variant": "PCD",
            "name": "运行状态", "manufacturer": "", "models": [], "protocol_version": "",
            "points": points, "blocks": []
        })
    }

    fn state(tag: &str, mask: u16, value: u16) -> Value {
        json!({
            "tag": tag, "di": "02F10005", "data_len": 2, "data_type": "BOOL",
            "access": "read", "enum_mask": mask, "enum_value": value
        })
    }

    #[test]
    fn solar_converter_exposes_nine_signals_and_keeps_the_control_separate() {
        let solar: Value = serde_json::from_str(include_str!("pcd-solar-converter.json")).unwrap();
        let points = solar["points"].as_array().unwrap();
        let signals: HashMap<_, _> = points
            .iter()
            .filter(|point| point["di"] == "02F10005")
            .map(|point| (point["tag"].as_str().unwrap(), point))
            .collect();
        assert_eq!(signals.len(), 9);
        for (tag, value) in [
            ("逆变器正常发电", 0),
            ("逆变器出力受控", 1),
            ("逆变器待机", 2),
            ("逆变器停运", 3),
            ("逆变器关机", 15),
        ] {
            assert_eq!(signals[tag]["enum_mask"], 15);
            assert_eq!(signals[tag]["enum_value"], value);
        }
        for (tag, byte, bit) in [
            ("转换器与逆变器通信在线", 0, 4),
            ("逆变器故障", 0, 5),
            ("外网远程运维", 0, 6),
            ("停电", 1, 4),
        ] {
            assert_eq!(signals[tag]["byte_index"], byte);
            assert_eq!(signals[tag]["bit_index"], bit);
        }
        let control = points.iter().find(|p| p["di"] == "06010701").unwrap();
        assert_eq!(control["access"], "readwrite");
        for di in [
            "04000101", "04000102", "04000103", "04000118", "04000119", "04020102", "04050301",
            "04080101", "04080102", "05300000",
        ] {
            assert!(!points.iter().any(|point| point["di"] == di));
        }
        let blocks = solar["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["block_di"], "0201FF00");
        assert_eq!(blocks[1]["block_di"], "0202FF00");
    }

    #[test]
    fn masked_states_and_bits_can_share_one_di() {
        let mut points = json!([
            state("正常发电", 15, 0),
            state("关机", 15, 15),
            state("整字匹配", 65535, 15),
            {"tag": "在线", "di": "02f10005", "data_len": 2, "data_type": "BOOL",
             "access": "read", "bit_index": 4}
        ]);
        validate(&template(points.clone())).unwrap();
        for conflict in [
            state("重复", 15, 0),
            json!({"tag": "原始值", "di": "02F10005", "data_len": 2,
                   "data_type": "UINT16", "access": "read"}),
            json!({"tag": "长度冲突", "di": "02F10005", "data_len": 1,
                   "data_type": "BOOL", "access": "read", "bit_index": 5}),
        ] {
            points[2] = conflict;
            assert!(validate(&template(points.clone())).is_err());
        }
    }

    #[test]
    fn masked_state_requires_a_valid_pair_on_a_read_only_two_byte_bool_point() {
        for (field, value) in [
            ("enum_mask", json!(0)),
            ("enum_mask", json!(65536)),
            ("enum_value", json!(-1)),
            ("enum_value", json!(2)),
            ("byte_index", json!(0)),
            ("bit_index", json!(0)),
            ("data_len", json!(1)),
            ("data_type", json!("UINT16")),
            ("access", json!("readwrite")),
        ] {
            let mut point = state("状态", 5, 0);
            point[field] = value;
            assert!(validate(&template(json!([point]))).is_err(), "{field}");
        }
        for field in ["enum_mask", "enum_value"] {
            let mut point = state("状态", 15, 0);
            point.as_object_mut().unwrap().remove(field);
            assert!(validate(&template(json!([point]))).is_err(), "{field}");
        }
        let mut item = state("状态", 15, 0);
        item.as_object_mut().unwrap().remove("di");
        let mut block = template(json!([]));
        block["blocks"] = json!([{
            "name": "测试块", "block_di": "02F1FF00", "block_data_len": 2, "items": [item]
        }]);
        assert!(validate(&block).is_err());
    }
}
