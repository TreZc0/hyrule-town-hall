#[cfg(unix)]
use async_proto::Protocol;
use {
    crate::{cal::Race, event::stream_delay::StreamDelayChoice},
    serde::{Deserialize, Serialize},
    sqlx::PgPool,
    std::collections::HashMap,
};

/// A (value, label) pair for a practice seed form dropdown or checkbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) struct PracticeOption {
    pub(crate) value: String,
    pub(crate) label: String,
}

/// Fully owned, JSON-configurable OWR event configuration stored in `events.seed_config`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) struct OwrEventConfig {
    #[serde(default)]
    pub(crate) choice_resolution: super::choice_resolution::Timing,
    #[serde(default)]
    pub(crate) base_settings: serde_json::Value,
    #[serde(default)]
    pub(crate) base_placements: serde_json::Value,
    #[serde(default)]
    pub(crate) start_inventory: Vec<String>,
    /// Per-choice config object. Each key maps to an entry with optional fields:
    /// - `label`: human-readable label for the practice seed form and display.
    /// - `value_labels`: optional display labels for `never`, `random`, and `always`.
    ///   Entries without seed patches are displayed as player rules instead of seed settings.
    /// - `settings`, `placements`, `start_inventory`: patch applied when the choice is enabled.
    ///   Legacy flat patches (bare key→value object, no section keys) are also accepted.
    /// - `priority`: optional integer; enabled patches are applied from low to high priority,
    ///   then by key, so a higher-priority patch can intentionally override individual fields.
    /// - `supercedes`: list of choice keys whose patches are suppressed when this choice is enabled.
    /// - `hidden_for_async`: if `true`, this choice is omitted from the scheduling thread display
    ///   for async races (e.g. a rule that only makes sense for a live, streamed race).
    /// - `baselines`: optional non-empty list of named baseline keys where this choice applies.
    ///   Omitted means shared by every baseline.
    #[serde(default)]
    pub(crate) choices: serde_json::Value,
    /// Unfiltered definitions retained after selecting a baseline, so saved race choices
    /// remain compatible with decisions made before the mode draft was completed.
    #[serde(skip)]
    pub(crate) all_choices: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) baselines: Option<std::collections::BTreeMap<String, NamedBaseline>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_baseline: Option<String>,
    /// Filled only by the selector, never accepted from event JSON.
    #[serde(skip)]
    pub(crate) selected_baseline: Option<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) struct NamedBaseline {
    pub(crate) label: String,
    pub(crate) base_settings: serde_json::Value,
    #[serde(default)]
    pub(crate) base_placements: serde_json::Value,
    #[serde(default)]
    pub(crate) start_inventory: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) enum OwrBuild {
    Regular,
    Tournament,
}

