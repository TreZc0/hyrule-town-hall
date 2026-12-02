use super::*;
use crate::racetime_bot::{SeedRollUpdate, baselines, seed_gen_type::OwrBuild};

fn fixture(timing: Timing) -> OwrEventConfig {
    OwrEventConfig {
        choice_resolution: timing,
        base_settings: json!({"goal": "crystals"}),
        choices: json!({
            "option": {"label": "Option", "settings": {"goal": "dungeons"}},
            "delay": {"label": "No delay", "hidden_for_async": true, "value_labels": {"always": "No delay agreed", "never": "Use stream delay"}}
        }),
        ..OwrEventConfig::default()
    }
}

#[test]
fn configuration_defaults_and_named_baselines_preserve_timing() {
    assert_eq!(
        OwrEventConfig::parse(&json!({"base_settings": {}}))
            .unwrap()
            .choice_resolution,
        Timing::SeedRolling
    );
    for (value, timing) in [
        ("race_creation", Timing::RaceCreation),
        ("room_opening", Timing::RoomOpening),
        ("seed_rolling", Timing::SeedRolling),
    ] {
        let config = OwrEventConfig::parse(&json!({"choice_resolution": value, "baselines": {"a": {"label": "A", "base_settings": {}}}, "default_baseline": "a"})).unwrap();
        assert_eq!(config.select(None).unwrap().choice_resolution, timing);
    }
    assert!(
        OwrEventConfig::parse(&json!({"base_settings": {}, "choice_resolution": "typo"})).is_err()
    );
}

#[test]
fn saved_outcomes_preserve_random_reveal_and_async_rule_filtering() {
    let config = fixture(Timing::RaceCreation);
    let snapshot = Snapshot {
        teams: vec![1, 2],
        definitions: config.choices.clone(),
        preferences: [
            ("option".into(), ChoiceValue::Random),
            ("delay".into(), ChoiceValue::Random),
        ]
        .into(),
        resolved: [("option".into(), false), ("delay".into(), true)].into(),
        timing: Timing::RaceCreation,
        selected_baseline: None,
    };
    let restored: Snapshot =
        serde_json::from_value(serde_json::to_value(&snapshot).unwrap()).unwrap();
    assert_eq!(restored.values()["option"], ChoiceValue::Never);
    assert!(
        restored
            .reveal(&config, &[])
            .unwrap()
            .contains("Option: Disabled")
    );
    assert!(restored.display(false).contains("No delay agreed"));
    assert!(!restored.display(true).contains("No delay agreed"));
    assert!(restored.validate(&[1, 3], &config).is_err());
    let mut changed = config.clone();
    changed.choices["option"]["settings"]["goal"] = json!("other");
    assert!(restored.validate(&[1, 2], &changed).is_err());
    changed = config;
    changed.choice_resolution = Timing::SeedRolling;
    assert!(restored.validate(&[1, 2], &changed).is_ok());
}

#[test]
fn display_identifies_suppressed_patches() {
    let mut config = fixture(Timing::RaceCreation);
    config.choices["stronger"] =
        json!({"label": "Stronger", "settings": {"goal": "other"}, "supercedes": ["option"]});
    let snapshot = Snapshot {
        teams: vec![1, 2],
        definitions: config.choices,
        preferences: HashMap::new(),
        resolved: [("option".into(), true), ("stronger".into(), true)].into(),
        timing: Timing::RaceCreation,
        selected_baseline: None,
    };
    assert!(
        snapshot
            .display(false)
            .contains("Option: not applied (superseded by Stronger)")
    );
}

#[test]
fn saved_choices_are_only_visible_at_the_selected_reveal_stage() {
    for timing in [Timing::RaceCreation, Timing::RoomOpening, Timing::SeedRolling] {
        let snapshot = Snapshot {
            teams: vec![1, 2],
            definitions: fixture(timing).choices,
            preferences: [("option".into(), ChoiceValue::Random)].into(),
            resolved: [("option".into(), true)].into(),
            timing,
            selected_baseline: None,
        };
        // Reloading a pre-rolled seed or opening a second async part must not
        // make its saved outcomes eligible for the shared scheduling thread.
        let restored: Snapshot = serde_json::from_value(serde_json::to_value(snapshot).unwrap()).unwrap();
        assert_eq!(restored.visible_at(Timing::RaceCreation), timing == Timing::RaceCreation);
        assert_eq!(restored.visible_at(Timing::RoomOpening), timing != Timing::SeedRolling);
        assert!(restored.visible_at(Timing::SeedRolling));
    }
    assert_eq!(Timing::SeedRolling.label(), "seed reveal");
}

