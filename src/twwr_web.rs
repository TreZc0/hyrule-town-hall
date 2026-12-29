//! API-only TWWR website generation: https://twwrandomizer.com/api/docs.
use crate::prelude::*;
use crate::zsr_web::{self, ApiClient, Error, Purpose, WebSettings};

pub(crate) type EventConfig = zsr_web::EventConfig<Settings>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(unix, derive(async_proto::Protocol))]
pub(crate) struct Settings {
    #[serde(default = "master")]
    pub(crate) branch: String,
    pub(crate) version: String,
    pub(crate) settings: serde_json::Value,
}

fn master() -> String {
    "master".into()
}

impl WebSettings for Settings {
    const SITE: &'static zsr_web::Site = &zsr_web::TWWR;

    fn settings(&self) -> &serde_json::Value {
        &self.settings
    }

    fn settings_mut(&mut self) -> &mut serde_json::Value {
        &mut self.settings
    }

    fn validate(&self) -> Result<(), String> {
        zsr_web::validate_version(Self::SITE, &self.branch, &self.version)?;
        let settings = self
            .settings
            .as_object()
            .filter(|settings| !settings.is_empty())
            .ok_or("TWWR settings must be a non-empty JSON settings map.")?;
        if settings.keys().any(|key| key.eq_ignore_ascii_case("seed") || key.eq_ignore_ascii_case("permalink")) {
            return Err("TWWR race settings cannot specify a fixed seed or permalink.".into());
        }
        Ok(())
    }

    /// The website has no encrypted seeds, so every seed is just locked.
    fn query(&self, _: Purpose) -> Vec<(String, String)> {
        vec![("version".into(), zsr_web::api_version(&self.branch, &self.version)), ("locked".into(), "true".into())]
    }

    fn body(&self) -> serde_json::Value {
        let mut settings = self.settings.clone();
        settings["do_not_generate_spoiler_log"] = json!(false);
        settings
    }

    fn payload(id: &str, details: &serde_json::Value, _: Purpose) -> Result<serde_json::Value, Error> {
        payload(id, details)
    }

    fn is_reusable(data: &serde_json::Value) -> bool {
        matches!(seed::Files::from_seed_data(data), Some(seed::Files::TwwrWeb { .. }))
            && data["locked"] == true
    }

    fn client(state: &racetime_bot::GlobalState) -> &ApiClient {
        &state.twwr_api_client
    }
}

/// Only the hash is kept from the settings log: it also contains the seed and permalink.
fn payload(id: &str, details: &serde_json::Value) -> Result<serde_json::Value, Error> {
    let log: serde_json::Value = details["settingsLog"]
        .as_str()
        .and_then(|log| serde_json::from_str(log).ok())
        .ok_or_else(|| Error::Invalid("TWWR", "missing or invalid settings log".into()))?;
    let hash = log["Hash"]
        .as_str()
        .filter(|hash| !hash.trim().is_empty())
        .ok_or_else(|| Error::Invalid("TWWR", "missing seed hash".into()))?;
    let version = details["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Invalid("TWWR", "missing version".into()))?;
    Ok(json!({"type":"twwr_web", "id":id, "version":version, "gen_time":details["creationTimestamp"], "hash":hash, "locked":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: serde_json::Value) -> Result<EventConfig, String> {
        EventConfig::parse(&value)
    }

    #[test]
    fn config_requires_pinned_version_and_random_seed() {
        assert!(config(json!({"version":"1.10.0", "settings":{"keylunacy":true}})).is_ok());
        assert!(config(json!({"branch":"devRS", "version":"1.10.0-1", "settings":{"keylunacy":true}})).is_ok());
        assert!(config(json!({"version":"latest", "settings":{"keylunacy":true}})).is_err());
        assert!(config(json!({"version":"1.10.0", "settings":{}})).is_err());
        assert!(config(json!({"version":"1.10.0", "settings":{"Seed":"x"}})).is_err());
    }

    #[test]
    fn choices_patch_settings_and_spoiler_log_is_forced() {
        let config = config(json!({"version":"1.10.0", "settings":{"keylunacy":false, "do_not_generate_spoiler_log":true},
            "choices":{"keys":{"label":"Keylunacy", "settings":{"keylunacy":true}}}})).unwrap();
        let body = config.settings_for(&[("keys".into(), true)].into()).unwrap().body();
        assert_eq!(body["keylunacy"], true);
        assert_eq!(body["do_not_generate_spoiler_log"], false);
    }

    #[test]
    fn payload_keeps_hash_but_not_seed_or_permalink() {
        let details = json!({"version":"1.10.0", "creationTimestamp":"2026-12-29T12:00:00.000Z", "seed":"private-seed",
            "settingsLog":"{\"Seed\":\"private-seed\",\"Hash\":\"Ganon Tingle\",\"Permalink\":\"private-permalink\"}"});
        let data = payload("42", &details).unwrap();
        assert!(!data.to_string().contains("private"));
        assert!(matches!(seed::Files::from_seed_data(&data), Some(seed::Files::TwwrWeb { id, hash, seed_page_secret: None }) if id == "42" && hash == "Ganon Tingle"));
        assert!(payload("42", &json!({"version":"1.10.0", "settingsLog":"{}"})).is_err());
    }
}
