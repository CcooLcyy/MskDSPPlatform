use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::HashMap, sync::LazyLock};

use super::store::StoreError;

pub(super) const DEVICE_REGIONS_JSON: &str = include_str!("../../web/device-regions.json");
type RegionCatalog = HashMap<String, HashMap<String, Vec<String>>>;
static DEVICE_REGIONS: LazyLock<RegionCatalog> = LazyLock::new(|| {
    serde_json::from_str(DEVICE_REGIONS_JSON).expect("内置行政区划数据必须是有效 JSON")
});

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRegion {
    pub province: String,
    pub city: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub district: Option<String>,
}

#[derive(Default)]
pub enum RegionUpdate {
    #[default]
    Keep,
    Set(Option<DeviceRegion>),
}

impl<'de> Deserialize<'de> for RegionUpdate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::deserialize(deserializer).map(Self::Set)
    }
}

pub(super) fn validate_region(region: &DeviceRegion) -> Result<(), StoreError> {
    let districts = DEVICE_REGIONS
        .get(&region.province)
        .and_then(|cities| cities.get(&region.city));
    let valid = districts.is_some_and(|districts| match &region.district {
        Some(district) => districts.contains(district),
        None => districts.is_empty(),
    });
    if valid {
        Ok(())
    } else {
        Err(StoreError::Invalid(
            "省、市、区县组合不在行政区划目录中".into(),
        ))
    }
}
