//! API-only MMR generation: https://mmrandomizer.com/api/docs.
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

impl Settings {
    fn api_version(&self) -> String {
        if self.branch == "master" {
            self.version.clone()
        } else {
            format!("{}_{}", self.branch, self.version)
        }
    }
}

impl WebSettings for Settings {
    const SITE: &'static zsr_web::Site = &zsr_web::MMR;

    fn settings(&self) -> &serde_json::Value {
        &self.settings
    }

    fn settings_mut(&mut self) -> &mut serde_json::Value {
        &mut self.settings
    }

    fn validate(&self) -> Result<(), String> {
        if self.branch != "master"
            && (!self.branch.starts_with("dev")
                || !self.branch.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            return Err("MMR branch must be master or a dev branch name.".into());
        }
        semver::Version::parse(&self.version).map_err(|_| {
            "MMR version must be a pinned version from the branch's availableVersions list."
                .to_owned()
        })?;
        let settings = self
            .settings
            .as_object()
            .filter(|settings| !settings.is_empty())
            .ok_or("MMR settings must be a non-empty, flat JSON settings map exported by MMR.")?;
        for (key, value) in settings {
            let normalized = key.to_ascii_lowercase().replace(['_', '.'], "");
            if normalized == "seed" || normalized.ends_with("seedstring") {
                return Err("MMR race settings cannot specify a fixed seed.".into());
            }
            if (normalized.contains("multiworld")
                && !matches!(
                    value,
                    serde_json::Value::Bool(false) | serde_json::Value::Null
                ))
                || (normalized.contains("worldcount") && value.as_u64() != Some(1))
            {
                return Err("MMR multiworld is not supported.".into());
            }
            // The API flattens setting names, not their values: exports include
            // dictionaries (e.g. TrapWeights) and arrays of objects.
            if !key.contains('.') {
                return Err(format!(
                    "MMR setting {key} must use the flat API settings format."
                ));
            }
        }
        Ok(())
    }

    fn query(&self, purpose: Purpose) -> Vec<(String, String)> {
        let mut query = vec![
            ("version".into(), self.api_version()),
            ("locked".into(), "true".into()),
        ];
        // These are presence flags: encrypt=false would still enable encryption.
        if purpose != Purpose::Practice {
            query.push(("encrypt".into(), "true".into()));
        }
        query
    }

    fn body(&self) -> serde_json::Value {
        let mut settings = self.settings.clone();
        settings["OutputSettings.GenerateSpoilerLog"] = json!(true);
        settings
    }

    fn payload(id: &str, details: &serde_json::Value, purpose: Purpose) -> Result<serde_json::Value, Error> {
        payload(id, details, purpose)
    }

    fn is_reusable(data: &serde_json::Value) -> bool {
        matches!(seed::Files::from_seed_data(data), Some(seed::Files::MmrWeb { .. }))
            && data["encrypted"] == true && data["locked"] == true
    }

    fn client(state: &racetime_bot::GlobalState) -> &ApiClient {
        &state.mmr_api_client
    }
}

