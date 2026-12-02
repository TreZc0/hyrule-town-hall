use {
    crate::{discord_bot::ADMIN_USER, prelude::*, racetime_bot::*},
    graphql_client::GraphQLQuery,
    serenity::all::{CreateActionRow, CreateButton, CreateMessage},
    std::{collections::HashMap, hash::Hash},
    tokio::time::timeout,
};

const STARTGG_REPORT_ATTEMPTS: u8 = 3;

#[derive(Debug, thiserror::Error)]
#[error("start.gg {operation} failed for set {set_id}: {source}")]
struct StartggReportError {
    operation: &'static str,
    set_id: startgg::ID,
    #[source]
    source: startgg::Error,
}

pub(crate) fn rejected_completed_set(error: &Error) -> bool {
    let Error::Custom(error) = error else {
        return false;
    };
    let Some(report) = error.downcast_ref::<StartggReportError>() else {
        return false;
    };
    matches!(&report.source, startgg::Error::GraphQL(errors) if errors.iter().any(|error| {
        error.message == "Cannot report completed set via API."
    }))
}

/// Runs a start.gg operation used by result reporting, retrying transient failures.
///
/// The mutations called through this helper set/reset a set to the same requested state on every
/// attempt. Retrying the identical payload also covers the ambiguous case where start.gg applied
/// a mutation but the response was lost. Deterministic GraphQL errors are not retried.
async fn startgg_report_request<T: GraphQLQuery + 'static>(
    http_client: &reqwest::Client,
    startgg_token: &str,
    set_id: &startgg::ID,
    operation: &'static str,
    variables: T::Variables,
) -> Result<T::ResponseData, Error>
where
    T::Variables: Clone + Eq + Hash + Send + Sync,
    T::ResponseData: Clone + Send + Sync,
{
    for attempt in 1..=STARTGG_REPORT_ATTEMPTS {
        match startgg::query_uncached::<T>(http_client, startgg_token, variables.clone()).await {
            Ok(response) => return Ok(response),
            Err(source) if source.is_network_error() && attempt < STARTGG_REPORT_ATTEMPTS => {
                eprintln!(
                    "transient start.gg {operation} failure for set {set_id} (attempt {attempt}/{STARTGG_REPORT_ATTEMPTS}), retrying: {}",
                    format_error_chain(&source),
                );
                sleep(Duration::from_secs(u64::from(attempt))).await;
            }
            Err(source) => {
                return Err(Error::Custom(Box::new(StartggReportError {
                    operation,
                    set_id: set_id.clone(),
                    source,
                })));
            }
        }
    }
    unreachable!("nonempty start.gg reporting attempt range")
}

/// Sends a Discord channel message with a timeout (`DISCORD_SEND_TIMEOUT`, defined alongside
/// `try_discord_send` in the parent module), retrying once on timeout or failure.
async fn say_with_retry(
    discord_ctx: &DiscordCtx,
    channel: ChannelId,
    msg: impl Into<String>,
) -> Result<(), Error> {
    let msg = msg.into();
    let mut result = timeout(DISCORD_SEND_TIMEOUT, channel.say(discord_ctx, &msg))
        .await
        .to_racetime()
        .and_then(|res| res.to_racetime());
    if let Err(e) = &result {
        eprintln!("failed to send Discord message to {channel}, retrying once: {e}");
        result = timeout(DISCORD_SEND_TIMEOUT, channel.say(discord_ctx, &msg))
            .await
            .to_racetime()
            .and_then(|res| res.to_racetime());
    }
    result.map(|_| ())
}

trait Score {
    type SortKey: Ord;

    fn is_dnf(&self) -> bool;
    fn sort_key(&self) -> Self::SortKey;
    fn time_window(&self, other: &Self) -> Option<Duration>;
    fn format(&self, language: Language) -> Cow<'_, str>;
    fn as_duration(&self) -> Option<Option<Duration>>;
}

impl Score for Option<Duration> {
    type SortKey = (bool, Option<Duration>);

    fn is_dnf(&self) -> bool {
        self.is_none()
    }

    fn sort_key(&self) -> Self::SortKey {
        (
            self.is_none(), // sort DNF last
            *self,
        )
    }

    fn time_window(&self, other: &Self) -> Option<Duration> {
        Some((*self)? - (*other)?)
    }

    fn format(&self, language: Language) -> Cow<'_, str> {
        match language {
            French => self.map_or(Cow::Borrowed("forfait"), |time| {
                Cow::Owned(French.format_duration(time, false))
            }),
            _ => self.map_or(Cow::Borrowed("DNF"), |time| {
                Cow::Owned(English.format_duration(time, false))
            }),
        }
    }

    fn as_duration(&self) -> Option<Option<Duration>> {
        Some(*self)
    }
}