impl OwrBuild {
    pub(crate) fn installation(self) -> (&'static str, &'static str) {
        match self {
            Self::Regular => (super::OWR_PYTHON, "/opt/owr"),
            Self::Tournament => {
                #[cfg(unix)]
                let python = "/opt/owr_tourney/.venv/bin/python";
                #[cfg(windows)]
                let python = "/opt/owr_tourney/.venv/Scripts/python.exe";
                (python, "/opt/owr_tourney")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) enum DoorRandoBuild {
    Stable,
    Latest,
}

impl DoorRandoBuild {
    pub(crate) fn installation(self) -> (&'static str, &'static str) {
        match self {
            Self::Stable => (super::ALTTPR_PYTHON, "/opt/alttpr"),
            Self::Latest => {
                #[cfg(unix)]
                let python = "/opt/alttpr_latest/.venv/bin/python";
                #[cfg(windows)]
                let python = "/opt/alttpr_latest/.venv/Scripts/python.exe";
                (python, "/opt/alttpr_latest")
            }
        }
    }

    pub(crate) fn boothisman_installation(self) -> (&'static str, &'static str) {
        match self {
            // Preserve the existing preset generator installation for stable events.
            Self::Stable => (super::PYTHON, "../ALttPDoorRandomizer"),
            Self::Latest => self.installation(),
        }
    }
}

/// Which seed generator an event uses, stored in `events.seed_gen_type`.
#[derive(Debug, Clone)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) enum SeedGenType {
    AlttprDoorRando {
        build: DoorRandoBuild,
        source: AlttprDrSource,
        /// Modes to display in the practice seed mode dropdown (from seed_config).
        practice_modes: Vec<PracticeOption>,
        /// Optional extra choices shown as checkboxes on the practice seed form (from seed_config).
        practice_choices: Vec<PracticeOption>,
    },
    AlttprAvianart {
        /// Preset used when a race does not supply one through a draft or per-race settings.
        default_preset: Option<String>,
        /// Presets to display in the practice seed preset dropdown (from seed_config).
        practice_presets: Vec<PracticeOption>,
    },
    /// OWR (Open World Randomizer) — player choices read from `teams.custom_choices`.
    Owr {
        build: OwrBuild,
        /// Full event config from `events.seed_config`.
        config: OwrEventConfig,
    },
    OoTRLegacy,
    TWWR {
        /// Default permalink for the event (used for generic preroll; races may override via draft).
        #[allow(dead_code)]
        permalink: String,
    },
    OotrTriforceBlitz,
    OotrRsl,
    Mmr { config: crate::mmr_web::EventConfig },
    TwwrWeb { config: crate::twwr_web::EventConfig },
    OotrWeb { config: crate::ootr_web::EventConfig },
}

/// Source/method used to produce ALTTPR Door Rando settings.
#[derive(Debug, Clone)]
#[cfg_attr(unix, derive(Protocol))]
pub(crate) enum AlttprDrSource {
    /// Fetch a preset YAML from the boothisman.de API.
    Boothisman,
    /// Read settings from `teams.custom_choices`; both teams must agree on each option.
    /// The `config` field drives YAML construction and display (base settings + choice patches).
    MutualChoices { config: OwrEventConfig },
    /// Download a mystery weights YAML from a URL and run Mystery.py.
    MysteryPool {
        #[allow(dead_code)]
        weights_url: String,
    },
}

impl OwrEventConfig {
    pub(crate) fn without_stream_delay(mut self, delay_choice: Option<StreamDelayChoice>) -> Self {
        if let Some(choice) = delay_choice {
            if let Some(choices) = self.choices.as_object_mut() {
                choices.remove(choice.key());
            }
        }
        self
    }
}

impl SeedGenType {
    /// Parse from DB columns `seed_gen_type VARCHAR(20)` and `seed_config JSONB`.
    ///
    /// Returns `None` if `seed_gen_type` is NULL or contains an unrecognised value.
    pub(crate) fn from_db(
        seed_gen_type: Option<&str>,
        seed_config: Option<&serde_json::Value>,
    ) -> Option<Self> {
        match seed_gen_type? {
            name @ ("alttpr_dr" | "alttpr_dr_latest") => {
                let source_str = seed_config
                    .and_then(|c| c.get("source"))
                    .and_then(|v| v.as_str());
                let source = match source_str {
                    Some("boothisman") | None => AlttprDrSource::Boothisman,
                    Some("mutual_choices") => {
                        let config = match OwrEventConfig::parse(seed_config?) {
                            Ok(config) => config,
                            Err(error) => {
                                eprintln!("alttpr_dr/mutual_choices: {error}");
                                return None;
                            }
                        };
                        AlttprDrSource::MutualChoices { config }
                    }
                    Some("mystery_pool") => {
                        let weights_url = seed_config
                            .and_then(|c| c.get("mystery_weights_url"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_owned();
                        AlttprDrSource::MysteryPool { weights_url }
                    }
                    Some(other) => {
                        eprintln!("unknown alttpr_dr source in seed_config: {other}");
                        AlttprDrSource::Boothisman
                    }
                };
                let practice_modes = seed_config
                    .and_then(|c| c.get("practice_modes"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let practice_choices = seed_config
                    .and_then(|c| c.get("practice_choices"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                Some(Self::AlttprDoorRando {
                    build: if name == "alttpr_dr_latest" { DoorRandoBuild::Latest } else { DoorRandoBuild::Stable },
                    source,
                    practice_modes,
                    practice_choices,
                })
            }
            "alttpr_avianart" => {
                let default_preset = seed_config
                    .and_then(|c| c.get("preset"))
                    .and_then(|v| v.as_str())
                    .filter(|preset| !preset.is_empty())
                    .map(str::to_owned);
                let practice_presets = seed_config
                    .and_then(|c| c.get("practice_presets"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                Some(Self::AlttprAvianart {
                    default_preset,
                    practice_presets,
                })
            }
            name @ ("owr" | "owr_tourney") => {
                let config = seed_config.and_then(|c| OwrEventConfig::parse(c).ok());
                if let Some(config) = config {
                    Some(Self::Owr {
                        build: if name == "owr_tourney" { OwrBuild::Tournament } else { OwrBuild::Regular },
                        config,
                    })
                } else {
                    eprintln!("owr event missing or invalid seed_config — skipping");
                    None
                }
            }
            "ootr_legacy" => Some(Self::OoTRLegacy),
            "ootr" => Some(Self::OotrWeb { config: crate::ootr_web::EventConfig::parse(seed_config?).ok()? }),
            "twwr" => {
                let permalink = seed_config
                    .and_then(|c| c.get("permalink"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                Some(Self::TWWR { permalink })
            }
            "ootr_tfb" => Some(Self::OotrTriforceBlitz),
            "ootr_rsl" => Some(Self::OotrRsl),
            "mmr" => Some(Self::Mmr { config: crate::mmr_web::EventConfig::parse(seed_config?).ok()? }),
            "twwr_web" => Some(Self::TwwrWeb { config: crate::twwr_web::EventConfig::parse(seed_config?).ok()? }),
            other => {
                eprintln!("unknown seed_gen_type: {other}");
                None
            }
        }
    }

    /// Returns the display string to append to a scheduling thread for this seed gen type,
    /// or `None` if no extra information needs to be shown.
    ///
    /// `is_async` hides choices configured with `hidden_for_async` (e.g. rules that only make
    /// sense for a live, streamed race).
    pub(crate) async fn scheduling_thread_str(
        &self,
        db_pool: &PgPool,
        race: &Race,
        round_modes: Option<&HashMap<String, String>>,
        is_async: bool,
        draft_required: bool,
        delay_choice: Option<StreamDelayChoice>,
    ) -> Option<String> {
        if let Some(config) = super::choice_resolution::config(self) {
            let baseline = config.pending_baseline(race, draft_required);
            if !self.has_display_settings() {
                return baseline;
            }
            let display_config = config.for_display(race, draft_required).without_stream_delay(delay_choice);
            let summary = if let Some(snapshot) = super::choice_resolution::read(db_pool, race.id).await.ok()? {
                snapshot.without_stream_delay(delay_choice).scheduling_display(is_async, &display_config)
            } else {
                let team_count = race.teams_opt()?.count();
                if team_count < 2 {
                    return None;
                }
                let mut connection = db_pool.acquire().await.ok()?;
                let (answer_count, preferences) = super::choice_resolution::preferences_for_race(&mut connection, race).await.ok()?;
                if answer_count != team_count {
                    return None;
                }
                super::choice_resolution::scheduling_preferences(&preferences, &display_config, is_async)
            };
            return Some(match baseline {
                Some(baseline) => format!("{baseline}\n{summary}"),
                None => summary,
            });
        }
        match self {
            Self::AlttprDoorRando {
                source: AlttprDrSource::Boothisman,
                ..
            } => {
                let opts = super::AlttprDeRaceOptions::for_race(db_pool, race, round_modes).await;
                opts.mode_display()
                    .map(|mode| format!("This race will be played in {} mode.", mode))
            }
            _ => None,
        }
    }

    /// Returns (key, label) pairs for all choice keys defined in the seed config,
    /// sorted alphabetically. Used to suggest radioChoice entries on the enter-flow page.
    pub(crate) fn radio_choice_suggestions(&self) -> Vec<(String, String)> {
        let Some(config) = super::choice_resolution::config(self) else { return vec![] };
        let Some(obj) = config.choices.as_object() else {
            return vec![];
        };
        let mut pairs: Vec<(String, String)> = obj
            .iter()
            .map(|(k, v)| {
                let label = v.get("label").and_then(|l| l.as_str()).unwrap_or(k);
                (k.clone(), label.to_owned())
            })
            .collect();
        pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
        pairs
    }

    /// Whether the event defines player choices for race tables and scheduling messages.
    pub(crate) fn has_display_settings(&self) -> bool {
        super::choice_resolution::config(self)
            .and_then(|config| config.choices.as_object())
            .is_some_and(|choices| !choices.is_empty())
    }

    pub(crate) async fn settings_display_str(
        &self,
        executor: &mut sqlx::PgConnection,
        race: &Race,
        labels: &[(&str, String)],
        delay_choice: Option<StreamDelayChoice>,
    ) -> Option<String> {
        let config = super::choice_resolution::config(self)?;
        let config = config.for_display(race, race.draft.is_some()).without_stream_delay(delay_choice);
        if let Some(snapshot) = super::choice_resolution::read(&mut *executor, race.id).await.ok().flatten() {
            let snapshot = snapshot.without_stream_delay(delay_choice);
            // This table is public, including while another async part is still pending.
            return Some(if race.is_ended() {
                snapshot.display_for_config(false, &config)
            } else {
                snapshot.scheduling_display(false, &config)
            });
        }
        if race.teams().count() < 2 {
            return None;
        }
        let (_, resolved) = super::choice_resolution::preferences_for_race(executor, race).await.ok()?;
        let seed_settings = super::owr_choices_description_with_labels(&resolved, &config, labels);
        match self {
            Self::AlttprDoorRando {
                source: AlttprDrSource::MutualChoices { .. },
                ..
            } => {
                if let Some(player_rules) = super::alttpr_dr_player_rules_str(&resolved, &config) {
                    Some(format!(
                        "Seed Settings: {seed_settings}\nRace Rules: {player_rules}"
                    ))
                } else {
                    Some(seed_settings)
                }
            }
            Self::Owr { .. } | Self::Mmr { .. } | Self::OotrWeb { .. } | Self::TwwrWeb { .. } => Some(seed_settings),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct UnknownSeedGenType;

impl std::fmt::Display for UnknownSeedGenType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown seed_gen_type slug or missing configuration; MMR requires an event seed_config"
        )
    }
}

impl std::error::Error for UnknownSeedGenType {}

impl std::str::FromStr for SeedGenType {
    type Err = UnknownSeedGenType;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ootr_rsl" => Ok(Self::OotrRsl),
            "ootr_tfb" => Ok(Self::OotrTriforceBlitz),
            "alttpr_avianart" => Ok(Self::AlttprAvianart {
                default_preset: None,
                practice_presets: vec![],
            }),
            "ootr_legacy" => Ok(Self::OoTRLegacy),
            "ootr" => Err(UnknownSeedGenType), // OoTR requires an event configuration.
            "mmr" => Err(UnknownSeedGenType), // MMR requires an event configuration.
            _ => Err(UnknownSeedGenType),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn race_table_settings_require_defined_choices() {
        for slug in ["owr", "mmr", "alttpr_dr"] {
            let mut config = match slug {
                "mmr" => serde_json::json!({"version": "2.0.0-0", "settings": {"GameplaySettings.DrawHash": true}}),
                "alttpr_dr" => serde_json::json!({"source": "mutual_choices", "base_settings": {"mode": "open"}}),
                _ => serde_json::json!({"base_settings": {"shuffle": "crossed"}}),
            };
            let shows_settings = |config: &serde_json::Value| {
                SeedGenType::from_db(Some(slug), Some(config)).unwrap().has_display_settings()
            };
            assert!(!shows_settings(&config), "{slug} without choices");
            config["choices"] = serde_json::json!({});
            assert!(!shows_settings(&config), "{slug} with empty choices");
            config["choices"] = serde_json::json!({"delay": {"label": "Stream delay", "value_labels": {"always": "Use stream delay"}}});
            assert!(shows_settings(&config), "{slug} with a defined choice");
        }
    }

    #[test]
    fn door_rando_build_selection_preserves_sources_and_settings() {
        use super::DoorRandoBuild;
        for (slug, expected_build, directory) in [
            ("alttpr_dr", DoorRandoBuild::Stable, "/opt/alttpr"),
            ("alttpr_dr_latest", DoorRandoBuild::Latest, "/opt/alttpr_latest"),
        ] {
            for source in ["boothisman", "mutual_choices", "mystery_pool"] {
                let input = serde_json::json!({
                    "source": source,
                    "base_settings": {"mode": "open"},
                    "choices": {"keydrop": {"label": "Key Drop Shuffle"}},
                    "mystery_weights_url": "https://example.com/weights.yaml",
                    "practice_modes": [{"value": "crossed", "label": "Crossed"}],
                    "practice_choices": [{"value": "keydrop", "label": "Key Drop Shuffle"}],
                });
                crate::event::configuration::validate_seed(Some(slug), Some(&input)).unwrap();
                let kind = SeedGenType::from_db(Some(slug), Some(&input)).unwrap();
                let SeedGenType::AlttprDoorRando { build, source: parsed_source, practice_modes, practice_choices } = &kind else {
                    panic!("expected Door Rando");
                };
                assert_eq!(*build, expected_build);
                assert_eq!(build.installation().1, directory);
                assert!(build.installation().0.starts_with(&format!("{directory}/.venv/")));
                assert_eq!(practice_modes[0].value, "crossed");
                assert_eq!(practice_choices[0].value, "keydrop");
                match (source, parsed_source) {
                    ("boothisman", AlttprDrSource::Boothisman) => {},
                    ("mutual_choices", AlttprDrSource::MutualChoices { config }) => {
                        assert_eq!(config.base_settings, input["base_settings"]);
                        assert_eq!(config.choices, input["choices"]);
                        assert!(kind.has_display_settings());
                    },
                    ("mystery_pool", AlttprDrSource::MysteryPool { weights_url }) => {
                        assert_eq!(weights_url, "https://example.com/weights.yaml");
                    },
                    _ => panic!("source changed for {slug}"),
                }
                assert_eq!(crate::event::pooled_qualifiers::generation::supported(&kind), source != "boothisman");
            }
            assert!(matches!(SeedGenType::from_db(Some(slug), None), Some(SeedGenType::AlttprDoorRando { source: AlttprDrSource::Boothisman, .. })));
        }
        assert_eq!(DoorRandoBuild::Stable.boothisman_installation(), (super::super::PYTHON, "../ALttPDoorRandomizer"));
        assert_eq!(DoorRandoBuild::Latest.boothisman_installation(), DoorRandoBuild::Latest.installation());
    }

    #[test]
    fn owr_build_selection_preserves_settings_and_choices() {
        let input = serde_json::json!({
            "base_settings": {"shuffle": "crossed"},
            "choices": {"flute": {"label": "Starting flute", "settings": {"flute_mode": "active"}}}
        });
        for (slug, expected_build, directory) in [
            ("owr", super::OwrBuild::Regular, "/opt/owr"),
            ("owr_tourney", super::OwrBuild::Tournament, "/opt/owr_tourney"),
        ] {
            let kind = SeedGenType::from_db(Some(slug), Some(&input)).unwrap();
            let SeedGenType::Owr { config, build } = &kind else { panic!("expected OWR") };
            assert_eq!(*build, expected_build);
            assert_eq!(build.installation().1, directory);
            assert!(build.installation().0.starts_with(&format!("{directory}/.venv/")));
            assert_eq!(config.base_settings, input["base_settings"]);
            assert_eq!(config.choices, input["choices"]);
            assert_eq!(kind.radio_choice_suggestions(), vec![("flute".into(), "Starting flute".into())]);
            assert!(kind.has_display_settings());
            assert!(SeedGenType::from_db(Some(slug), None).is_none());
        }
    }

    use super::{AlttprDrSource, SeedGenType};

    #[test]
    fn parses_configured_avianart_default_preset() {
        let config = serde_json::json!({
            "preset": "casualboots",
            "practice_presets": [{"value": "casualboots", "label": "Casual Boots"}],
        });
        let Some(SeedGenType::AlttprAvianart {
            default_preset,
            practice_presets,
        }) = SeedGenType::from_db(Some("alttpr_avianart"), Some(&config))
        else {
            panic!("expected Avianart seed generator");
        };
        assert_eq!(default_preset.as_deref(), Some("casualboots"));
        assert_eq!(practice_presets.len(), 1);
        assert_eq!(practice_presets[0].value, "casualboots");
    }

    #[test]
    fn parses_configured_mystery_pool_url() {
        let config = serde_json::json!({
            "source": "mystery_pool",
            "mystery_weights_url": "https://example.com/weights.yaml",
        });
        let Some(SeedGenType::AlttprDoorRando {
            source: AlttprDrSource::MysteryPool { weights_url },
            ..
        }) = SeedGenType::from_db(Some("alttpr_dr"), Some(&config))
        else {
            panic!("expected mystery-pool Door Randomizer seed generator");
        };
        assert_eq!(weights_url, "https://example.com/weights.yaml");
    }

    #[test]
    fn parses_mutual_choices_without_event_identity() {
        let config = serde_json::json!({
            "source": "mutual_choices",
            "base_settings": {"mode": "open"},
            "choices": {"keydrop": {"label": "Key Drop Shuffle"}},
        });
        let Some(SeedGenType::AlttprDoorRando {
            source: AlttprDrSource::MutualChoices { config },
            ..
        }) = SeedGenType::from_db(Some("alttpr_dr"), Some(&config))
        else {
            panic!("expected mutual-choices Door Randomizer seed generator");
        };
        assert_eq!(config.base_settings["mode"], "open");
        assert_eq!(config.choices["keydrop"]["label"], "Key Drop Shuffle");
    }
}