fn payload(
    id: &str,
    details: &serde_json::Value,
    purpose: Purpose,
) -> Result<serde_json::Value, Error> {
    let log = match &details["settingsLog"] {
        serde_json::Value::String(log) => {
            serde_json::from_str(log).map_err(|_| Error::Invalid("MMR", "invalid settings log".into()))?
        }
        serde_json::Value::Object(_) => details["settingsLog"].clone(),
        _ => {
            return Err(Error::Invalid("MMR", "missing settings log; check locked spoiler access scopes".into(),
            ));
        }
    };
    let hash: Vec<String> = serde_json::from_value(log["Hash"].clone())
        .map_err(|_| Error::Invalid("MMR", "missing seed hash".into()))?;
    if hash.is_empty() || hash.iter().any(|s| s.trim().is_empty()) {
        return Err(Error::Invalid("MMR", "empty seed hash".into()));
    }
    let version = details["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Invalid("MMR", "missing version".into()))?;
    let timestamp = details["creationTimestamp"]
        .as_str()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok())
        .ok_or_else(|| Error::Invalid("MMR", "invalid creation timestamp".into()))?;
    Ok(
        json!({"type":"mmr", "id":id, "version":version, "gen_time":timestamp, "hash":hash,
        "encrypted":purpose != Purpose::Practice, "locked":true}),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn settings() -> Settings {
        Settings::parse(&json!({"version":"2.0.0-0", "settings": {
            "GameplaySettings.DrawHash": true,
            "OutputSettings.GenerateSpoilerLog": false
        }}))
        .unwrap()
    }

    fn details() -> serde_json::Value {
        json!({"version":"2.0.0-0", "creationTimestamp":"2026-10-02T12:00:00Z",
            "settingsLog": "{\"Hash\":[\"ITEM_BOW\",\"ITEM_BOMB\",\"0x61\",\"ITEM_MAP\",\"ITEM_OCARINA\"]}",
            "seed":"private-seed-string", "spoilerLog":"private-spoiler"})
    }

    /// Real HTTP requests against a local server; never contacts MMR.
    pub(crate) async fn server(
        replies: Vec<(u16, String)>,
    ) -> (ApiClient, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = ApiClient::new(&zsr_web::MMR, reqwest::Client::new(), Some("test-api-secret".into()));
        client.base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0; 4096];
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0);
                    bytes.extend_from_slice(&buffer[..read]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let length = header
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")
                                    .and_then(|n| n.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(bytes).unwrap());
                socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 0\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        (client, task)
    }

    #[tokio::test]
    async fn mmr_choices_patch_only_api_settings_and_preserve_spoiler_policy() {
        let mut value = json!(settings());
        value["choice_resolution"] = json!("room_opening");
        value["choices"] = json!({
            "option": {"settings": {"GameplaySettings.DrawHash": false, "OutputSettings.GenerateSpoilerLog": false}},
            "delay": {"label": "Stream delay", "value_labels": {"always": "Use delay"}},
        });
        let config = EventConfig::parse(&value).unwrap();
        assert_eq!(config.choices.choice_resolution, racetime_bot::choice_resolution::Timing::RoomOpening);
        assert_eq!(config.settings_for(&HashMap::new()).unwrap().settings, settings().settings);
        let patched = config.settings_for(&[("option".into(), true), ("delay".into(), true)].into()).unwrap();
        assert_eq!(patched.settings["GameplaySettings.DrawHash"], false);
        let (client, requests) = server(vec![
            (200, "{\"id\":123}".into()),
            (200, "{\"status\":1}".into()),
            (200, details().to_string()),
        ]).await;
        let (tx, _rx) = mpsc::channel(16);
        client.roll(patched, Purpose::Competition, &tx).await.unwrap();
        let requests = requests.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, json!({"GameplaySettings.DrawHash": false, "OutputSettings.GenerateSpoilerLog": true}));
        assert!(requests[0].contains("locked=true"));
        assert!(requests[0].contains("encrypt=true"));
        assert_eq!(config.settings.settings["GameplaySettings.DrawHash"], true);
    }

    #[test]
    fn mmr_choices_preserve_priority_suppression_and_removals() {
        let mut value = json!(settings());
        value["choices"] = json!({
            "first": {"settings": {"GameplaySettings.DrawHash": false}},
            "later": {"priority": 10, "settings": {"GameplaySettings.DrawHash": true}},
            "remove": {"supercedes": ["first", "later"], "settings": {"GameplaySettings.DrawHash": null}},
        });
        let config = EventConfig::parse(&value).unwrap();
        let mut resolved = [("first".into(), true), ("later".into(), true)].into();
        assert_eq!(config.settings_for(&resolved).unwrap().settings["GameplaySettings.DrawHash"], true);
        resolved.insert("remove".into(), true);
        assert!(config.settings_for(&resolved).unwrap().settings.get("GameplaySettings.DrawHash").is_none());
        assert_eq!(config.settings_for(&HashMap::new()).unwrap().settings, settings().settings);
    }

    #[test]
    fn mmr_choices_reject_invalid_definitions_and_keep_strict_root_validation() {
        for entry in [
            json!(true), json!({"settings": []}), json!({"settings": {"seed": "fixed"}}),
            json!({"settings": {"GameplaySettings.MultiWorld": true}}),
            json!({"settings": {"GameplaySettings.WorldCount": 2}}),
            json!({"settings": {"GameplaySettings": {"DrawHash": true}}}),
            json!({"placements": {}}), json!({"start_inventory": []}),
            json!({"baselines": ["default"]}), json!({"label": false}),
            json!({"value_labels": {"always": true}}), json!({"priority": "high"}),
            json!({"hidden_for_async": "true"}), json!({"supercedes": ["missing"]}),
            json!({"GameplaySettings.DrawHash": false}), json!({"typo": true}),
        ] {
            let mut config = json!(settings());
            config["choices"] = json!({"option": entry});
            assert!(EventConfig::parse(&config).is_err(), "accepted {config}");
        }
        let mut config = json!(settings());
        assert_eq!(EventConfig::parse(&config).unwrap().choices.choice_resolution, racetime_bot::choice_resolution::Timing::SeedRolling);
        config["choice_resolution"] = json!("typo");
        assert!(EventConfig::parse(&config).is_err());
        config["choice_resolution"] = json!("race_creation");
        assert!(EventConfig::parse(&config).is_ok());
        config["unknown"] = json!(true);
        assert!(EventConfig::parse(&config).is_err());
    }

    #[tokio::test]
    async fn mmr_competition_roll_is_encrypted_and_reads_encoded_hash() {
        let (client, requests) = server(vec![
            (200, "{\"id\":123}".into()),
            (200, "{\"status\":1}".into()),
            (200, details().to_string()),
        ])
        .await;
        let (tx, _rx) = mpsc::channel(16);
        let seed = client
            .roll(settings(), Purpose::Competition, &tx)
            .await
            .unwrap();
        let requests = requests.await.unwrap();
        assert!(requests[0].contains("locked=true"));
        assert!(requests[0].contains("encrypt=true"));
        assert!(requests[0].contains("version=2.0.0-0"));
        let body: serde_json::Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["OutputSettings.GenerateSpoilerLog"], true);
        let data = seed.to_seed_data().unwrap();
        assert_eq!(data["encrypted"], true);
        assert_eq!(data["id"], "123");
        assert_eq!(data["hash"][2], "0x61");
        assert!(!data.to_string().contains("private"));
        assert!(
            matches!(seed.files(), Some(seed::Files::MmrWeb { id, hash, .. }) if id == "123" && hash.len() == 5)
        );
    }

    #[tokio::test]
    async fn mmr_async_qualifier_sends_and_stores_seed_page_password() {
        let (client, requests) = server(vec![
            (200, "{\"id\":123}".into()),
            (200, "{\"status\":1}".into()),
            (200, details().to_string()),
        ])
        .await;
        let (tx, _rx) = mpsc::channel(16);
        let data = client.roll(settings(), Purpose::AsyncQualifier, &tx).await.unwrap().to_seed_data().unwrap();
        let secret = zsr_web::seed_page_secret(&data).unwrap().unwrap();
        let requests = requests.await.unwrap();
        assert!(requests[0].contains("passwordLock=true"));
        assert!(requests[0].contains(&format!("seedPageSecret={secret}")));
    }

    #[tokio::test]
    async fn mmr_practice_omits_encryption_and_waits_for_details() {
        let (client, requests) = server(vec![
            (200, "{\"id\":\"321\"}".into()),
            (200, "{\"status\":1}".into()),
            (204, String::new()),
            (200, "{\"status\":1}".into()),
            (200, details().to_string()),
        ])
        .await;
        let (tx, _rx) = mpsc::channel(16);
        let data = client
            .roll(settings(), Purpose::Practice, &tx)
            .await
            .unwrap()
            .to_seed_data()
            .unwrap();
        let requests = requests.await.unwrap();
        assert!(requests[0].contains("locked=true"));
        assert!(!requests[0].contains("encrypt"));
        assert_eq!(data["encrypted"], false);
        assert_eq!(requests.len(), 5);
    }

    #[tokio::test]
    async fn mmr_queue_rejection_can_retry_but_failed_generation_does_not_reroll() {
        let (client, requests) = server(vec![
            (423, String::new()),
            (200, "{\"id\":42}".into()),
            (200, "{\"status\":3}".into()),
        ])
        .await;
        let (tx, _rx) = mpsc::channel(16);
        let error = client
            .roll(settings(), Purpose::Competition, &tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed to generate"));
        assert_eq!(requests.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn mmr_uncertain_create_is_not_repeated_and_errors_do_not_expose_key() {
        let (client, requests) = server(vec![(500, "test-api-secret".into())]).await;
        let (tx, _rx) = mpsc::channel(16);
        let error = client
            .roll(settings(), Purpose::Competition, &tx)
            .await
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("test-api-secret"));
        assert_eq!(requests.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mmr_unlock_distinguishes_pending_and_already_unlocked() {
        let (client, requests) = server(vec![(204, String::new()), (208, String::new())]).await;
        assert!(!client.unlock("42").await.unwrap());
        assert!(client.unlock("42").await.unwrap());
        assert!(
            requests
                .await
                .unwrap()
                .iter()
                .all(|request| request.starts_with("POST /api/v2/seed/unlock?"))
        );
    }

    #[test]
    fn mmr_config_rejects_multiworld_fixed_seeds_and_unsupported_policies() {
        for (key, value) in [
            ("GameplaySettings.MultiWorld", json!(true)),
            ("world_count", json!(2)),
            ("seed", json!("fixed")),
            ("GameplaySettings", json!({"LogicMode": "Casual"})),
        ] {
            let mut config = json!(settings());
            config["settings"][key] = value;
            assert!(Settings::parse(&config).is_err());
        }
        assert!(Settings::parse(&json!({"settings":{}})).is_err());
        let mut config = settings();
        config.branch = "devactorizer".into();
        assert_eq!(config.api_version(), "devactorizer_2.0.0-0");
        for policy in ["after", "never"] {
            for preroll in ["none", "short", "medium", "long"] {
                assert!(
                    event::configuration::validate_seed_policies(preroll, policy, Some("mmr"))
                        .is_ok()
                );
            }
        }
        assert!(
            event::configuration::validate_seed_policies("none", "immediately", Some("mmr"))
                .is_err()
        );
        assert!(event::configuration::validate_seed(Some("mmr"), Some(&json!(settings()))).is_ok());
    }

    #[test]
    fn mmr_requires_valid_metadata_and_keeps_unknown_hash_identifiers() {
        let mut details = details();
        details["settingsLog"] = json!({"Hash":["future-icon", "0x61"]});
        let data = payload("id", &details, Purpose::Competition).unwrap();
        let files = seed::Files::from_seed_data(&data).unwrap();
        assert!(seed::Files::from_seed_data(&files.to_seed_data_base()).is_some());
        assert_eq!(data["hash"][0], "future-icon");
        details["settingsLog"] = json!({"Hash":[]});
        assert!(payload("id", &details, Purpose::Competition).is_err());
        assert!(!zsr_web::is_valid_seed_id("bad&id=other"));
    }

    #[tokio::test]
    #[ignore = "requires HTH_MMR_TEST_DATABASE_URL; uses connection-local temporary tables"]
    async fn mmr_spoilers_wait_for_every_race_part_and_shared_async_submission() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("HTH_MMR_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        sqlx::raw_sql(r#"
            CREATE TEMP TABLE events (series TEXT, event TEXT, spoiler_unlock TEXT);
            CREATE TEMP TABLE races (
                series TEXT DEFAULT 'test', event TEXT DEFAULT 'after', seed_data JSONB,
                ignored BOOLEAN DEFAULT FALSE, end_time TIMESTAMPTZ,
                async_start1 TIMESTAMPTZ, async_start2 TIMESTAMPTZ, async_start3 TIMESTAMPTZ,
                async_end1 TIMESTAMPTZ, async_end2 TIMESTAMPTZ, async_end3 TIMESTAMPTZ,
                team3 BIGINT, p3 TEXT
            );
            CREATE TEMP TABLE asyncs (series TEXT DEFAULT 'test', event TEXT DEFAULT 'after', id BIGINT, seed_data JSONB, end_time TIMESTAMPTZ);
            CREATE TEMP TABLE teams (id BIGINT, series TEXT DEFAULT 'test', event TEXT DEFAULT 'after');
            CREATE TEMP TABLE async_teams (team BIGINT, async_id BIGINT, requested TIMESTAMPTZ, submitted TIMESTAMPTZ);
            CREATE TEMP TABLE qualifier_seeds (seed_data JSONB);
            INSERT INTO events VALUES ('test','after','after'), ('test','never','never');
            INSERT INTO races (seed_data)
                SELECT jsonb_build_object('type','mmr','id',id::text,'locked',true) FROM generate_series(1,10) id;
            UPDATE races SET end_time=NOW() WHERE seed_data->>'id' IN ('1','7','8','9','10');
            UPDATE races SET async_start1=NOW(), async_end1=NOW() WHERE seed_data->>'id' IN ('3','4','5','6');
            UPDATE races SET async_end2=NOW() WHERE seed_data->>'id' IN ('4','5','6');
            UPDATE races SET team3=99 WHERE seed_data->>'id'='4';
            UPDATE races SET p3='third entrant' WHERE seed_data->>'id'='5';
            UPDATE races SET ignored=TRUE WHERE seed_data->>'id'='7';
            UPDATE races SET event='never' WHERE seed_data->>'id'='8';
            INSERT INTO races (seed_data) SELECT seed_data FROM races WHERE seed_data->>'id'='9';
            INSERT INTO qualifier_seeds SELECT seed_data FROM races WHERE seed_data->>'id'='10';
            INSERT INTO asyncs (id,seed_data,end_time)
                SELECT id, jsonb_build_object('type','mmr','id',id::text,'locked',true), NOW()-INTERVAL '1 minute' FROM generate_series(11,13) id;
            UPDATE asyncs SET end_time=NOW()+INTERVAL '1 hour' WHERE id=13;
            INSERT INTO teams (id) VALUES (1), (2);
            INSERT INTO async_teams VALUES (1,'11',NOW(),NULL), (2,'12',NOW(),NOW());
        "#).execute(&pool).await.unwrap();
        let (client, requests) = server(vec![(200, String::new()); 9]).await;
        client.unlock_finished(&pool).await.unwrap();
        let released = sqlx::query_scalar::<_, String>("SELECT seed_data->>'id' FROM races WHERE seed_data->>'locked'='false' UNION SELECT seed_data->>'id' FROM asyncs WHERE seed_data->>'locked'='false' ORDER BY 1").fetch_all(&pool).await.unwrap();
        assert_eq!(released, ["1", "12", "6"]);
        // A second pass must not call the API again for already released seeds.
        client.unlock_finished(&pool).await.unwrap();
        sqlx::raw_sql(r#"
            UPDATE races SET end_time=NOW() WHERE seed_data->>'id' IN ('2','9');
            UPDATE races SET async_end2=NOW(), async_end3=NOW() WHERE seed_data->>'id' IN ('3','4','5');
            UPDATE async_teams SET submitted=NOW() WHERE async_id=11;
        "#).execute(&pool).await.unwrap();
        client.unlock_finished(&pool).await.unwrap();
        let mut unlocked = requests
            .await
            .unwrap()
            .into_iter()
            .map(|request| {
                let url = Url::parse(&format!(
                    "http://local{}",
                    request.split_whitespace().nth(1).unwrap()
                ))
                .unwrap();
                url.query_pairs()
                    .find(|(name, _)| name == "id")
                    .unwrap()
                    .1
                    .into_owned()
            })
            .collect_vec();
        unlocked.sort();
        assert_eq!(unlocked, ["1", "11", "12", "2", "3", "4", "5", "6", "9"]);
        // A missing seed is asked for twice, then left alone: the third pass must not reach the 200.
        sqlx::raw_sql(r#"INSERT INTO races (seed_data, end_time) VALUES ('{"type":"mmr","id":"14","locked":true}', NOW())"#)
            .execute(&pool).await.unwrap();
        let (client, requests) = server(vec![(404, String::new()), (404, String::new()), (200, String::new())]).await;
        for _ in 0..3 {
            client.unlock_finished(&pool).await.unwrap();
        }
        let data = sqlx::query_scalar::<_, serde_json::Value>("SELECT seed_data FROM races WHERE seed_data->>'id'='14'").fetch_one(&pool).await.unwrap();
        assert_eq!(data["unlock_abandoned"], true);
        assert_eq!(data["locked"], true);
        requests.abort();
        pool.close().await;
    }
}
