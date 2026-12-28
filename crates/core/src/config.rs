use crate::utils::get_project_root;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

const DEFAULT_PLATFORMS: &str = include_str!("../../../config/platforms.json");
const DEFAULT_REGIONS: &str = include_str!("../../../config/regions.json");
const DEFAULT_ATS_COMPANIES: &str = include_str!("../../../config/ats_companies.json");

fn load_config_json_from_root(root: &Path, filename: &str, embedded_default: &str) -> Value {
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

fn load_config_json(filename: &str, embedded_default: &str) -> Value {
    load_config_json_from_root(&get_project_root(), filename, embedded_default)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_legacy_src_config_fallback_when_root_config_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let legacy_dir = root.path().join("src").join("job_applier").join("config");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("platforms.json"),
            r#"{"tracking_query_params":["legacy_param"]}"#,
        )
        .unwrap();

        let from_legacy =
            load_config_json_from_root(root.path(), "platforms.json", DEFAULT_PLATFORMS);
        assert_eq!(
            from_legacy["tracking_query_params"],
            serde_json::json!(["legacy_param"])
        );

        let current_dir = root.path().join("config");
        fs::create_dir_all(&current_dir).unwrap();
        fs::write(
            current_dir.join("platforms.json"),
            r#"{"tracking_query_params":["root_param"]}"#,
        )
        .unwrap();

        let from_root =
            load_config_json_from_root(root.path(), "platforms.json", DEFAULT_PLATFORMS);
        assert_eq!(
            from_root["tracking_query_params"],
            serde_json::json!(["root_param"])
        );

        let empty_root = tempfile::tempdir().unwrap();
        let from_embedded = load_config_json_from_root(
            empty_root.path(),
            "platforms.json",
            r#"{"tracking_query_params":["embedded_param"]}"#,
        );
        assert_eq!(
            from_embedded["tracking_query_params"],
            serde_json::json!(["embedded_param"])
        );
    }
}
