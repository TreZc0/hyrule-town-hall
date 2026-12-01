use super::*;

// Both queries use the same finish and review checks for bracket recordings.
const BRACKET_VOD_SLOTS: &str = "
WITH bracket_asyncs AS (
    SELECT r.id AS race, r.series, r.event,
           first_runner.player AS player1, second_runner.player AS player2,
           -- The bot finalizes official results by recorded_by. Older slash-command
           -- inserts can have a reviewer but no recorded_at timestamp.
           r.async_end1 IS NOT NULL AND r.async_end2 IS NOT NULL
               AND first_result.recorded_by IS NOT NULL
               AND second_result.recorded_by IS NOT NULL AS confirmed,
           first_result.link AS link1, second_result.link AS link2
    FROM races r
    JOIN LATERAL (
        SELECT min(member) AS player FROM team_members WHERE team = r.team1 HAVING count(*) = 1
    ) first_runner ON TRUE
    JOIN LATERAL (
        SELECT min(member) AS player FROM team_members WHERE team = r.team2 HAVING count(*) = 1
    ) second_runner ON TRUE
    LEFT JOIN async_times first_result ON first_result.race_id = r.id AND first_result.async_part = 1
    LEFT JOIN async_times second_result ON second_result.race_id = r.id AND second_result.async_part = 2
    WHERE r.id = ANY($1) AND NOT r.is_qualifier AND r.team3 IS NULL AND r.p3 IS NULL
      AND r.start IS NULL AND (r.async_start1 IS NOT NULL OR r.async_start2 IS NOT NULL)
), confirmed_slots AS (
    SELECT b.race, b.series, b.event, runner.part, runner.player, runner.link,
           NULLIF(trim(runner.link), '') IS NULL AND NOT EXISTS (
               SELECT 1 FROM race_player_videos v WHERE v.race = b.race AND v.player = runner.player
           ) AS missing
    FROM bracket_asyncs b
    CROSS JOIN LATERAL (VALUES (1, b.player1, b.link1), (2, b.player2, b.link2)) runner(part, player, link)
    WHERE b.confirmed
)
";

#[derive(Default)]
pub(super) struct RaceVods {
    pub(super) videos: Vec<(String, Url)>,
    pub(super) missing: Vec<(Id<Users>, String)>,
}