/// Queries start.gg for current set state and builds complete game results including the new game
async fn collect_completed_game_results(
    http_client: &reqwest::Client,
    startgg_token: &str,
    set_id: &startgg::ID,
    current_game: i16,
    current_winner_id: &startgg::ID,
    double_rr_enabled: bool,
    rr_play_all: bool,
    total_games: i16,
) -> Result<(Vec<startgg::GameResult>, ReportSetFormat), Error> {
    let set_data = startgg_report_request::<startgg::SetQuery>(
        http_client,
        startgg_token,
        set_id,
        "completed-games query",
        startgg::set_query::Variables {
            set_id: set_id.clone(),
        },
    )
    .await?;

    let format = classify_report_set(&set_data, double_rr_enabled, rr_play_all, total_games)
        .map_err(|error| Error::Custom(format!("start.gg set {set_id}: {error}").into()))?;
    let mut results = Vec::new();

    if let Some(set) = set_data.set {
        if let Some(games) = set.games {
            for game in games.into_iter().flatten() {
                if let (Some(order_num), Some(winner_id)) = (game.order_num, game.winner_id) {
                    results.push(startgg::GameResult {
                        game_num: order_num,
                        winner_entrant_id: startgg::ID(winner_id.to_string()),
                    });
                }
            }
        }
    }

    let current_game_num = current_game as i64;
    if let Some(existing) = results.iter_mut().find(|r| r.game_num == current_game_num) {
        // Update existing game (shouldn't normally happen, but handle it)
        existing.winner_entrant_id = current_winner_id.clone();
    } else {
        results.push(startgg::GameResult {
            game_num: current_game_num,
            winner_entrant_id: current_winner_id.clone(),
        });
    }

    results.sort_by_key(|r| r.game_num);

    Ok((results, format))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportSetFormat {
    BestOf,
    DoubleRoundRobin,
    PlayAllRoundRobinBo3,
}

struct SetReportOutcome {
    decided: bool,
    ignore_remaining: bool,
}

fn classify_report_set(
    data: &startgg::set_query::ResponseData,
    double_rr_enabled: bool,
    rr_play_all: bool,
    total_games: i16,
) -> Result<ReportSetFormat, String> {
    if !double_rr_enabled && !rr_play_all {
        return Ok(ReportSetFormat::BestOf);
    }
    let set = data
        .set
        .as_ref()
        .ok_or("Set format unavailable; result was not reported.")?;
    let group = set
        .phase_group
        .as_ref()
        .ok_or("Set phase group unavailable; result was not reported.")?;
    let bracket = group
        .bracket_type
        .as_ref()
        .ok_or("Set bracket type unavailable; result was not reported.")?;
    if *bracket != startgg::set_query::BracketType::ROUND_ROBIN {
        return Ok(ReportSetFormat::BestOf);
    }
    let set_type = set
        .set_games_type
        .ok_or("Set games type unavailable; result was not reported.")?;
    if set_type == 2 {
        return Ok(ReportSetFormat::BestOf);
    }
    if set_type != 1 {
        return Err("Unknown set games type; result was not reported.".into());
    }
    let round = set
        .round
        .ok_or("Set round unavailable; result was not reported.")?;
    let best_of = group
        .rounds
        .as_ref()
        .and_then(|rounds| rounds.iter().flatten().find(|r| r.number == Some(round)))
        .and_then(|r| r.best_of)
        .ok_or("Round best-of format unavailable; result was not reported.")?;
    let special = startgg::uses_double_rr(double_rr_enabled, Some(set_type), true, Some(best_of));
    if special && total_games != 2 {
        return Err(
            "Double-RR BO1 sets must have exactly two local games; check the imported match."
                .into(),
        );
    }
    if special {
        Ok(ReportSetFormat::DoubleRoundRobin)
    } else if rr_play_all && best_of == 3 {
        if total_games != 3 {
            return Err("Play-all RR BO3 sets must have exactly three local games; check the imported match, including any ignored games.".into());
        }
        Ok(ReportSetFormat::PlayAllRoundRobinBo3)
    } else {
        Ok(ReportSetFormat::BestOf)
    }
}

async fn report_startgg_games(
    http_client: &reqwest::Client,
    startgg_token: &str,
    set: &startgg::ID,
    game: i16,
    winner_entrant_id: &startgg::ID,
    double_rr_enabled: bool,
    rr_play_all: bool,
    total_games: i16,
) -> Result<SetReportOutcome, Error> {
    let (completed_game_results, format) = collect_completed_game_results(
        http_client,
        startgg_token,
        set,
        game,
        winner_entrant_id,
        double_rr_enabled,
        rr_play_all,
        total_games,
    )
    .await?;
    let is_double_rr_set = format == ReportSetFormat::DoubleRoundRobin;
    let match_decided = match format {
        ReportSetFormat::DoubleRoundRobin => game == total_games,
        ReportSetFormat::BestOf => is_match_decided(&completed_game_results, total_games),
        ReportSetFormat::PlayAllRoundRobinBo3 => {
            let mut seen = HashSet::new();
            if completed_game_results
                .iter()
                .any(|result| !(1..=3).contains(&result.game_num) || !seen.insert(result.game_num))
            {
                return Err(Error::Custom(format!("start.gg set {set}: invalid or duplicate RR BO3 game numbers; result was not reported.").into()));
            }
            // Game 3 can be reported before game 1 or 2. A majority, or the
            // current game's number, is not enough to finish a play-all set.
            seen.len() == 3
        }
    };
    if match_decided {
        if is_double_rr_set {
            let score_data = startgg_report_request::<startgg::SetScoreQuery>(
                http_client,
                startgg_token,
                set,
                "double-round-robin first-game winner query",
                startgg::set_score_query::Variables {
                    set_id: set.clone(),
                },
            )
            .await?;
            let game1_winner_id = score_data
                .set
                .and_then(|s| s.slots)
                .into_iter()
                .flatten()
                .flatten()
                .find(|slot| slot.standing.as_ref().and_then(|st| st.placement) == Some(1))
                .and_then(|slot| slot.entrant)
                .and_then(|e| e.id)
                .ok_or_else(|| {
                    Error::Custom(
                        "Double-RR first-game winner unavailable; result was not reported.".into(),
                    )
                })?;
            let all_game_results = vec![
                startgg::GameResult {
                    game_num: 1,
                    winner_entrant_id: game1_winner_id,
                },
                startgg::GameResult {
                    game_num: 2,
                    winner_entrant_id: winner_entrant_id.clone(),
                },
            ];
            startgg_report_request::<startgg::ResetSetMutation>(
                http_client,
                startgg_token,
                set,
                "double-round-robin reset",
                startgg::reset_set_mutation::Variables {
                    set_id: set.clone(),
                },
            )
            .await?;
            let overall_winner_id = if is_match_decided(&all_game_results, total_games) {
                Some(determine_overall_winner(&all_game_results))
            } else {
                None
            };
            startgg_report_request::<startgg::ReportBracketSetMutation>(
                http_client,
                startgg_token,
                set,
                "combined double-round-robin result report",
                startgg::report_bracket_set_mutation::Variables {
                    set_id: set.clone(),
                    winner_id: overall_winner_id,
                    game_data: Some(
                        all_game_results
                            .iter()
                            .map(|gr| Some(gr.to_game_data_input()))
                            .collect(),
                    ),
                },
            )
            .await?;
        } else {
            let overall_winner = determine_overall_winner(&completed_game_results);
            startgg_report_request::<startgg::ReportBracketSetMutation>(
                http_client,
                startgg_token,
                set,
                "completed multi-game result report",
                startgg::report_bracket_set_mutation::Variables {
                    set_id: set.clone(),
                    winner_id: Some(overall_winner),
                    game_data: Some(
                        completed_game_results
                            .iter()
                            .map(|gr| Some(gr.to_game_data_input()))
                            .collect(),
                    ),
                },
            )
            .await?;
        }
    } else if is_double_rr_set {
        startgg_report_request::<startgg::ReportBracketSetMutation>(
            http_client,
            startgg_token,
            set,
            "first double-round-robin game report",
            startgg::report_bracket_set_mutation::Variables {
                set_id: set.clone(),
                winner_id: Some(winner_entrant_id.clone()),
                game_data: Some(
                    completed_game_results
                        .iter()
                        .map(|gr| Some(gr.to_game_data_input()))
                        .collect(),
                ),
            },
        )
        .await?;
    } else {
        // reportBracketSet marks the set complete when winnerId is supplied.
        // Play-all BO3 sets still send only game data at 2–0, preserving the
        // results on start.gg for the final three-game report without a reset.
        startgg_report_request::<startgg::ReportBracketSetMutation>(
            http_client,
            startgg_token,
            set,
            "partial multi-game result report",
            startgg::report_bracket_set_mutation::Variables {
                set_id: set.clone(),
                winner_id: None,
                game_data: Some(
                    completed_game_results
                        .iter()
                        .map(|gr| Some(gr.to_game_data_input()))
                        .collect(),
                ),
            },
        )
        .await?;
    }
    Ok(SetReportOutcome {
        decided: match_decided,
        // All three races count, including when game 1 or 2 is reported last.
        ignore_remaining: match_decided && format != ReportSetFormat::PlayAllRoundRobinBo3,
    })
}

/// Shared by live races and Discord async results. Only a decided set may retire
/// its remaining local games or refresh standings.
pub(crate) async fn report_startgg_result(
    transaction: &mut Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    startgg_token: &str,
    race: &Race,
    winner_entrant_id: &startgg::ID,
    double_rr_enabled: bool,
    rr_play_all: bool,
) -> Result<(bool, Vec<Id<Races>>), Error> {
    let cal::Source::StartGG { set, .. } = &race.source else {
        return Err(Error::Custom("Race has no start.gg set".into()));
    };
    if let Some(game) = race.game {
        let total_games = race.game_count(transaction).await.to_racetime()?;
        let outcome = report_startgg_games(
            http_client,
            startgg_token,
            set,
            game,
            winner_entrant_id,
            double_rr_enabled,
            rr_play_all,
            total_games,
        )
        .await?;
        let ignored = if outcome.ignore_remaining {
            race.ignore_remaining_games(transaction)
                .await
                .to_racetime()?
        } else {
            Vec::new()
        };
        Ok((outcome.decided, ignored))
    } else {
        startgg_report_request::<startgg::ReportOneGameResultMutation>(
            http_client,
            startgg_token,
            set,
            "single-game result report",
            startgg::report_one_game_result_mutation::Variables {
                set_id: set.clone(),
                winner_entrant_id: winner_entrant_id.clone(),
            },
        )
        .await?;
        Ok((true, Vec::new()))
    }
}

fn is_match_decided(game_results: &[startgg::GameResult], total_games: i16) -> bool {
    let games_to_win = (total_games / 2) + 1;

    let mut win_counts: HashMap<&startgg::ID, i16> = HashMap::new();
    for result in game_results {
        *win_counts.entry(&result.winner_entrant_id).or_insert(0) += 1;
    }

    win_counts.values().any(|&wins| wins >= games_to_win)
}

fn determine_overall_winner(game_results: &[startgg::GameResult]) -> startgg::ID {
    let mut win_counts: HashMap<startgg::ID, i16> = HashMap::new();
    for result in game_results {
        *win_counts
            .entry(result.winner_entrant_id.clone())
            .or_insert(0) += 1;
    }

    win_counts
        .into_iter()
        .max_by_key(|(_, wins)| *wins)
        .map(|(id, _)| id)
        .expect("No games completed")
}

async fn dm_admin_about_result_announcement_failure(discord_ctx: &DiscordCtx, message: String) {
    match ADMIN_USER.create_dm_channel(discord_ctx).await {
        Ok(dm) => {
            if let Err(e) = say_with_retry(discord_ctx, dm.id, message).await {
                eprintln!("failed to DM admin about result announcement failure: {e}");
            }
        }
        Err(e) => eprintln!("failed to open admin DM about result announcement failure: {e}"),
    }
}

async fn post_result_announcement(discord_ctx: &DiscordCtx, event: &event::Data<'_>, msg: String) {
    let Some(primary_channel) = event
        .discord_race_results_channel
        .or(event.discord_organizer_channel)
    else {
        return;
    };

    if let Err(primary_error) = say_with_retry(discord_ctx, primary_channel, &msg).await {
        eprintln!("failed to post race result announcement to {primary_channel}: {primary_error}");

        if let Some(organizer_channel) = event
            .discord_organizer_channel
            .filter(|&channel| channel != primary_channel)
        {
            if let Err(fallback_error) = say_with_retry(
                discord_ctx,
                organizer_channel,
                format!(
                    "Failed to post the race result announcement in <#{}>: {}\n\nIntended announcement:\n{}",
                    primary_channel.get(),
                    primary_error,
                    msg,
                ),
            ).await {
                eprintln!("failed to post race result announcement fallback to {organizer_channel}: {fallback_error}");
            }
        }

        dm_admin_about_result_announcement_failure(
            discord_ctx,
            format!(
                "Failed to post race result announcement in <#{}>: {}\n\nThe final reporting flow is continuing.\n\nIntended announcement:\n{}",
                primary_channel.get(),
                primary_error,
                msg,
            ),
        ).await;
    }
}

async fn report_1v1<'a, S: Score>(
    mut transaction: Transaction<'a, Postgres>,
    ctx: &RaceContext<GlobalState>,
    cal_event: &cal::Event,
    event: &event::Data<'_>,
    mut entrants: [(Entrant, S, Url); 2],
) -> Result<(Transaction<'a, Postgres>, Vec<Id<Races>>), Error> {
    entrants.sort_unstable_by_key(|(_, time, _)| time.sort_key());
    let [
        (winner, winning_time, winning_room),
        (loser, losing_time, losing_room),
    ] = entrants;
    let ignored_race_ids: Vec<Id<Races>> = vec![];
    if winning_time.is_dnf() && losing_time.is_dnf() {
        if event.discord_race_results_channel.is_some() || event.discord_organizer_channel.is_some()
        {
            let msg = if_chain! {
                if let French = event.language;
                if let Some(phase_round) = match (&cal_event.race.phase, &cal_event.race.round) {
                    (Some(phase), Some(round)) => if let Some(Some(phase_round)) = sqlx::query_scalar!("SELECT display_fr FROM phase_round_options WHERE series = $1 AND event = $2 AND phase = $3 AND round = $4", event.series as _, &event.event, phase, round).fetch_optional(&mut *transaction).await.to_racetime()? {
                        Some(Some(phase_round))
                    } else {
                        None // no translation
                    },
                    (Some(_), None) | (None, Some(_)) => None, // no translation
                    (None, None) => Some(None), // no phase/round
                };
                if cal_event.race.game.is_none();
                then {
                    let mut builder = MessageBuilder::default();
                    if let Some(phase_round) = phase_round {
                        builder.push_safe(phase_round);
                        builder.push(" : ");
                    }
                    builder.push("Ni ");
                    builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(winning_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(" ni ");
                    builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(losing_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(" n'ont fini");
                    if winning_room == losing_room {
                        builder.push(" <");
                        builder.push(winning_room);
                        builder.push('>');
                    }
                    builder.build()
                } else {
                    let mut builder = MessageBuilder::default();
                    let info_prefix = match (&cal_event.race.phase, &cal_event.race.round) {
                        (Some(phase), Some(round)) => Some(format!("{phase} {round}")),
                        (Some(phase), None) => Some(phase.clone()),
                        (None, Some(round)) => Some(round.clone()),
                        (None, None) => None,
                    };
                    match (info_prefix, cal_event.race.game) {
                        (Some(prefix), Some(game)) => {
                            builder.push_safe(prefix);
                            builder.push(", game ");
                            builder.push(game.to_string());
                            builder.push(": ");
                        }
                        (Some(prefix), None) => {
                            builder.push_safe(prefix);
                            builder.push(": ");
                        }
                        (None, Some(game)) => {
                            builder.push("game ");
                            builder.push(game.to_string());
                            builder.push(": ");
                        }
                        (None, None) => {}
                    }
                    builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(winning_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(" and ");
                    builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(losing_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(" both did not finish");
                    if winning_room == losing_room {
                        builder.push(" <");
                        builder.push(winning_room);
                        builder.push('>');
                    }
                    builder.build()
                }
            };
            post_result_announcement(&*ctx.global_state.discord_ctx.read().await, event, msg).await;
        }
    } else if losing_time
        .time_window(&winning_time)
        .is_some_and(|time_window| time_window <= event.retime_window)
    {
        if let Some(organizer_channel) = event.discord_organizer_channel {
            let mut msg = MessageBuilder::default();
            msg.push("Race");
            // Add matchup info: (Player A vs. Player B, Phase - Round)
            let mut matchup_parts = Vec::new();
            let discord_ctx = ctx.global_state.discord_ctx.read().await;
            // Get entrant names
            if let (Some(winner_name), Some(loser_name)) = (
                winner
                    .name(&mut transaction, &*discord_ctx)
                    .await
                    .to_racetime()?,
                loser
                    .name(&mut transaction, &*discord_ctx)
                    .await
                    .to_racetime()?,
            ) {
                matchup_parts.push(format!("{} vs. {}", winner_name, loser_name));
            }
            // Add phase/round info
            let phase_round = match (&cal_event.race.phase, &cal_event.race.round) {
                (Some(phase), Some(round)) => Some(format!("{} - {}", phase, round)),
                (Some(phase), None) => Some(phase.clone()),
                (None, Some(round)) => Some(round.clone()),
                (None, None) => None,
            };
            if let Some(phase_round) = phase_round {
                matchup_parts.push(phase_round);
            }
            if !matchup_parts.is_empty() {
                msg.push(" (");
                msg.push(matchup_parts.join(", "));
                msg.push(")");
            }
            msg.push(" finished too close for automatic reporting (potential draw): <");
            msg.push(winning_room.to_string());
            if winning_room != losing_room {
                msg.push("> and <");
                msg.push(losing_room);
            }
            msg.push('>');
            let discord_ctx = ctx.global_state.discord_ctx.read().await;
            if winning_time.as_duration().is_some() {
                msg.push("\nPlease decide how to proceed. You can either trigger a rematch or check the results and frame count the VoDs if necessary (<https://somewes.com/frame-count/>), then report the finalized results via the buttons below.");
                organizer_channel
                    .send_message(
                        &*discord_ctx,
                        CreateMessage::new().content(msg.build()).components(vec![
                            CreateActionRow::Buttons(vec![
                                CreateButton::new(format!(
                                    "draw_report_result_{}",
                                    cal_event.race.id
                                ))
                                .label("Report final result")
                                .style(ButtonStyle::Primary),
                                CreateButton::new(format!(
                                    "draw_restart_race_{}",
                                    cal_event.race.id
                                ))
                                .label("Restart race")
                                .style(ButtonStyle::Danger),
                            ]),
                        ]),
                    )
                    .await
                    .to_racetime()?;
            } else {
                // TFB or other non-time score: text only
                if event.discord_race_results_channel.is_some()
                    || matches!(cal_event.race.source, cal::Source::StartGG { .. })
                {
                    msg.push(" — please manually ");
                    if let Some(results_channel) = event.discord_race_results_channel {
                        msg.push("post the announcement in ");
                        msg.mention(&results_channel);
                    }
                    if let Some(startgg_set_url) = cal_event.race.startgg_set_url().to_racetime()? {
                        if event.discord_race_results_channel.is_some() {
                            msg.push(" and ");
                        }
                        msg.push_named_link_no_preview(
                            "report the result on start.gg",
                            startgg_set_url,
                        );
                    }
                    msg.push(" after adjusting the times");
                }
                say_with_retry(&*discord_ctx, organizer_channel, msg.build()).await?;
            }
        }
    } else if let (Some(winner_time), Some(loser_time)) =
        (winning_time.as_duration(), losing_time.as_duration())
    {
        return complete_1v1_result(
            transaction,
            &*ctx.global_state,
            &cal_event.race,
            event,
            winner,
            winner_time,
            winning_room,
            loser,
            loser_time,
            losing_room,
        )
        .await;
    } else {
        // Non-duration score (e.g. TFB piece count): announce result and report to start.gg/draft as applicable.
        if event.discord_race_results_channel.is_some() || event.discord_organizer_channel.is_some()
        {
            let msg = if_chain! {
                if let French = event.language;
                if let Some(phase_round) = match (&cal_event.race.phase, &cal_event.race.round) {
                    (Some(phase), Some(round)) => if let Some(Some(phase_round)) = sqlx::query_scalar!("SELECT display_fr FROM phase_round_options WHERE series = $1 AND event = $2 AND phase = $3 AND round = $4", event.series as _, &event.event, phase, round).fetch_optional(&mut *transaction).await.to_racetime()? {
                        Some(Some(phase_round))
                    } else {
                        None // no translation
                    },
                    (Some(_), None) | (None, Some(_)) => None, // no translation
                    (None, None) => Some(None), // no phase/round
                };
                if cal_event.race.game.is_none();
                then {
                    let mut builder = MessageBuilder::default();
                    if let Some(phase_round) = phase_round {
                        builder.push_safe(phase_round);
                        builder.push(" : ");
                    }
                    builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                    builder.push(" (");
                    builder.push(winning_time.format(French));
                    builder.push(')');
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(winning_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(if winner.name_is_plural() { " ont battu " } else { " a battu " });
                    builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                    builder.push(" (");
                    builder.push(losing_time.format(French));
                    builder.push(if winning_room == losing_room { ") <" } else { ") [<" });
                    builder.push(losing_room.to_string());
                    builder.push(if winning_room == losing_room { ">" } else { ">]" });
                    builder.build()
                } else {
                    let mut builder = MessageBuilder::default();
                    let info_prefix = match (&cal_event.race.phase, &cal_event.race.round) {
                        (Some(phase), Some(round)) => Some(format!("{phase} {round}")),
                        (Some(phase), None) => Some(phase.clone()),
                        (None, Some(round)) => Some(round.clone()),
                        (None, None) => None,
                    };
                    match (info_prefix, cal_event.race.game) {
                        (Some(prefix), Some(game)) => {
                            builder.push_safe(prefix);
                            builder.push(", game ");
                            builder.push(game.to_string());
                            builder.push(": ");
                        }
                        (Some(prefix), None) => {
                            builder.push_safe(prefix);
                            builder.push(": ");
                        }
                        (None, Some(game)) => {
                            builder.push("game ");
                            builder.push(game.to_string());
                            builder.push(": ");
                        }
                        (None, None) => {}
                    }
                    builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                    builder.push(" (");
                    builder.push(winning_time.format(English));
                    builder.push(')');
                    if winning_room != losing_room {
                        builder.push(" [<");
                        builder.push(winning_room.to_string());
                        builder.push(">]");
                    }
                    builder.push(if winner.name_is_plural() { " defeat " } else { " defeats " });
                    builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                    builder.push(" (");
                    builder.push(losing_time.format(English));
                    builder.push(if winning_room == losing_room { ") <" } else { ") [<" });
                    builder.push(losing_room.to_string());
                    builder.push(if winning_room == losing_room { ">" } else { ">]" });
                    builder.build()
                }
            };
            post_result_announcement(&*ctx.global_state.discord_ctx.read().await, event, msg).await;
        }
        return report_external_and_init_draft(
            transaction,
            &*ctx.global_state,
            &cal_event.race,
            event,
            winner,
            None,
            winning_room,
            loser,
            None,
        )
        .await;
    }
    Ok((transaction, ignored_race_ids))
}

pub(crate) async fn complete_1v1_result<'a>(
    mut transaction: Transaction<'a, Postgres>,
    global_state: &GlobalState,
    race: &Race,
    event: &event::Data<'_>,
    winner: Entrant,
    winner_time: Option<Duration>,
    winning_room: Url,
    loser: Entrant,
    loser_time: Option<Duration>,
    losing_room: Url,
) -> Result<(Transaction<'a, Postgres>, Vec<Id<Races>>), Error> {
    let show_millis = [winner_time, loser_time]
        .into_iter()
        .flatten()
        .any(|time| time.subsec_millis() != 0);
    let fmt_time = |time: Option<Duration>, language: Language| -> Cow<'static, str> {
        if show_millis && let Some(time) = time {
            return Cow::Owned(finish::format_millis(time));
        }
        match language {
            French => time.map_or(Cow::Borrowed("forfait"), |t| {
                Cow::Owned(French.format_duration(t, false))
            }),
            _ => time.map_or(Cow::Borrowed("DNF"), |t| {
                Cow::Owned(English.format_duration(t, false))
            }),
        }
    };

    // 1. Post Discord announcement
    if event.discord_race_results_channel.is_some() || event.discord_organizer_channel.is_some() {
        let msg = if_chain! {
            if let French = event.language;
            if let Some(phase_round) = match (&race.phase, &race.round) {
                (Some(phase), Some(round)) => if let Some(Some(phase_round)) = sqlx::query_scalar!("SELECT display_fr FROM phase_round_options WHERE series = $1 AND event = $2 AND phase = $3 AND round = $4", event.series as _, &event.event, phase, round).fetch_optional(&mut *transaction).await.to_racetime()? {
                    Some(Some(phase_round))
                } else {
                    None
                },
                (Some(_), None) | (None, Some(_)) => None,
                (None, None) => Some(None),
            };
            if race.game.is_none();
            then {
                let mut builder = MessageBuilder::default();
                if let Some(phase_round) = phase_round {
                    builder.push_safe(phase_round);
                    builder.push(" : ");
                }
                builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                builder.push(" (");
                builder.push(fmt_time(winner_time, French));
                builder.push(')');
                if winning_room != losing_room {
                    builder.push(" [<");
                    builder.push(winning_room.to_string());
                    builder.push(">]");
                }
                builder.push(if winner.name_is_plural() { " ont battu " } else { " a battu " });
                builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                builder.push(" (");
                builder.push(fmt_time(loser_time, French));
                builder.push(if winning_room == losing_room { ") <" } else { ") [<" });
                builder.push(losing_room.to_string());
                builder.push(if winning_room == losing_room { ">" } else { ">]" });
                builder.build()
            } else {
                let mut builder = MessageBuilder::default();
                let info_prefix = match (&race.phase, &race.round) {
                    (Some(phase), Some(round)) => Some(format!("{phase} {round}")),
                    (Some(phase), None) => Some(phase.clone()),
                    (None, Some(round)) => Some(round.clone()),
                    (None, None) => None,
                };
                match (info_prefix, race.game) {
                    (Some(prefix), Some(game)) => {
                        builder.push_safe(prefix);
                        builder.push(", game ");
                        builder.push(game.to_string());
                        builder.push(": ");
                    }
                    (Some(prefix), None) => {
                        builder.push_safe(prefix);
                        builder.push(": ");
                    }
                    (None, Some(game)) => {
                        builder.push("game ");
                        builder.push(game.to_string());
                        builder.push(": ");
                    }
                    (None, None) => {}
                }
                builder.mention_entrant(&mut transaction, event.discord_guild, &winner).await.to_racetime()?;
                builder.push(" (");
                builder.push(fmt_time(winner_time, English));
                builder.push(')');
                if winning_room != losing_room {
                    builder.push(" [<");
                    builder.push(winning_room.to_string());
                    builder.push(">]");
                }
                builder.push(if winner.name_is_plural() { " defeat " } else { " defeats " });
                builder.mention_entrant(&mut transaction, event.discord_guild, &loser).await.to_racetime()?;
                builder.push(" (");
                builder.push(fmt_time(loser_time, English));
                builder.push(if winning_room == losing_room { ") <" } else { ") [<" });
                builder.push(losing_room.to_string());
                builder.push(if winning_room == losing_room { ">" } else { ">]" });
                builder.build()
            }
        };
        post_result_announcement(&*global_state.discord_ctx.read().await, event, msg).await;
    }

    report_external_and_init_draft(
        transaction,
        global_state,
        race,
        event,
        winner,
        winner_time,
        winning_room,
        loser,
        loser_time,
    )
    .await
}

fn partition_entries_for_race<S: Score + Clone>(
    cal_event: &cal::Event,
    entries: &[(Entrant, S, Url)],
) -> Option<[(Entrant, S, Url); 2]> {
    let Entrants::Two([ref entrant1, ref entrant2]) = cal_event.race.entrants else {
        return None;
    };
    entries
        .iter()
        .filter(|(entrant, _, _)| entrant == entrant1 || entrant == entrant2)
        .cloned()
        .collect::<Vec<_>>()
        .try_into()
        .ok()
}

async fn warn_companion_result_partition(
    ctx: &RaceContext<GlobalState>,
    event: &event::Data<'_>,
    message: &str,
) -> Result<(), Error> {
    ctx.say(format!(
        "Automatic result reporting for this shared race room needs organizer review: {message}"
    ))
    .await?;
    if let Some(organizer_channel) = event.discord_organizer_channel {
        say_with_retry(
            &*ctx.global_state.discord_ctx.read().await,
            organizer_channel,
            format!("Shared race room result reporting needs organizer review: {message}"),
        )
        .await?;
    }
    Ok(())
}

async fn report_partitioned_companion_results<'a, S: Score + Clone>(
    mut transaction: Transaction<'a, Postgres>,
    ctx: &RaceContext<GlobalState>,
    primary_event: &cal::Event,
    companion_event: &cal::Event,
    event: &event::Data<'_>,
    entries: Vec<(Entrant, S, Url)>,
) -> Result<(Transaction<'a, Postgres>, Vec<Id<Races>>), Error> {
    let Some(primary_entries) = partition_entries_for_race(primary_event, &entries) else {
        warn_companion_result_partition(
            ctx,
            event,
            "could not map exactly two finishers to the primary race",
        )
        .await?;
        return Ok((transaction, Vec::new()));
    };
    let Some(companion_entries) = partition_entries_for_race(companion_event, &entries) else {
        warn_companion_result_partition(
            ctx,
            event,
            "could not map exactly two finishers to the companion race",
        )
        .await?;
        return Ok((transaction, Vec::new()));
    };
    let (t, mut ignored_race_ids) =
        report_1v1(transaction, ctx, primary_event, event, primary_entries).await?;
    transaction = t;
    let (t, companion_ignored_race_ids) =
        report_1v1(transaction, ctx, companion_event, event, companion_entries).await?;
    ignored_race_ids.extend(companion_ignored_race_ids);
    Ok((t, ignored_race_ids))
}

async fn report_external_and_init_draft<'a>(
    mut transaction: Transaction<'a, Postgres>,
    global_state: &GlobalState,
    race: &Race,
    event: &event::Data<'_>,
    winner: Entrant,
    winner_time: Option<Duration>,
    winning_room: Url,
    loser: Entrant,
    loser_time: Option<Duration>,
) -> Result<(Transaction<'a, Postgres>, Vec<Id<Races>>), Error> {
    let mut ignored_race_ids: Vec<Id<Races>> = vec![];
    let mut series_decided = false;
    let mut standings_changed = false;
    match race.source {
        cal::Source::Manual | cal::Source::Sheet { .. } => {}
        cal::Source::Challonge { .. } => {} //TODO
        cal::Source::League { id } => {
            if let (Some(winner_rt), Some(loser_rt)) =
                (
                    match &winner {
                        Entrant::MidosHouseTeam(team) => team
                            .members(&mut transaction)
                            .await
                            .to_racetime()?
                            .into_iter()
                            .exactly_one()
                            .ok()
                            .and_then(|member| member.racetime)
                            .map(|racetime| racetime.id),
                        Entrant::Discord { racetime_id, .. }
                        | Entrant::Named { racetime_id, .. } => racetime_id.clone(),
                    },
                    match &loser {
                        Entrant::MidosHouseTeam(team) => team
                            .members(&mut transaction)
                            .await
                            .to_racetime()?
                            .into_iter()
                            .exactly_one()
                            .ok()
                            .and_then(|member| member.racetime)
                            .map(|racetime| racetime.id),
                        Entrant::Discord { racetime_id, .. }
                        | Entrant::Named { racetime_id, .. } => racetime_id.clone(),
                    },
                )
            {
                let mut form = collect![as HashMap<_, _>:
                    "id" => id.to_string(),
                    "racetimeRoom" => winning_room.to_string(),
                    "fpa" => "0".to_owned(),
                    "winner" => winner_rt,
                    "loser" => loser_rt,
                ];
                if let Some(t) = winner_time {
                    form.insert("winningTime", t.as_secs().to_string());
                }
                if let Some(t) = loser_time {
                    form.insert("losingTime", t.as_secs().to_string());
                }
                let request = global_state
                    .http_client
                    .post("https://league.ootrandomizer.com/reportResultFromMidoHouse")
                    .bearer_auth(&global_state.league_api_key)
                    .form(&form);
                println!(
                    "reporting draw-resolved result to League website: {:?}",
                    serde_urlencoded::to_string(&form)
                );
                request
                    .send()
                    .await
                    .to_racetime()?
                    .detailed_error_for_status()
                    .await
                    .to_racetime()?;
            }
        }
        cal::Source::StartGG { .. } => {
            if let Entrant::MidosHouseTeam(Team {
                startgg_id: Some(winner_entrant_id),
                ..
            }) = &winner
            {
                (standings_changed, ignored_race_ids) = report_startgg_result(
                    &mut transaction,
                    &global_state.http_client,
                    &global_state.startgg_token,
                    race,
                    winner_entrant_id,
                    event.startgg_double_rr,
                    event.startgg_rr_play_all,
                )
                .await?;
                series_decided = standings_changed && race.game.is_some();
            } else if let Some(organizer_channel) = event.discord_organizer_channel {
                let mut msg = MessageBuilder::default();
                msg.push("failed to report race result to start.gg: <");
                msg.push(winning_room.to_string());
                msg.push("> (winner has no start.gg entrant ID)");
                say_with_retry(
                    &*global_state.discord_ctx.read().await,
                    organizer_channel,
                    msg.build(),
                )
                .await?;
            }
        }
        cal::Source::SpeedGaming { .. } => {}
    }

    if standings_changed && event.swiss_standings {
        if let MatchSource::StartGG(event_slug) = event.match_source() {
            startgg::refresh_swiss_standings(
                global_state.http_client.clone(),
                event_slug.to_owned(),
                global_state.startgg_token.clone(),
            )
            .await;
        }
    }

    if_chain! {
        if !series_decided;
        if let Entrant::MidosHouseTeam(winner) = winner;
        if let Entrant::MidosHouseTeam(loser) = loser;
        if let Some(draft_kind) = event.draft_kind();
        if let Some(next_game) = race.next_game(&mut transaction, &global_state.http_client).await.to_racetime()?;
        if next_game.custom_baseline.is_none();
        then {
            let draft = match draft_kind {
                draft::Kind::PickOnly { .. }
                | draft::Kind::BanPick { .. }
                | draft::Kind::BanOnly { .. } => {
                    sqlx::query_scalar!(
                        r#"SELECT draft_state AS "draft_state: sqlx::types::Json<Draft>" FROM races WHERE id = $1"#,
                        race.id as _,
                    ).fetch_one(&mut *transaction).await.to_racetime()?
                        .expect("series-draft race should have draft state")
                        .0
                },
                _ => Draft::for_next_game(&mut transaction, &draft_kind, event, loser.id, winner.id).await.to_racetime()?,
            };
            sqlx::query!("UPDATE races SET draft_state = $1 WHERE id = $2", sqlx::types::Json(&draft) as _, next_game.id as _).execute(&mut *transaction).await.to_racetime()?;
            if_chain! {
                if let Some(guild_id) = event.discord_guild;
                if let Some(scheduling_thread) = next_game.scheduling_thread;
                let discord_ctx = global_state.discord_ctx.read().await;
                let data = discord_ctx.data.read().await;
                if let Some(Some(command_ids)) = data.get::<CommandIds>().and_then(|command_ids| command_ids.get(&guild_id).copied());
                then {
                    let mut msg_ctx = draft::MessageContext::Discord {
                        teams: next_game.teams().cloned().collect(),
                        team: Team::dummy(),
                        transaction, guild_id, command_ids,
                    };
                    let step = draft.next_step(&draft_kind, next_game.game, &mut msg_ctx).await.to_racetime()?;
                    if !step.message.is_empty() {
                        say_with_retry(&*discord_ctx, scheduling_thread, step.message).await?;
                    }
                    transaction = msg_ctx.into_transaction();
                }
            }
        }
    }

    Ok((transaction, ignored_race_ids))
}

async fn report_ffa(
    ctx: &RaceContext<GlobalState>,
    cal_event: &cal::Event,
    event: &event::Data<'_>,
    room: Url,
) -> Result<(), Error> {
    if event.discord_race_results_channel.is_some() || event.discord_organizer_channel.is_some() {
        let mut builder = MessageBuilder::default();
        let info_prefix = match (&cal_event.race.phase, &cal_event.race.round) {
            (Some(phase), Some(round)) => Some(format!("{phase} {round}")),
            (Some(phase), None) => Some(phase.clone()),
            (None, Some(round)) => Some(round.clone()),
            (None, None) => None,
        };
        match (info_prefix, cal_event.race.game) {
            (Some(prefix), Some(game)) => {
                builder.push_safe(prefix);
                builder.push(", game ");
                builder.push(game.to_string());
                builder.push(": ");
            }
            (Some(prefix), None) => {
                builder.push_safe(prefix);
                builder.push(": ");
            }
            (None, Some(game)) => {
                builder.push("game ");
                builder.push(game.to_string());
                builder.push(": ");
            }
            (None, None) => {}
        }
        builder.push("race finished: <");
        builder.push(room.to_string());
        builder.push('>');
        post_result_announcement(
            &*ctx.global_state.discord_ctx.read().await,
            event,
            builder.build(),
        )
        .await;
    }
    Ok(())
}

async fn record_live_end(
    transaction: &mut Transaction<'_, Postgres>,
    race_id: Id<Races>,
    companion_race_id: Option<Id<Races>>,
    ended_at: DateTime<Utc>,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    let result = sqlx::query!(
        "UPDATE races SET end_time = $1 WHERE id = $2",
        ended_at,
        race_id as _
    )
    .execute(&mut **transaction)
    .await?;
    if let Some(companion_race_id) = companion_race_id {
        sqlx::query!(
            "UPDATE races SET end_time = $1 WHERE id = $2",
            ended_at,
            companion_race_id as _
        )
        .execute(&mut **transaction)
        .await?;
    }
    Ok(result)
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[tokio::test]
    async fn identifies_completed_set_rejection_from_single_game_report() {
        startgg::MOCK_QUERIES
            .scope(
                std::cell::RefCell::new(startgg::MockQueries {
                    responses: std::collections::VecDeque::from([(
                        "ReportOneGameResultMutation".into(),
                        json!({"errors": [{"message": "Cannot report completed set via API."}]}),
                    )]),
                    requests: Vec::new(),
                }),
                async {
                    let error = startgg_report_request::<startgg::ReportOneGameResultMutation>(
                        &reqwest::Client::new(),
                        "unused-test-token",
                        &startgg::ID("110588368".into()),
                        "single-game result report",
                        startgg::report_one_game_result_mutation::Variables {
                            set_id: startgg::ID("110588368".into()),
                            winner_entrant_id: startgg::ID("1".into()),
                        },
                    )
                    .await
                    .err()
                    .expect("start.gg should reject the report");
                    assert!(rejected_completed_set(&error));
                },
            )
            .await;
    }

    fn set_response(bracket: &str, best_of: i64, winners: &[&str]) -> serde_json::Value {
        json!({"data": {"set": {"id": "1", "setGamesType": 1, "round": 1, "phaseGroup": {"bracketType": bracket, "rounds": [{"number": 1, "bestOf": best_of}]}, "games": winners.iter().enumerate().map(|(i, winner)| json!({"id": i.to_string(), "orderNum": i + 1, "winnerId": winner.parse::<i64>().unwrap()})).collect::<Vec<_>>()}}})
    }

    async fn exercise_report(
        bracket: &str,
        best_of: i64,
        previous: &[&str],
        current: &str,
        enabled: bool,
        total_games: i16,
        expected_decided: bool,
        expected_reset: bool,
        expected_winner: Option<&str>,
    ) {
        let mut responses = std::collections::VecDeque::from([(
            "SetQuery".into(),
            set_response(bracket, best_of, previous),
        )]);
        if expected_reset {
            responses.push_back(("SetScoreQuery".into(), json!({"data": {"set": {"slots": [{"entrant": {"id": previous[0]}, "standing": {"placement": 1}}]}}})));
            responses.push_back((
                "ResetSetMutation".into(),
                json!({"data": {"resetSet": {"id": "1", "state": 1}}}),
            ));
        }
        responses.push_back((
            "ReportBracketSetMutation".into(),
            json!({"data": {"reportBracketSet": [{"id": "1"}]}}),
        ));
        startgg::MOCK_QUERIES
            .scope(
                std::cell::RefCell::new(startgg::MockQueries {
                    responses,
                    requests: Vec::new(),
                }),
                async {
                    let decided = report_startgg_games(
                        &reqwest::Client::new(),
                        "unused-test-token",
                        &startgg::ID("1".into()),
                        previous.len() as i16 + 1,
                        &startgg::ID(current.into()),
                        enabled,
                        false,
                        total_games,
                    )
                    .await
                    .unwrap();
                    assert_eq!(decided.decided, expected_decided);
                    startgg::MOCK_QUERIES.with(|mock| {
                        let mock = mock.borrow();
                        assert!(mock.responses.is_empty());
                        let vars = &mock.requests.last().unwrap()["variables"];
                        assert_eq!(
                            vars["winnerID"],
                            expected_winner.map_or(serde_json::Value::Null, |winner| json!(winner))
                        );
                        assert_eq!(
                            vars["gameData"].as_array().unwrap().len(),
                            previous.len() + 1
                        );
                    });
                },
            )
            .await;
    }

    #[tokio::test]
    async fn game_two_played_first_does_not_report_a_bo3_winner() {
        for enabled in [false, true] {
            startgg::MOCK_QUERIES
                .scope(
                    std::cell::RefCell::new(startgg::MockQueries {
                        responses: std::collections::VecDeque::from([
                            (
                                "SetQuery".into(),
                                set_response("SINGLE_ELIMINATION", 3, &[]),
                            ),
                            (
                                "ReportBracketSetMutation".into(),
                                json!({"data": {"reportBracketSet": [{"id": "1"}]}}),
                            ),
                        ]),
                        requests: Vec::new(),
                    }),
                    async {
                        assert!(
                            !report_startgg_games(
                                &reqwest::Client::new(),
                                "unused",
                                &startgg::ID("1".into()),
                                2,
                                &startgg::ID("10".into()),
                                enabled,
                                false,
                                3,
                            )
                            .await
                            .unwrap()
                            .decided
                        );
                        startgg::MOCK_QUERIES.with(|mock| {
                            let mock = mock.borrow();
                            assert!(mock.responses.is_empty());
                            let vars = &mock.requests.last().unwrap()["variables"];
                            assert!(vars["winnerID"].is_null());
                            let games = vars["gameData"].as_array().unwrap();
                            assert_eq!(games.len(), 1);
                            assert_eq!(games[0]["gameNum"], 2);
                            assert_eq!(games[0]["winnerId"], "10");
                        });
                    },
                )
                .await;
        }
    }

    #[tokio::test]
    async fn mixed_stage_reporting_uses_real_set_format_and_keeps_rr_behavior() {
        exercise_report(
            "ROUND_ROBIN",
            1,
            &[],
            "10",
            true,
            2,
            false,
            false,
            Some("10"),
        )
        .await;
        exercise_report(
            "ROUND_ROBIN",
            1,
            &["10"],
            "10",
            true,
            2,
            true,
            true,
            Some("10"),
        )
        .await;
        exercise_report("ROUND_ROBIN", 1, &["10"], "20", true, 2, true, true, None).await;
        for enabled in [false, true] {
            exercise_report(
                "SINGLE_ELIMINATION",
                3,
                &[],
                "10",
                enabled,
                3,
                false,
                false,
                None,
            )
            .await;
            exercise_report(
                "SINGLE_ELIMINATION",
                3,
                &["10"],
                "10",
                enabled,
                3,
                true,
                false,
                Some("10"),
            )
            .await;
            exercise_report(
                "DOUBLE_ELIMINATION",
                3,
                &["10"],
                "20",
                enabled,
                3,
                false,
                false,
                None,
            )
            .await;
            exercise_report(
                "SINGLE_ELIMINATION",
                3,
                &["10", "20"],
                "20",
                enabled,
                3,
                true,
                false,
                Some("20"),
            )
            .await;
        }
        exercise_report(
            "ROUND_ROBIN",
            3,
            &["10"],
            "10",
            true,
            3,
            true,
            false,
            Some("10"),
        )
        .await;
    }

    #[tokio::test]
    async fn unknown_rr_format_aborts_before_any_mutation() {
        for value in [
            json!({"data": {"set": null}}),
            json!({"data": {"set": {"id": "1", "setGamesType": 1, "round": 1, "phaseGroup": {"bracketType": "ROUND_ROBIN", "rounds": null}, "games": []}}}),
            json!({"errors": [{"message": "Invalid test request"}]}),
        ] {
            let responses = std::collections::VecDeque::from([("SetQuery".into(), value)]);
            startgg::MOCK_QUERIES
                .scope(
                    std::cell::RefCell::new(startgg::MockQueries {
                        responses,
                        requests: Vec::new(),
                    }),
                    async {
                        assert!(
                            report_startgg_games(
                                &reqwest::Client::new(),
                                "unused-test-token",
                                &startgg::ID("1".into()),
                                2,
                                &startgg::ID("10".into()),
                                true,
                                false,
                                3
                            )
                            .await
                            .is_err()
                        );
                        startgg::MOCK_QUERIES
                            .with(|mock| assert_eq!(mock.borrow().requests.len(), 1));
                    },
                )
                .await;
        }
    }

    async fn exercise_play_all_report(
        previous: &[(i64, &str)],
        game: i16,
        winner: &str,
        double_rr: bool,
        expected_winner: Option<&str>,
        reject_report: bool,
    ) {
        let mut response = set_response("ROUND_ROBIN", 3, &[]);
        response["data"]["set"]["games"] = json!(previous.iter().map(|(number, winner)| {
            json!({"id": number.to_string(), "orderNum": number, "winnerId": winner.parse::<i64>().unwrap()})
        }).collect::<Vec<_>>());
        startgg::MOCK_QUERIES
            .scope(
                std::cell::RefCell::new(startgg::MockQueries {
                    responses: std::collections::VecDeque::from([
                        ("SetQuery".into(), response),
                        (
                            "ReportBracketSetMutation".into(),
                            if reject_report {
                                json!({"errors": [{"message": "Result reporting rejected"}]})
                            } else {
                                json!({"data": {"reportBracketSet": [{"id": "1"}]}})
                            },
                        ),
                    ]),
                    requests: Vec::new(),
                }),
                async {
                    let result = report_startgg_games(
                        &reqwest::Client::new(),
                        "unused",
                        &startgg::ID("1".into()),
                        game,
                        &startgg::ID(winner.into()),
                        double_rr,
                        true,
                        3,
                    )
                    .await;
                    if reject_report {
                        assert!(result.is_err());
                    } else {
                        let outcome = result.unwrap();
                        assert_eq!(outcome.decided, expected_winner.is_some());
                        assert!(!outcome.ignore_remaining);
                    }
                    startgg::MOCK_QUERIES.with(|mock| {
                        let mock = mock.borrow();
                        assert!(mock.responses.is_empty());
                        assert_eq!(mock.requests.len(), 2); // Never reset the BO3 set.
                        let vars = &mock.requests[1]["variables"];
                        assert_eq!(
                            vars["winnerID"],
                            expected_winner.map_or(json!(null), |id| json!(id))
                        );
                        let mut expected: Vec<_> = previous
                            .iter()
                            .copied()
                            .filter(|(number, _)| *number != i64::from(game))
                            .collect();
                        expected.push((i64::from(game), winner));
                        expected.sort_by_key(|(number, _)| *number);
                        let games = vars["gameData"].as_array().unwrap();
                        assert_eq!(games.len(), expected.len());
                        for (actual, (number, winner)) in games.iter().zip(expected) {
                            assert_eq!(actual["gameNum"], number);
                            assert_eq!(actual["winnerId"], winner);
                        }
                    });
                },
            )
            .await;
    }

    #[tokio::test]
    async fn play_all_rr_bo3_requires_every_result_even_after_two_wins() {
        for double_rr in [false, true] {
            exercise_play_all_report(&[], 1, "10", double_rr, None, false).await;
            exercise_play_all_report(&[(1, "10")], 2, "10", double_rr, None, false).await;
            exercise_play_all_report(
                &[(1, "10"), (2, "10")],
                3,
                "10",
                double_rr,
                Some("10"),
                false,
            )
            .await;
            // The last race's winner is not necessarily the set winner.
            exercise_play_all_report(
                &[(1, "10"), (2, "10")],
                3,
                "20",
                double_rr,
                Some("10"),
                false,
            )
            .await;
            exercise_play_all_report(
                &[(1, "10"), (2, "20")],
                3,
                "20",
                double_rr,
                Some("20"),
                false,
            )
            .await;
            // Out-of-order reporting: game 3 alone, or two wins with a gap,
            // cannot complete the set. Reporting the missing game can.
            exercise_play_all_report(&[], 3, "10", double_rr, None, false).await;
            exercise_play_all_report(&[(1, "10")], 3, "10", double_rr, None, false).await;
            exercise_play_all_report(
                &[(3, "20"), (2, "10")],
                1,
                "10",
                double_rr,
                Some("10"),
                false,
            )
            .await;
            exercise_play_all_report(
                &[(1, "10"), (3, "20")],
                2,
                "20",
                double_rr,
                Some("20"),
                false,
            )
            .await;
            // A retry replaces an existing game rather than counting it twice.
            exercise_play_all_report(&[(1, "10"), (2, "10")], 2, "20", double_rr, None, false)
                .await;
            exercise_play_all_report(
                &[(1, "10"), (2, "10"), (3, "20")],
                3,
                "20",
                double_rr,
                Some("10"),
                false,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn play_all_report_failure_propagates_without_completing_locally() {
        exercise_play_all_report(&[(1, "10")], 2, "10", false, None, true).await;
        exercise_play_all_report(&[(1, "10"), (2, "10")], 3, "20", false, Some("10"), true).await;
    }

    #[tokio::test]
    async fn play_all_rejects_invalid_game_numbers_before_reporting() {
        for numbers in [[1, 1], [0, 1], [1, 4]] {
            let mut response = set_response("ROUND_ROBIN", 3, &["10", "10"]);
            for (game, number) in response["data"]["set"]["games"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .zip(numbers)
            {
                game["orderNum"] = json!(number);
            }
            startgg::MOCK_QUERIES
                .scope(
                    std::cell::RefCell::new(startgg::MockQueries {
                        responses: std::collections::VecDeque::from([(
                            "SetQuery".into(),
                            response,
                        )]),
                        requests: Vec::new(),
                    }),
                    async {
                        assert!(
                            report_startgg_games(
                                &reqwest::Client::new(),
                                "unused",
                                &startgg::ID("1".into()),
                                3,
                                &startgg::ID("20".into()),
                                false,
                                true,
                                3,
                            )
                            .await
                            .is_err()
                        );
                        startgg::MOCK_QUERIES
                            .with(|mock| assert_eq!(mock.borrow().requests.len(), 1));
                    },
                )
                .await;
        }
    }

    #[test]
    fn play_all_is_opt_in_and_only_applies_to_rr_bo3() {
        for double_rr in [false, true] {
            for play_all in [false, true] {
                for bracket in ["ROUND_ROBIN", "SINGLE_ELIMINATION", "DOUBLE_ELIMINATION"] {
                    for best_of in [1, 3, 5] {
                        let double = bracket == "ROUND_ROBIN" && best_of == 1 && double_rr;
                        let data = serde_json::from_value(
                            set_response(bracket, best_of, &[])["data"].clone(),
                        )
                        .unwrap();
                        let expected = if double {
                            ReportSetFormat::DoubleRoundRobin
                        } else if bracket == "ROUND_ROBIN" && best_of == 3 && play_all {
                            ReportSetFormat::PlayAllRoundRobinBo3
                        } else {
                            ReportSetFormat::BestOf
                        };
                        assert_eq!(
                            classify_report_set(
                                &data,
                                double_rr,
                                play_all,
                                if double { 2 } else { best_of as i16 }
                            )
                            .unwrap(),
                            expected
                        );
                    }
                }
            }
        }
        let data =
            serde_json::from_value(set_response("ROUND_ROBIN", 3, &[])["data"].clone()).unwrap();
        for count in [1, 2, 4] {
            assert!(classify_report_set(&data, false, true, count).is_err());
        }
        for missing in [
            json!({"set": null}),
            json!({"set": {"phaseGroup": null}}),
            json!({"set": {"setGamesType": 1, "round": 1, "phaseGroup": {"bracketType": "ROUND_ROBIN", "rounds": null}}}),
        ] {
            let data = serde_json::from_value(missing).unwrap();
            assert!(classify_report_set(&data, false, true, 3).is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated production-copy *_test database"]
    async fn database_shared_room_finishes_both_race_records() {
        let pool = event::configuration::test_pool().await;
        let mut transaction = pool.begin().await.unwrap();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM races ORDER BY id LIMIT 2")
            .fetch_all(&mut *transaction)
            .await
            .unwrap();
        assert_eq!(ids.len(), 2);
        let ended_at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        record_live_end(
            &mut transaction,
            ids[0].into(),
            Some(ids[1].into()),
            ended_at,
        )
        .await
        .unwrap();
        let times: Vec<Option<DateTime<Utc>>> =
            sqlx::query_scalar("SELECT end_time FROM races WHERE id = ANY($1) ORDER BY id")
                .bind(&ids)
                .fetch_all(&mut *transaction)
                .await
                .unwrap();
        assert_eq!(times, vec![Some(ended_at); 2]);
        transaction.rollback().await.unwrap();
    }
}

impl Handler {
    pub(super) async fn official_race_finished(
        &self,
        ctx: &RaceContext<GlobalState>,
        data: RaceData,
        cal_event: &cal::Event,
        event: &event::Data<'_>,
        fpa_invoked: bool,
        breaks_used: bool,
    ) -> Result<(), Error> {
        let stream_delay = match cal_event.race.entrants {
            Entrants::Open | Entrants::Count { .. } => event.open_stream_delay,
            Entrants::Two(_) | Entrants::Three(_) | Entrants::Many(_) | Entrants::Named(_) => {
                event.invitational_stream_delay
            }
        };
        sleep(stream_delay).await;
        let mut transaction = ctx.global_state.db_pool.begin().await.to_racetime()?;
        if let Some(ended_at) = data.ended_at {
            match cal_event.kind {
                cal::EventKind::Normal => record_live_end(
                    &mut transaction,
                    cal_event.race.id,
                    cal_event.race.companion_race_id,
                    ended_at,
                )
                .await
                .to_racetime()?,
                cal::EventKind::Async1 => sqlx::query!(
                    "UPDATE races SET async_end1 = $1 WHERE id = $2",
                    ended_at,
                    cal_event.race.id as _
                )
                .execute(&mut *transaction)
                .await
                .to_racetime()?,
                cal::EventKind::Async2 => sqlx::query!(
                    "UPDATE races SET async_end2 = $1 WHERE id = $2",
                    ended_at,
                    cal_event.race.id as _
                )
                .execute(&mut *transaction)
                .await
                .to_racetime()?,
                cal::EventKind::Async3 => sqlx::query!(
                    "UPDATE races SET async_end3 = $1 WHERE id = $2",
                    ended_at,
                    cal_event.race.id as _
                )
                .execute(&mut *transaction)
                .await
                .to_racetime()?,
            };
        }
        if cal_event.is_private_async_part() {
            ctx.say("@entrants Please remember to send the videos of your run to a tournament organizer.").await?;
            if fpa_invoked {
                sqlx::query!(
                    "UPDATE races SET fpa_invoked = TRUE WHERE id = $1",
                    cal_event.race.id as _
                )
                .execute(&mut *transaction)
                .await
                .to_racetime()?;
            }
            if breaks_used {
                sqlx::query!(
                    "UPDATE races SET breaks_used = TRUE WHERE id = $1",
                    cal_event.race.id as _
                )
                .execute(&mut *transaction)
                .await
                .to_racetime()?;
            }
            if let Some(organizer_channel) = event.discord_organizer_channel {
                say_with_retry(
                    &*ctx.global_state.discord_ctx.read().await,
                    organizer_channel,
                    MessageBuilder::default()
                        .push("first half of async finished")
                        .push(if fpa_invoked {
                            " with FPA call"
                        } else if event.manual_reporting_with_breaks && breaks_used {
                            " with breaks"
                        } else {
                            ""
                        })
                        .push(": <https://")
                        .push(racetime_host())
                        .push(&ctx.data().await.url)
                        .push('>')
                        .build(),
                )
                .await?;
            }
        } else if fpa_invoked {
            if let Some(organizer_channel) = event.discord_organizer_channel {
                let mut msg = MessageBuilder::default();
                msg.push("race finished with FPA call: <https://");
                msg.push(racetime_host());
                msg.push(&ctx.data().await.url);
                msg.push('>');
                if event.discord_race_results_channel.is_some()
                    || matches!(cal_event.race.source, cal::Source::StartGG { .. })
                {
                    msg.push(" — please manually ");
                    if let Some(results_channel) = event.discord_race_results_channel {
                        msg.push("post the announcement in ");
                        msg.mention(&results_channel);
                    }
                    if let Some(startgg_set_url) = cal_event.race.startgg_set_url().to_racetime()? {
                        if event.discord_race_results_channel.is_some() {
                            msg.push(" and ");
                        }
                        msg.push_named_link_no_preview(
                            "report the result on start.gg",
                            startgg_set_url,
                        );
                    }
                    msg.push(" after adjusting the times");
                }
                //TODO note to manually initialize high seed for next game's draft (if any) and use `/post-status`
                say_with_retry(
                    &*ctx.global_state.discord_ctx.read().await,
                    organizer_channel,
                    msg.build(),
                )
                .await?;
            }
        } else if event.manual_reporting_with_breaks && breaks_used {
            if let Some(organizer_channel) = event.discord_organizer_channel {
                let mut msg = MessageBuilder::default();
                msg.push("race finished with breaks: <https://");
                msg.push(racetime_host());
                msg.push(&ctx.data().await.url);
                msg.push('>');
                if event.discord_race_results_channel.is_some()
                    || matches!(cal_event.race.source, cal::Source::StartGG { .. })
                {
                    msg.push(" — please manually ");
                    if let Some(results_channel) = event.discord_race_results_channel {
                        msg.push("post the announcement in ");
                        msg.mention(&results_channel);
                    }
                    if let Some(startgg_set_url) = cal_event.race.startgg_set_url().to_racetime()? {
                        if event.discord_race_results_channel.is_some() {
                            msg.push(" and ");
                        }
                        msg.push_named_link_no_preview(
                            "report the result on start.gg",
                            startgg_set_url,
                        );
                    }
                    msg.push(" after adjusting the times");
                }
                //TODO note to manually initialize high seed for next game's draft (if any) and use `/post-status`
                say_with_retry(
                    &*ctx.global_state.discord_ctx.read().await,
                    organizer_channel,
                    msg.build(),
                )
                .await?;
            }
        } else if cal_event.race.phase.as_deref() == Some("Seeding") {
            // Seeding race: assign qualifier_rank based on finish order
            let mut entrants: Vec<_> = data
                .entrants
                .iter()
                .filter_map(|e| e.user.as_ref().map(|u| (&u.id, e.finish_time)))
                .collect();
            entrants.sort_by_key(|(_, t)| (t.is_none(), *t));
            for (rank, (rt_id, _)) in entrants.iter().enumerate() {
                if let Some(user) = User::from_racetime(&mut *transaction, rt_id)
                    .await
                    .to_racetime()?
                {
                    if let Some(team) = Team::from_event_and_member(
                        &mut transaction,
                        event.series,
                        &event.event,
                        user.id,
                    )
                    .await
                    .to_racetime()?
                    {
                        sqlx::query!(
                            "UPDATE teams SET qualifier_rank = $1 WHERE id = $2",
                            rank as i16 + 1,
                            team.id as _
                        )
                        .execute(&mut *transaction)
                        .await
                        .to_racetime()?;
                    }
                }
            }
            if let Some(organizer_channel) = event.discord_organizer_channel {
                let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                    .to_racetime()?;
                say_with_retry(
                    &*ctx.global_state.discord_ctx.read().await,
                    organizer_channel,
                    format!("Seeding race finished — qualifier ranks assigned: <{room}>"),
                )
                .await?;
            }
            transaction.commit().await.to_racetime()?;
            return Ok(());
        } else {
            let mut ignored_race_ids = Vec::new();
            if let Some(companion_race_id) = cal_event.race.companion_race_id {
                let companion_event = cal::Event {
                    race: Race::from_id(
                        &mut transaction,
                        &ctx.global_state.http_client,
                        companion_race_id,
                    )
                    .await
                    .to_racetime()?,
                    kind: cal::EventKind::Normal,
                };
                let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                    .to_racetime()?;
                match event.team_config {
                    TeamConfig::Solo => {
                        let mut entries = Vec::with_capacity(data.entrants.len());
                        for entrant in &data.entrants {
                            if let Some(rt_user) = &entrant.user {
                                entries.push((if_chain! {
                                    if let Some(user) = User::from_racetime(&mut *transaction, &rt_user.id).await.to_racetime()?;
                                    if let Some(team) = Team::from_event_and_member(&mut transaction, event.series, &event.event, user.id).await.to_racetime()?;
                                    then {
                                        Entrant::MidosHouseTeam(team)
                                    } else {
                                        Entrant::Named {
                                            name: rt_user.full_name.clone(),
                                            racetime_id: Some(rt_user.id.clone()),
                                            twitch_username: rt_user.twitch_name.clone(),
                                        }
                                    }
                                }, entrant.finish_time, room.clone()));
                            }
                        }
                        let (t, ids) = report_partitioned_companion_results(
                            transaction,
                            ctx,
                            cal_event,
                            &companion_event,
                            event,
                            entries,
                        )
                        .await?;
                        transaction = t;
                        ignored_race_ids = ids;
                    }
                    TeamConfig::Pictionary => unimplemented!(),
                    _ => {
                        let mut team_times = HashMap::<_, Vec<_>>::default();
                        let mut team_rooms = HashMap::new();
                        for entrant in &data.entrants {
                            if let Some(ref team) = entrant.team {
                                if let hash_map::Entry::Vacant(entry) =
                                    team_rooms.entry(team.slug.clone())
                                {
                                    entry.insert(room.clone());
                                }
                                team_times
                                    .entry(team.slug.clone())
                                    .or_default()
                                    .push(entrant.finish_time);
                            }
                        }
                        let mut entries = Vec::with_capacity(team_times.len());
                        let mut all_teams_found = true;
                        for (team_slug, times) in team_times {
                            if let Some(team) = Team::from_racetime(
                                &mut transaction,
                                event.series,
                                &event.event,
                                &team_slug,
                            )
                            .await
                            .to_racetime()?
                            {
                                entries.push((
                                    Entrant::MidosHouseTeam(team),
                                    times
                                        .iter()
                                        .try_fold(Duration::default(), |acc, &time| {
                                            Some(acc + time?)
                                        })
                                        .map(|total| {
                                            total
                                                / u32::try_from(times.len())
                                                    .expect("too many team members")
                                        }),
                                    team_rooms
                                        .remove(&team_slug)
                                        .expect("each team should have a room"),
                                ));
                            } else {
                                all_teams_found = false;
                            }
                        }
                        if all_teams_found {
                            let (t, ids) = report_partitioned_companion_results(
                                transaction,
                                ctx,
                                cal_event,
                                &companion_event,
                                event,
                                entries,
                            )
                            .await?;
                            transaction = t;
                            ignored_race_ids = ids;
                        } else {
                            warn_companion_result_partition(
                                ctx,
                                event,
                                "could not map every racetime team to a Hyrule Town Hall team",
                            )
                            .await?;
                        }
                    }
                }
                transaction.commit().await.to_racetime()?;
                if !ignored_race_ids.is_empty() {
                    let discord_ctx = ctx.global_state.discord_ctx.read().await;
                    for race_id in ignored_race_ids {
                        let _ = crate::volunteer_requests::update_volunteer_post_for_race(
                            &ctx.global_state.db_pool,
                            &discord_ctx,
                            race_id,
                        )
                        .await;
                    }
                }
                return Ok(());
            }
            match event.team_config {
                TeamConfig::Solo => match cal_event.race.entrants {
                    Entrants::Open | Entrants::Count { .. } => {
                        let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                            .to_racetime()?;
                        report_ffa(ctx, cal_event, event, room).await?;
                    }
                    Entrants::Named(_) => unimplemented!(),
                    Entrants::Many(_) => {} // multi-entrant match lifecycle is tracked, but results are not reported
                    Entrants::Two(_) | Entrants::Three(_) => {
                        let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                            .to_racetime()?;
                        let mut teams = Vec::with_capacity(data.entrants.len());
                        for entrant in &data.entrants {
                            if let Some(rt_user) = &entrant.user {
                                teams.push((if_chain! {
                                        if let Some(user) = User::from_racetime(&mut *transaction, &rt_user.id).await.to_racetime()?;
                                        if let Some(team) = Team::from_event_and_member(&mut transaction, event.series, &event.event, user.id).await.to_racetime()?;
                                        then {
                                            Entrant::MidosHouseTeam(team)
                                        } else {
                                            Entrant::Named {
                                                name: rt_user.full_name.clone(),
                                                racetime_id: Some(rt_user.id.clone()),
                                                twitch_username: rt_user.twitch_name.clone(),
                                            }
                                        }
                                    }, entrant.finish_time, room.clone()));
                            }
                        }
                        if let Ok(teams) = teams.try_into() {
                            let (t, ids) =
                                report_1v1(transaction, ctx, cal_event, event, teams).await?;
                            transaction = t;
                            ignored_race_ids = ids;
                        } else {
                            //TODO separate function for reporting 3-entrant results
                            report_ffa(ctx, cal_event, event, room).await?;
                        }
                    }
                },
                TeamConfig::Pictionary => unimplemented!(), //TODO calculate like solo but report as teams
                _ => match cal_event.race.entrants {
                    Entrants::Open | Entrants::Count { .. } => {
                        let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                            .to_racetime()?;
                        report_ffa(ctx, cal_event, event, room).await?;
                    }
                    Entrants::Named(_) => unimplemented!(),
                    Entrants::Many(_) => {} // multi-entrant match lifecycle is tracked, but results are not reported
                    Entrants::Two(_) | Entrants::Three(_) => {
                        let mut team_times = HashMap::<_, Vec<_>>::default();
                        let mut team_rooms = HashMap::new();
                        if cal_event.is_public_async_part() {
                            #[derive(Debug, thiserror::Error)]
                            #[error("ExactlyOneError while formatting result of last async half")]
                            struct ExactlyOneError;

                            for private_async_part in cal_event
                                .race
                                .cal_events()
                                .filter(|cal_event| cal_event.is_private_async_part())
                            {
                                if let Some(ref room) = private_async_part.room() {
                                    let nonactive_team = private_async_part
                                        .active_teams()
                                        .exactly_one()
                                        .map_err(|_| Error::Custom(Box::new(ExactlyOneError)))?;
                                    let data = ctx
                                        .global_state
                                        .http_client
                                        .get(format!("{}/data", room.to_string()))
                                        .send()
                                        .await
                                        .to_racetime()?
                                        .detailed_error_for_status()
                                        .await
                                        .to_racetime()?
                                        .json_with_text_in_error::<RaceData>()
                                        .await
                                        .to_racetime()?;
                                    team_rooms.insert(
                                        nonactive_team
                                            .racetime_slug
                                            .clone()
                                            .expect("non-racetime.gg team"),
                                        Url::clone(room),
                                    );
                                    for entrant in &data.entrants {
                                        team_times
                                            .entry(
                                                nonactive_team
                                                    .racetime_slug
                                                    .clone()
                                                    .expect("non-racetime.gg team"),
                                            )
                                            .or_default()
                                            .push(entrant.finish_time);
                                    }
                                }
                            }
                            let active_team = cal_event
                                .active_teams()
                                .exactly_one()
                                .map_err(|_| Error::Custom(Box::new(ExactlyOneError)))?;
                            team_rooms.insert(
                                active_team
                                    .racetime_slug
                                    .clone()
                                    .expect("non-racetime.gg team"),
                                Url::parse(&format!("https://{}{}", racetime_host(), data.url))
                                    .to_racetime()?,
                            );
                            for entrant in &data.entrants {
                                team_times
                                    .entry(
                                        active_team
                                            .racetime_slug
                                            .clone()
                                            .expect("non-racetime.gg team"),
                                    )
                                    .or_default()
                                    .push(entrant.finish_time);
                            }
                        } else {
                            for entrant in &data.entrants {
                                if let Some(ref team) = entrant.team {
                                    if let hash_map::Entry::Vacant(entry) =
                                        team_rooms.entry(team.slug.clone())
                                    {
                                        entry.insert(
                                            Url::parse(&format!(
                                                "https://{}{}",
                                                racetime_host(),
                                                data.url
                                            ))
                                            .to_racetime()?,
                                        );
                                    }
                                    team_times
                                        .entry(team.slug.clone())
                                        .or_default()
                                        .push(entrant.finish_time);
                                } else {
                                    unimplemented!("solo runner in team race") //TODO report error in organizer channel
                                }
                            }
                        }
                        let mut all_teams_found = true;
                        let mut teams = Vec::with_capacity(team_times.len());
                        for (team_slug, times) in team_times {
                            if let Some(team) = Team::from_racetime(
                                &mut transaction,
                                event.series,
                                &event.event,
                                &team_slug,
                            )
                            .await
                            .to_racetime()?
                            {
                                teams.push((
                                    Entrant::MidosHouseTeam(team),
                                    times
                                        .iter()
                                        .try_fold(Duration::default(), |acc, &time| {
                                            Some(acc + time?)
                                        })
                                        .map(|total| {
                                            total
                                                / u32::try_from(times.len())
                                                    .expect("too many team members")
                                        }),
                                    team_rooms
                                        .remove(&team_slug)
                                        .expect("each team should have a room"),
                                ));
                            } else {
                                all_teams_found = false;
                            }
                        }
                        if_chain! {
                            if all_teams_found;
                            if let Ok(teams) = teams.try_into();
                            then {
                                let (t, ids) = report_1v1(transaction, ctx, cal_event, event, teams).await?;
                                transaction = t;
                                ignored_race_ids = ids;
                            } else { //TODO separate function for reporting 3-entrant results
                                let room = Url::parse(&format!("https://{}{}", racetime_host(), data.url)).to_racetime()?;
                                report_ffa(ctx, cal_event, event, room).await?;
                            }
                        }
                    }
                },
            }
            transaction.commit().await.to_racetime()?;
            if !ignored_race_ids.is_empty() {
                let discord_ctx = ctx.global_state.discord_ctx.read().await;
                for race_id in ignored_race_ids {
                    let _ = crate::volunteer_requests::update_volunteer_post_for_race(
                        &ctx.global_state.db_pool,
                        &discord_ctx,
                        race_id,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        transaction.commit().await.to_racetime()?;
        Ok(())
    }
}
