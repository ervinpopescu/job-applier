use crate::utils::get_project_root;
use serde_json::Value;
use std::fs;
use std::sync::OnceLock;

const DEFAULT_PLATFORMS: &str = include_str!("../../../config/platforms.json");
const DEFAULT_REGIONS: &str = include_str!("../../../config/regions.json");
const DEFAULT_ATS_COMPANIES: &str = include_str!("../../../config/ats_companies.json");

fn load_config_json(filename: &str, embedded_default: &str) -> Value {
    let path = get_project_root().join("config").join(filename);
    if path.is_file() {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                return parsed;
            }
        }
    }

    serde_json::from_str(embedded_default).unwrap_or(Value::Object(Default::default()))
}

pub fn get_platforms_config() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| load_config_json("platforms.json", DEFAULT_PLATFORMS))
}

pub fn get_regions_config() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| load_config_json("regions.json", DEFAULT_REGIONS))
}

pub fn get_ats_companies_config() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| load_config_json("ats_companies.json", DEFAULT_ATS_COMPANIES))
}