#[test]
fn no_preference_defers_only_for_the_enabled_requirement() {
    let abstains = json!({"option": event::enter::NO_PREFERENCE, "unrelated": "never"});
    let allows_no_preference = |key: &str| key == "option";
    for (answer, expected) in [
        (json!({"option": "yes", "unrelated": "always"}), ChoiceValue::Always),
        (json!({"option": "always"}), ChoiceValue::Always),
        (json!({"option": "random"}), ChoiceValue::Random),
        (json!({"option": "no"}), ChoiceValue::Never),
        (json!({"option": "never"}), ChoiceValue::Never),
        (abstains.clone(), ChoiceValue::Never),
        (json!({}), ChoiceValue::Never),
    ] {
        for answers in [[abstains.clone(), answer.clone()], [answer, abstains.clone()]] {
            let resolved = super::super::resolve_choice_values(&answers, allows_no_preference);
            assert_eq!(resolved.get("option").copied().unwrap_or_default(), expected);
            assert!(!resolved.contains_key("unrelated"));
            assert!(!super::super::resolve_choice_values(&answers, |_| false).contains_key("option"));
        }
    }
    let other_answers = [abstains, json!({"option": "always"}), json!({"option": "never"})];
    assert!(!super::super::resolve_choice_values(&other_answers, allows_no_preference).contains_key("option"));
}

#[test]
fn scheduling_threads_show_agreements_without_revealing_saved_random_outcomes() {
    for timing in [Timing::RoomOpening, Timing::SeedRolling] {
        let mut config = fixture(timing);
        config.choices["boots"] = json!({"label": "Boots", "settings": {"boots": true}});
        let preferences = super::super::resolve_choice_values(&[
            json!({"option": "random", "boots": "always", "delay": "never"}),
            json!({"option": "always", "boots": "always", "delay": "always"}),
        ], |_| false);
        let expected = "Agreed on: Boots, Use stream delay\nRandom Choice: Option";
        assert_eq!(scheduling_preferences(&preferences, &config, false), expected);
        assert_eq!(scheduling_preferences(&preferences, &config, true), "Agreed on: Boots\nRandom Choice: Option");
        for enabled in [false, true] {
            let snapshot = Snapshot {
                teams: vec![1, 2],
                definitions: config.choices.clone(),
                preferences: preferences.clone(),
                resolved: [("option".into(), enabled), ("boots".into(), true), ("delay".into(), false)].into(),
                timing,
                selected_baseline: None,
            };
            assert_eq!(snapshot.scheduling_display(false, &config), expected);
        }
    }
}

#[test]
fn scheduling_preferences_respect_pending_and_selected_baselines() {
    let mut config = fixture(Timing::SeedRolling);
    config.choices["option"]["baselines"] = json!(["a"]);
    config.choices["other"] = json!({"label": "Other", "settings": {"other": true}, "baselines": ["b"]});
    let preferences = [("option".into(), ChoiceValue::Always), ("other".into(), ChoiceValue::Always)].into();
    assert_eq!(scheduling_preferences(&preferences, &config, true), "If a is selected:\nAgreed on: Option\nIf b is selected:\nAgreed on: Other");
    config.choices = OwrEventConfig::choices_for_baseline(&config.choices, "a");
    config.selected_baseline = Some(("a".into(), "A".into()));
    assert_eq!(scheduling_preferences(&preferences, &config, true), "Agreed on: Option");
}

