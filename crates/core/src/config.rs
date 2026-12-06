use crate::utils::get_project_root;
use serde_json::Value;
use std::fs;
use std::sync::OnceLock;

const DEFAULT_PLATFORMS: &str = include_str!("../../../config/platforms.json");
const DEFAULT_REGIONS: &str = include_str!("../../../config/regions.json");
const DEFAULT_ATS_COMPANIES: &str = include_str!("../../../config/ats_companies.json");
const DEFAULT_JOB_FILTERS: &str = include_str!("../../../config/job_filters.json");

fn load_config_json(filename: &str, embedded_default: &str) -> Value {
    let root = get_project_root();
    let candidates = [
        root.join("config").join(filename),
        root.join("src")
            .join("job_applier")
            .join("config")
            .join(filename),
    ];

    for path in candidates {
        if path.is_file() {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                    return parsed;
                }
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

pub fn get_job_filters_config() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| load_config_json("job_filters.json", DEFAULT_JOB_FILTERS))
}
