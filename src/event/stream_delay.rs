use crate::prelude::*;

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
            .race_uses_delay(transaction, &room.race, companion)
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

    fn uses_delay<'a>(
        self,
        team_count: usize,
        answers: impl Iterator<Item = Option<&'a str>>,
    ) -> bool {
        let agreed = answers
            .filter(|answer| matches!(answer, Some("yes" | "always")))
            .count();
        let unanimous = team_count > 0 && agreed == team_count;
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
    ) -> sqlx::Result<bool> {
        let teams = matchup_team_ids(race, companion);
        let ids = teams.iter().copied().map(i64::from).collect_vec();
        let answers = load_answers(transaction, &ids).await?;
        Ok(self.teams_use_delay(&teams, &answers))
    }

    pub(crate) fn teams_use_delay(
        self,
        teams: &[Id<Teams>],
        answers: &HashMap<Id<Teams>, serde_json::Value>,
    ) -> bool {
        self.uses_delay(
            teams.len(),
            teams
                .iter()
                .map(|id| answers.get(id)?.get(self.key())?.as_str()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                StreamDelayChoice::OptIn.uses_delay(team_count, answers.iter().copied()),
                unanimous
            );
            assert_eq!(
                StreamDelayChoice::OptOut.uses_delay(team_count, answers.into_iter()),
                !unanimous
            );
        }
    }
}
