use super::*;

// Phase IDs and ranks from the Main Bracket set between AstroFelipe and homemadebeer.
const GROUPS: i64 = 2395860;
const BRACKET: i64 = 2395861;

fn entrant(id: &str, group_seed: i64, bracket_seed: i64) -> serde_json::Value {
    json!({
        "id": id, "initialSeedNum": group_seed, "seeds": [
            {"phase": {"id": GROUPS}, "seedNum": group_seed},
            {"phase": {"id": BRACKET}, "seedNum": bracket_seed}
        ]
    })
}

#[test]
fn bracket_seed_requires_two_distinct_ranks_in_the_sets_phase() {
    let phase = |bracket_type: &str| {
        serde_json::from_value(json!({
            "bracketType": bracket_type, "phase": {"id": BRACKET}
        }))
        .unwrap()
    };
    let astro = serde_json::from_value(entrant("astro", 30, 14)).unwrap();
    let mut opponent: event_sets_query::EventSetsQueryEventSetsNodesSlotsEntrant =
        serde_json::from_value(entrant("beer", 14, 19)).unwrap();
    for bracket_type in [
        "SINGLE_ELIMINATION",
        "DOUBLE_ELIMINATION",
        "ELIMINATION_ROUNDS",
    ] {
        let group = phase(bracket_type);
        assert!(matches!(
            ImportDraftSeeding::from_slots(true, Some(&group), [&opponent, &astro]),
            Ok(ImportDraftSeeding::Bracket {
                first_slot_is_higher: false
            })
        ));
    }
    let bracket = phase("SINGLE_ELIMINATION");
    let groups = phase("ROUND_ROBIN");
    for (enabled, group) in [(true, &groups), (false, &bracket)] {
        assert!(matches!(
            ImportDraftSeeding::from_slots(enabled, Some(group), [&astro, &opponent]),
            Ok(ImportDraftSeeding::EventDefault(Some([30, 14])))
        ));
    }
    for invalid in [Some(14), Some(0), None] {
        opponent.seeds.as_mut().unwrap()[1]
            .as_mut()
            .unwrap()
            .seed_num = invalid;
        assert!(matches!(
            ImportDraftSeeding::from_slots(true, Some(&bracket), [&astro, &opponent]),
            Err(ImportSkipReason::InvalidPhaseSeeds)
        ));
    }
    opponent.seeds.as_mut().unwrap().pop();
    assert!(matches!(
        ImportDraftSeeding::from_slots(true, Some(&bracket), [&astro, &opponent]),
        Err(ImportSkipReason::InvalidPhaseSeeds)
    ));
}

#[tokio::test]
#[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
async fn bracket_seed_import_and_reset_use_the_entrants_phase_rank_every_round() {
    let pool = event::configuration::test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    let slug = "draft-bracket-test";
    let config = json!({
        "label": "mode", "can_defer": true,
        "options": [{"display_name":"A","preset":"a"}, {"display_name":"B","preset":"b"}, {"display_name":"C","preset":"c"}],
        "order": [{"phase":"pick","team":"high_seed"}, {"phase":"pick","team":"low_seed"}]
    });
    sqlx::query("INSERT INTO events (series,event,display_name,team_config,qualifier_mode,draft_kind,draft_config,startgg_bracket_draft_seeding) VALUES ('alttprmain',$1,'Draft test','solo','pooled_by_mode','ban_pick',$2,true)")
        .bind(slug).bind(config).execute(&mut *tx).await.unwrap();
    let event = event::Data::new(&mut tx, Series::AlttprMain, slug)
        .await
        .unwrap()
        .unwrap();
    let mut teams = Vec::new();
    for (id, rank) in [("astro", 30_i16), ("beer", 14), ("next", 32)] {
        let team = Id::<Teams>::new(&mut tx).await.unwrap();
        sqlx::query("INSERT INTO teams (id,series,event,startgg_id,qualifier_rank) VALUES ($1,'alttprmain',$2,$3,$4)")
            .bind(i64::from(team)).bind(slug).bind(id).bind(rank).execute(&mut *tx).await.unwrap();
        teams.push(Team::from_id(&mut tx, team).await.unwrap().unwrap());
    }
    let set = |round, slots: [serde_json::Value; 2]| {
        json!({
            "id": format!("bracket-test-{round}"), "round": round, "setGamesType": 1,
            "phaseGroup": {"phase": {"id": BRACKET, "name": "Main Bracket"}, "bracketType": "SINGLE_ELIMINATION",
                "rounds": [{"number": round, "bestOf": 3}]},
            "slots": slots.map(|entrant| json!({"entrant": entrant}))
        })
    };
    let astro = entrant("astro", 30, 14);
    let sets = [
        set(1, [astro.clone(), entrant("beer", 14, 19)]),
        set(2, [astro.clone(), entrant("next", 32, 8)]),
        set(3, [astro, entrant("beer", 14, 14)]),
    ];
    let response = serde_json::from_value(
        json!({"event":{"sets":{"pageInfo":{"totalPages":1},"nodes":sets}}}),
    )
    .unwrap();
    let variables = event_sets_query::Variables {
        event_slug: slug.into(),
        page: 1,
        include_phase_seeds: true,
    };
    lock!(cache = CACHE; {
        cache.1.entry::<QueryCache<EventSetsQuery>>().or_default().insert(variables, (Instant::now(), response));
    });
    let mut config: serde_json::Value =
        serde_json::from_str(include_str!("../../cfg/hth.json.example")).unwrap();
    config["discord"]["clientID"] = json!("1");
    let config = serde_json::from_value(config).unwrap();
    let client = reqwest::Client::new();
    let (races, skipped) = races_to_import(&mut tx, &client, &config, &event, slug, None)
        .await
        .unwrap();
    invalidate_event_sets(slug).await;
    assert!(
        matches!(&skipped[..], [(id, ImportSkipReason::InvalidPhaseSeeds)] if id.0 == "bracket-test-3")
    );
    assert_eq!(races.len(), 2);
    let kind = event.draft_kind().unwrap();
    for (race, high, low) in [
        (&races[0], &teams[0], &teams[1]),
        (&races[1], &teams[2], &teams[0]),
    ] {
        assert_eq!(race.game, Some(3));
        let mut draft = race.draft.clone().unwrap();
        assert!(draft.is_active_team(&kind, Some(1), high.id).await.unwrap());
        draft
            .apply(
                &kind,
                Some(1),
                &mut draft::MessageContext::None,
                draft::Action::Defer,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(draft.is_active_team(&kind, Some(1), low.id).await.unwrap());
        let saved: Draft = serde_json::from_value(serde_json::to_value(draft).unwrap()).unwrap();
        let reset = saved
            .reset(&mut tx, &client, &kind, &event, [low, high])
            .await
            .unwrap();
        assert!(
            reset.bracket_seeded && reset.is_active_team(&kind, Some(1), high.id).await.unwrap()
        );
    }
    tx.rollback().await.unwrap();
}