#[test]
fn room_preamble_shows_base_and_agreed_settings_without_leaking_random_outcomes() {
    for timing in [Timing::RaceCreation, Timing::RoomOpening, Timing::SeedRolling] {
        let config = fixture(timing);
        for value in [ChoiceValue::Never, ChoiceValue::Always, ChoiceValue::Random] {
            for enabled in [false, true] {
                if value != ChoiceValue::Random && enabled != (value == ChoiceValue::Always) {
                    continue;
                }
                let snapshot = Snapshot {
                    teams: vec![1, 2],
                    definitions: config.choices.clone(),
                    preferences: [("option".into(), value)].into(),
                    resolved: [("option".into(), enabled)].into(),
                    timing,
                    selected_baseline: None,
                };
                let expected = if value == ChoiceValue::Random && timing == Timing::SeedRolling {
                    "random choice for Option"
                } else if enabled {
                    "Option"
                } else {
                    "base settings"
                };
                assert_eq!(snapshot.seed_options_description(&config, Timing::RoomOpening), expected);
            }
        }
    }
}

#[test]
fn public_base_settings_remain_visible_before_reveal() {
    for timing in [Timing::RoomOpening, Timing::SeedRolling] {
        let mut config = fixture(timing);
        config.choices.as_object_mut().unwrap().remove("delay");
        let snapshot = Snapshot {
            teams: vec![1, 2],
            definitions: config.choices.clone(),
            preferences: HashMap::new(),
            resolved: [("option".into(), false)].into(),
            timing,
            selected_baseline: None,
        };
        assert_eq!(snapshot.scheduling_display(false, &config), "This match will be played on base settings");
    }
}

#[tokio::test]
async fn agreed_settings_and_random_outcomes_travel_with_the_seed() {
    let config = OwrEventConfig {
        choices: json!({
            "zw": {"label": "ZW", "settings": {"zw": true}},
            "flute": {"label": "Starting Flute", "start_inventory": ["Flute"]},
            "pseudoboots": {"label": "Pseudoboots", "settings": {"pseudoboots": true}},
            "hovering": {"value_labels": {"always": "Hovering/Moldorm Bouncing: allowed", "never": "Hovering/Moldorm Bouncing: banned"}},
            "delay": {"hidden_for_async": true, "value_labels": {"always": "No Delay", "never": "Stream delay"}}
        }),
        ..OwrEventConfig::default()
    };
    let mut snapshot = Snapshot {
        teams: vec![1, 2],
        definitions: config.choices.clone(),
        preferences: [("pseudoboots".into(), ChoiceValue::Always), ("delay".into(), ChoiceValue::Always)].into(),
        resolved: [("zw".into(), false), ("flute".into(), false), ("pseudoboots".into(), true), ("hovering".into(), false), ("delay".into(), true)].into(),
        timing: Timing::SeedRolling,
        selected_baseline: None,
    };
    let expected = "Choices resolved at seed reveal:\nPseudoboots: applied\nHovering/Moldorm Bouncing: banned";
    assert_eq!(snapshot.display(true), expected);
    assert_eq!(snapshot.display(false), format!("{expected}\nNo Delay"));

    // No random choices are required to deliver the agreed settings.
    let (tx, rx) = mpsc::channel(1);
    tx.send(SeedRollUpdate::Done {
        seed: seed::Data {
            seed_data: Some(seed::Files::AlttprDoorRando { uuid: Uuid::nil(), is_owr: false }.to_seed_data_base()),
            ..Default::default()
        },
        resolved_randoms: None,
        rsl_preset: None,
        version: None,
        unlock_spoiler_log: UnlockSpoilerLog::Never,
    }).await.unwrap();
    drop(tx);
    let mut updates = baselines::with_presentation(rx, Some(snapshot.seed_presentation(&config)));
    let SeedRollUpdate::Done { seed, .. } = updates.recv().await.unwrap() else { panic!() };
    let saved = seed.to_seed_data().unwrap();
    // Both async participants get the same summary from the persisted seed.
    for _part in 1..=2 {
        assert_eq!(baselines::seed_summary(&saved, true).as_deref(), Some(expected));
        assert_eq!(
            baselines::discord_summary(&baselines::seed_summary(&saved, true).unwrap()),
            "**Enabled:** Pseudoboots\n\n**Rules:** Hovering/Moldorm Bouncing: banned",
        );
    }
    snapshot.preferences.insert("flute".into(), ChoiceValue::Random);
    let summary = snapshot.display(true);
    assert!(summary.contains("Starting Flute: not applied"));
    assert!(!summary.contains("ZW"));
    assert!(!summary.contains("baseline unchanged"));
}

