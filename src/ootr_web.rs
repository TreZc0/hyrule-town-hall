//! API-only OoTR website generation: https://ootrandomizer.com/api/docs.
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
    const SITE: &'static zsr_web::Site = &zsr_web::OOTR;
    /// The website's `passwordLock` is the in-game password (see `password_lock`), not a seed page password.
    const SEED_PAGE_PASSWORD: bool = false;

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
            .ok_or("OoTR settings must be a non-empty JSON settings map.")?;
        if settings.contains_key("seed") {
            return Err("OoTR race settings cannot specify a fixed seed.".into());
        }
        if settings.get("world_count").is_some_and(|count| count.as_u64() != Some(1)) {
            return Err("OoTR multiworld is not supported.".into());
        }
        if settings.contains_key("encrypt") {
            return Err("OoTR settings cannot set encrypt.".into());
        }
        if settings.get("password_lock").is_some_and(|value| !value.is_boolean()) {
            return Err("OoTR password_lock must be a boolean.".into());
        }
        Ok(())
    }

    fn query(&self, purpose: Purpose) -> Vec<(String, String)> {
        let mut query = vec![
            ("version".into(), zsr_web::api_version(&self.branch, &self.version)),
            ("locked".into(), "true".into()),
        ];
        // Only release versions support encryption.
        if purpose != Purpose::Practice && self.branch == "master" {
            query.push(("encrypt".into(), "true".into()));
        }
        if self.in_game_password(purpose) {
            query.push(("passwordLock".into(), "true".into()));
        }
        query
    }

    fn body(&self) -> serde_json::Value {
        let mut settings = self.settings.clone();
        settings["create_spoiler"] = json!(true);
        // The site only takes this from the `passwordLock` query parameter.
        settings.as_object_mut().expect("validated as object").remove("password_lock");
        settings
    }

    fn in_game_password(&self, purpose: Purpose) -> bool {
        purpose != Purpose::Practice && self.settings["password_lock"] == true
    }

    fn payload(id: &str, details: &serde_json::Value, _: Purpose) -> Result<serde_json::Value, Error> {
        payload(id, details)
    }

    fn is_reusable(data: &serde_json::Value) -> bool {
        matches!(seed::Files::from_seed_data(data), Some(seed::Files::OotrWeb { .. }))
            && data["locked"] == true
    }

    fn client(state: &racetime_bot::GlobalState) -> &ApiClient {
        &state.ootr_web_client
    }
}

/// Only the hash is kept from the settings log.
fn payload(id: &str, details: &serde_json::Value) -> Result<serde_json::Value, Error> {
    let log: serde_json::Value = details["settingsLog"]
        .as_str()
        .and_then(|log| serde_json::from_str(log).ok())
        .ok_or_else(|| Error::Invalid("OoTR", "missing or invalid settings log".into()))?;
    let hash = serde_json::from_value::<[String; 5]>(log["file_hash"].clone())
        .map_err(|_| Error::Invalid("OoTR", "missing seed hash".into()))?;
    let version = details["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Invalid("OoTR", "missing version".into()))?;
    Ok(json!({"type":"ootr_web", "id":id, "version":version, "gen_time":details["creationTimestamp"], "hash":hash, "locked":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(branch: &str) -> Settings {
        Settings::parse(&json!({"branch":branch, "version":"8.1.0", "settings":{"bridge":"medallions", "create_spoiler":false}})).unwrap()
    }

    #[test]
    fn config_rejects_unsupported_settings() {
        for (key, value) in [("seed", json!("x")), ("world_count", json!(2)), ("encrypt", json!(true)), ("password_lock", json!("yes"))] {
            let mut config = json!(settings("master"));
            config["settings"][key] = value;
            assert!(Settings::parse(&config).is_err(), "accepted {key}");
        }
    }

    #[test]
    fn only_release_competition_seeds_are_encrypted() {
        let encrypts = |branch, purpose| settings(branch).query(purpose).iter().any(|(key, _)| key == "encrypt");
        assert!(encrypts("master", Purpose::Competition));
        assert!(!encrypts("master", Purpose::Practice));
        assert!(!encrypts("devR", Purpose::Competition));
    }

    #[tokio::test]
    async fn async_qualifier_does_not_request_a_password_by_default() {
        let details = json!({"version":"8.1.0", "creationTimestamp":"2026-12-29T12:00:00.000Z",
            "settingsLog":"{\"file_hash\":[\"Bow\",\"Bomb\",\"Map\",\"Frog\",\"Bean\"]}"});
        let (mut client, requests) = crate::mmr_web::tests::server(vec![
            (200, "{\"id\":123}".into()),
            (200, "{\"status\":1}".into()),
            (200, details.to_string()),
        ]).await;
        client.site = &zsr_web::OOTR;
        let (tx, _rx) = mpsc::channel(16);
        let seed = client.roll(settings("master"), Purpose::AsyncQualifier, &tx).await.unwrap();
        assert!(matches!(seed.files(), Some(seed::Files::OotrWeb { id, hash }) if id == "123" && hash.len() == 5));
        let requests = requests.await.unwrap();
        assert!(!requests[0].contains("passwordLock"));
        assert!(requests[0].contains("\"create_spoiler\":true"));
    }

    #[tokio::test]
    async fn password_lock_fetches_and_keeps_the_in_game_password() {
        let details = json!({"version":"8.1.0", "creationTimestamp":"2026-12-29T12:00:00.000Z",
            "settingsLog":"{\"file_hash\":[\"Bow\",\"Bomb\",\"Map\",\"Frog\",\"Bean\"]}"});
        let (mut client, requests) = crate::mmr_web::tests::server(vec![
            (200, "{\"id\":123}".into()),
            (200, "{\"status\":1}".into()),
            (200, details.to_string()),
            (200, "{\"pw\":[\"A\",\"C down\",\"C right\",\"C left\",\"C up\",\"A\"]}".into()),
        ]).await;
        client.site = &zsr_web::OOTR;
        let mut config = settings("master");
        config.settings["password_lock"] = json!(true);
        assert!(!config.in_game_password(Purpose::Practice));
        let (tx, _rx) = mpsc::channel(16);
        let seed = client.roll(config, Purpose::Competition, &tx).await.unwrap();
        let requests = requests.await.unwrap();
        assert!(requests[0].contains("passwordLock=true"));
        assert!(!requests[0].contains("password_lock"));
        assert!(requests[3].starts_with("GET /api/v2/seed/pw?"));
        assert!(seed.password.is_some());
        // Survives being saved and loaded again, as for prerolled seeds.
        let reloaded = seed::Data::from_seed_data_only(seed.to_seed_data(), None, false);
        assert_eq!(reloaded.extra(Utc::now()).await.unwrap().password.map(|pw| pw.len()), Some(6));
    }
}
