use {
    super::enter::{ChoiceLockTiming, Requirement},
    crate::prelude::*,
    sqlx::types::Json,
    tokio::time::timeout,
};

/// A live room with a signup preference shows the result even when its delay is zero.
pub(crate) async fn live_room_delay(
    transaction: &mut Transaction<'_, Postgres>,
    room: &cal::Event,
    event: &event::Data<'_>,
    companion: Option<&Race>,
) -> sqlx::Result<Option<Duration>> {
    let Some(choice) = StreamDelayChoice::for_event(event) else {
        return Ok(None);
    };
    if !matches!(room.kind, cal::EventKind::Normal) {
        return Ok(None);
    }
    let duration = room.race.stream_delay(event);
    if duration.is_zero()
        || choice
            .race_uses_delay(transaction, &room.race, companion, event.allows_no_preference(choice.key()))
            .await?
    {
        Ok(Some(duration))
    } else {
        Ok(Some(Duration::ZERO))
    }
}

pub(crate) fn room_notice(delay: Duration) -> String {
    if delay.is_zero() {
        "No stream delay for this race.".to_owned()
    } else {
        format!(
            "Use a stream delay of {} ({} seconds) for this race.",
            English.format_duration(delay, true),
            delay.as_secs()
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StreamDelayChoice {
    OptOut,
    OptIn,
}

/// Empty when any matchup has unidentified entrants, who cannot give unanimous consent.
pub(crate) fn matchup_team_ids(race: &Race, companion: Option<&Race>) -> Vec<Id<Teams>> {
    let mut ids = Vec::new();
    for race in iter::once(race).chain(companion) {
        let previous_count = ids.len();
        if let Some(teams) = race.teams_opt() {
            ids.extend(teams.map(|team| team.id));
        }
        if ids.len() == previous_count {
            return Vec::new();
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(crate) async fn load_answers(
    transaction: &mut Transaction<'_, Postgres>,
    team_ids: &[i64],
) -> sqlx::Result<HashMap<Id<Teams>, serde_json::Value>> {
    Ok(sqlx::query_as::<_, (Id<Teams>, serde_json::Value)>(
        "SELECT id, custom_choices FROM teams WHERE id = ANY($1)",
    )
    .bind(team_ids)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect())
}

impl StreamDelayChoice {
    pub(crate) fn is_key(key: &str) -> bool {
        key == Self::OptOut.key() || key == Self::OptIn.key()
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::OptOut => "no_delay",
            Self::OptIn => "stream_delay",
        }
    }

    pub(crate) fn for_event(event: &event::Data<'_>) -> Option<Self> {
        // Keep the existing opt-out behavior for manually configured flows containing both keys.
        [Self::OptOut, Self::OptIn]
            .into_iter()
            .find(|choice| event.has_custom_choice(choice.key()))
    }

    pub(super) fn scheduled_for_flow(flow: &super::enter::Flow) -> Option<Self> {
        let (choice, timing) = [Self::OptOut, Self::OptIn].into_iter().find_map(|choice| {
            flow.iter_requirements().find_map(|req| match req {
                Requirement::BooleanChoice {
                    key, lock_timing, ..
                }
                | Requirement::RadioChoice {
                    key, lock_timing, ..
                } if key == choice.key() => Some((choice, *lock_timing)),
                _ => None,
            })
        })?;
        (timing == ChoiceLockTiming::ScheduledLiveRace).then_some(choice)
    }

    pub(super) fn conflicts_with_seed(
        self,
        generator: Option<&racetime_bot::seed_gen_type::SeedGenType>,
    ) -> bool {
        use racetime_bot::seed_gen_type::{AlttprDrSource, SeedGenType};
        if matches!(
            generator,
            Some(SeedGenType::AlttprDoorRando {
                source: AlttprDrSource::Boothisman,
                ..
            })
        ) {
            return true;
        }
        generator
            .and_then(racetime_bot::choice_resolution::config)
            .and_then(|config| config.choices.get(self.key()))
            .is_some_and(|entry| racetime_bot::choice_entry_affects_seed(Some(entry)))
    }

    pub(crate) fn scheduled_for_event(event: &event::Data<'_>) -> Option<Self> {
        Self::scheduled_for_flow(event.enter_flow.as_ref()?)
            .filter(|choice| !choice.conflicts_with_seed(event.seed_gen_type.as_ref()))
    }

    fn combine(self, first: bool, second: bool) -> bool {
        match self {
            Self::OptOut => first || second,
            Self::OptIn => first && second,
        }
    }

    fn uses_delay<'a>(
        self,
        team_count: usize,
        answers: impl Iterator<Item = Option<&'a str>>,
        allow_no_preference: bool,
    ) -> bool {
        let (agreed, abstained) = answers.fold((0, 0), |(agreed, abstained), answer| match answer {
            Some("yes" | "always") => (agreed + 1, abstained),
            Some(super::enter::NO_PREFERENCE) if allow_no_preference => (agreed, abstained + 1),
            _ => (agreed, abstained),
        });
        let unanimous = agreed > 0 && agreed + abstained == team_count;
        match self {
            Self::OptOut => !unanimous,
            Self::OptIn => unanimous,
        }
    }

    pub(crate) async fn race_uses_delay(
        self,
        transaction: &mut Transaction<'_, Postgres>,
        race: &Race,
        companion: Option<&Race>,
        allow_no_preference: bool,
    ) -> sqlx::Result<bool> {
        if let Some(uses_delay) = frozen_decisions(transaction, &[i64::from(race.id)])
            .await?
            .get(&race.id)
        {
            return Ok(*uses_delay);
        }
        let teams = matchup_team_ids(race, companion);
        let ids = teams.iter().copied().map(i64::from).collect_vec();
        let answers = load_answers(transaction, &ids).await?;
        Ok(self.teams_use_delay(&teams, &answers, allow_no_preference))
    }

    pub(crate) fn teams_use_delay(
        self,
        teams: &[Id<Teams>],
        answers: &HashMap<Id<Teams>, serde_json::Value>,
        allow_no_preference: bool,
    ) -> bool {
        self.uses_delay(
            teams.len(),
            teams
                .iter()
                .map(|id| answers.get(id)?.get(self.key())?.as_str()),
            allow_no_preference,
        )
    }
}

pub(crate) async fn frozen_decisions(
    transaction: &mut Transaction<'_, Postgres>,
    races: &[i64],
) -> sqlx::Result<HashMap<Id<Races>, bool>> {
    Ok(sqlx::query_as::<_, (Id<Races>, bool)>(
        r#"SELECT id, (resolved_settings #>> '{stream_delay,uses_delay}')::boolean
           FROM races WHERE id = ANY($1)
             AND start IS NOT NULL AND resolved_settings ? 'stream_delay'"#,
    )
    .bind(races)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect())
}

pub(crate) async fn lock_event(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(132921457, hashtext($1))")
        .bind(format!("{}/{event}", series.slug()))
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(super) async fn refresh_configuration(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
) -> sqlx::Result<()> {
    let Some(event) = event::Data::new(transaction, series, event)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?
    else {
        return Ok(());
    };
    if let Some(choice) = StreamDelayChoice::scheduled_for_event(&event) {
        synchronize(transaction, &event, choice).await?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DelayDecision {
    choice_key: String,
    team_ids: Vec<i64>,
    individual_uses_delay: bool,
    uses_delay: bool,
}

#[derive(sqlx::FromRow)]
struct RacePreference {
    id: i64,
    companion: Option<i64>,
    thread: Option<i64>,
    game: Option<i16>,
    team_ids: Vec<i64>,
    previous: Option<Json<DelayDecision>>,
}

async fn matchups(
    transaction: &mut Transaction<'_, Postgres>,
    event: &event::Data<'_>,
    scheduled: bool,
) -> sqlx::Result<Vec<RacePreference>> {
    sqlx::query_as::<_, RacePreference>(
        r#"SELECT r.id, COALESCE(r.companion_race_id, primary_race.id) AS companion,
                  r.scheduling_thread AS thread, r.game,
                  CASE
                      WHEN (r.team1 IS NULL AND (r.p1 IS NOT NULL OR r.p1_discord IS NOT NULL))
                        OR (r.team2 IS NULL AND (r.p2 IS NOT NULL OR r.p2_discord IS NOT NULL))
                        OR (r.team3 IS NULL AND r.p3 IS NOT NULL)
                      THEN ARRAY[]::bigint[]
                      ELSE ARRAY(
                          SELECT team FROM (
                              SELECT unnest(ARRAY[r.team1, r.team2, r.team3]) AS team
                              UNION SELECT team FROM race_entrants WHERE race = r.id
                          ) entrants WHERE team IS NOT NULL ORDER BY team
                      )
                  END AS team_ids,
                  r.resolved_settings #> '{stream_delay}' AS previous
           FROM races r LEFT JOIN races primary_race ON primary_race.companion_race_id = r.id
           WHERE r.series = $1 AND r.event = $2 AND NOT r.ignored AND r.end_time IS NULL
             AND r.async_start1 IS NULL AND r.async_start2 IS NULL AND r.async_start3 IS NULL
             AND ((r.start IS NOT NULL AND $3) OR (r.start IS NULL AND NOT $3 AND r.scheduling_thread IS NOT NULL))
             AND (r.team1 IS NOT NULL OR r.team2 IS NOT NULL OR r.team3 IS NOT NULL
                  OR r.p2 IS NOT NULL OR r.p2_discord IS NOT NULL
                  OR EXISTS (SELECT 1 FROM race_entrants WHERE race = r.id))"#,
    )
    .bind(event.series)
    .bind(event.event.as_ref())
    .bind(scheduled)
    .fetch_all(&mut **transaction)
    .await
}

/// Save the live agreement once per matchup. The individual agreement also lets
/// organizers combine or separate scheduled races that share a race room.
pub(crate) async fn synchronize(
    transaction: &mut Transaction<'_, Postgres>,
    event: &event::Data<'_>,
    choice: StreamDelayChoice,
) -> sqlx::Result<()> {
    let rows = matchups(transaction, event, true).await?;
    let ids = rows
        .iter()
        .flat_map(|row| row.team_ids.iter().copied())
        .unique()
        .collect_vec();
    let answers = load_answers(transaction, &ids).await?;
    let allow_no_preference = event.allows_no_preference(choice.key());
    let decisions = rows
        .iter()
        .map(|row| {
            let frozen = row.previous.as_deref().filter(|previous| {
                previous.choice_key == choice.key() && previous.team_ids == row.team_ids
            });
            let uses_delay = frozen.map_or_else(
                || {
                    let teams = row.team_ids.iter().copied().map(Id::from).collect_vec();
                    choice.teams_use_delay(&teams, &answers, allow_no_preference)
                },
                |previous| previous.individual_uses_delay,
            );
            (row.id, uses_delay)
        })
        .collect::<HashMap<_, _>>();
    for row in rows {
        let individual = decisions[&row.id];
        let uses_delay = row
            .companion
            .and_then(|id| decisions.get(&id))
            .map_or(individual, |&other| choice.combine(individual, other));
        let decision = DelayDecision {
            choice_key: choice.key().to_owned(),
            team_ids: row.team_ids,
            individual_uses_delay: individual,
            uses_delay,
        };
        if row.previous.as_deref() != Some(&decision) {
            sqlx::query(
                r#"UPDATE races SET resolved_settings = jsonb_set(
                       COALESCE(resolved_settings, '{}'::jsonb), '{stream_delay}', $2::jsonb
                   ) WHERE id = $1"#,
            )
            .bind(row.id)
            .bind(Json(&decision))
            .execute(&mut **transaction)
            .await?;
        }
    }
    // Drop a freeze when a race is switched to async or its live start is removed.
    // A completed race keeps its last recorded decision for historical displays.
    sqlx::query(
        r#"UPDATE races SET resolved_settings = resolved_settings - 'stream_delay'
           WHERE series = $1 AND event = $2 AND start IS NULL AND end_time IS NULL
             AND resolved_settings ? 'stream_delay'"#,
    )
    .bind(event.series)
    .bind(event.event.as_ref())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

pub(super) struct DelayNotice {
    thread: ChannelId,
    content: String,
}

pub(crate) fn delay_label(duration: Duration, uses_delay: bool) -> String {
    if uses_delay && !duration.is_zero() {
        English.format_duration(duration, true).to_string()
    } else {
        "no delay".to_owned()
    }
}

pub(super) async fn preference_notices(
    transaction: &mut Transaction<'_, Postgres>,
    event: &event::Data<'_>,
    choice: StreamDelayChoice,
    team: Id<Teams>,
    new_answer: Option<&str>,
) -> sqlx::Result<Vec<DelayNotice>> {
    let delay = event.invitational_stream_delay;
    if delay.is_zero() {
        return Ok(Vec::new());
    }
    let team_id = i64::from(team);
    let matchups = matchups(transaction, event, false)
        .await?
        .into_iter()
        .filter(|race| race.team_ids.contains(&team_id))
        .collect_vec();
    let ids = matchups
        .iter()
        .flat_map(|race| race.team_ids.iter().copied())
        .unique()
        .collect_vec();
    let answers = load_answers(transaction, &ids).await?;
    let allow_no_preference = event.allows_no_preference(choice.key());
    let old_answer = |id| answers.get(&Id::from(id))?.get(choice.key())?.as_str();
    let mut notices = Vec::new();
    for race in matchups {
        let before = choice.uses_delay(
            race.team_ids.len(),
            race.team_ids.iter().copied().map(old_answer),
            allow_no_preference,
        );
        let after = choice.uses_delay(
            race.team_ids.len(),
            race.team_ids.iter().copied().map(|id| {
                if id == team_id {
                    new_answer
                } else {
                    old_answer(id)
                }
            }),
            allow_no_preference,
        );
        if before != after {
            let game = race
                .game
                .map_or_else(String::new, |game| format!("Game {game} · "));
            notices.push(DelayNotice {
                thread: ChannelId::new(
                    race.thread.expect("unscheduled matchups have threads") as u64
                ),
                content: format!(
                    "{game}Stream delay changed from {} to {}.",
                    delay_label(delay, before),
                    delay_label(delay, after)
                ),
            });
        }
    }
    Ok(notices)
}

pub(super) async fn publish_notices(ctx: &RwFuture<DiscordCtx>, notices: Vec<DelayNotice>) {
    if notices.is_empty() {
        return;
    }
    let ctx = ctx.read().await.clone();
    tokio::spawn(async move {
        for notice in notices {
            let result = timeout(
                Duration::from_secs(10),
                notice.thread.say(&ctx, notice.content),
            )
            .await;
            if !matches!(result, Ok(Ok(_))) {
                log::warn!(
                    "Could not post a stream delay update in {}: {result:?}",
                    notice.thread
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stream_delay_can_opt_in_to_scheduling_time() {
        let flow = |key, timing| {
            json!({"requirements": [{
                "type": "radioChoice", "label": "Delay", "key": key, "lockTiming": timing
            }]})
        };
        for key in ["no_delay", "stream_delay"] {
            let default = serde_json::from_value(flow(key, "schedulingThread")).unwrap();
            assert!(StreamDelayChoice::scheduled_for_flow(&default).is_none());
            let opted_in = serde_json::from_value(flow(key, "scheduledLiveRace")).unwrap();
            assert_eq!(
                StreamDelayChoice::scheduled_for_flow(&opted_in)
                    .unwrap()
                    .key(),
                key
            );
        }
        assert!(
            serde_json::from_value::<super::super::enter::Flow>(flow(
                "hard_mode",
                "scheduledLiveRace"
            ))
            .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
    async fn scheduling_freezes_the_delay_and_each_unfinished_live_race_counts() {
        let pool = event::configuration::test_pool().await;
        let mut tx = pool.begin().await.unwrap();
        let slug = format!("delay-{:012x}", rng().random::<u64>() >> 16);
        sqlx::query("INSERT INTO events (series, event, display_name, team_config, enter_flow, invitational_stream_delay) VALUES ('xkeys', $1, 'Delay test', 'solo', $2, INTERVAL '10 minutes')")
            .bind(&slug)
            .bind(json!({"requirements": [{"type":"booleanChoice", "label":"Delay", "key":"no_delay", "lockTiming":"scheduledLiveRace", "allowNoPreference":true}]}))
            .execute(&mut *tx).await.unwrap();
        let ids = [rng().random::<i64>(), rng().random()];
        sqlx::query("INSERT INTO teams (id, series, event, custom_choices) SELECT id, 'xkeys', $2, '{\"no_delay\": \"yes\"}'::jsonb FROM unnest($1::bigint[]) AS id")
            .bind(&ids[..]).bind(&slug).execute(&mut *tx).await.unwrap();
        let races = [rng().random::<i64>(), rng().random()];
        sqlx::query("INSERT INTO races (id, series, event, team1, team2, scheduling_thread) SELECT id, 'xkeys', $2, $3, $4, 100 FROM unnest($1::bigint[]) AS id")
            .bind(&races[..]).bind(&slug).bind(ids[0]).bind(ids[1]).execute(&mut *tx).await.unwrap();
        let event = event::Data::new(&mut tx, Series::Crosskeys, slug.as_str())
            .await
            .unwrap()
            .unwrap();
        let choice = StreamDelayChoice::scheduled_for_event(&event).unwrap();
        let notices = preference_notices(&mut tx, &event, choice, ids[1].into(), Some(super::super::enter::NO_PREFERENCE))
            .await
            .unwrap();
        assert!(notices.is_empty());
        sqlx::query("UPDATE teams SET custom_choices = $1 WHERE id = $2")
            .bind(json!({"no_delay": super::super::enter::NO_PREFERENCE}))
            .bind(ids[1])
            .execute(&mut *tx)
            .await
            .unwrap();
        lock_event(&mut tx, event.series, &slug).await.unwrap();
        let team = Id::from(ids[0]);
        let state = super::super::team_choice_races(&mut tx, event.series, &slug, team)
            .await
            .unwrap();
        assert!(state.0);
        assert!(!state.1);
        assert!(!super::super::signup_choice_locked(
            choice.key(),
            false,
            Some(choice),
            state
        ));
        assert!(super::super::signup_choice_locked(
            "other",
            false,
            Some(choice),
            state
        ));
        assert!(super::super::signup_choice_locked(
            choice.key(),
            true,
            Some(choice),
            state
        ));
        synchronize(&mut tx, &event, choice).await.unwrap();
        assert!(frozen_decisions(&mut tx, &races).await.unwrap().is_empty());
        sqlx::query("UPDATE races SET start = NOW() WHERE id = $1")
            .bind(races[0])
            .execute(&mut *tx)
            .await
            .unwrap();
        synchronize(&mut tx, &event, choice).await.unwrap();
        let notices = preference_notices(&mut tx, &event, choice, ids[1].into(), None)
            .await
            .unwrap();
        assert_eq!(notices.len(), 1);
        sqlx::query("UPDATE teams SET custom_choices = '{}'::jsonb WHERE id = $1")
            .bind(ids[1])
            .execute(&mut *tx)
            .await
            .unwrap();
        synchronize(&mut tx, &event, choice).await.unwrap();
        let decisions = frozen_decisions(&mut tx, &races).await.unwrap();
        assert_eq!(decisions, HashMap::from([(races[0].into(), false)]));
        sqlx::query("UPDATE races SET start = NOW() WHERE id = $1")
            .bind(races[1])
            .execute(&mut *tx)
            .await
            .unwrap();
        synchronize(&mut tx, &event, choice).await.unwrap();
        for (i, race) in races.into_iter().enumerate() {
            sqlx::query("UPDATE races SET end_time = NOW() WHERE id = $1")
                .bind(race)
                .execute(&mut *tx)
                .await
                .unwrap();
            let state = super::super::team_choice_races(&mut tx, event.series, &slug, team)
                .await
                .unwrap();
            assert_eq!(state.1, i == 0);
        }
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
    async fn stream_delay_in_cross_event_and_event_race_tables() {
        let pool = event::configuration::test_pool().await;
        let mut tx = pool.begin().await.unwrap();
        let slug = format!("delay-{:012x}", rng().random::<u64>() >> 16);
        sqlx::query("INSERT INTO events (series, event, display_name, team_config) VALUES ('xkeys', $1, 'Delay test', 'solo')")
            .bind(&slug).execute(&mut *tx).await.unwrap();
        let teams: [i64; 4] = rng().random();
        sqlx::query("INSERT INTO teams (id, series, event, name) SELECT id, 'xkeys', $1, 'Runner' FROM unnest($2::bigint[]) AS id")
            .bind(&slug).bind(&teams[..]).execute(&mut *tx).await.unwrap();
        let [primary, companion]: [i64; 2] = rng().random();
        for (id, runners, linked) in [
            (companion, &teams[2..], None),
            (primary, &teams[..2], Some(companion)),
        ] {
            sqlx::query("INSERT INTO races (id, series, event, start, team1, team2, companion_race_id) VALUES ($1, 'xkeys', $2, NOW(), $3, $4, $5)")
                .bind(id).bind(&slug).bind(runners[0]).bind(runners[1]).bind(linked).execute(&mut *tx).await.unwrap();
        }
        let http = reqwest::Client::new();
        let primary = Race::from_id(&mut tx, &http, primary.into()).await.unwrap();
        let companion = Race::from_id(&mut tx, &http, companion.into())
            .await
            .unwrap();
        let uri = Origin(rocket::http::uri::Origin::parse("/").unwrap());
        for (key, last_answer, minutes, expected) in [
            (None, None, 10, true),
            (Some("no_delay"), Some("yes"), 10, false),
            (Some("no_delay"), Some("no"), 10, true),
            (Some("no_delay"), None, 10, true),
            (Some("stream_delay"), Some("yes"), 10, true),
            (Some("stream_delay"), Some("no"), 10, false),
            (Some("stream_delay"), None, 10, false),
            (Some("stream_delay"), Some("yes"), 0, false),
        ] {
            let flow = key.map(|key| json!({"requirements": [{"type":"booleanChoice", "label":"Delay", "key":key}]}));
            sqlx::query("UPDATE events SET enter_flow = $2, invitational_stream_delay = make_interval(mins => $3) WHERE series = 'xkeys' AND event = $1")
                .bind(&slug).bind(flow).bind(minutes).execute(&mut *tx).await.unwrap();
            if let Some(key) = key {
                sqlx::query("UPDATE teams SET custom_choices = CASE WHEN id = $2 THEN $3::jsonb ELSE $4::jsonb END WHERE series = 'xkeys' AND event = $1")
                    .bind(&slug).bind(teams[3]).bind(last_answer.map_or(json!({}), |answer| json!({key: answer})))
                    .bind(json!({key: "yes"})).execute(&mut *tx).await.unwrap();
            }
            let event = primary.event(&mut tx).await.unwrap();
            for (race, scope) in [(&primary, None), (&companion, Some(&event))] {
                let table = cal::race_table(
                    &mut tx,
                    None,
                    &http,
                    &uri,
                    scope,
                    cal::RaceTableOptions {
                        show_multistreams: scope.is_some(),
                        can_edit: false,
                        show_restream_consent: false,
                        import_ctx: None,
                        concluded_asyncs: &[],
                    },
                    std::slice::from_ref(race),
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    table.0.contains("stream delay"),
                    expected,
                    "{key:?} {last_answer:?} {minutes}m on race {}",
                    race.id
                );
                if expected {
                    assert!(table.0.contains("+ 10m stream delay"));
                }
            }
        }
        tx.rollback().await.unwrap();
    }

    #[test]
    fn stream_delay_room_notice_includes_the_duration_or_explicitly_says_zero() {
        assert_eq!(
            room_notice(Duration::ZERO),
            "No stream delay for this race."
        );
        assert!(room_notice(Duration::from_secs(600)).contains("600 seconds"));
    }

    #[test]
    fn stream_delay_requires_unanimous_agreement_to_change_the_default() {
        for (team_count, answers, unanimous) in [
            (2, vec![Some("yes"), Some("always")], true),
            (2, vec![Some("yes"), Some("no")], false),
            (2, vec![Some("yes"), None], false),
            (2, vec![Some("yes"), Some("random")], false),
            (3, vec![Some("yes"), Some("yes")], false),
            (0, vec![], false),
        ] {
            assert_eq!(
                StreamDelayChoice::OptIn.uses_delay(team_count, answers.iter().copied(), false),
                unanimous
            );
            assert_eq!(
                StreamDelayChoice::OptOut.uses_delay(team_count, answers.into_iter(), false),
                !unanimous
            );
        }
    }

    #[test]
    fn stream_delay_follows_the_other_answer_or_uses_the_template_default() {
        let no_preference = Some(super::super::enter::NO_PREFERENCE);
        for (answers, allow_no_preference, affirmative) in [
            ([no_preference, Some("yes")], true, true),
            ([Some("yes"), no_preference], true, true),
            ([no_preference, Some("no")], true, false),
            ([no_preference, no_preference], true, false),
            ([no_preference, None], true, false),
            ([no_preference, Some("yes")], false, false),
        ] {
            assert_eq!(StreamDelayChoice::OptIn.uses_delay(2, answers.into_iter(), allow_no_preference), affirmative);
            assert_eq!(StreamDelayChoice::OptOut.uses_delay(2, answers.into_iter(), allow_no_preference), !affirmative);
        }
    }
}