pub(super) fn web_url(value: &str) -> Option<Url> {
    Url::parse(value.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

pub(super) async fn for_races(
    transaction: &mut Transaction<'_, Postgres>,
    race_ids: &[i64],
) -> sqlx::Result<HashMap<Id<Races>, RaceVods>> {
    let rows = sqlx::query_as::<_, (Id<Races>, Id<Users>, String, Option<String>, bool)>(&format!(
        "{BRACKET_VOD_SLOTS}, recordings AS (
            SELECT race, player, link, missing FROM confirmed_slots
            UNION
            SELECT v.race, v.player, v.video, FALSE FROM race_player_videos v
            WHERE v.race = ANY($1) AND NOT EXISTS (
                SELECT 1 FROM bracket_asyncs b WHERE b.race = v.race AND NOT b.confirmed
            )
        )
        SELECT r.race, r.player, CASE u.display_source
            WHEN 'racetime' THEN u.racetime_display_name WHEN 'discord' THEN u.discord_display_name
        END AS name, r.link, r.missing
        FROM recordings r JOIN users u ON u.id = r.player ORDER BY r.race, name, r.player, r.link"
    ))
    .bind(race_ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut result = HashMap::<_, RaceVods>::new();
    for (race, player, name, link, missing) in rows {
        let vods = result.entry(race).or_default();
        if missing {
            vods.missing.push((player, name));
        } else if let Some(url) = link.as_deref().and_then(web_url) {
            vods.videos.push((name, url));
        }
    }
    Ok(result)
}

pub(super) async fn add_missing(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
    race: Id<Races>,
    player: Id<Users>,
    url: &Url,
) -> sqlx::Result<bool> {
    // Recheck the target row's current link as well as the shared eligibility
    // criteria, so two organizers submitting simultaneously cannot overwrite it.
    let saved = sqlx::query(&format!(
        "{BRACKET_VOD_SLOTS} UPDATE async_times t SET link = $5 FROM confirmed_slots s
        WHERE s.series = $2 AND s.event = $3 AND s.player = $4 AND s.missing
          AND t.race_id = s.race AND t.async_part = s.part
          AND t.recorded_by IS NOT NULL AND NULLIF(trim(t.link), '') IS NULL"
    ))
    .bind(&[i64::from(race)][..])
    .bind(series.to_string())
    .bind(event)
    .bind(player)
    .bind(url.as_str())
    .execute(&mut **transaction)
    .await?;
    Ok(saved.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recordings_require_a_web_url() {
        assert!(web_url(" https://youtu.be/example ").is_some());
        assert!(web_url("not a URL").is_none());
        assert!(web_url("javascript:alert(1)").is_none());
    }

    #[tokio::test]
    #[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
    async fn both_runners_must_finish_and_be_reviewed_before_publication_or_addition() {
        let pool = event::configuration::test_pool().await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(
            "CREATE TEMP TABLE races AS SELECT * FROM public.races WITH NO DATA;
             CREATE TEMP TABLE async_times AS SELECT * FROM public.async_times WITH NO DATA;
             CREATE TEMP TABLE team_members AS SELECT * FROM public.team_members WITH NO DATA;
             CREATE TEMP TABLE users AS SELECT * FROM public.users WITH NO DATA;
             CREATE TEMP TABLE race_player_videos AS SELECT * FROM public.race_player_videos WITH NO DATA;
             INSERT INTO users (id, display_source, discord_display_name) VALUES (10, 'discord', 'Link'), (20, 'discord', 'Zelda');
             INSERT INTO team_members (team, member) VALUES (1, 10), (2, 20);
             INSERT INTO races (id, series, event, team1, team2, is_qualifier, async_start1, async_start2, async_end1)
                 VALUES (42, 's', 'test', 1, 2, FALSE, now(), now(), now());
             INSERT INTO async_times (race_id, async_part, link, recorded_by) VALUES
                 (42, 1, 'https://example.com/first', 10), (42, 2, NULL, NULL);
             INSERT INTO race_player_videos VALUES (42, 10, 'https://example.com/first');",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        let race = Id::from(42_u64);
        let player = Id::from(20_u64);
        let url = web_url("https://example.com/second").unwrap();
        // Even a manually archived copy must stay hidden, and end times alone are insufficient.
        for update in [
            "UPDATE async_times SET recorded_by = 20 WHERE async_part = 2",
            "UPDATE async_times SET recorded_by = NULL WHERE async_part = 2; UPDATE races SET async_end2 = now()",
        ] {
            sqlx::raw_sql(update).execute(&mut *tx).await.unwrap();
            assert!(for_races(&mut tx, &[42]).await.unwrap().is_empty());
            assert!(
                !add_missing(&mut tx, Series::Standard, "test", race, player, &url)
                    .await
                    .unwrap()
            );
        }
        sqlx::query("UPDATE async_times SET recorded_by = 20 WHERE async_part = 2")
            .execute(&mut *tx)
            .await
            .unwrap();
        let before = for_races(&mut tx, &[42])
            .await
            .unwrap()
            .remove(&race)
            .unwrap();
        assert_eq!(
            before.videos,
            [(
                "Link".to_owned(),
                web_url("https://example.com/first").unwrap()
            )]
        );
        assert_eq!(before.missing, [(player, "Zelda".to_owned())]);
        assert!(
            !add_missing(&mut tx, Series::Standard, "other", race, player, &url)
                .await
                .unwrap()
        );
        assert!(
            add_missing(&mut tx, Series::Standard, "test", race, player, &url)
                .await
                .unwrap()
        );
        assert!(
            !add_missing(
                &mut tx,
                Series::Standard,
                "test",
                race,
                player,
                &web_url("https://example.com/stale").unwrap()
            )
            .await
            .unwrap()
        );
        let after = for_races(&mut tx, &[42])
            .await
            .unwrap()
            .remove(&race)
            .unwrap();
        assert!(after.missing.is_empty());
        assert_eq!(
            after.videos,
            [before.videos[0].clone(), ("Zelda".to_owned(), url)]
        );
        tx.rollback().await.unwrap();
    }
}
