use job_applier_core::config::get_regions_config;

#[derive(Debug, Clone)]
pub struct RegionScope {
    pub region: String,
    pub strict: bool,
    pub allowed_tokens: Vec<String>,
    pub blocked_tokens: Vec<String>,
}

impl RegionScope {
    pub fn new(region: &str, strict: bool) -> Self {
        let cfg = get_regions_config();
        let key = region.to_uppercase();
        let allowed_tokens = cfg
            .pointer(&format!("/regions/{key}/keywords"))
            .or_else(|| cfg.get(&key))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                    .collect()
            })
            .unwrap_or_else(|| {
                vec![
                    "romania",
                    "bucharest",
                    "bucuresti",
                    "cluj",
                    "europe",
                    "emea",
                    "eu",
                    "uk",
                    "germany",
                    "france",
                    "netherlands",
                    "remote",
                ]
                .into_iter()
                .map(String::from)
                .collect()
            });

        let blocked_tokens = vec![
            "us only",
            "usa only",
            "united states only",
            "must reside in the us",
            "us citizens only",
            "canada only",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        Self {
            region: key,
            strict,
            allowed_tokens,
            blocked_tokens,
        }
    }

    /// Adds countries or cities to the accepted locations.
    pub fn with_countries(mut self, countries: &[String]) -> Self {
        self.allowed_tokens.extend(
            countries
                .iter()
                .map(|country| country.trim().to_lowercase())
                .filter(|country| !country.is_empty()),
        );
        self
    }

    pub fn matches_optional_location(&self, location: Option<&str>, description: &str) -> bool {
        location.is_none_or(|location| self.matches(location, description))
    }

    pub fn matches(&self, location: &str, description: &str) -> bool {
        let loc_l = location.to_lowercase();
        let desc_l = description.to_lowercase();

        for blocked in &self.blocked_tokens {
            if loc_l.contains(blocked) || desc_l.contains(blocked) {
                return false;
            }
        }
        if !self.strict {
            return true;
        }
        if loc_l.is_empty() {
            return true;
        }
        self.allowed_tokens.iter().any(|tok| loc_l.contains(tok))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_region_scope_filters_us_only() {
        let scope = RegionScope::new("EMEA", true);
        assert!(scope.matches("Bucharest, Romania", "Cloud role"));
        assert!(!scope.matches("Remote - US Only", "Must reside in the US"));
    }

    #[test]
    fn unknown_location_is_preserved_by_strict_filter() {
        let scope = RegionScope::new("EMEA", true);
        assert!(scope.matches_optional_location(None, ""));
        assert!(scope.matches_optional_location(Some("Bucharest, Romania"), ""));
        assert!(!scope.matches_optional_location(Some("Austin, Texas"), ""));
    }
}