fn race(id: i64) -> Race {
    let mut first = Team::dummy();
    first.id = 1_i64.into();
    let mut second = Team::dummy();
    second.id = 2_i64.into();
    Race {
        id: id.into(),
        series: Series::AlttprDe,
        event: "choice-test".into(),
        source: cal::Source::Manual,
        entrants: Entrants::Two([
            Entrant::MidosHouseTeam(first),
            Entrant::MidosHouseTeam(second),
        ]),
        is_qualifier: false,
        qualifier_number: None,
        phase: None,
        round: None,
        game: Some(id as i16),
        scheduling_thread: None,
        schedule: RaceSchedule::Unscheduled,
        schedule_updated_at: None,
        fpa_invoked: false,
        breaks_used: false,
        draft: None,
        seed: seed::Data::default(),
        video_urls: HashMap::new(),
        restreamers: HashMap::new(),
        last_edited_by: None,
        last_edited_at: None,
        ignored: false,
        schedule_locked: false,
        notified: false,
        async_notified_1: false,
        async_notified_2: false,
        async_notified_3: false,
        discord_scheduled_event_id: None,
        volunteer_request_sent: false,
        volunteer_request_message_id: None,
        racetime_goal_slug: None,
        scheduling_deadline: None,
        restream_consent_required: false,
        custom_title: None,
        custom_create_room: true,
        custom_baseline: None,
        custom_match_id: None,
        companion_race_id: None,
    }
}

#[tokio::test]
async fn scheduling_without_choices_only_announces_the_baseline() {
    let pool = PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    pool.close().await;
    let race = race(1);
    let named_mode = json!({
        "baselines": {"open": {"label": "Open", "base_settings": {}}},
        "default_baseline": "open",
        "choices": {}
    });
    for (slug, config, draft_required, expected) in [
        ("owr", json!({"base_settings": {}}), false, None),
        ("mmr", json!({"version": "2.0.0-0", "settings": {"GameplaySettings.DrawHash": true}}), false, None),
        ("alttpr_dr", json!({"source": "mutual_choices", "base_settings": {}, "choices": {}}), false, None),
        ("owr", named_mode.clone(), false, Some("Baseline: Open")),
        ("owr", named_mode, true, Some("Baseline: awaiting mode draft")),
    ] {
        let kind = SeedGenType::from_db(Some(slug), Some(&config)).unwrap();
        for is_async in [false, true] {
            assert_eq!(kind.scheduling_thread_str(&pool, &race, None, is_async, draft_required, None).await.as_deref(), expected);
        }
    }
}

#[tokio::test]
#[ignore = "requires HTH_TEST_DATABASE_URL pointing to a *_test database; uses an isolated schema"]
async fn database_timing_retries_concurrency_and_per_game_storage() {
    let admin = event::configuration::test_pool().await;
    let schema = format!("choice_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let search_path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _| {
            let sql = search_path.clone();
            Box::pin(async move {
                sqlx::query(&sql).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&std::env::var("HTH_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE races (id BIGINT PRIMARY KEY, team1 BIGINT, team2 BIGINT, team3 BIGINT); CREATE TABLE teams (id BIGINT PRIMARY KEY, custom_choices JSONB); CREATE TABLE race_entrants (race BIGINT, team BIGINT);")
        .execute(&pool).await.unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/113_resolved_race_settings.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO teams VALUES (1, '{\"option\":\"random\",\"delay\":\"random\"}'), (2, '{\"option\":\"always\",\"delay\":\"random\"}')").execute(&pool).await.unwrap();
    for (id, timing) in [
        (1, Timing::RaceCreation),
        (2, Timing::RoomOpening),
        (3, Timing::SeedRolling),
    ] {
        sqlx::query("INSERT INTO races (id, team1, team2) VALUES ($1, 1, 2)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let race = race(id);
        let config = fixture(timing);
        let mut first = None;
        for stage in [
            Timing::RaceCreation,
            Timing::RoomOpening,
            Timing::SeedRolling,
        ] {
            let mut transaction = pool.begin().await.unwrap();
            let result = ensure(&mut transaction, &race, &config, stage)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
            assert_eq!(result.is_some(), stage >= timing);
            if let Some(result) = result {
                let original = first.get_or_insert_with(|| result.resolved.clone());
                assert_eq!(&result.resolved, original);
            }
        }
        // Simulate a new process and both async handlers requesting the same seed at once.
        let (a, b) = tokio::join!(
            for_seed(&pool, &race, &config),
            for_seed(&pool, &race, &config)
        );
        assert_eq!(a.unwrap().unwrap().resolved, first.clone().unwrap());
        assert_eq!(b.unwrap().unwrap().resolved, first.unwrap());
    }
    // A seed generated early must never enqueue a scheduling-thread announcement.
    sqlx::raw_sql("ALTER TABLE races ADD COLUMN series TEXT DEFAULT 'test', ADD COLUMN event TEXT DEFAULT 'test', ADD COLUMN scheduling_thread BIGINT DEFAULT 42, ADD COLUMN game SMALLINT, ADD COLUMN async_start1 TIMESTAMPTZ, ADD COLUMN seed_data JSONB DEFAULT '{}'::jsonb, ADD COLUMN ignored BOOLEAN DEFAULT FALSE; CREATE TABLE events (series TEXT, event TEXT, automated_asyncs BOOLEAN, enter_flow JSONB); INSERT INTO events VALUES ('test', 'test', TRUE, NULL);")
        .execute(&pool).await.unwrap();
    let pending = sqlx::query_as::<_, (i64, Json<Snapshot>, i64, Option<i16>, bool)>(PENDING_ANNOUNCEMENTS)
        .fetch_all(&pool).await.unwrap();
    assert_eq!(pending.iter().map(|(race, ..)| *race).collect_vec(), vec![1]);
    for id in [2_i64, 3] {
        let kind = SeedGenType::Owr { config: fixture(if id == 2 { Timing::RoomOpening } else { Timing::SeedRolling }), build: OwrBuild::Regular };
        assert_eq!(kind.scheduling_thread_str(&pool, &race(id), None, true, false, None).await.as_deref(), Some("Random Choice: Option"));
        let mut connection = pool.acquire().await.unwrap();
        assert_eq!(kind.settings_display_str(&mut connection, &race(id), &[], None).await.as_deref(), Some("Random Choice: No delay, Option"));
        let mut finished = race(id);
        finished.schedule = RaceSchedule::Live { start: Utc::now(), end: Some(Utc::now()), room: None };
        let expected = read(&pool, finished.id).await.unwrap().unwrap().display(false);
        assert_eq!(kind.settings_display_str(&mut connection, &finished, &[], None).await.as_deref(), Some(expected.as_str()));
    }
    // A concurrent first resolution must also choose only once.
    sqlx::query("INSERT INTO races (id, team1, team2) VALUES (4, 1, 2)")
        .execute(&pool)
        .await
        .unwrap();
    let game4 = race(4);
    let config = fixture(Timing::SeedRolling);
    let kind = SeedGenType::Owr { config: config.clone(), build: OwrBuild::Regular };
    assert_eq!(kind.scheduling_thread_str(&pool, &game4, None, true, false, None).await.as_deref(), Some("Random Choice: Option"));
    assert!(read(&pool, game4.id).await.unwrap().is_none());
    let (a, b) = tokio::join!(
        for_seed(&pool, &game4, &config),
        for_seed(&pool, &game4, &config)
    );
    assert_eq!(a.unwrap().unwrap().resolved, b.unwrap().unwrap().resolved);
    // Resolve before drafting, then select a mode without rerolling or invalidating
    // the original full definitions. The unused mode must disappear from delivery.
    let mut named = fixture(Timing::RaceCreation);
    named.baselines = Some(serde_json::from_value(json!({
        "a": {"label": "Mode A", "base_settings": {}},
        "b": {"label": "Mode B", "base_settings": {}}
    })).unwrap());
    named.choices["option"]["baselines"] = json!(["a"]);
    named.choices["delay"]["baselines"] = json!(["b"]);
    sqlx::query("INSERT INTO races (id, team1, team2) VALUES (6, 1, 2)").execute(&pool).await.unwrap();
    let game6 = race(6);
    let mut tx = pool.begin().await.unwrap();
    let before_draft = ensure(&mut tx, &game6, &named, Timing::RaceCreation).await.unwrap().unwrap();
    tx.commit().await.unwrap();
    assert!(before_draft.display(false).contains("If a is selected:"));
    assert!(before_draft.display(false).contains("If b is selected:"));
    sqlx::query("UPDATE races SET resolved_settings = jsonb_set(resolved_settings, '{announced}', 'true') WHERE id = 6").execute(&pool).await.unwrap();
    let selected = named.select(Some("a")).unwrap();
    let after_draft = for_seed(&pool, &game6, &selected).await.unwrap().unwrap();
    assert_eq!(after_draft.resolved, before_draft.resolved);
    assert_eq!(after_draft.definitions, named.choices);
    assert!(after_draft.display(false).contains("Baseline: Mode A"));
    assert!(!after_draft.display(false).contains("delay"));
    assert!(!after_draft.display(false).contains("If b"));
    assert!(sqlx::query_scalar::<_, bool>("SELECT (resolved_settings->>'announced')::boolean FROM races WHERE id = 6").fetch_one(&pool).await.unwrap());
    assert_eq!(read(&pool, game6.id).await.unwrap().unwrap().selected_baseline, after_draft.selected_baseline);
    assert_eq!(for_seed(&pool, &game6, &selected).await.unwrap().unwrap().resolved, before_draft.resolved);
    assert!(for_seed(&pool, &game6, &named.select(Some("b")).unwrap()).await.is_err());
    let original = read(&pool, game4.id).await.unwrap().unwrap();
    sqlx::query("UPDATE teams SET custom_choices = '{}'::jsonb")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        for_seed(&pool, &game4, &config)
            .await
            .unwrap()
            .unwrap()
            .resolved,
        original.resolved
    );
    // The next game uses the new preferences; existing games remain untouched.
    sqlx::query("INSERT INTO races (id, team1, team2) VALUES (5, 1, 2)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        for_seed(&pool, &race(5), &config)
            .await
            .unwrap()
            .unwrap()
            .resolved
            .values()
            .all(|enabled| !enabled)
    );
    let mut connection = pool.acquire().await.unwrap();
    assert_eq!(kind.settings_display_str(&mut connection, &race(5), &[], None).await.as_deref(), Some("Agreed on: Use stream delay"));
    // Later preference edits must not alter the public summary of a saved race.
    assert_eq!(kind.settings_display_str(&mut connection, &game4, &[], None).await.as_deref(), Some("Random Choice: No delay, Option"));
    drop(connection);
    // Base settings still have a tooltip after early seed generation, for both generators.
    let mut base_config = config.clone();
    base_config.choices.as_object_mut().unwrap().remove("delay");
    sqlx::query("INSERT INTO races (id, team1, team2) VALUES (7, 1, 2)").execute(&pool).await.unwrap();
    for_seed(&pool, &race(7), &base_config).await.unwrap().unwrap();
    for slug in ["owr", "alttpr_dr", "alttpr_dr_latest"] {
        let mut value = serde_json::to_value(&base_config).unwrap();
        value["source"] = json!("mutual_choices");
        let kind = SeedGenType::from_db(Some(slug), Some(&value)).unwrap();
        let mut connection = pool.acquire().await.unwrap();
        assert_eq!(kind.settings_display_str(&mut connection, &race(7), &[], None).await.as_deref(), Some("This match will be played on base settings"));
    }
    let no_preference_race = race(8);
    sqlx::query("INSERT INTO events VALUES ($1, $2, FALSE, $3)")
        .bind(no_preference_race.series)
        .bind(&*no_preference_race.event)
        .bind(json!({"requirements": [{"type": "radioChoice", "key": "option", "label": "Option", "allowNoPreference": true}]}))
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE teams SET custom_choices = CASE WHEN id = 1 THEN $1 ELSE $2 END")
        .bind(json!({"option": event::enter::NO_PREFERENCE, "delay": event::enter::NO_PREFERENCE}))
        .bind(json!({"option": "always", "delay": "always"}))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO races (id, team1, team2) VALUES (8, 1, 2)").execute(&pool).await.unwrap();
    let snapshot = for_seed(&pool, &no_preference_race, &config).await.unwrap().unwrap();
    assert!(snapshot.resolved["option"]);
    assert!(!snapshot.resolved["delay"]);
    sqlx::query("UPDATE races SET team2 = 3 WHERE id = 4")
        .execute(&pool)
        .await
        .unwrap();
    assert!(for_seed(&pool, &game4, &config).await.is_err());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
