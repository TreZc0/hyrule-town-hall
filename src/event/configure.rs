use rocket::response::content::RawText;
use serde::Serializer;
pub(crate) mod enter_flow_layout;
use {
    crate::{
        config::Config,
        discord_bot::PgSnowflake,
        event::{Data, Tab, enter, stream_delay::StreamDelayChoice},
        prelude::*,
        racetime_bot::VersionedBranch,
        startgg,
        user::DisplaySource,
    },
    serenity::model::id::{ChannelId, RoleId},
};

#[cfg(test)]
mod room_opening_tests;

async fn configure_form(
    mut transaction: Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let query_string = uri.0.query().map(|q| q.to_string());
    let sync_success = query_string.as_deref().and_then(|q| {
        q.split('&')
            .find(|param| param.starts_with("sync_success="))
            .and_then(|param| param.split('=').nth(1))
            .and_then(|encoded| urlencoding::decode(encoded).ok())
    });

    let sync_failed = query_string.as_deref().and_then(|q| {
        q.split('&')
            .find(|param| param.starts_with("sync_failed="))
            .and_then(|param| param.split('=').nth(1))
            .and_then(|encoded| urlencoding::decode(encoded).ok())
    });
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, false)
        .await?;
    let success_message = if let Some(success) = sync_success {
        if let Some(failed) = sync_failed {
            html! {
                div(class = "success") {
                    p : format!("{}. Failed to sync: {}", success, failed);
                }
            }
        } else {
            html! {
                div(class = "success") {
                    p : success;
                }
            }
        }
    } else if let Some(failed) = sync_failed {
        html! {
            div(class = "error") {
                p : failed.as_ref();
            }
        }
    } else {
        html! {}
    };

    let content = if event.is_ended() {
        html! {
            article {
                p : "This event has ended and can no longer be configured.";
            }
        }
    } else if let Some(ref me) = me {
        let is_organizer_or_global =
            event.organizers(&mut transaction).await?.contains(me) || me.is_global_admin();
        let is_game_admin = if let Some(game) = event.game(&mut transaction).await? {
            game.is_admin(&mut transaction, me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if is_organizer_or_global {
            let startgg_bulk_add: Option<(String, Vec<(String, String)>)> =
                if let MatchSource::StartGG(event_slug) = event.match_source() {
                    let tournament_slug = event_slug
                        .split('/')
                        .nth(1)
                        .map(str::to_string)
                        .unwrap_or_default();
                    let qualifier_kind = event.qualifier_kind(&mut transaction, Some(me)).await?;
                    let mut cache = super::teams::Cache::new(http_client.clone());
                    let signups = super::teams::signups_sorted(
                        &mut transaction,
                        &mut cache,
                        None,
                        &event,
                        is_organizer_or_global,
                        qualifier_kind,
                        None,
                        true,
                        false,
                    )
                    .await?;
                    let names: Vec<String> = signups
                        .into_iter()
                        .filter(|s| match (&qualifier_kind, &s.qualification) {
                            (QualifierKind::None, _) => true,
                            (
                                _,
                                super::teams::Qualification::Single { qualified }
                                | super::teams::Qualification::TriforceBlitz { qualified, .. },
                            ) => *qualified,
                            (
                                QualifierKind::Score(score_kind),
                                super::teams::Qualification::Multiple { num_finished, .. },
                            ) => *num_finished >= score_kind.required_qualifiers(),
                            (_, super::teams::Qualification::Multiple { num_finished, .. }) => {
                                *num_finished >= 1
                            }
                        })
                        .flat_map(|s| {
                            s.members.into_iter().filter_map(|m| match m.user {
                                super::teams::MemberUser::MidosHouse(user) => {
                                    Some(user.display_name().to_owned())
                                }
                                super::teams::MemberUser::RaceTime { name, .. } => Some(name),
                                _ => None,
                            })
                        })
                        .collect();
                    let chunks: Vec<(String, String)> = names
                        .chunks(50)
                        .enumerate()
                        .map(|(i, chunk)| {
                            let start = i * 50 + 1;
                            let end = start + chunk.len() - 1;
                            (
                                format!("Copy seeds {}–{}", start, end),
                                serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string()),
                            )
                        })
                        .collect();
                    if chunks.is_empty() {
                        None
                    } else {
                        Some((tournament_slug, chunks))
                    }
                } else {
                    None
                };
            let mut errors = ctx.errors().collect_vec();
            let listed = ctx
                .field_value("listed")
                .map_or(event.listed && errors.is_empty(), |value| value == "on");
            html! {
                : full_form(uri!(post(event.series, &*event.event)), csrf, html! {
                        : form_field("listed", &mut errors, html! {
                            input(type = "checkbox", id = "listed", name = "listed", checked? = listed);
                            label(for = "listed") : "Listed";
                            label(class = "help") : " (Publish this event on the main page)";
                        });
                        : form_field("allow_resignation", &mut errors, html! {
                            input(type = "checkbox", id = "allow_resignation", name = "allow_resignation", checked? = ctx.field_value("allow_resignation").map_or(event.allow_resignation && ctx.errors().next().is_none(), |value| value == "on"));
                            label(for = "allow_resignation") : "Allow participants to resign";
                            label(class = "help") : " (When disabled, participants must contact an organizer to withdraw or retract their registration. Organizers can still remove entrants.)";
                        });
                        @if matches!(event.match_source(), MatchSource::StartGG(_) | MatchSource::Challonge { .. }) {
                            : form_field("auto_import", &mut errors, html! {
                                input(type = "checkbox", id = "auto_import", name = "auto_import", checked? = ctx.field_value("auto_import").map_or(event.auto_import, |value| value == "on"));
                                label(for = "auto_import") : "Automatically import new races";
                                label(class = "help") : " (If this option is turned off, you can import races by clicking the Import button on the Races tab.)";
                            });
                            : form_field("sync_startgg_ids", &mut errors, html! {
                                button(type = "submit", name = "sync_startgg_ids", value = "sync") : "Sync Tournament Participant IDs";
                                label(class = "help") : "(This will attempt to match teams to their tournament participant IDs on challonge/start.gg)";
                            });
                            @if let Some((ref slug, ref chunks)) = startgg_bulk_add {
                                : form_field("startgg_bulk_add", &mut errors, html! {
                                    a(
                                        href = format!("https://www.start.gg/admin/tournament/{}/bulk-add", slug),
                                        target = "_blank",
                                        rel = "noopener noreferrer",
                                        class = "button",
                                        onclick = "return confirm('Reminder: on the start.gg bulk-add page, UNCHECK \\'Link existing players\\' on tab 2, and CHECK \\'Added\\' for every event shown on tab 3.');",
                                    ) : "Open start.gg Bulk Add";
                                    : " ";
                                    @for (label, chunk_json) in chunks {
                                        button(type = "button", class = "button startgg-bulk-add-copy", data_names = chunk_json) : label;
                                        : " ";
                                    }
                                    br;
                                    strong : "Reminder: on the start.gg bulk-add page, uncheck \"Link existing players\" on tab 2, and check \"Added\" for every event shown on tab 3.";
                                    label(class = "help") : "(Opens the start.gg bulk-add page in a new tab. Copy seeds and paste into the search field on that page to add in seeding order.)";
                                    script(src = static_url!("startgg-bulk-add.js")) {}
                                });
                            }
                        }
                        : form_field("min_schedule_notice", &mut errors, html! {
                            label(for = "min_schedule_notice") : "Minimum scheduling notice:";
                            input(type = "text", name = "min_schedule_notice", value = ctx.field_value("min_schedule_notice").map(Cow::Borrowed).unwrap_or_else(|| Cow::Owned(unparse_duration(event.min_schedule_notice)))); //TODO h:m:s fields?
                            br;
                            label(class = "help") : "(Races must be scheduled at least this far in advance. Can be as low as 0 seconds. Scheduling within the applicable room-opening window opens the room immediately; seed release follows the event's seed workflow.)";
                        });
                        : form_field("live_room_open_minutes_before", &mut errors, html! {
                            label(for = "live_room_open_minutes_before") : "Open live rooms (minutes before start):";
                            input(type = "number", id = "live_room_open_minutes_before", name = "live_room_open_minutes_before", min = "15", max = "60", required, value = ctx.field_value("live_room_open_minutes_before").unwrap_or(&event.live_room_open_minutes_before.to_string()));
                            label(class = "help") : "(15–60 minutes; default 30. Weekly schedules use their own room-opening setting.)";
                        });
                        : form_field("async_room_open_minutes_before", &mut errors, html! {
                            label(for = "async_room_open_minutes_before") : "Open async rooms (minutes before start):";
                            input(type = "number", id = "async_room_open_minutes_before", name = "async_room_open_minutes_before", min = "15", max = "60", required, value = ctx.field_value("async_room_open_minutes_before").unwrap_or(&event.async_room_open_minutes_before.to_string()));
                            label(class = "help") : "(15–60 minutes; default 30. Applies to each scheduled async part, independently of live rooms.)";
                        });
                        @if matches!(event.match_source(), MatchSource::StartGG(_)) || event.discord_race_results_channel.is_some() {
                            : form_field("retime_window", &mut errors, html! {
                                label(for = "retime_window") : "Retime window:";
                                input(type = "text", name = "retime_window", value = ctx.field_value("retime_window").map(Cow::Borrowed).unwrap_or_else(|| Cow::Owned(unparse_duration(event.retime_window)))); //TODO h:m:s fields?
                                br;
                                label(class = "help") {
                                    : "(If the time difference between ";
                                    @if event.team_config.is_racetime_team_format() {
                                        : "teams'";
                                    } else {
                                        : "runners'";
                                    }
                                    : " finish times is less than this, the result is not auto-reported.)";
                                }
                            });
                            : form_field("manual_reporting_with_breaks", &mut errors, html! {
                                input(type = "checkbox", id = "manual_reporting_with_breaks", name = "manual_reporting_with_breaks", checked? = ctx.field_value("manual_reporting_with_breaks").map_or(event.manual_reporting_with_breaks, |value| value == "on"));
                                label(for = "manual_reporting_with_breaks") : "Disable automatic result reporting if !breaks command is used";
                            });
                        }
                        @if let Some(VersionedBranch::Tww { identifier, .. }) = &event.rando_version {
                            : form_field("settings_string", &mut errors, html! {
                                label(for = "settings_string") : "Settings string:";
                                input(type = "text", id = "settings_string", name = "settings_string", value? = ctx.field_value("settings_string").or(event.twwr_permalink()));
                                label(class = "help") : format!("(needs to be compatible with version {})", identifier);
                            });
                        }
                        : form_field("fpa_enabled", &mut errors, html! {
                            input(type = "checkbox", id = "fpa_enabled", name = "fpa_enabled", checked? = ctx.field_value("fpa_enabled").map_or(event.fpa_enabled, |value| value == "on"));
                            label(for = "fpa_enabled") : "FPA Enabled";
                            label(class = "help") : "(Announce fair play agreement when official race rooms open)";
                        });
                        : form_field("auto_start_with_restream", &mut errors, html! {
                            input(type = "checkbox", id = "auto_start_with_restream", name = "auto_start_with_restream", checked? = ctx.field_value("auto_start_with_restream").map_or(event.auto_start_with_restream, |value| value == "on"));
                            label(for = "auto_start_with_restream") : "Auto-start races with restreams";
                            label(class = "help") : "(Restreamers can use !restream when they arrive to disable auto-start until the restream is ready)";
                        });
                        @if event.discord_guild.is_some() {
                            : form_field("asyncs_active", &mut errors, html! {
                                input(type = "checkbox", id = "asyncs_active", name = "asyncs_active", checked? = ctx.field_value("asyncs_active").map_or(event.asyncs_active, |value| value == "on"));
                                label(for = "asyncs_active") : "Allow async races";
                                label(class = "help") : "(If disabled, Discord scheduling threads will not mention the /schedule-async command and async races will not be possible)";
                            });
                            : form_field("async_start_delay", &mut errors, html! {
                                label(for = "async_start_delay") : "Force-Start Delay (minutes)";
                                input(type = "number", id = "async_start_delay", name = "async_start_delay", min = "0", value = ctx.field_value("async_start_delay").unwrap_or(
                                    &event.async_start_delay.map(|d| d.to_string()).unwrap_or_default()
                                ), style = "width: 100%; max-width: 200px;");
                                label(class = "help") : " (After seed is distributed, auto-start after this many minutes. Leave empty or set 0 to disable.)";
                            });
                            : form_field("discord_events_enabled", &mut errors, html! {
                                input(type = "checkbox", id = "discord_events_enabled", name = "discord_events_enabled", checked? = ctx.field_value("discord_events_enabled").map_or(event.discord_events_enabled, |value| value == "on"));
                                label(for = "discord_events_enabled") : "Create Discord scheduled events for races";
                                label(class = "help") : "(If enabled, Discord scheduled events will be automatically created when races are scheduled)";
                            });
                            : form_field("discord_events_require_restream", &mut errors, html! {
                                input(type = "checkbox", id = "discord_events_require_restream", name = "discord_events_require_restream", checked? = ctx.field_value("discord_events_require_restream").map_or(event.discord_events_require_restream, |value| value == "on"));
                                label(for = "discord_events_require_restream") : "Only create Discord events for races with restreams";
                                label(class = "help") : "(If enabled, Discord scheduled events will only be created for races that have at least one restream URL set)";
                            });
                        }
                    }, errors, "Save");
                h2 : "More options";
                ul {
                    li {
                        a(href = uri!(super::volunteer_managers::settings(event.series, &*event.event))) : "Manage volunteer managers";
                    }
                    li {
                        a(href = uri!(restreamers_get(event.series, &*event.event, _))) : "Manage restream coordinators";
                    }
                    li {
                        a(href = uri!(weekly_schedules_get(event.series, &*event.event))) : "Manage weekly schedules";
                    }
                    li {
                        a(href = uri!(info_page_get(event.series, &*event.event))) : "Edit info page";
                    }
                    li {
                        a(href = uri!(enter_flow_get(event.series, &*event.event))) : "Configure enter flow";
                    }
                    @if let MatchSource::StartGG(_) = event.match_source() {
                        li {
                            a(href = uri!(round_labels_get(event.series, &*event.event))) : "Manage round labels";
                        }
                    }
                    li {
                        a(href = uri!(rounds_get(event.series, &*event.event))) : "Manage rounds and deadlines";
                    }
                }
            }
        } else if is_game_admin {
            html! {
                ul {
                    li {
                        a(href = uri!(restreamers_get(event.series, &*event.event, _))) : "Manage restream coordinators";
                    }
                }
            }
        } else {
            html! {
                article {
                    p : "This page is for organizers of this event only.";
                }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(get(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Configure — {}", event.display_name),
        html! {
            : header;
            : success_message;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure")]
pub(crate) async fn get(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(configure_form(
        transaction,
        http_client,
        me,
        uri,
        csrf.as_ref(),
        data,
        Context::default(),
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct ConfigureForm {
    #[field(default = String::new())]
    csrf: String,
    listed: bool,
    allow_resignation: bool,
    auto_import: bool,
    #[field(default = String::new())]
    min_schedule_notice: String,
    #[field(default = 30, validate = range(15..=60))]
    live_room_open_minutes_before: i16,
    #[field(default = 30, validate = range(15..=60))]
    async_room_open_minutes_before: i16,
    retime_window: Option<String>,
    manual_reporting_with_breaks: bool,
    sync_startgg_ids: Option<String>,
    asyncs_active: bool,
    #[field(default = None)]
    async_start_delay: Option<i32>,
    discord_events_enabled: bool,
    discord_events_require_restream: bool,
    fpa_enabled: bool,
    auto_start_with_restream: bool,
    settings_string: Option<String>,
}

#[rocket::post("/event/<series>/<event>/configure", data = "<form>")]
pub(crate) async fn post(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, ConfigureForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        let min_schedule_notice =
            if let Some(time) = parse_duration(&value.min_schedule_notice, None) {
                Some(time)
            } else {
                form.context.push_error(
                    form::Error::validation(
                        "Duration must be formatted like '1:23:45' or '1h 23m 45s'.",
                    )
                    .with_name("min_schedule_notice"),
                );
                None
            };
        let retime_window = if let Some(retime_window) = &value.retime_window {
            if let Some(time) = parse_duration(retime_window, None) {
                Some(time)
            } else {
                form.context.push_error(
                    form::Error::validation(
                        "Duration must be formatted like '1:23:45' or '1h 23m 45s'.",
                    )
                    .with_name("retime_window"),
                );
                None
            }
        } else {
            None
        };
        // Handle participant ID sync first, regardless of other validation errors
        if let Some(_) = value.sync_startgg_ids {
            let sync_result = match data.match_source() {
                MatchSource::StartGG(event_slug) => {
                    sync_startgg_participant_ids(&mut transaction, &data, &event_slug).await
                }
                MatchSource::Challonge {
                    community,
                    tournament,
                } => match Config::load().await {
                    Ok(config) => {
                        let http_client = reqwest::Client::new();
                        match challonge::import::sync_team_challonge_ids(
                            &mut transaction,
                            &http_client,
                            &config,
                            data.series,
                            &data.event,
                            community,
                            tournament,
                        )
                        .await
                        {
                            Ok(synced_count) => Ok(SyncResult {
                                synced_count,
                                failed_count: 0,
                                failed_teams: Vec::new(),
                                error_message: None,
                            }),
                            Err(e) => Err(format!("Challonge sync error: {e}").into()),
                        }
                    }
                    Err(e) => Err(format!("Failed to load config: {e}").into()),
                },
                _ => Err("This event does not have a tournament source configured.".into()),
            };
            match sync_result {
                Ok(sync_result) => {
                    transaction.commit().await?;
                    let redirect_url = if let Some(ref msg) = sync_result.error_message {
                        format!(
                            "{}?sync_failed={}",
                            uri!(get(series, event)),
                            urlencoding::encode(msg)
                        )
                    } else {
                        let success_msg = format!(
                            "Sync completed: {} teams synced, {} teams could not be synced",
                            sync_result.synced_count, sync_result.failed_count
                        );
                        if !sync_result.failed_teams.is_empty() {
                            let failed_list = sync_result.failed_teams.join(", ");
                            format!(
                                "{}?sync_success={}&sync_failed={}",
                                uri!(get(series, event)),
                                urlencoding::encode(&success_msg),
                                urlencoding::encode(&failed_list)
                            )
                        } else {
                            format!(
                                "{}?sync_success={}",
                                uri!(get(series, event)),
                                urlencoding::encode(&success_msg)
                            )
                        }
                    };
                    return Ok(RedirectOrContent::Redirect(Redirect::to(redirect_url)));
                }
                Err(sync_error) => {
                    form.context.push_error(form::Error::validation(format!(
                        "Failed to sync participant IDs: {}",
                        sync_error
                    )));
                }
            }
        }

        if matches!(
            data.seed_gen_type,
            Some(racetime_bot::seed_gen_type::SeedGenType::TWWR { .. })
        ) && value
            .settings_string
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            form.context.push_error(
                form::Error::validation("A TWWR event requires a non-empty settings permalink.")
                    .with_name("settings_string"),
            );
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                configure_form(
                    transaction,
                    http_client,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    form.context,
                )
                .await?,
            )
        } else {
            if value.listed != data.listed {
                sqlx::query!(
                    "UPDATE events SET listed = $1 WHERE series = $2 AND event = $3",
                    value.listed,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            sqlx::query("UPDATE events SET allow_resignation = $1 WHERE series = $2 AND event = $3")
                .bind(value.allow_resignation)
                .bind(data.series)
                .bind(&data.event)
                .execute(&mut *transaction)
                .await?;
            if let MatchSource::StartGG(_) = data.match_source() {
                sqlx::query!(
                    "UPDATE events SET auto_import = $1 WHERE series = $2 AND event = $3",
                    value.auto_import,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if let Some(min_schedule_notice) = min_schedule_notice {
                sqlx::query!(
                    "UPDATE events SET min_schedule_notice = $1 WHERE series = $2 AND event = $3",
                    min_schedule_notice as _,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if let Some(retime_window) = retime_window {
                sqlx::query!(
                    "UPDATE events SET retime_window = $1 WHERE series = $2 AND event = $3",
                    retime_window as _,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if matches!(data.match_source(), MatchSource::StartGG(_))
                || data.discord_race_results_channel.is_some()
            {
                sqlx::query!("UPDATE events SET manual_reporting_with_breaks = $1 WHERE series = $2 AND event = $3", value.manual_reporting_with_breaks, data.series as _, &data.event).execute(&mut *transaction).await?;
            }
            if value.asyncs_active != data.asyncs_active {
                sqlx::query!(
                    "UPDATE events SET asyncs_active = $1 WHERE series = $2 AND event = $3",
                    value.asyncs_active,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if value.async_start_delay != data.async_start_delay {
                sqlx::query!(
                    "UPDATE events SET async_start_delay = $1 WHERE series = $2 AND event = $3",
                    value.async_start_delay,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if value.discord_events_enabled != data.discord_events_enabled {
                sqlx::query!("UPDATE events SET discord_events_enabled = $1 WHERE series = $2 AND event = $3", value.discord_events_enabled, data.series as _, &data.event).execute(&mut *transaction).await?;
            }
            sqlx::query!(
                "UPDATE events SET live_room_open_minutes_before = $1, async_room_open_minutes_before = $2 WHERE series = $3 AND event = $4",
                value.live_room_open_minutes_before,
                value.async_room_open_minutes_before,
                data.series as _,
                &data.event,
            )
            .execute(&mut *transaction)
            .await?;
            if value.discord_events_require_restream != data.discord_events_require_restream {
                sqlx::query!("UPDATE events SET discord_events_require_restream = $1 WHERE series = $2 AND event = $3", value.discord_events_require_restream, data.series as _, &data.event).execute(&mut *transaction).await?;
            }
            if value.fpa_enabled != data.fpa_enabled {
                sqlx::query!(
                    "UPDATE events SET fpa_enabled = $1 WHERE series = $2 AND event = $3",
                    value.fpa_enabled,
                    data.series as _,
                    &data.event
                )
                .execute(&mut *transaction)
                .await?;
            }
            if value.auto_start_with_restream != data.auto_start_with_restream {
                sqlx::query!("UPDATE events SET auto_start_with_restream = $1 WHERE series = $2 AND event = $3", value.auto_start_with_restream, data.series as _, &data.event).execute(&mut *transaction).await?;
            }
            if matches!(data.rando_version, Some(VersionedBranch::Tww { .. })) {
                let new_settings_string = value
                    .settings_string
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_owned());
                if new_settings_string.as_deref() != data.twwr_permalink() {
                    if let Some(permalink) = new_settings_string {
                        event::configuration::save_twwr_permalink(
                            &mut transaction,
                            data.series,
                            &data.event,
                            &permalink,
                        )
                        .await?;
                    }
                }
            }
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(get(series, event))))
        }
    } else {
        RedirectOrContent::Content(
            configure_form(
                transaction,
                http_client,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                form.context,
            )
            .await?,
        )
    })
}

enum RestreamersFormDefaults<'v> {
    None,
    AddContext(Context<'v>),
    RemoveContext(Id<Users>, Context<'v>),
    CopyContext(Context<'v>),
}

impl<'v> RestreamersFormDefaults<'v> {
    fn remove_errors(&self, for_restreamer: Id<Users>) -> Vec<&form::Error<'v>> {
        match self {
            Self::RemoveContext(restreamer, ctx) if *restreamer == for_restreamer => {
                ctx.errors().collect()
            }
            _ => Vec::default(),
        }
    }

    fn add_errors(&self) -> Vec<&form::Error<'v>> {
        if let Self::AddContext(ctx) = self {
            ctx.errors().collect()
        } else {
            Vec::default()
        }
    }

    fn copy_errors(&self) -> Vec<&form::Error<'v>> {
        if let Self::CopyContext(ctx) = self {
            ctx.errors().collect()
        } else {
            Vec::default()
        }
    }

    fn add_restreamer(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("restreamer")
        } else {
            None
        }
    }
}

fn parse_language_code(language: &str) -> Option<Language> {
    match language {
        "en" => Some(English),
        "fr" => Some(French),
        "de" => Some(German),
        "pt" => Some(Portuguese),
        _ => None,
    }
}

async fn restream_coordinator_discord_roles(
    transaction: &mut Transaction<'_, Postgres>,
    data: &Data<'_>,
) -> Result<HashMap<Language, i64>, event::Error> {
    Ok(sqlx::query_as::<_, (Language, i64)>(
        "SELECT language, discord_role_id FROM event_restreamer_discord_roles WHERE series = $1 AND event = $2",
    )
    .bind(data.series)
    .bind(&data.event)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect())
}

async fn event_restreamers_for_language(
    transaction: &mut Transaction<'_, Postgres>,
    data: &Data<'_>,
    language: Language,
) -> Result<Vec<Id<Users>>, event::Error> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT DISTINCT restreamer FROM restreamers WHERE series = $1 AND event = $2 AND language = $3",
    )
    .bind(data.series)
    .bind(&data.event)
    .bind(language)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .map(Id::<Users>::from)
    .collect())
}

async fn sync_restream_coordinator_discord_roles(
    transaction: &mut Transaction<'_, Postgres>,
    discord_ctx: &DiscordCtx,
    data: &Data<'_>,
    user_id: Id<Users>,
    extra_managed_role_ids: &[i64],
) -> Result<(), event::Error> {
    let Some(discord_guild) = data.discord_guild else {
        return Ok(());
    };
    let Some(user) = User::from_id(&mut **transaction, user_id).await? else {
        return Ok(());
    };
    let Some(discord_user) = user.discord else {
        return Ok(());
    };

    let mut managed_role_ids: HashSet<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT DISTINCT discord_role_id FROM event_restreamer_discord_roles WHERE series = $1 AND event = $2",
    )
    .bind(data.series)
    .bind(&data.event)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect();
    managed_role_ids.extend(extra_managed_role_ids.iter().copied());
    if managed_role_ids.is_empty() {
        return Ok(());
    }

    let desired_role_ids: HashSet<i64> = sqlx::query_scalar::<_, i64>(
        r#"SELECT DISTINCT rd.discord_role_id
           FROM event_restreamer_discord_roles rd
           JOIN restreamers r ON r.series = rd.series AND r.event = rd.event AND r.language = rd.language
           WHERE r.series = $1 AND r.event = $2 AND r.restreamer = $3"#,
    )
    .bind(data.series)
    .bind(&data.event)
    .bind(i64::from(user_id))
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect();

    let Ok(member) = discord_guild.member(discord_ctx, discord_user.id).await else {
        return Ok(());
    };
    let current_role_ids: HashSet<i64> =
        member.roles.iter().map(|role| role.get() as i64).collect();
    for role_id in desired_role_ids.difference(&current_role_ids) {
        if let Err(e) = member
            .add_role(discord_ctx, RoleId::new(*role_id as u64))
            .await
        {
            eprintln!(
                "Failed to assign restream coordinator Discord role {} to user {}: {}",
                role_id, discord_user.id, e
            );
        }
    }
    for role_id in managed_role_ids.difference(&desired_role_ids) {
        if current_role_ids.contains(role_id) {
            if let Err(e) = member
                .remove_role(discord_ctx, RoleId::new(*role_id as u64))
                .await
            {
                eprintln!(
                    "Failed to remove restream coordinator Discord role {} from user {}: {}",
                    role_id, discord_user.id, e
                );
            }
        }
    }
    Ok(())
}

async fn restreamers_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    defaults: RestreamersFormDefaults<'_>,
    selected_lang: Option<Language>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let content = if event.is_ended() {
        html! {
            article {
                p : "This event has ended and can no longer be configured.";
            }
        }
    } else if let Some(ref me) = me {
        let is_game_admin = if let Some(game) = event.game(&mut transaction).await? {
            game.is_admin(&mut transaction, me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if event.organizers(&mut transaction).await?.contains(me)
            || me.is_global_admin()
            || is_game_admin
        {
            let event_restreamers_with_langs =
                event.restreamers_with_languages(&mut transaction).await?;
            let effective_bindings = super::roles::EffectiveRoleBinding::for_event(
                &mut transaction,
                event.series,
                &event.event,
            )
            .await?;
            let active_languages = super::roles::EffectiveRoleBinding::active_languages(
                &effective_bindings,
                event.default_volunteer_language,
            );
            let coordinator_role_ids =
                restream_coordinator_discord_roles(&mut transaction, &event).await?;
            let current_language = selected_lang
                .filter(|l| active_languages.contains(l))
                .or_else(|| {
                    active_languages
                        .iter()
                        .find(|&&l| l == event.default_volunteer_language)
                        .copied()
                })
                .or_else(|| active_languages.first().copied())
                .unwrap_or(English);
            let active_language_codes = active_languages
                .iter()
                .map(|l| l.short_code())
                .collect::<Vec<_>>()
                .join(",");
            let base_url = format!(
                "/event/{}/{}/configure/restreamers",
                event.series.slug(),
                &event.event
            );
            // Fetch game-level coordinators (grouped by user)
            let game_coordinator_ids: HashSet<Id<Users>>;
            let game_restreamers_grouped: Vec<(User, Vec<Language>)>;
            if let Some(game) = event
                .game(&mut transaction)
                .await
                .map_err(event::Error::from)?
            {
                let flat = game
                    .restreamers(&mut transaction)
                    .await
                    .map_err(event::Error::from)?;
                let mut by_id: std::collections::BTreeMap<Id<Users>, (User, Vec<Language>)> =
                    std::collections::BTreeMap::new();
                for (user, lang) in flat {
                    let entry = by_id.entry(user.id).or_insert_with(|| (user, Vec::new()));
                    entry.1.push(lang);
                }
                game_coordinator_ids = by_id.keys().copied().collect();
                game_restreamers_grouped = by_id.into_values().collect();
            } else {
                game_coordinator_ids = HashSet::new();
                game_restreamers_grouped = Vec::new();
            }
            // Only show event coordinators not already covered by game coordinator entry
            let event_only_restreamers: Vec<&(User, Vec<Language>)> = event_restreamers_with_langs
                .iter()
                .filter(|(u, _)| !game_coordinator_ids.contains(&u.id))
                .collect();
            // Filter by selected language for display
            let filtered_game_coordinators: Vec<&(User, Vec<Language>)> = game_restreamers_grouped
                .iter()
                .filter(|(_, langs)| langs.contains(&current_language))
                .collect();
            let filtered_event_only_restreamers: Vec<&&(User, Vec<Language>)> =
                event_only_restreamers
                    .iter()
                    .filter(|(_, langs)| langs.contains(&current_language))
                    .collect();
            let any_coordinators =
                !game_restreamers_grouped.is_empty() || !event_only_restreamers.is_empty();
            let any_filtered = !filtered_game_coordinators.is_empty()
                || !filtered_event_only_restreamers.is_empty();
            let is_elevated = me.is_global_admin() || is_game_admin;
            let all_events = sqlx::query!(
                r#"SELECT e.series AS "series: Series", e.event, e.display_name FROM events e WHERE ($1::bool) OR EXISTS (SELECT 1 FROM organizers o WHERE o.series = e.series AND o.event = e.event AND o.organizer = $2) ORDER BY e.series, e.event"#,
                is_elevated, me.id as _
            ).fetch_all(&mut *transaction).await?;
            html! {
                h2 : "Manage restream coordinators";
                p : "Restream coordinators can add/edit restream URLs and assign restreamers to this event's races.";
                : super::roles::render_language_tabs(&active_languages, current_language, &base_url);
                h3 : format!("{} coordinator Discord role", current_language);
                @let existing_role_id = coordinator_role_ids.get(&current_language).copied();
                @let mut role_errors = Vec::new();
                : full_form(uri!(save_restream_coordinator_discord_role(event.series, &*event.event, current_language.short_code())), csrf, html! {
                    : form_field("discord_role_id", &mut role_errors, html! {
                        label(for = "discord_role_id") : "Discord Role ID:";
                        input(type = "text", id = "discord_role_id", name = "discord_role_id", value? = existing_role_id.map(|id| id.to_string()), placeholder = "e.g. 123456789012345678");
                    });
                }, role_errors, "Save role");
                @if existing_role_id.is_some() {
                    @let (errors, clear_button) = button_form_confirm(
                        uri!(clear_restream_coordinator_discord_role(event.series, &*event.event, current_language.short_code())),
                        csrf,
                        Vec::new(),
                        "Clear role",
                        &format!("Clear the {} restream coordinator Discord role?", current_language),
                    );
                    : errors;
                    div(class = "button-row") : clear_button;
                }
                @if !any_coordinators {
                    p : "No restream coordinators so far.";
                } else if !any_filtered {
                    p : format!("No restream coordinators for {}.", current_language);
                } else {
                    table {
                        thead {
                            tr {
                                th : "Restream coordinator";
                                th : "Languages";
                                th;
                            }
                        }
                        tbody {
                            @for (restreamer, langs) in &filtered_game_coordinators {
                                tr {
                                    td : restreamer;
                                    td : langs.iter().map(|l| l.short_code().to_uppercase()).collect::<Vec<_>>().join(", ");
                                    td : "Game coordinator";
                                }
                            }
                            @for (restreamer, langs) in &filtered_event_only_restreamers {
                                @let lang_codes = langs.iter().map(|l| l.short_code()).collect::<Vec<_>>().join(",");
                                tr(data_user_id = restreamer.id.to_string(), data_languages = &lang_codes, data_available_languages = &active_language_codes, data_update_url = uri!(update_restreamer_languages(event.series, &*event.event, restreamer.id)).to_string(), data_remove_url = uri!(remove_restreamer(event.series, &*event.event, restreamer.id)).to_string()) {
                                    td : restreamer;
                                    td(class = "coordinator-languages") : langs.iter().map(|l| l.short_code().to_uppercase()).collect::<Vec<_>>().join(", ");
                                    td(class = "coordinator-actions") {
                                        @let errors = defaults.remove_errors(restreamer.id);
                                        @let (errors, button) = button_form(uri!(remove_restreamer(event.series, &*event.event, restreamer.id)), csrf, errors, "Remove");
                                        : errors;
                                        div(class = "button-row") {
                                            button(class = "button config-edit-btn", onclick = format!("startEditCoordinator('{}')", restreamer.id)) : "Edit";
                                            : button;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                h3 : "Add restream coordinator";
                @let mut errors = defaults.add_errors();
                : full_form(uri!(add_restreamer(event.series, &*event.event)), csrf, html! {
                    : form_field("restreamer", &mut errors, html! {
                        label(for = "restreamer") : "Restream coordinator:";
                        div(class = "autocomplete-container") {
                            input(type = "text", id = "restreamer", name = "restreamer", value? = defaults.add_restreamer(), autocomplete = "off");
                            div(id = "user-suggestions", class = "suggestions", style = "display: none;") {}
                        }
                        label(class = "help") : "(Start typing a username to search for users. The search will match display names, racetime.gg IDs, and Discord usernames.)";
                    });
                    : form_field("languages", &mut errors, html! {
                        label : "Languages:";
                        @for lang in &active_languages {
                            label {
                                input(type = "checkbox", name = "languages", value = lang.short_code());
                                : " ";
                                : lang;
                            }
                        }
                        label(class = "help") : "Select which languages this coordinator will handle. Only languages with active role bindings are shown.";
                    });
                }, errors, "Add");

                h3 : "Copy from another event";
                @let mut copy_errors = defaults.copy_errors();
                : full_form(uri!(copy_restreamers(event.series, &*event.event)), csrf, html! {
                    : form_field("source_event", &mut copy_errors, html! {
                        label(for = "source_event") : "Copy restream coordinators from:";
                        select(id = "source_event", name = "source_event") {
                            option(value = "") : "-- Select event --";
                            @for ev in &all_events {
                                @if !(ev.series == event.series && ev.event == *event.event) {
                                    option(value = format!("{}/{}", ev.series.slug(), ev.event)) {
                                        : format!("{} / {}", ev.series.display_name(), ev.display_name);
                                    }
                                }
                            }
                        }
                    });
                    p(class = "help") : "All restream coordinators from the selected event will be added to this event. Existing coordinators are kept.";
                    : form_field("languages", &mut copy_errors, html! {
                        label : "Languages to copy:";
                        @for lang in &active_languages {
                            label {
                                input(type = "checkbox", name = "languages", value = lang.short_code());
                                : " ";
                                : lang;
                            }
                        }
                    });
                    p(class = "help") : "Only coordinators assigned to the selected languages will be copied.";
                    label {
                        input(type = "checkbox", name = "copy_role_ids", value = "true");
                        : " Copy Discord role IDs for selected languages";
                    }
                }, copy_errors, "Copy");

                script(src = static_url!("user-search.js")) {}
                script(src = static_url!("coordinator-edit.js")) {}
            }
        } else {
            html! {
                article {
                    p : "This page is for organizers of this event only.";
                }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(restreamers_get(event.series, &*event.event, _)))))) : "Sign in or create a Mido's House account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Manage restream coordinators — {}", event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/restreamers?<lang>")]
pub(crate) async fn restreamers_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
    lang: Option<Language>,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(restreamers_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        data,
        RestreamersFormDefaults::None,
        lang,
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct AddRestreamerForm {
    #[field(default = String::new())]
    csrf: String,
    restreamer: String,
    #[field(default = Vec::new())]
    languages: Vec<Language>,
}

#[rocket::post("/event/<series>/<event>/configure/restreamers", data = "<form>")]
pub(crate) async fn add_restreamer(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, AddRestreamerForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        let restreamer_id = match value.restreamer.parse::<u64>() {
            Ok(id) => id,
            Err(_) => {
                form.context.push_error(
                    form::Error::validation("Invalid user ID format.").with_name("restreamer"),
                );
                return Ok(RedirectOrContent::Content(
                    restreamers_form(
                        transaction,
                        Some(me),
                        uri,
                        csrf.as_ref(),
                        data,
                        RestreamersFormDefaults::AddContext(form.context),
                        None,
                    )
                    .await?,
                ));
            }
        };
        let restreamer_id = Id::<Users>::from(restreamer_id);

        match User::from_id(&mut *transaction, restreamer_id).await? {
            None => form.context.push_error(
                form::Error::validation("There is no user with this ID.").with_name("restreamer"),
            ),
            Some(ref candidate) => {
                // Block adding someone who is already a game-level coordinator
                if let Some(game) = data.game(&mut transaction).await? {
                    if game
                        .is_restreamer_any_language(&mut transaction, candidate)
                        .await
                        .map_err(event::Error::from)?
                    {
                        form.context.push_error(form::Error::validation("This user is already a game-level restream coordinator and is automatically included.").with_name("restreamer"));
                    }
                }
            }
        }
        if value.languages.is_empty() {
            form.context.push_error(
                form::Error::validation("Please select at least one language.")
                    .with_name("languages"),
            );
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                restreamers_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    RestreamersFormDefaults::AddContext(form.context),
                    None,
                )
                .await?,
            )
        } else {
            for &lang in &value.languages {
                sqlx::query!(
                    "INSERT INTO restreamers (series, event, restreamer, language) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                    data.series as _, &data.event, restreamer_id as _, lang as _
                ).execute(&mut *transaction).await?;
            }
            let discord_ctx = discord_ctx.read().await;
            sync_restream_coordinator_discord_roles(
                &mut transaction,
                &discord_ctx,
                &data,
                restreamer_id,
                &[],
            )
            .await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(restreamers_get(series, event, _))))
        }
    } else {
        RedirectOrContent::Content(
            restreamers_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                RestreamersFormDefaults::AddContext(form.context),
                None,
            )
            .await?,
        )
    })
}

#[rocket::post(
    "/event/<series>/<event>/configure/restreamers/<restreamer>/remove",
    data = "<form>"
)]
pub(crate) async fn remove_restreamer(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    restreamer: Id<Users>,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if form.value.is_some() {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        if let Some(restreamer) = User::from_id(&mut *transaction, restreamer).await? {
            if !data
                .restreamers(&mut transaction)
                .await?
                .contains(&restreamer)
            {
                form.context.push_error(form::Error::validation(
                    "This user is already not a restream coordinator for this event.",
                ));
            }
        } else {
            form.context
                .push_error(form::Error::validation("There is no user with this ID."));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                restreamers_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    RestreamersFormDefaults::RemoveContext(restreamer, form.context),
                    None,
                )
                .await?,
            )
        } else {
            sqlx::query!(
                "DELETE FROM restreamers WHERE series = $1 AND event = $2 AND restreamer = $3",
                data.series as _,
                &data.event,
                restreamer as _
            )
            .execute(&mut *transaction)
            .await?;
            let discord_ctx = discord_ctx.read().await;
            sync_restream_coordinator_discord_roles(
                &mut transaction,
                &discord_ctx,
                &data,
                restreamer,
                &[],
            )
            .await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(restreamers_get(series, event, _))))
        }
    } else {
        RedirectOrContent::Content(
            restreamers_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                RestreamersFormDefaults::RemoveContext(restreamer, form.context),
                None,
            )
            .await?,
        )
    })
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct SaveRestreamCoordinatorDiscordRoleForm {
    #[field(default = String::new())]
    csrf: String,
    discord_role_id: String,
}

#[rocket::post(
    "/event/<series>/<event>/configure/restreamer-discord-roles/<language>",
    data = "<form>"
)]
pub(crate) async fn save_restream_coordinator_discord_role(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    language: &str,
    form: Form<Contextual<'_, SaveRestreamCoordinatorDiscordRoleForm>>,
) -> Result<Redirect, StatusOrError<event::Error>> {
    let language =
        parse_language_code(language).ok_or(StatusOrError::Status(Status::BadRequest))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        let discord_role_id = value
            .discord_role_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or(StatusOrError::Status(Status::BadRequest))?;
        let mut transaction = pool.begin().await?;
        let data = Data::new(&mut transaction, series, event)
            .await?
            .ok_or(StatusOrError::Status(Status::NotFound))?;
        if data.is_ended() {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        let old_role_id = sqlx::query_scalar::<_, i64>(
            "SELECT discord_role_id FROM event_restreamer_discord_roles WHERE series = $1 AND event = $2 AND language = $3",
        )
        .bind(data.series)
        .bind(&data.event)
        .bind(language)
        .fetch_optional(&mut *transaction)
        .await?;
        sqlx::query(
            r#"INSERT INTO event_restreamer_discord_roles (series, event, language, discord_role_id)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (series, event, language)
               DO UPDATE SET discord_role_id = EXCLUDED.discord_role_id"#,
        )
        .bind(data.series)
        .bind(&data.event)
        .bind(language)
        .bind(discord_role_id)
        .execute(&mut *transaction)
        .await?;
        let affected_users =
            event_restreamers_for_language(&mut transaction, &data, language).await?;
        let extra_roles = old_role_id.into_iter().collect::<Vec<_>>();
        let discord_ctx = discord_ctx.read().await;
        for user_id in affected_users {
            sync_restream_coordinator_discord_roles(
                &mut transaction,
                &discord_ctx,
                &data,
                user_id,
                &extra_roles,
            )
            .await?;
        }
        transaction.commit().await?;
    }
    Ok(Redirect::to(format!(
        "/event/{}/{}/configure/restreamers?lang={}",
        series.slug(),
        event,
        language.short_code()
    )))
}

#[rocket::post(
    "/event/<series>/<event>/configure/restreamer-discord-roles/<language>/clear",
    data = "<form>"
)]
pub(crate) async fn clear_restream_coordinator_discord_role(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    language: &str,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<Redirect, StatusOrError<event::Error>> {
    let language =
        parse_language_code(language).ok_or(StatusOrError::Status(Status::BadRequest))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.value.is_some() {
        let mut transaction = pool.begin().await?;
        let data = Data::new(&mut transaction, series, event)
            .await?
            .ok_or(StatusOrError::Status(Status::NotFound))?;
        if data.is_ended() {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        let old_role_id = sqlx::query_scalar::<_, i64>(
            "DELETE FROM event_restreamer_discord_roles WHERE series = $1 AND event = $2 AND language = $3 RETURNING discord_role_id",
        )
        .bind(data.series)
        .bind(&data.event)
        .bind(language)
        .fetch_optional(&mut *transaction)
        .await?;
        let affected_users =
            event_restreamers_for_language(&mut transaction, &data, language).await?;
        let extra_roles = old_role_id.into_iter().collect::<Vec<_>>();
        let discord_ctx = discord_ctx.read().await;
        for user_id in affected_users {
            sync_restream_coordinator_discord_roles(
                &mut transaction,
                &discord_ctx,
                &data,
                user_id,
                &extra_roles,
            )
            .await?;
        }
        transaction.commit().await?;
    }
    Ok(Redirect::to(format!(
        "/event/{}/{}/configure/restreamers?lang={}",
        series.slug(),
        event,
        language.short_code()
    )))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct UpdateRestreamerLanguagesForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = Vec::new())]
    languages: Vec<Language>,
}

#[rocket::post(
    "/event/<series>/<event>/configure/restreamers/<restreamer>/update-languages",
    data = "<form>"
)]
pub(crate) async fn update_restreamer_languages(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    restreamer: Id<Users>,
    form: Form<Contextual<'_, UpdateRestreamerLanguagesForm>>,
) -> Result<Redirect, StatusOrError<event::Error>> {
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        if value.languages.is_empty() {
            return Err(StatusOrError::Status(Status::BadRequest));
        }
        let mut transaction = pool.begin().await?;
        let data = Data::new(&mut transaction, series, event)
            .await?
            .ok_or(StatusOrError::Status(Status::NotFound))?;
        if data.is_ended() {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        sqlx::query!(
            "DELETE FROM restreamers WHERE series = $1 AND event = $2 AND restreamer = $3",
            data.series as _,
            &data.event,
            restreamer as _
        )
        .execute(&mut *transaction)
        .await?;
        for &language in &value.languages {
            sqlx::query!(
                "INSERT INTO restreamers (series, event, restreamer, language) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                data.series as _, &data.event, restreamer as _, language as _
            ).execute(&mut *transaction).await?;
        }
        let discord_ctx = discord_ctx.read().await;
        sync_restream_coordinator_discord_roles(
            &mut transaction,
            &discord_ctx,
            &data,
            restreamer,
            &[],
        )
        .await?;
        transaction.commit().await?;
    }
    Ok(Redirect::to(uri!(restreamers_get(series, event, _))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct CopyRestreamersForm {
    #[field(default = String::new())]
    csrf: String,
    source_event: String,
    #[field(default = Vec::new())]
    languages: Vec<Language>,
    #[field(default = false)]
    copy_role_ids: bool,
}

#[rocket::post(
    "/event/<series>/<event>/configure/restreamers/copy-from",
    data = "<form>"
)]
pub(crate) async fn copy_restreamers(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, CopyRestreamersForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured.",
            ));
        }
        let is_game_admin = if let Some(game) = data.game(&mut transaction).await? {
            game.is_admin(&mut transaction, &me)
                .await
                .map_err(event::Error::from)?
        } else {
            false
        };
        if !data.organizers(&mut transaction).await?.contains(&me)
            && !me.is_global_admin()
            && !is_game_admin
        {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        let (source_series, source_event_slug) =
            match value.source_event.splitn(2, '/').collect::<Vec<_>>()[..] {
                [s, e] => {
                    let source_series = s
                        .parse::<Series>()
                        .map_err(|()| StatusOrError::Status(Status::BadRequest))?;
                    (source_series, e.to_owned())
                }
                _ => {
                    form.context.push_error(
                        form::Error::validation("Please select a source event.")
                            .with_name("source_event"),
                    );
                    return Ok(RedirectOrContent::Content(
                        restreamers_form(
                            transaction,
                            Some(me),
                            uri,
                            csrf.as_ref(),
                            data,
                            RestreamersFormDefaults::CopyContext(form.context),
                            None,
                        )
                        .await?,
                    ));
                }
            };
        if value.languages.is_empty() {
            form.context.push_error(
                form::Error::validation("Please select at least one language.")
                    .with_name("languages"),
            );
        }
        if form.context.errors().next().is_some() {
            return Ok(RedirectOrContent::Content(
                restreamers_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    RestreamersFormDefaults::CopyContext(form.context),
                    None,
                )
                .await?,
            ));
        }
        let mut extra_managed_role_ids = Vec::new();
        if value.copy_role_ids {
            for &lang in &value.languages {
                if let Some(old_role_id) = sqlx::query_scalar::<_, i64>(
                    "SELECT discord_role_id FROM event_restreamer_discord_roles WHERE series = $1 AND event = $2 AND language = $3",
                )
                .bind(data.series)
                .bind(&data.event)
                .bind(lang)
                .fetch_optional(&mut *transaction)
                .await? {
                    extra_managed_role_ids.push(old_role_id);
                }
                sqlx::query(
                    r#"INSERT INTO event_restreamer_discord_roles (series, event, language, discord_role_id)
                       SELECT $1, $2, language, discord_role_id
                       FROM event_restreamer_discord_roles
                       WHERE series = $3 AND event = $4 AND language = $5
                       ON CONFLICT (series, event, language)
                       DO UPDATE SET discord_role_id = EXCLUDED.discord_role_id"#,
                )
                .bind(data.series)
                .bind(&data.event)
                .bind(source_series)
                .bind(&source_event_slug)
                .bind(lang)
                .execute(&mut *transaction)
                .await?;
            }
        }
        for &lang in &value.languages {
            sqlx::query!(
                "INSERT INTO restreamers (series, event, restreamer, language) SELECT $1, $2, restreamer, language FROM restreamers WHERE series = $3 AND event = $4 AND language = $5 ON CONFLICT DO NOTHING",
                data.series as _, &data.event, source_series as _, &source_event_slug, lang as _
            ).execute(&mut *transaction).await?;
        }
        let mut affected_users = HashSet::new();
        for &lang in &value.languages {
            affected_users
                .extend(event_restreamers_for_language(&mut transaction, &data, lang).await?);
        }
        let discord_ctx = discord_ctx.read().await;
        for user_id in affected_users {
            sync_restream_coordinator_discord_roles(
                &mut transaction,
                &discord_ctx,
                &data,
                user_id,
                &extra_managed_role_ids,
            )
            .await?;
        }
        transaction.commit().await?;
        RedirectOrContent::Redirect(Redirect::to(uri!(restreamers_get(series, event, _))))
    } else {
        RedirectOrContent::Content(
            restreamers_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                RestreamersFormDefaults::CopyContext(form.context),
                None,
            )
            .await?,
        )
    })
}

#[derive(Debug)]
struct SyncResult {
    synced_count: usize,
    failed_count: usize,
    failed_teams: Vec<String>,
    error_message: Option<String>,
}

async fn sync_startgg_participant_ids(
    transaction: &mut Transaction<'_, Postgres>,
    event: &Data<'_>,
    event_slug: &str,
) -> Result<SyncResult, Box<dyn std::error::Error + Send + Sync>> {
    use crate::config::Config;

    let http_client = reqwest::Client::new();
    let config = Config::load().await.map_err(|e| {
        log::error!("Failed to load config for StartGG sync: {}", e);
        format!("Failed to load config: {}", e)
    })?;

    log::info!(
        "Starting StartGG participant sync for event: {} (series: {})",
        event_slug,
        event.series.slug()
    );

    let entrants = startgg::fetch_event_entrants(&http_client, &config, event_slug)
        .await
        .map_err(|e| {
            // Log detailed error information to systemd log
            match &e {
                startgg::Error::GraphQL(errors) => {
                    log::error!(
                        "StartGG GraphQL errors during participant sync for event '{}':",
                        event_slug
                    );
                    for (i, error) in errors.iter().enumerate() {
                        log::error!("  Error {}: {}", i + 1, error.message);
                        if let Some(locations) = &error.locations {
                            for location in locations {
                                log::error!(
                                    "    Location: line {}, column {}",
                                    location.line,
                                    location.column
                                );
                            }
                        }
                        if let Some(path) = &error.path {
                            log::error!("    Path: {:?}", path);
                        }
                    }
                }
                startgg::Error::Reqwest(reqwest_err) => {
                    log::error!(
                        "StartGG HTTP request failed for event '{}': {}",
                        event_slug,
                        reqwest_err
                    );
                    if let Some(url) = reqwest_err.url() {
                        log::error!("  Request URL: {}", url);
                    }
                }
                startgg::Error::Wheel(wheel_err) => {
                    log::error!(
                        "StartGG wheel error for event '{}': {}",
                        event_slug,
                        wheel_err
                    );
                }
                startgg::Error::NoDataNoErrors => {
                    log::error!(
                        "StartGG API returned no data and no errors for event '{}'",
                        event_slug
                    );
                }
                startgg::Error::NoQueryMatch(response_data) => {
                    log::error!(
                        "StartGG query did not match expected response format for event '{}': {:?}",
                        event_slug,
                        response_data
                    );
                }
                startgg::Error::MalformedSet => {
                    log::error!("StartGG returned a malformed match for event '{event_slug}'");
                }
            }
            format!("Failed to fetch entrants from StartGG: {}", e)
        })?;

    let teams = sqlx::query_as!(Team, r#"
        SELECT id AS "id: Id<Teams>", series AS "series: Series", event, name, racetime_slug, startgg_id AS "startgg_id: startgg::ID", NULL as challonge_id, plural_name, restream_consent, mw_impl AS "mw_impl: mw::Impl", qualifier_rank 
        FROM teams
        WHERE series = $1 AND event = $2 AND startgg_id IS NULL AND NOT resigned
        AND NOT EXISTS (
            SELECT 1 FROM team_members tm
            JOIN opt_outs oo ON oo.user_id = tm.member AND oo.series = $1 AND oo.event = $2
            WHERE tm.team = teams.id
        )
    "#, event.series as _, &event.event).fetch_all(&mut **transaction).await
        .map_err(|e| {
            log::error!("Database error while fetching teams for StartGG sync (event: {}, series: {}): {}", event_slug, event.series.slug(), e);
            e
        })?;

    log::info!(
        "Fetched {} entrants from StartGG for event '{}'",
        entrants.len(),
        event_slug
    );
    if entrants.is_empty() {
        return Ok(SyncResult {
            synced_count: 0,
            failed_count: 0,
            failed_teams: Vec::new(),
            error_message: Some(format!(
                "StartGG returned 0 entrants for slug '{}' — check that the event URL is correct and entrants are registered",
                event_slug
            )),
        });
    }
    log::info!(
        "Found {} teams to sync for event '{}'",
        teams.len(),
        event_slug
    );

    let mut synced_count = 0;
    let mut failed_teams = Vec::new();

    for team in teams {
        let team_members = sqlx::query!(
            r#"
            SELECT tm.member, tm.startgg_id AS "startgg_id: startgg::ID",
                   CASE WHEN u.display_source = 'racetime' THEN u.racetime_display_name
                        WHEN u.display_source = 'discord' THEN u.discord_display_name
                   END AS display_name
            FROM team_members tm
            LEFT JOIN users u ON u.id = tm.member
            WHERE tm.team = $1
        "#,
            team.id as _
        )
        .fetch_all(&mut **transaction)
        .await
        .map_err(|e| {
            log::error!(
                "Database error while fetching team members for team {} (event: {}): {}",
                team.id,
                event_slug,
                e
            );
            e
        })?;

        if team_members.len() == 1 {
            let member = &team_members[0];

            if let Some(entrant_id) =
                find_matching_entrant(&entrants, member.member.into(), transaction)
                    .await
                    .map_err(|e| {
                        log::error!(
                            "Error finding matching entrant for team {} (event: {}): {}",
                            team.id,
                            event_slug,
                            e
                        );
                        e
                    })?
            {
                sqlx::query!(
                    r#"
                    UPDATE teams 
                    SET startgg_id = $1 
                    WHERE id = $2
                "#,
                    entrant_id as _,
                    team.id as _
                )
                .execute(&mut **transaction)
                .await
                .map_err(|e| {
                    log::error!(
                        "Database error while updating team {} with StartGG ID {} (event: {}): {}",
                        team.id,
                        entrant_id,
                        event_slug,
                        e
                    );
                    e
                })?;

                synced_count += 1;
                log::debug!(
                    "Successfully synced team '{}' (ID: {}) with StartGG entrant {}",
                    team.name.as_deref().unwrap_or("Unknown"),
                    team.id,
                    entrant_id
                );
            } else {
                // Could not find a matching entrant
                let team_label = team
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("Team {}", team.id));
                let display = if let Some(ref display_name) = member.display_name {
                    format!("{} [{}]", team_label, display_name)
                } else {
                    team_label
                };
                log::warn!(
                    "Could not find matching StartGG entrant for team '{}' (ID: {}) in event '{}'",
                    display,
                    team.id,
                    event_slug
                );
                failed_teams.push(display);
            }
        } else {
            log::warn!(
                "Team '{}' (ID: {}) has {} members, expected 1 for StartGG sync (event: '{}')",
                team.name.as_deref().unwrap_or("Unknown"),
                team.id,
                team_members.len(),
                event_slug
            );
        }
    }

    let failed_count = failed_teams.len();

    log::info!(
        "StartGG participant sync completed for event '{}': {} teams synced, {} teams failed",
        event_slug,
        synced_count,
        failed_count
    );

    if !failed_teams.is_empty() {
        log::warn!(
            "Failed to sync teams for event '{}': {}",
            event_slug,
            failed_teams.join(", ")
        );
    }

    Ok(SyncResult {
        synced_count,
        failed_count,
        failed_teams,
        error_message: None,
    })
}

async fn find_matching_entrant(
    entrants: &[(startgg::ID, String, Vec<Option<startgg::ID>>)],
    member_id: Id<Users>,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<Option<startgg::ID>, Box<dyn std::error::Error + Send + Sync>> {
    let user = User::from_id(&mut **transaction, member_id)
        .await?
        .ok_or("User not found")?;

    for (entrant_id, entrant_name, participant_user_ids) in entrants {
        if let Some(user_startgg_id) = &user.startgg_id {
            if participant_user_ids
                .iter()
                .any(|id| id.as_ref() == Some(user_startgg_id))
            {
                return Ok(Some(entrant_id.clone()));
            }
        }

        let entrant_name_lower = entrant_name.to_lowercase();

        let user_names = [
            user.racetime.as_ref().map(|r| r.display_name.as_str()),
            user.discord.as_ref().map(|d| d.display_name.as_str()),
            user.discord
                .as_ref()
                .and_then(|d| match &d.username_or_discriminator {
                    Either::Left(username) => Some(username.as_str()),
                    Either::Right(_) => None,
                }),
        ];

        for user_name in user_names.iter().filter_map(|&name| name) {
            let user_name_lower = user_name.to_lowercase();

            // First try exact match
            if entrant_name_lower == user_name_lower {
                return Ok(Some(entrant_id.clone()));
            }

            // If that fails, check if there's a clan tag (| character)
            if entrant_name_lower.contains('|') {
                if let Some(stripped_entrant_name) = entrant_name_lower.split('|').nth(1) {
                    let stripped_entrant_name = stripped_entrant_name.trim();
                    if stripped_entrant_name == user_name_lower {
                        return Ok(Some(entrant_id.clone()));
                    }
                }
            }
        }
    }

    Ok(None)
}

#[rocket::get("/api/users/search?<query>")]
pub(crate) async fn search_users(
    pool: &State<PgPool>,
    query: Option<&str>,
) -> Result<RawText<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;

    let query = query.unwrap_or("").trim();
    if query.is_empty() {
        return Ok(RawText(serde_json::to_string(
            &Vec::<UserSearchResult>::new(),
        )?));
    }

    // Search for users by display name, racetime ID, or Discord username
    let users = sqlx::query_as!(
        UserSearchRow,
        r#"
        SELECT 
            id as "id: Id<Users>",
            display_source as "display_source: DisplaySource",
            racetime_id,
            racetime_display_name,
            discord_display_name,
            discord_username
        FROM users 
        WHERE 
            racetime_display_name ILIKE $1 
            OR discord_display_name ILIKE $1 
            OR discord_username ILIKE $1
            OR racetime_id ILIKE $1
        ORDER BY 
            CASE 
                WHEN racetime_display_name ILIKE $1 THEN 1
                WHEN discord_display_name ILIKE $1 THEN 2
                WHEN discord_username ILIKE $1 THEN 3
                WHEN racetime_id ILIKE $1 THEN 4
                ELSE 5
            END,
            racetime_display_name,
            discord_display_name
        LIMIT 20
        "#,
        format!("%{}%", query)
    )
    .fetch_all(&mut *transaction)
    .await?;

    let results: Vec<UserSearchResult> = users
        .into_iter()
        .map(|row| {
            let display_name = match row.display_source {
                DisplaySource::RaceTime => row
                    .racetime_display_name
                    .unwrap_or_else(|| "Unknown".to_string()),
                DisplaySource::Discord => row
                    .discord_display_name
                    .unwrap_or_else(|| "Unknown".to_string()),
            };

            UserSearchResult {
                id: row.id,
                display_name,
                racetime_id: row.racetime_id,
                discord_username: row.discord_username,
            }
        })
        .collect();

    Ok(RawText(serde_json::to_string(&results)?))
}

#[derive(Serialize)]
struct UserSearchResult {
    #[serde(serialize_with = "serialize_user_id")]
    id: Id<Users>,
    display_name: String,
    racetime_id: Option<String>,
    discord_username: Option<String>,
}

fn serialize_user_id<S>(id: &Id<Users>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&id.to_string())
}

#[derive(sqlx::FromRow)]
struct UserSearchRow {
    id: Id<Users>,
    display_source: DisplaySource,
    racetime_id: Option<String>,
    racetime_display_name: Option<String>,
    discord_display_name: Option<String>,
    discord_username: Option<String>,
}

#[rocket::get("/api/restreamers/search?<query>")]
pub(crate) async fn restreamer_search(
    pool: &State<PgPool>,
    query: Option<&str>,
) -> Result<RawText<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;

    let query = query.unwrap_or("").trim();
    if query.is_empty() {
        return Ok(RawText(serde_json::to_string(
            &Vec::<UserSearchResult>::new(),
        )?));
    }

    // Search for users with racetime connections by display name, racetime ID, or Discord username
    let users = sqlx::query_as!(
        UserSearchRow,
        r#"
        SELECT
            id as "id: Id<Users>",
            display_source as "display_source: DisplaySource",
            racetime_id,
            racetime_display_name,
            discord_display_name,
            discord_username
        FROM users
        WHERE
            racetime_id IS NOT NULL
            AND (
                racetime_display_name ILIKE $1
                OR discord_display_name ILIKE $1
                OR discord_username ILIKE $1
                OR racetime_id ILIKE $1
            )
        ORDER BY
            CASE
                WHEN racetime_display_name ILIKE $1 THEN 1
                WHEN discord_display_name ILIKE $1 THEN 2
                WHEN discord_username ILIKE $1 THEN 3
                WHEN racetime_id ILIKE $1 THEN 4
                ELSE 5
            END,
            racetime_display_name,
            discord_display_name
        LIMIT 20
        "#,
        format!("%{}%", query)
    )
    .fetch_all(&mut *transaction)
    .await?;

    let results: Vec<UserSearchResult> = users
        .into_iter()
        .map(|row| {
            let display_name = match row.display_source {
                DisplaySource::RaceTime => row
                    .racetime_display_name
                    .unwrap_or_else(|| "Unknown".to_string()),
                DisplaySource::Discord => row
                    .discord_display_name
                    .unwrap_or_else(|| "Unknown".to_string()),
            };

            UserSearchResult {
                id: row.id,
                display_name,
                racetime_id: row.racetime_id,
                discord_username: row.discord_username,
            }
        })
        .collect();

    Ok(RawText(serde_json::to_string(&results)?))
}

#[rocket::get("/api/video-urls/suggestions")]
pub(crate) async fn video_url_suggestions(
    pool: &State<PgPool>,
) -> Result<RawText<String>, StatusOrError<event::Error>> {
    // Lookup table entries take priority; stored as normalized patterns without scheme
    let lookup_patterns =
        sqlx::query_scalar!("SELECT url_pattern FROM restream_channels ORDER BY url_pattern")
            .fetch_all(pool.inner())
            .await?;

    // Cache of URLs used in past races
    let cached_urls = sqlx::query_scalar!(
        r#"SELECT DISTINCT video_url::TEXT FROM (
            SELECT video_url FROM races WHERE video_url IS NOT NULL
            UNION
            SELECT video_url_fr FROM races WHERE video_url_fr IS NOT NULL
            UNION
            SELECT video_url_de FROM races WHERE video_url_de IS NOT NULL
            UNION
            SELECT video_url_pt FROM races WHERE video_url_pt IS NOT NULL
        ) AS all_video_urls
        ORDER BY video_url::TEXT"#
    )
    .fetch_all(pool.inner())
    .await?;

    const MAX: usize = 20;
    let mut seen_normalized = HashSet::new();
    let mut result: Vec<String> = Vec::new();

    for pattern in lookup_patterns {
        if result.len() >= MAX {
            break;
        }
        let normalized = crate::admin::normalize_restream_url_pattern(&pattern);
        if seen_normalized.insert(normalized) {
            result.push(format!("https://{}", pattern));
        }
    }

    for url in cached_urls.into_iter().flatten() {
        if result.len() >= MAX {
            break;
        }
        let normalized = crate::admin::normalize_restream_url_pattern(&url);
        if seen_normalized.insert(normalized) {
            result.push(url);
        }
    }

    result.sort();
    Ok(RawText(serde_json::to_string(&result)?))
}

// Weekly Schedules Management

enum WeeklySchedulesFormDefaults<'v> {
    None,
    AddContext(Context<'v>),
    DeleteContext(Id<WeeklySchedules>, Context<'v>),
    ToggleContext(Id<WeeklySchedules>, Context<'v>),
}

impl<'v> WeeklySchedulesFormDefaults<'v> {
    fn delete_errors(&self, for_schedule: Id<WeeklySchedules>) -> Vec<&form::Error<'v>> {
        match self {
            Self::DeleteContext(schedule_id, ctx) if *schedule_id == for_schedule => {
                ctx.errors().collect()
            }
            _ => Vec::default(),
        }
    }

    fn toggle_errors(&self, for_schedule: Id<WeeklySchedules>) -> Vec<&form::Error<'v>> {
        match self {
            Self::ToggleContext(schedule_id, ctx) if *schedule_id == for_schedule => {
                ctx.errors().collect()
            }
            _ => Vec::default(),
        }
    }

    fn add_errors(&self) -> Vec<&form::Error<'v>> {
        if let Self::AddContext(ctx) = self {
            ctx.errors().collect()
        } else {
            Vec::default()
        }
    }

    fn add_name(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("name")
        } else {
            None
        }
    }

    fn add_frequency(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("frequency_days")
        } else {
            None
        }
    }

    fn add_time(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("time_of_day")
        } else {
            None
        }
    }

    fn add_timezone(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("timezone")
        } else {
            None
        }
    }

    fn add_anchor_date(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("anchor_date")
        } else {
            None
        }
    }

    fn add_active(&self) -> Option<bool> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("active").map(|v| v == "on")
        } else {
            None
        }
    }

    fn add_settings_description(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("settings_description")
        } else {
            None
        }
    }

    fn add_room_open_minutes(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("room_open_minutes_before")
        } else {
            None
        }
    }

    fn add_notification_channel(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("notification_channel_id")
        } else {
            None
        }
    }

    fn add_notification_role(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("notification_role_id")
        } else {
            None
        }
    }

    fn add_racetime_goal(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("racetime_goal")
        } else {
            None
        }
    }

    fn add_racetime_goal_custom(&self) -> Option<&str> {
        if let Self::AddContext(ctx) = self {
            ctx.field_value("racetime_goal_custom")
        } else {
            None
        }
    }
}

fn frequency_display(days: i16) -> &'static str {
    match days {
        7 => "Weekly",
        14 => "Biweekly",
        28 | 30 => "Monthly",
        _ => "Custom",
    }
}

async fn weekly_schedules_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    defaults: WeeklySchedulesFormDefaults<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let content = if event.is_ended() {
        html! {
            article {
                p : "This event has ended and can no longer be configured.";
            }
        }
    } else if let Some(ref me) = me {
        if event.organizers(&mut transaction).await?.contains(me) || me.is_global_admin() {
            let schedules =
                WeeklySchedule::for_event(&mut transaction, event.series, &event.event).await?;
            let now = Utc::now();
            let event_goals: Vec<String> = sqlx::query_scalar!(
                r#"SELECT DISTINCT racetime_goal_slug AS "slug!" FROM events WHERE racetime_goal_slug IS NOT NULL ORDER BY racetime_goal_slug"#
            ).fetch_all(&mut *transaction).await?;
            html! {
                h2 : "Manage Weekly Schedules";
                p : "Weekly schedules define recurring race times for this event. Races are automatically created based on these schedules.";
                @if schedules.is_empty() {
                    p : "No weekly schedules configured for this event.";
                } else {
                    table {
                        thead {
                            tr {
                                th : "Name";
                                th : "Frequency";
                                th : "Time";
                                th : "Timezone";
                                th : "Next Race";
                                th : "Active";
                                th;
                            }
                        }
                        tbody {
                            @for schedule in &schedules {
                                tr {
                                    td : &schedule.name;
                                    td : format!("{} ({} days)", frequency_display(schedule.frequency_days), schedule.frequency_days);
                                    td : schedule.time_of_day.format("%H:%M").to_string();
                                    td : schedule.timezone.name();
                                    td {
                                        @if schedule.active {
                                            : format_datetime(schedule.next_after(now), DateTimeFormat { long: false, running_text: false });
                                        } else {
                                            : "(inactive)";
                                        }
                                    }
                                    td {
                                        @if schedule.active {
                                            : "Yes";
                                        } else {
                                            : "No";
                                        }
                                    }
                                    td {
                                        div(class = "button-row") {
                                            a(class = "button config-edit-btn", href = uri!(weekly_schedule_edit_get(event.series, &*event.event, schedule.id))) : "Edit";
                                            @let toggle_text = if schedule.active { "Pause" } else { "Resume" };
                                            @let toggle_errors = defaults.toggle_errors(schedule.id);
                                            @let (toggle_errors, toggle_button) = button_form(uri!(weekly_schedule_toggle(event.series, &*event.event, schedule.id)), csrf, toggle_errors, toggle_text);
                                            : toggle_errors;
                                            : toggle_button;
                                            @let errors = defaults.delete_errors(schedule.id);
                                            @let (errors, button) = button_form(uri!(weekly_schedule_delete(event.series, &*event.event, schedule.id)), csrf, errors, "Delete");
                                            : errors;
                                            : button;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                h3 : "Add New Schedule";
                @let mut errors = defaults.add_errors();
                : full_form(uri!(weekly_schedule_add(event.series, &*event.event)), csrf, html! {
                    : form_field("name", &mut errors, html! {
                        label(for = "name") : "Schedule Name:";
                        input(type = "text", id = "name", name = "name", value? = defaults.add_name(), placeholder = "e.g., Saturday, Kokiri");
                        label(class = "help") : "(A unique name for this schedule)";
                    });
                    : form_field("frequency_days", &mut errors, html! {
                        label(for = "frequency_days") : "Frequency:";
                        select(id = "frequency_days", name = "frequency_days") {
                            option(value = "7", selected? = defaults.add_frequency().map_or(true, |v| v == "7")) : "Weekly (7 days)";
                            option(value = "14", selected? = defaults.add_frequency().map_or(false, |v| v == "14")) : "Biweekly (14 days)";
                            option(value = "28", selected? = defaults.add_frequency().map_or(false, |v| v == "28")) : "Monthly (28 days)";
                        }
                    });
                    : form_field("time_of_day", &mut errors, html! {
                        label(for = "time_of_day") : "Time of Day:";
                        input(type = "time", id = "time_of_day", name = "time_of_day", value = defaults.add_time().unwrap_or("18:00"));
                    });
                    : form_field("timezone", &mut errors, html! {
                        label(for = "timezone") : "Timezone:";
                        select(id = "timezone", name = "timezone") {
                            option(value = "", disabled = "disabled", selected? = defaults.add_timezone().map_or(me.timezone.is_none(), |v| v.is_empty() && me.timezone.is_none())) : "Select timezone";
                            option(value = me.timezone.map(|timezone| timezone.name()).unwrap_or(""), id = "local-tz-option", selected? = defaults.add_timezone().map_or(me.timezone.is_some(), |v| v.is_empty() && me.timezone.is_some())) {
                                @if let Some(timezone) = me.timezone {
                                    : format!("Profile timezone ({})", timezone.name());
                                } else {
                                    : "Local timezone (detecting...)";
                                }
                            }
                            option(value = "UTC", selected? = defaults.add_timezone().map_or(false, |v| v == "UTC")) : "UTC";
                            option(value = "Europe/Berlin", selected? = defaults.add_timezone().map_or(false, |v| v == "Europe/Berlin")) : "Europe/Berlin (CET/CEST)";
                            option(value = "America/New_York", selected? = defaults.add_timezone().map_or(false, |v| v == "America/New_York")) : "America/New_York (Eastern)";
                            option(value = "America/Los_Angeles", selected? = defaults.add_timezone().map_or(false, |v| v == "America/Los_Angeles")) : "America/Los_Angeles (Pacific)";
                        }
                        label(class = "help") : "(Defaults to your local timezone)";
                    });
                    : form_field("anchor_date", &mut errors, html! {
                        label(for = "anchor_date") : "Anchor Date:";
                        input(type = "date", id = "anchor_date", name = "anchor_date", value? = defaults.add_anchor_date());
                        label(class = "help") : "(The first occurrence date; future races are calculated from this)";
                    });
                    : form_field("settings_description", &mut errors, html! {
                        label(for = "settings_description") : "Settings Description:";
                        input(type = "text", id = "settings_description", name = "settings_description", value? = defaults.add_settings_description(), placeholder = "e.g., variety, standard");
                        label(class = "help") : "(Short description shown in race room welcome message)";
                    });
                    : form_field("notification_channel_id", &mut errors, html! {
                        label(for = "notification_channel_id") : "Notification Channel ID:";
                        input(type = "text", id = "notification_channel_id", name = "notification_channel_id", value? = defaults.add_notification_channel(), placeholder = "Discord channel ID (optional)");
                        label(class = "help") : "(Discord channel to post race notifications when room opens; leave empty for default)";
                    });
                    : form_field("notification_role_id", &mut errors, html! {
                        label(for = "notification_role_id") : "Notification Role ID:";
                        input(type = "text", id = "notification_role_id", name = "notification_role_id", value? = defaults.add_notification_role(), placeholder = "Discord role ID (optional)");
                        label(class = "help") : "(Discord role to ping in the race announcement; leave empty for no ping)";
                    });
                    : form_field("room_open_minutes_before", &mut errors, html! {
                        label(for = "room_open_minutes_before") : "Open Room (minutes before):";
                        input(type = "number", id = "room_open_minutes_before", name = "room_open_minutes_before", value = defaults.add_room_open_minutes().unwrap_or("30"), min = "1", max = "60");
                        label(class = "help") : "(How many minutes before the race start time to open the room)";
                    });
                    : form_field("racetime_goal", &mut errors, html! {
                        label(for = "racetime_goal") : "racetime.gg Goal Override:";
                        @let current_goal = defaults.add_racetime_goal().unwrap_or("");
                        @let unique_goals = event_goals.iter().map(|s| s.as_str()).collect::<Vec<_>>();
                        select(id = "racetime_goal", name = "racetime_goal") {
                            option(value = "", selected? = current_goal.is_empty()) : "None (use event default)";
                            @for goal_str in &unique_goals {
                                option(value = goal_str, selected? = current_goal == *goal_str) : goal_str;
                            }
                            option(value = "custom", selected? = current_goal == "custom") : "Custom...";
                        }
                        label(class = "help") : "(Override the racetime.gg goal used when opening rooms for this schedule)";
                    });
                    : form_field("racetime_goal_custom", &mut errors, html! {
                        label(for = "racetime_goal_custom") : "Custom Goal String:";
                        input(type = "text", id = "racetime_goal_custom", name = "racetime_goal_custom", value? = defaults.add_racetime_goal_custom(), placeholder = "Exact goal string on racetime.gg");
                        label(class = "help") : "(Only used when \"Custom...\" is selected above)";
                    });
                    : form_field("active", &mut errors, html! {
                        input(type = "checkbox", id = "active", name = "active", checked? = defaults.add_active().unwrap_or(true));
                        label(for = "active") : "Active";
                        label(class = "help") : "(Inactive schedules do not generate races)";
                    });
                }, errors, "Add Schedule");
            }
        } else {
            html! {
                article {
                    p : "This page is for organizers of this event only.";
                }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(weekly_schedules_get(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Manage Weekly Schedules — {}", event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/weekly-schedules")]
pub(crate) async fn weekly_schedules_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(weekly_schedules_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        data,
        WeeklySchedulesFormDefaults::None,
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct AddWeeklyScheduleForm {
    #[field(default = String::new())]
    csrf: String,
    name: String,
    frequency_days: i16,
    time_of_day: String,
    timezone: String,
    anchor_date: String,
    active: bool,
    #[field(default = None)]
    settings_description: Option<String>,
    #[field(default = None)]
    notification_channel_id: Option<String>,
    #[field(default = None)]
    notification_role_id: Option<String>,
    #[field(default = Some(30))]
    room_open_minutes_before: Option<i16>,
    /// Empty string = use event default, "custom" = use racetime_goal_custom, otherwise the literal goal string.
    #[field(default = String::new())]
    racetime_goal: String,
    #[field(default = None)]
    racetime_goal_custom: Option<String>,
}

#[rocket::post("/event/<series>/<event>/configure/weekly-schedules", data = "<form>")]
pub(crate) async fn weekly_schedule_add(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, AddWeeklyScheduleForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        if value.name.trim().is_empty() {
            form.context.push_error(
                form::Error::validation("Schedule name is required.").with_name("name"),
            );
        }
        // Check for duplicate name
        let existing =
            WeeklySchedule::for_event(&mut transaction, data.series, &data.event).await?;
        if existing
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(value.name.trim()))
        {
            form.context.push_error(
                form::Error::validation("A schedule with this name already exists.")
                    .with_name("name"),
            );
        }
        let time_of_day = match NaiveTime::parse_from_str(&value.time_of_day, "%H:%M") {
            Ok(t) => Some(t),
            Err(_) => {
                form.context.push_error(
                    form::Error::validation("Invalid time format. Use HH:MM.")
                        .with_name("time_of_day"),
                );
                None
            }
        };
        let timezone: Option<Tz> = match value.timezone.parse() {
            Ok(tz) => Some(tz),
            Err(_) => {
                form.context
                    .push_error(form::Error::validation("Invalid timezone.").with_name("timezone"));
                None
            }
        };
        let anchor_date = match NaiveDate::parse_from_str(&value.anchor_date, "%Y-%m-%d") {
            Ok(d) => Some(d),
            Err(_) => {
                form.context.push_error(
                    form::Error::validation("Invalid date format. Use YYYY-MM-DD.")
                        .with_name("anchor_date"),
                );
                None
            }
        };
        let notification_channel_id = value.notification_channel_id.as_ref().and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                match trimmed.parse::<u64>() {
                    Ok(id) => Some(PgSnowflake(ChannelId::new(id))),
                    Err(_) => {
                        form.context.push_error(
                            form::Error::validation(
                                "Invalid Discord channel ID. Must be a number.",
                            )
                            .with_name("notification_channel_id"),
                        );
                        None
                    }
                }
            }
        });
        let notification_role_id = value.notification_role_id.as_ref().and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                match trimmed.parse::<u64>() {
                    Ok(id) => Some(PgSnowflake(RoleId::new(id))),
                    Err(_) => {
                        form.context.push_error(
                            form::Error::validation("Invalid Discord role ID. Must be a number.")
                                .with_name("notification_role_id"),
                        );
                        None
                    }
                }
            }
        });
        let racetime_goal = match value.racetime_goal.as_str() {
            "" => None,
            "custom" => {
                let custom = value
                    .racetime_goal_custom
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if custom.is_none() {
                    form.context.push_error(
                        form::Error::validation("Please enter a custom goal string.")
                            .with_name("racetime_goal_custom"),
                    );
                }
                custom
            }
            other => Some(other.to_string()),
        };
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                weekly_schedules_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    WeeklySchedulesFormDefaults::AddContext(form.context),
                )
                .await?,
            )
        } else {
            let schedule = WeeklySchedule {
                id: Id::new(&mut transaction).await?,
                series: data.series,
                event: data.event.to_string(),
                name: value.name.trim().to_string(),
                frequency_days: value.frequency_days,
                time_of_day: time_of_day.unwrap(),
                timezone: timezone.unwrap(),
                anchor_date: anchor_date.unwrap(),
                active: value.active,
                settings_description: value.settings_description.as_ref().and_then(|s| {
                    if s.trim().is_empty() {
                        None
                    } else {
                        Some(s.trim().to_string())
                    }
                }),
                notification_channel_id,
                notification_role_id,
                room_open_minutes_before: value.room_open_minutes_before.unwrap_or(30),
                racetime_goal,
            };
            schedule.save(&mut transaction).await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(weekly_schedules_get(series, event))))
        }
    } else {
        RedirectOrContent::Content(
            weekly_schedules_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                WeeklySchedulesFormDefaults::AddContext(form.context),
            )
            .await?,
        )
    })
}

#[rocket::post(
    "/event/<series>/<event>/configure/weekly-schedules/<schedule_id>/delete",
    data = "<form>"
)]
pub(crate) async fn weekly_schedule_delete(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    schedule_id: Id<WeeklySchedules>,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if form.value.is_some() {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        let schedule = WeeklySchedule::from_id(&mut transaction, schedule_id).await?;
        if schedule.is_none() {
            form.context
                .push_error(form::Error::validation("Schedule not found."));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                weekly_schedules_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    WeeklySchedulesFormDefaults::DeleteContext(schedule_id, form.context),
                )
                .await?,
            )
        } else {
            let schedule = schedule.unwrap();
            let affected_message_ids = schedule.delete_upcoming_races(&mut transaction).await?;
            WeeklySchedule::delete(&mut transaction, schedule_id).await?;
            transaction.commit().await?;
            let discord_ctx = discord_ctx.read().await;
            for message_id in affected_message_ids {
                let _ = crate::volunteer_requests::update_volunteer_post_by_message_id(
                    pool,
                    &discord_ctx,
                    series,
                    event,
                    message_id,
                )
                .await;
            }
            RedirectOrContent::Redirect(Redirect::to(uri!(weekly_schedules_get(series, event))))
        }
    } else {
        RedirectOrContent::Content(
            weekly_schedules_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                WeeklySchedulesFormDefaults::DeleteContext(schedule_id, form.context),
            )
            .await?,
        )
    })
}

#[rocket::post(
    "/event/<series>/<event>/configure/weekly-schedules/<schedule_id>/toggle",
    data = "<form>"
)]
pub(crate) async fn weekly_schedule_toggle(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    schedule_id: Id<WeeklySchedules>,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if form.value.is_some() {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        let schedule = WeeklySchedule::from_id(&mut transaction, schedule_id).await?;
        if schedule.is_none() {
            form.context
                .push_error(form::Error::validation("Schedule not found."));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                weekly_schedules_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    WeeklySchedulesFormDefaults::ToggleContext(schedule_id, form.context),
                )
                .await?,
            )
        } else {
            let mut schedule = schedule.unwrap();
            let was_active = schedule.active;
            schedule.active = !schedule.active;
            let affected_message_ids = if was_active {
                // Pausing: remove upcoming races so they aren't stale when the schedule resumes
                schedule.delete_upcoming_races(&mut transaction).await?
            } else {
                vec![]
            };
            schedule.save(&mut transaction).await?;
            transaction.commit().await?;
            let discord_ctx = discord_ctx.read().await;
            for message_id in affected_message_ids {
                let _ = crate::volunteer_requests::update_volunteer_post_by_message_id(
                    pool,
                    &discord_ctx,
                    series,
                    event,
                    message_id,
                )
                .await;
            }
            RedirectOrContent::Redirect(Redirect::to(uri!(weekly_schedules_get(series, event))))
        }
    } else {
        RedirectOrContent::Content(
            weekly_schedules_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                WeeklySchedulesFormDefaults::ToggleContext(schedule_id, form.context),
            )
            .await?,
        )
    })
}

async fn weekly_schedule_edit_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    schedule: WeeklySchedule,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    // Get the racetime category slug for this series
    let racetime_category = sqlx::query_scalar!(
        r#"
        SELECT grc.category_slug
        FROM game_series gs
        JOIN game_racetime_connection grc ON gs.game_id = grc.game_id
        WHERE gs.series = $1
        LIMIT 1
        "#,
        event.series as _
    )
    .fetch_optional(&mut *transaction)
    .await?;

    let event_goals: Vec<String> = sqlx::query_scalar!(
        r#"SELECT DISTINCT racetime_goal_slug AS "slug!" FROM events WHERE racetime_goal_slug IS NOT NULL ORDER BY racetime_goal_slug"#
    ).fetch_all(&mut *transaction).await?;

    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let content = if event.is_ended() {
        html! {
            article {
                p : "This event has ended and can no longer be configured.";
            }
        }
    } else if let Some(ref me) = me {
        if event.organizers(&mut transaction).await?.contains(me) || me.is_global_admin() {
            let mut errors = ctx.errors().collect_vec();
            html! {
                h2 : format!("Edit Schedule: {}", schedule.name);
                : full_form(uri!(weekly_schedule_edit_post(event.series, &*event.event, schedule.id)), csrf, html! {
                    : form_field("name", &mut errors, html! {
                        label(for = "name") : "Schedule Name:";
                        input(type = "text", id = "name", name = "name", value = ctx.field_value("name").unwrap_or(&schedule.name));
                    });
                    : form_field("frequency_days", &mut errors, html! {
                        label(for = "frequency_days") : "Frequency:";
                        select(id = "frequency_days", name = "frequency_days") {
                            @let current_freq = ctx.field_value("frequency_days").and_then(|v| v.parse::<i16>().ok()).unwrap_or(schedule.frequency_days);
                            option(value = "7", selected? = current_freq == 7) : "Weekly (7 days)";
                            option(value = "14", selected? = current_freq == 14) : "Biweekly (14 days)";
                            option(value = "28", selected? = current_freq == 28) : "Monthly (28 days)";
                        }
                    });
                    : form_field("time_of_day", &mut errors, html! {
                        label(for = "time_of_day") : "Time of Day:";
                        input(type = "time", id = "time_of_day", name = "time_of_day", value = ctx.field_value("time_of_day").unwrap_or(&schedule.time_of_day.format("%H:%M").to_string()));
                    });
                    : form_field("timezone", &mut errors, html! {
                        label(for = "timezone") : "Timezone:";
                        @let current_tz = ctx.field_value("timezone").unwrap_or(schedule.timezone.name());
                        select(id = "timezone", name = "timezone") {
                            @if current_tz != "UTC" && current_tz != "Europe/Berlin" && current_tz != "America/New_York" && current_tz != "America/Los_Angeles" {
                                option(value = current_tz, selected = "selected") : format!("{} (current)", current_tz);
                            }
                            option(value = me.timezone.map(|timezone| timezone.name()).unwrap_or(""), id = "local-tz-option") {
                                @if let Some(timezone) = me.timezone {
                                    : format!("Profile timezone ({})", timezone.name());
                                } else {
                                    : "Local timezone (detecting...)";
                                }
                            }
                            option(value = "UTC", selected? = current_tz == "UTC") : "UTC";
                            option(value = "Europe/Berlin", selected? = current_tz == "Europe/Berlin") : "Europe/Berlin (CET/CEST)";
                            option(value = "America/New_York", selected? = current_tz == "America/New_York") : "America/New_York (Eastern)";
                            option(value = "America/Los_Angeles", selected? = current_tz == "America/Los_Angeles") : "America/Los_Angeles (Pacific)";
                        }
                        label(class = "help") : "(Defaults to your local timezone)";
                    });
                    : form_field("anchor_date", &mut errors, html! {
                        label(for = "anchor_date") : "Anchor Date:";
                        input(type = "date", id = "anchor_date", name = "anchor_date", value = ctx.field_value("anchor_date").unwrap_or(&schedule.anchor_date.format("%Y-%m-%d").to_string()));
                    });
                    : form_field("settings_description", &mut errors, html! {
                        label(for = "settings_description") : "Settings Description:";
                        input(type = "text", id = "settings_description", name = "settings_description", value = ctx.field_value("settings_description").unwrap_or(schedule.settings_description.as_deref().unwrap_or("")), placeholder = "e.g., variety, standard");
                        label(class = "help") : "(Short description shown in race room welcome message)";
                    });
                    @let notification_channel_str = schedule.notification_channel_id.map(|PgSnowflake(id)| id.get().to_string()).unwrap_or_default();
                    : form_field("notification_channel_id", &mut errors, html! {
                        label(for = "notification_channel_id") : "Notification Channel ID:";
                        input(type = "text", id = "notification_channel_id", name = "notification_channel_id", value = ctx.field_value("notification_channel_id").unwrap_or(&notification_channel_str), placeholder = "Discord channel ID (optional)");
                        label(class = "help") : "(Discord channel to post race notifications when room opens; leave empty for default)";
                    });
                    @let notification_role_str = schedule.notification_role_id.map(|PgSnowflake(id)| id.get().to_string()).unwrap_or_default();
                    : form_field("notification_role_id", &mut errors, html! {
                        label(for = "notification_role_id") : "Notification Role ID:";
                        input(type = "text", id = "notification_role_id", name = "notification_role_id", value = ctx.field_value("notification_role_id").unwrap_or(&notification_role_str), placeholder = "Discord role ID (optional)");
                        label(class = "help") : "(Discord role to ping in the race announcement; leave empty for no ping)";
                    });
                    : form_field("room_open_minutes_before", &mut errors, html! {
                        label(for = "room_open_minutes_before") : "Open Room (minutes before):";
                        @let current_minutes = ctx.field_value("room_open_minutes_before").and_then(|v| v.parse::<i16>().ok()).unwrap_or(schedule.room_open_minutes_before);
                        input(type = "number", id = "room_open_minutes_before", name = "room_open_minutes_before", value = current_minutes.to_string(), min = "1", max = "60");
                        label(class = "help") : "(How many minutes before the race start time to open the room)";
                    });
                    : form_field("racetime_goal", &mut errors, html! {
                        label(for = "racetime_goal") : "racetime.gg Goal Override:";
                        @let current_goal = ctx.field_value("racetime_goal").unwrap_or_else(|| {
                            match schedule.racetime_goal.as_deref() {
                                None => "",
                                Some(g) if event_goals.iter().any(|s| s == g) => g,
                                Some(_) => "custom",
                            }
                        });
                        @let unique_goals = event_goals.iter().map(|s| s.as_str()).collect::<Vec<_>>();
                        select(id = "racetime_goal", name = "racetime_goal", data_racetime_category = racetime_category.as_deref().unwrap_or(""), data_current_goal = current_goal) {
                            option(value = "", selected? = current_goal.is_empty()) : "None (use event default)";
                            @for goal_str in &unique_goals {
                                option(value = goal_str, selected? = current_goal == *goal_str) : goal_str;
                            }
                            option(value = "custom", selected? = current_goal == "custom") : "Custom...";
                        }
                        label(class = "help") : "(Override the racetime.gg goal used when opening rooms for this schedule)";
                    });
                    : form_field("racetime_goal_custom", &mut errors, html! {
                        label(for = "racetime_goal_custom") : "Custom Goal String:";
                        @let custom_val = ctx.field_value("racetime_goal_custom").unwrap_or_else(|| {
                            match schedule.racetime_goal.as_deref() {
                                Some(g) if !event_goals.iter().any(|s| s == g) => g,
                                _ => "",
                            }
                        });
                        input(type = "text", id = "racetime_goal_custom", name = "racetime_goal_custom", value = custom_val, placeholder = "Exact goal string on racetime.gg");
                        label(class = "help") : "(Only used when \"Custom...\" is selected above)";
                    });
                    : form_field("active", &mut errors, html! {
                        input(type = "checkbox", id = "active", name = "active", checked? = ctx.field_value("active").map_or(schedule.active, |v| v == "on"));
                        label(for = "active") : "Active";
                    });
                }, errors, "Save");
                p {
                    a(href = uri!(weekly_schedules_get(event.series, &*event.event))) : "Back to schedule list";
                }
            }
        } else {
            html! {
                article {
                    p : "This page is for organizers of this event only.";
                }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(weekly_schedule_edit_get(event.series, &*event.event, schedule.id)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Edit Schedule — {}", event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/weekly-schedules/<schedule_id>/edit")]
pub(crate) async fn weekly_schedule_edit_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
    schedule_id: Id<WeeklySchedules>,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let schedule = WeeklySchedule::from_id(&mut transaction, schedule_id)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(weekly_schedule_edit_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        data,
        schedule,
        Context::default(),
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EditWeeklyScheduleForm {
    #[field(default = String::new())]
    csrf: String,
    name: String,
    frequency_days: i16,
    time_of_day: String,
    timezone: String,
    anchor_date: String,
    active: bool,
    #[field(default = None)]
    settings_description: Option<String>,
    #[field(default = None)]
    notification_channel_id: Option<String>,
    #[field(default = None)]
    notification_role_id: Option<String>,
    #[field(default = Some(30))]
    room_open_minutes_before: Option<i16>,
    /// Empty string = use event default, "custom" = use racetime_goal_custom, otherwise the literal goal string.
    #[field(default = String::new())]
    racetime_goal: String,
    #[field(default = None)]
    racetime_goal_custom: Option<String>,
}

#[rocket::post(
    "/event/<series>/<event>/configure/weekly-schedules/<schedule_id>/edit",
    data = "<form>"
)]
pub(crate) async fn weekly_schedule_edit_post(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    schedule_id: Id<WeeklySchedules>,
    form: Form<Contextual<'_, EditWeeklyScheduleForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut schedule = WeeklySchedule::from_id(&mut transaction, schedule_id)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    Ok(if let Some(ref value) = form.value {
        if data.is_ended() {
            form.context.push_error(form::Error::validation(
                "This event has ended and can no longer be configured",
            ));
        }
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            form.context.push_error(form::Error::validation(
                "You must be an organizer to configure this event.",
            ));
        }
        if value.name.trim().is_empty() {
            form.context.push_error(
                form::Error::validation("Schedule name is required.").with_name("name"),
            );
        }
        // Check for duplicate name (excluding current schedule)
        let existing =
            WeeklySchedule::for_event(&mut transaction, data.series, &data.event).await?;
        if existing
            .iter()
            .any(|s| s.id != schedule_id && s.name.eq_ignore_ascii_case(value.name.trim()))
        {
            form.context.push_error(
                form::Error::validation("A schedule with this name already exists.")
                    .with_name("name"),
            );
        }
        let time_of_day = match NaiveTime::parse_from_str(&value.time_of_day, "%H:%M") {
            Ok(t) => Some(t),
            Err(_) => {
                form.context.push_error(
                    form::Error::validation("Invalid time format. Use HH:MM.")
                        .with_name("time_of_day"),
                );
                None
            }
        };
        let timezone: Option<Tz> = match value.timezone.parse() {
            Ok(tz) => Some(tz),
            Err(_) => {
                form.context
                    .push_error(form::Error::validation("Invalid timezone.").with_name("timezone"));
                None
            }
        };
        let anchor_date = match NaiveDate::parse_from_str(&value.anchor_date, "%Y-%m-%d") {
            Ok(d) => Some(d),
            Err(_) => {
                form.context.push_error(
                    form::Error::validation("Invalid date format. Use YYYY-MM-DD.")
                        .with_name("anchor_date"),
                );
                None
            }
        };
        let notification_channel_id = value.notification_channel_id.as_ref().and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                match trimmed.parse::<u64>() {
                    Ok(id) => Some(PgSnowflake(ChannelId::new(id))),
                    Err(_) => {
                        form.context.push_error(
                            form::Error::validation(
                                "Invalid Discord channel ID. Must be a number.",
                            )
                            .with_name("notification_channel_id"),
                        );
                        None
                    }
                }
            }
        });
        let notification_role_id = value.notification_role_id.as_ref().and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                match trimmed.parse::<u64>() {
                    Ok(id) => Some(PgSnowflake(RoleId::new(id))),
                    Err(_) => {
                        form.context.push_error(
                            form::Error::validation("Invalid Discord role ID. Must be a number.")
                                .with_name("notification_role_id"),
                        );
                        None
                    }
                }
            }
        });
        let racetime_goal = match value.racetime_goal.as_str() {
            "" => None,
            "custom" => {
                let custom = value
                    .racetime_goal_custom
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if custom.is_none() {
                    form.context.push_error(
                        form::Error::validation("Please enter a custom goal string.")
                            .with_name("racetime_goal_custom"),
                    );
                }
                custom
            }
            other => Some(other.to_string()),
        };
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                weekly_schedule_edit_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    data,
                    schedule,
                    form.context,
                )
                .await?,
            )
        } else {
            schedule.name = value.name.trim().to_string();
            schedule.frequency_days = value.frequency_days;
            schedule.time_of_day = time_of_day.unwrap();
            schedule.timezone = timezone.unwrap();
            schedule.anchor_date = anchor_date.unwrap();
            schedule.active = value.active;
            schedule.settings_description = value.settings_description.as_ref().and_then(|s| {
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s.trim().to_string())
                }
            });
            schedule.notification_channel_id = notification_channel_id;
            schedule.notification_role_id = notification_role_id;
            schedule.room_open_minutes_before = value.room_open_minutes_before.unwrap_or(30);
            schedule.racetime_goal = racetime_goal;
            schedule.save(&mut transaction).await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(weekly_schedules_get(series, event))))
        }
    } else {
        RedirectOrContent::Content(
            weekly_schedule_edit_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                data,
                schedule,
                form.context,
            )
            .await?,
        )
    })
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct InfoPageForm {
    #[field(default = String::new())]
    csrf: String,
    content: String,
    #[field(default = false)]
    reset: bool,
}

#[rocket::get("/event/<series>/<event>/configure/info-page")]
pub(crate) async fn info_page_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let is_authorized = if let Some(ref me) = me {
        data.organizers(&mut transaction).await?.contains(me) || me.is_global_admin()
    } else {
        false
    };
    if !is_authorized {
        let header = data
            .header(&mut transaction, me.as_ref(), Tab::Configure, false)
            .await?;
        return Ok(page(
            transaction,
            &me,
            &uri,
            PageStyle {
                chests: data.chests().await?,
                ..PageStyle::default()
            },
            &format!("Edit Info Page — {}", data.display_name),
            html! {
                : header;
                article {
                    p : "This page is for organizers of this event only.";
                }
            },
        )
        .await?);
    }
    let existing: Option<String> = sqlx::query_scalar!(
        "SELECT content FROM event_descriptions WHERE series = $1 AND event = $2",
        data.series as _,
        &*data.event,
    )
    .fetch_optional(&mut *transaction)
    .await?;
    let has_custom = existing.is_some();
    let initial_content = existing.unwrap_or_else(|| {
        let dn_escaped = data
            .display_name
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!(
            "<p>Welcome to the <strong>{}</strong> event.</p>",
            dn_escaped
        )
    });
    let csrf = csrf.as_ref();
    let header = data
        .header(&mut transaction, me.as_ref(), Tab::Configure, false)
        .await?;
    let content = html! {
        : header;
        article {
            h2 : "Edit Info Page";
            p {
                : "Use the editor below to customize the info page for this event. ";
                : "Use the ";
                strong : "Insert organizer list";
                : " button to add a placeholder that automatically shows the current organizer names.";
            }
            form(action = uri!(info_page_post(data.series, &*data.event)), method = "post") {
                : csrf;
                textarea(name = "content", id = "editor-content", style = "min-height: 300px; width: 100%;") {
                    : RawHtml(initial_content);
                }
                div(style = "margin-top: 1em;") {
                    input(type = "submit", value = "Save");
                    @if has_custom {
                        : " ";
                        button(
                            type = "submit",
                            name = "reset",
                            value = "true",
                            style = "margin-left: 1em;",
                            onclick = "return confirm('Delete custom description? The info page will revert to the default content.')"
                        ) : "Delete custom description";
                    }
                }
            }
            script(src = "https://cdnjs.cloudflare.com/ajax/libs/tinymce/8.1.2/tinymce.min.js") {}
            script(src = static_url!("info-page-editor.js")) {}
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: data.chests().await?,
            ..PageStyle::default()
        },
        &format!("Edit Info Page — {}", data.display_name),
        content,
    )
    .await?)
}

#[rocket::post("/event/<series>/<event>/configure/info-page", data = "<form>")]
pub(crate) async fn info_page_post(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, InfoPageForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.context.errors().next().is_some() {
        return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
            info_page_get(data.series, &*data.event)
        ))));
    }
    if let Some(ref value) = form.value {
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        if value.reset {
            sqlx::query!(
                "DELETE FROM event_descriptions WHERE series = $1 AND event = $2",
                data.series as _,
                &*data.event,
            )
            .execute(&mut *transaction)
            .await?;
        } else if !value.content.trim().is_empty() {
            sqlx::query!(
                "INSERT INTO event_descriptions (series, event, content) VALUES ($1, $2, $3)
                 ON CONFLICT (series, event) DO UPDATE SET content = EXCLUDED.content",
                data.series as _,
                &*data.event,
                value.content,
            )
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        crate::event::info(data.series, &*data.event)
    ))))
}

async fn round_labels_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let content = if let Some(ref me) = me {
        if event.organizers(&mut transaction).await?.contains(me) || me.is_global_admin() {
            let pool_names = sqlx::query_scalar!(
                "SELECT mapped_name FROM startgg_pool_name_mappings \
                 WHERE series = $1 AND event = $2 \
                 ORDER BY original_identifier::int",
                event.series as _,
                &event.event
            )
            .fetch_all(&mut *transaction)
            .await?;
            let pool_names_text = pool_names.join("\n");

            let mappings = sqlx::query!(
                "SELECT id, original_phase, original_round, mapped_phase, mapped_round \
                 FROM startgg_phase_round_mappings \
                 WHERE series = $1 AND event = $2 \
                 ORDER BY id",
                event.series as _,
                &event.event
            )
            .fetch_all(&mut *transaction)
            .await?;

            let sample_race = sqlx::query!(
                "SELECT phase, round FROM races \
                 WHERE series = $1 AND event = $2 AND ignored = false \
                 AND (phase IS NOT NULL OR round IS NOT NULL) \
                 ORDER BY start NULLS LAST LIMIT 1",
                event.series as _,
                &event.event
            )
            .fetch_optional(&mut *transaction)
            .await?;

            let sample_phase = sample_race
                .as_ref()
                .and_then(|r| r.phase.clone())
                .unwrap_or_else(|| "Winners Bracket".to_owned());
            let sample_round = sample_race
                .as_ref()
                .and_then(|r| r.round.clone())
                .unwrap_or_else(|| "Round 1".to_owned());
            let sample_pool = pool_names
                .first()
                .cloned()
                .unwrap_or_else(|| "Pool 1".to_owned());

            html! {
                h2 : "Pool Names";
                p : "Enter pool display names, one per line. The 1st line replaces Pool 1, 2nd line Pool 2, and so on.";
                : full_form(uri!(save_pool_names(event.series, &*event.event)), csrf, html! {
                    fieldset {
                        textarea(name = "pool_names", rows = "6", style = "width: 100%; max-width: 400px;") : pool_names_text;
                    }
                }, vec![], "Save Pool Names");

                h2 : "Round Label Rules";
                p {
                    : "Rules remap phase/round strings from start.gg. Most specific rules (both fields matched) take priority over wildcards (blank = match any). Leave \"Set to\" fields blank to leave that value unchanged.";
                    br;
                    : "Placeholders: ";
                    code : "{% pool %}";
                    : ", ";
                    code : "{% phase %}";
                    : ", ";
                    code : "{% round %}";
                }
                @if mappings.is_empty() {
                    p : "No rules configured.";
                } else {
                    table {
                        thead {
                            tr {
                                th : "Match phase";
                                th : "Match round";
                                th : "Set phase to";
                                th : "Set round to";
                                th;
                            }
                        }
                        tbody {
                            @for row in &mappings {
                                tr {
                                    td : row.original_phase.as_deref().unwrap_or("(any)");
                                    td : row.original_round.as_deref().unwrap_or("(any)");
                                    td : row.mapped_phase.as_deref().unwrap_or("(unchanged)");
                                    td : row.mapped_round.as_deref().unwrap_or("(unchanged)");
                                    td {
                                        @let (apply_errors, apply_button) = button_form(uri!(apply_round_mapping(event.series, &*event.event, row.id)), csrf, vec![], "Apply to Existing");
                                        : apply_errors;
                                        @let (errors, button) = button_form(uri!(remove_round_mapping(event.series, &*event.event, row.id)), csrf, vec![], "Remove");
                                        : errors;
                                        div(class = "button-row") {
                                            : apply_button;
                                            : button;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                h3 : "Add a rule";
                : full_form(uri!(add_round_mapping(event.series, &*event.event)), csrf, html! {
                    fieldset {
                        label(for = "original_phase") : "Match phase:";
                        input(type = "text", id = "original_phase", name = "original_phase", placeholder = "blank = any");
                    }
                    fieldset {
                        label(for = "original_round") : "Match round:";
                        input(type = "text", id = "original_round", name = "original_round", placeholder = "blank = any");
                    }
                    fieldset {
                        label(for = "mapped_phase") : "Set phase to:";
                        input(type = "text", id = "mapped_phase", name = "mapped_phase", placeholder = "blank = leave unchanged");
                    }
                    fieldset {
                        label(for = "mapped_round") : "Set round to:";
                        input(type = "text", id = "mapped_round", name = "mapped_round", placeholder = "blank = leave unchanged");
                    }
                    p(id = "round-label-preview",
                      data_event_name = event.display_name.as_str(),
                      data_sample_phase = sample_phase.as_str(),
                      data_sample_round = sample_round.as_str(),
                      data_sample_pool = sample_pool.as_str(),
                      style = "font-style: italic; color: var(--text-muted);") {};
                }, vec![], "Add Rule");
                script(src = static_url!("zsr-title-preview.js")) {}
            }
        } else {
            html! {
                article {
                    p : "This page is for organizers of this event only.";
                }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(round_labels_get(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Manage Round Labels — {}", event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/round-labels")]
pub(crate) async fn round_labels_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(round_labels_form(transaction, me, uri, csrf.as_ref(), data).await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct SavePoolNamesForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = String::new())]
    pool_names: String,
}

#[rocket::post(
    "/event/<series>/<event>/configure/round-labels/pool-names",
    data = "<form>"
)]
pub(crate) async fn save_pool_names(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, SavePoolNamesForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.context.errors().next().is_some() {
        return Ok(RedirectOrContent::Content(
            round_labels_form(transaction, Some(me), uri, csrf.as_ref(), data).await?,
        ));
    }
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if let Some(ref value) = form.value {
        sqlx::query!(
            "DELETE FROM startgg_pool_name_mappings WHERE series = $1 AND event = $2",
            data.series as _,
            &data.event
        )
        .execute(&mut *transaction)
        .await?;
        for (i, line) in value
            .pool_names
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            let identifier = (i + 1).to_string();
            sqlx::query!(
                "INSERT INTO startgg_pool_name_mappings (series, event, original_identifier, mapped_name) \
                 VALUES ($1, $2, $3, $4)",
                data.series as _, &data.event, &identifier, line.trim()
            ).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        round_labels_get(series, event)
    ))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct AddRoundMappingForm {
    #[field(default = String::new())]
    csrf: String,
    original_phase: Option<String>,
    original_round: Option<String>,
    mapped_phase: Option<String>,
    mapped_round: Option<String>,
}

#[rocket::post(
    "/event/<series>/<event>/configure/round-labels/mappings/add",
    data = "<form>"
)]
pub(crate) async fn add_round_mapping(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, AddRoundMappingForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.context.errors().next().is_some() {
        return Ok(RedirectOrContent::Content(
            round_labels_form(transaction, Some(me), uri, csrf.as_ref(), data).await?,
        ));
    }
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if let Some(ref value) = form.value {
        let original_phase = value
            .original_phase
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::trim)
            .map(str::to_owned);
        let original_round = value
            .original_round
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::trim)
            .map(str::to_owned);
        let mapped_phase = value
            .mapped_phase
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::trim)
            .map(str::to_owned);
        let mapped_round = value
            .mapped_round
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::trim)
            .map(str::to_owned);
        sqlx::query!(
            "INSERT INTO startgg_phase_round_mappings \
             (series, event, original_phase, original_round, mapped_phase, mapped_round) \
             VALUES ($1, $2, $3, $4, $5, $6)",
            data.series as _,
            &data.event,
            original_phase as _,
            original_round as _,
            mapped_phase as _,
            mapped_round as _
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        round_labels_get(series, event)
    ))))
}

#[rocket::post(
    "/event/<series>/<event>/configure/round-labels/mappings/<mapping_id>/remove",
    data = "<form>"
)]
pub(crate) async fn remove_round_mapping(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    mapping_id: i64,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.context.errors().next().is_some() {
        return Ok(RedirectOrContent::Content(
            round_labels_form(transaction, Some(me), uri, csrf.as_ref(), data).await?,
        ));
    }
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if form.value.is_some() {
        sqlx::query!(
            "DELETE FROM startgg_phase_round_mappings WHERE id = $1 AND series = $2 AND event = $3",
            mapping_id,
            data.series as _,
            &data.event
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        round_labels_get(series, event)
    ))))
}

#[rocket::post(
    "/event/<series>/<event>/configure/round-labels/mappings/<mapping_id>/apply",
    data = "<form>"
)]
pub(crate) async fn apply_round_mapping(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    mapping_id: i64,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.context.errors().next().is_some() {
        return Ok(RedirectOrContent::Content(
            round_labels_form(transaction, Some(me), uri, csrf.as_ref(), data).await?,
        ));
    }
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if form.value.is_some() {
        let mapping = sqlx::query!(
            "SELECT original_phase, original_round, mapped_phase, mapped_round \
             FROM startgg_phase_round_mappings WHERE id = $1 AND series = $2 AND event = $3",
            mapping_id,
            data.series as _,
            &data.event
        )
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(mapping) = mapping {
            // Existing races have already been through the normalize step (Winners→WB, Losers→LB),
            // so normalize the original match values before comparing against stored phase/round.
            let normalize = |s: &str| s.replace("Winners", "WB").replace("Losers", "LB");
            let norm_orig_phase = mapping.original_phase.as_deref().map(&normalize);
            let norm_orig_round = mapping.original_round.as_deref().map(&normalize);

            let races = sqlx::query!(
                r#"SELECT id AS "id: i64", phase, round FROM races
                   WHERE series = $1 AND event = $2
                     AND ($3::text IS NULL OR phase = $3)
                     AND ($4::text IS NULL OR round = $4)"#,
                data.series as _,
                &data.event,
                norm_orig_phase as _,
                norm_orig_round as _
            )
            .fetch_all(&mut *transaction)
            .await?;

            for race in races {
                let orig_phase = race.phase.clone();
                let orig_round = race.round.clone();
                // Expand placeholders; skip races that need {% pool %} (pool info not stored).
                let new_phase = if let Some(ref template) = mapping.mapped_phase {
                    match crate::startgg::expand_placeholders(
                        template.clone(),
                        &orig_phase,
                        &orig_round,
                        None,
                    ) {
                        Ok(s) => Some(normalize(&s)),
                        Err(_) => continue,
                    }
                } else {
                    orig_phase.clone()
                };
                let new_round = if let Some(ref template) = mapping.mapped_round {
                    match crate::startgg::expand_placeholders(
                        template.clone(),
                        &orig_phase,
                        &orig_round,
                        None,
                    ) {
                        Ok(s) => Some(normalize(&s)),
                        Err(_) => continue,
                    }
                } else {
                    orig_round.clone()
                };
                sqlx::query!(
                    "UPDATE races SET phase = $2, round = $3 WHERE id = $1",
                    race.id,
                    new_phase as _,
                    new_round as _
                )
                .execute(&mut *transaction)
                .await?;
            }
            transaction.commit().await?;
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        round_labels_get(series, event)
    ))))
}

// ── Round Management ─────────────────────────────────────────────────────────

async fn rounds_form(
    mut transaction: Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    config: &Config,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let query_string = uri.0.query().map(|q| q.to_string());
    let saved = query_string
        .as_deref()
        .map_or(false, |q| q.split('&').any(|param| param == "saved=1"));

    let round_configs = event.round_configs(&mut transaction).await?;

    let mut rounds: Vec<String> = round_configs.keys().cloned().collect();

    // Primary source: start.gg API round names (canonical, normalized, no pool names, no qualifiers)
    if let MatchSource::StartGG(event_slug) = event.match_source() {
        if let Ok(startgg_rounds) = startgg::event_rounds(http_client, config, event_slug).await {
            for round in startgg_rounds {
                if !rounds.contains(&round) {
                    rounds.push(round);
                }
            }
        }
    }

    rounds.sort();

    let csrf_token = csrf.map(|c| c.authenticity_token());

    let content = html! {
        h1 : "Manage Rounds and Deadlines";
        @if saved {
            div(class = "success") {
                p : "Round settings saved successfully.";
            }
        }
        p {
            a(href = uri!(get(event.series, &*event.event))) : "← Back to Configure";
        }

        h2 : "Apply to All Rounds";
        form(method = "POST", action = uri!(rounds_apply_all(event.series, &*event.event)).to_string()) {
            @if let Some(ref token) = csrf_token {
                input(type = "hidden", name = "csrf", value = token);
            }
            input(type = "hidden", name = "tz_offset", value = "0");
            table {
                tr {
                    th : "Restream consent required";
                    th : "Scheduling deadline (your local time)";
                }
                tr {
                    td { input(type = "checkbox", name = "restream_consent_required"); }
                    td { input(type = "datetime-local", name = "scheduling_deadline"); }
                }
            }
            button(type = "submit") : "Apply to all rounds";
        }

        h2 : "Per-Round Settings";
        @if rounds.is_empty() {
            p : "No rounds found. Import races to get started.";
        } else {
            form(method = "POST", action = uri!(rounds_save(event.series, &*event.event)).to_string()) {
                @if let Some(ref token) = csrf_token {
                    input(type = "hidden", name = "csrf", value = token);
                }
                input(type = "hidden", name = "tz_offset", value = "0");
                table {
                    tr {
                        th : "Round";
                        th : "Restream consent required";
                        th : "Scheduling deadline (your local time)";
                    }
                    @for (i, round) in rounds.iter().enumerate() {
                        @let cfg = round_configs.get(round);
                        tr {
                            td {
                                input(type = "hidden", name = format!("round[{i}]"), value = round);
                                : round;
                            }
                            td {
                                input(type = "checkbox", name = format!("restream_consent_required[{i}]"),
                                      value = "true",
                                      checked? = cfg.map_or(false, |c| c.restream_consent_required));
                            }
                            td {
                                @let deadline_utc = cfg
                                    .and_then(|c| c.scheduling_deadline)
                                    .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
                                    .unwrap_or_default();
                                input(type = "datetime-local", name = format!("scheduling_deadline[{i}]"),
                                      data_utc = &deadline_utc, value = &deadline_utc);
                            }
                        }
                    }
                }
                button(type = "submit") : "Save";
            }
        }

        h2 : "Stamp Deadlines onto Open Races";
        p : "Updates all open races to use their round's current deadline. Resets reminder flags so notifications are re-sent.";
        form(method = "POST", action = uri!(rounds_apply_deadlines(event.series, &*event.event)).to_string()) {
            @if let Some(ref token) = csrf_token {
                input(type = "hidden", name = "csrf", value = token);
            }
            button(type = "submit") : "Apply deadlines to open races";
        }

        script {
            : RawHtml(r#"
                document.addEventListener('DOMContentLoaded', function() {
                    var offset = new Date().getTimezoneOffset();
                    document.querySelectorAll('input[name="tz_offset"]').forEach(function(el) { el.value = offset; });
                    document.querySelectorAll('input[type="datetime-local"][data-utc]').forEach(function(el) {
                        var utc = el.dataset.utc;
                        if (!utc) return;
                        var d = new Date(utc + 'Z');
                        var pad = function(n) { return String(n).padStart(2, '0'); };
                        el.value = d.getFullYear() + '-' + pad(d.getMonth()+1) + '-' + pad(d.getDate()) + 'T' + pad(d.getHours()) + ':' + pad(d.getMinutes());
                    });
                });
            "#);
        }
    };

    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Manage Rounds — {}", event.display_name),
        html! {
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/rounds")]
pub(crate) async fn rounds_get(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    config: &State<Config>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(rounds_form(
        transaction,
        http_client,
        config,
        me,
        uri,
        csrf.as_ref(),
        data,
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct RoundsApplyAllForm {
    #[field(default = String::new())]
    csrf: String,
    restream_consent_required: bool,
    scheduling_deadline: Option<String>,
    tz_offset: Option<i32>,
}

#[rocket::post("/event/<series>/<event>/configure/rounds/apply-all", data = "<form>")]
pub(crate) async fn rounds_apply_all(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, RoundsApplyAllForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if let Some(ref value) = form.value {
        let tz_offset = chrono::Duration::minutes(value.tz_offset.unwrap_or(0) as i64);
        let deadline = value
            .scheduling_deadline
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").ok())
            .map(|ndt| (ndt + tz_offset).and_utc());

        let mut rounds: Vec<String> = sqlx::query_scalar!(
            "SELECT DISTINCT round FROM races WHERE series = $1 AND event = $2 AND round IS NOT NULL",
            data.series as _, &data.event
        ).fetch_all(&mut *transaction).await?.into_iter().flatten().collect();
        let config_rounds: Vec<String> = sqlx::query_scalar!(
            "SELECT round FROM event_round_configs WHERE series = $1 AND event = $2",
            data.series as _,
            &data.event
        )
        .fetch_all(&mut *transaction)
        .await?;
        for r in config_rounds {
            if !rounds.contains(&r) {
                rounds.push(r);
            }
        }

        for round in rounds {
            sqlx::query!(
                "INSERT INTO event_round_configs (series, event, round, restream_consent_required, scheduling_deadline)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (series, event, round) DO UPDATE
                 SET restream_consent_required = EXCLUDED.restream_consent_required,
                     scheduling_deadline        = EXCLUDED.scheduling_deadline",
                data.series as _, &data.event, &round, value.restream_consent_required, deadline
            ).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(format!(
        "{}?saved=1",
        uri!(rounds_get(series, event))
    ))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct RoundsSaveForm {
    #[field(default = String::new())]
    csrf: String,
    round: HashMap<usize, String>,
    restream_consent_required: HashMap<usize, bool>,
    scheduling_deadline: HashMap<usize, String>,
    tz_offset: Option<i32>,
}

#[rocket::post("/event/<series>/<event>/configure/rounds", data = "<form>")]
pub(crate) async fn rounds_save(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, RoundsSaveForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if let Some(ref value) = form.value {
        let tz_offset = chrono::Duration::minutes(value.tz_offset.unwrap_or(0) as i64);
        for (i, round) in &value.round {
            if round.is_empty() {
                continue;
            }
            let consent = value
                .restream_consent_required
                .get(i)
                .copied()
                .unwrap_or(false);
            let deadline = value
                .scheduling_deadline
                .get(i)
                .filter(|s| !s.is_empty())
                .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").ok())
                .map(|ndt| (ndt + tz_offset).and_utc());
            sqlx::query!(
                "INSERT INTO event_round_configs (series, event, round, restream_consent_required, scheduling_deadline)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (series, event, round) DO UPDATE
                 SET restream_consent_required = EXCLUDED.restream_consent_required,
                     scheduling_deadline        = EXCLUDED.scheduling_deadline",
                data.series as _, &data.event, round, consent, deadline
            ).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(format!(
        "{}?saved=1",
        uri!(rounds_get(series, event))
    ))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct RoundsApplyDeadlinesForm {
    #[field(default = String::new())]
    csrf: String,
}

#[rocket::post(
    "/event/<series>/<event>/configure/rounds/apply-deadlines",
    data = "<form>"
)]
pub(crate) async fn rounds_apply_deadlines(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, RoundsApplyDeadlinesForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    if form.value.is_some() {
        sqlx::query!(
            r#"
            UPDATE races r
            SET scheduling_deadline         = erc.scheduling_deadline,
                deadline_reminded_3d        = false,
                deadline_reminded_24h       = false,
                deadline_organizer_notified = false
            FROM event_round_configs erc
            WHERE r.series = $1 AND r.event = $2
              AND erc.series = $1 AND erc.event = $2
              AND (erc.round = r.round OR r.round ILIKE '% ' || erc.round)
              AND erc.scheduling_deadline IS NOT NULL
              AND r.end_time IS NULL
              AND NOT r.ignored
        "#,
            data.series as _,
            &data.event
        )
        .execute(&mut *transaction)
        .await?;

        sqlx::query!(
            r#"
            UPDATE races r
            SET scheduling_deadline         = NULL,
                deadline_reminded_3d        = false,
                deadline_reminded_24h       = false,
                deadline_organizer_notified = false
            WHERE r.series = $1 AND r.event = $2
              AND r.end_time IS NULL
              AND NOT r.ignored
              AND NOT EXISTS (
                  SELECT 1 FROM event_round_configs erc
                  WHERE erc.series = $1 AND erc.event = $2
                    AND (erc.round = r.round OR r.round ILIKE '% ' || erc.round)
                    AND erc.scheduling_deadline IS NOT NULL
              )
        "#,
            data.series as _,
            &data.event
        )
        .execute(&mut *transaction)
        .await?;

        transaction.commit().await?;
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(format!(
        "{}?saved=1",
        uri!(rounds_get(series, event))
    ))))
}

// ==================== Enter Flow Configuration ====================

fn req_type_label(type_str: &str) -> &'static str {
    match type_str {
        "raceTime" => "RaceTime Account",
        "raceTimeInvite" => "Invite List",
        "twitch" => "Twitch Account",
        "discord" => "Discord Account",
        "discordGuild" => "Discord Server Membership",
        "challonge" => "Challonge Account",
        "startGG" => "start.gg Account",
        "startGGEventSignup" => "start.gg Event Signup",
        "textField" => "Text Field",
        "textField2" => "Text Field (2nd slot)",
        "yesNo" => "Yes/No Question",
        "booleanChoice" => "Boolean Choice",
        "streamDelayOptOut" => "Stream delay by default (opt out)",
        "streamDelayOptIn" => "Stream delay by agreement (opt in)",
        "radioChoice" => "Radio Choice",
        "rules" => "Rules Agreement",
        "poll" => "Poll",
        "restreamConsent" => "Restream Consent",
        "qualifier" => "Qualifier",
        "tripleQualifier" => "Triple Qualifier",
        "qualifierPlacement" => "Qualifier Placement",
        "rslLeaderboard" => "RSL Leaderboard",
        "external" => "External Verification",
        _ => "Unknown",
    }
}

fn req_type_tooltip(type_str: &str) -> &'static str {
    match type_str {
        "raceTime" => {
            "Requires a racetime.gg account linked to the participant's profile. This is a prerequisite for all race-based events."
        }
        "raceTimeInvite" => {
            "Restricts sign-ups to a specific allowlist of racetime.gg user IDs. Use for invitational or closed events where only pre-selected players may enter."
        }
        "twitch" => {
            "Requires a Twitch account linked via the participant's racetime.gg account. Typically used for events that require streaming."
        }
        "discord" => "Requires a Discord account linked to the participant's profile.",
        "discordGuild" => {
            "Requires membership in a specific Discord server, optionally a particular role within it. Use to limit entry to community members."
        }
        "challonge" => "Requires a Challonge account linked to the participant's profile.",
        "startGG" => {
            "Requires a start.gg account linked to the participant's profile. Can be set to optional so participants can skip linking."
        }
        "startGGEventSignup" => {
            "Requires the participant to be registered for a specific bracket on start.gg. The event slug is the URL path (e.g. tournament/my-event/event/open)."
        }
        "textField" => {
            "Shows a custom text input validated against a regular expression. Use to collect info like pronouns, team names, or handles."
        }
        "textField2" => {
            "A second independent text field, identical to Text Field but stored separately. Use when two text inputs are needed."
        }
        "yesNo" => {
            "Presents a simple yes/no question. The answer is stored but does not feed into race settings automatically."
        }
        "booleanChoice" => {
            "A yes/no question stored under a custom key in the team's choices map. The key can be referenced by race settings to conditionally apply rules. Locked prevents changes after races begin."
        }
        "radioChoice" => {
            "A never/random/always question stored under a custom key in the team's choices map. Seed generators can use it to apply a setting always, randomly, or never. Locked prevents changes after races begin."
        }
        "streamDelayOptOut" => "Use the configured delay unless all runners agree to skip it. The live race room and ZSR export read the no_delay signup choice.",
        "streamDelayOptIn" => "Use the configured delay only when all runners ask for it. The live race room and ZSR export read the stream_delay signup choice.",
        "rules" => {
            "Requires acknowledging the event rules. Links to the event info page or a custom document URL."
        }
        "poll" => "Requires completing a specific poll. Provide the poll document URL.",
        "restreamConsent" => {
            "Asks whether the participant consents to being restreamed. If optional, they can opt in or out. If required, they must agree to enter."
        }
        "qualifier" => {
            "Requires participation in a qualifier race — either an async seed within the async window, or attendance at the live qualifier session."
        }
        "tripleQualifier" => {
            "Like Qualifier but with three separate race windows. Participants must complete at least one to be eligible."
        }
        "qualifierPlacement" => {
            "Requires placing within the top N on the qualifier leaderboard after a minimum number of races. Can exclude top players, e.g. for a Challenge Cup bracket."
        }
        "rslLeaderboard" => {
            "Requires at least 3 completed races on the RSL leaderboard for the current season."
        }
        "external" => {
            "A manual verification step. If blocks submit is enabled, an organizer must manually clear this requirement before the participant can complete sign-up."
        }
        _ => "",
    }
}

fn req_type_default_json(type_str: &str, allow_no_preference: bool) -> serde_json::Value {
    let mut requirement = match type_str {
        "raceTime" => json!({"type": "raceTime"}),
        "raceTimeInvite" => json!({"type": "raceTimeInvite", "invites": []}),
        "twitch" => json!({"type": "twitch"}),
        "discord" => json!({"type": "discord"}),
        "discordGuild" => json!({"type": "discordGuild", "name": ""}),
        "challonge" => json!({"type": "challonge"}),
        "startGG" => json!({"type": "startGG", "optional": false}),
        "startGGEventSignup" => json!({"type": "startGGEventSignup", "eventSlug": ""}),
        "textField" => {
            json!({"type": "textField", "label": "Enter information here.", "long": false, "regex": "^.+$", "regexErrorMessages": {}, "fallbackErrorMessage": "This field is required."})
        }
        "textField2" => {
            json!({"type": "textField2", "label": "Enter information here.", "long": false, "regex": "^.+$", "regexErrorMessages": {}, "fallbackErrorMessage": "This field is required."})
        }
        "yesNo" => json!({"type": "yesNo", "label": "Your question here"}),
        "streamDelayOptOut" => json!({"type": "booleanChoice", "key": StreamDelayChoice::OptOut.key(), "label": "No delay OK?", "prompt": "Are you okay with racing without stream delay if all runners agree?", "locked": false}),
        "streamDelayOptIn" => json!({"type": "booleanChoice", "key": StreamDelayChoice::OptIn.key(), "label": "Wants stream delay", "prompt": "Would you like stream delay if all runners agree to use it?", "locked": false}),
        "booleanChoice" => {
            json!({"type": "booleanChoice", "key": "my_choice", "label": "Your question here", "locked": false})
        }
        "radioChoice" => {
            json!({"type": "radioChoice", "key": "my_choice", "label": "Your question here", "locked": false})
        }
        "rules" => json!({"type": "rules"}),
        "poll" => json!({"type": "poll"}),
        "restreamConsent" => json!({"type": "restreamConsent", "optional": false}),
        "qualifier" => {
            json!({"type": "qualifier", "asyncStart": "2024-01-01T00:00:00Z", "asyncEnd": "2024-01-08T00:00:00Z", "liveStart": "2024-01-06T18:00:00Z"})
        }
        "tripleQualifier" => json!({"type": "tripleQualifier",
            "asyncStarts": ["2024-01-01T00:00:00Z", "2024-01-08T00:00:00Z", "2024-01-15T00:00:00Z"],
            "asyncEnds": ["2024-01-07T23:59:59Z", "2024-01-14T23:59:59Z", "2024-01-21T23:59:59Z"],
            "liveStarts": ["2024-01-06T18:00:00Z", "2024-01-13T18:00:00Z", "2024-01-20T18:00:00Z"]}),
        "qualifierPlacement" => {
            json!({"type": "qualifierPlacement", "numPlayers": 8, "minRaces": 0, "needFinish": false, "excludePlayers": 0})
        }
        "rslLeaderboard" => json!({"type": "rslLeaderboard"}),
        "external" => {
            json!({"type": "external", "text": "Manual verification required.", "blocksSubmit": true})
        }
        _ => serde_json::Value::Null,
    };
    if allow_no_preference
        && matches!(requirement["type"].as_str(), Some("booleanChoice" | "radioChoice"))
    {
        requirement["allowNoPreference"] = json!(true);
    }
    requirement
}

#[test]
fn stream_delay_templates_create_unlocked_boolean_choices() {
    for (template, expected_key) in [
        ("streamDelayOptOut", "no_delay"),
        ("streamDelayOptIn", "stream_delay"),
    ] {
        let req = req_type_default_json(template, false);
        assert!(matches!(serde_json::from_value(req),
            Ok(enter::Requirement::BooleanChoice { key, locked: false, prompt: Some(_), .. })
                if key == expected_key));
    }
}

#[test]
fn choice_requirements_only_offer_no_preference_when_enabled() {
    for kind in ["booleanChoice", "radioChoice", "streamDelayOptIn", "streamDelayOptOut", "yesNo"] {
        for enabled in [false, true] {
            let requirement: enter::Requirement =
                serde_json::from_value(req_type_default_json(kind, enabled)).unwrap();
            let expected = enabled && kind != "yesNo";
            assert_eq!(requirement.allows_no_preference(), expected, "{kind}");
            assert_eq!(
                requirement.choice_options().any(|(value, _)| value == enter::NO_PREFERENCE),
                expected,
                "{kind}"
            );
        }
    }
}

#[test]
fn choice_requirement_summary_shows_effective_lock_timing() {
    let mut delay = json!({"type": "booleanChoice", "key": "no_delay", "label": "No delay OK?"});
    assert!(req_summary(&delay, None).ends_with("Locks when a scheduling thread opens"));
    assert!(req_summary(&delay, Some("no_delay")).ends_with("Locks when a live race is scheduled"));
    delay["locked"] = json!(true);
    assert!(req_summary(&delay, Some("no_delay")).ends_with("Locked for runners"));

    let radio = json!({"type": "radioChoice", "key": "hard_mode", "label": "Hard mode"});
    assert!(req_summary(&radio, Some("no_delay")).ends_with("Locks when a scheduling thread opens"));
}

fn req_summary(req: &serde_json::Value, scheduled_delay_key: Option<&str>) -> String {
    let type_str = req.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match type_str {
        "raceTimeInvite" => {
            let count = req
                .get("invites")
                .and_then(|v| v.as_array())
                .map_or(0, |a| a.len());
            format!("{count} invited user(s)")
        }
        "discordGuild" => {
            let name = req
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("(unnamed)");
            match req.get("roleId").and_then(|v| v.as_i64()) {
                Some(id) => format!("Server: {name}, role ID: {id}"),
                None => format!("Server: {name}"),
            }
        }
        "startGG" => {
            if req
                .get("optional")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "optional".to_owned()
            } else {
                "required".to_owned()
            }
        }
        "startGGEventSignup" => {
            let slug = req
                .get("eventSlug")
                .and_then(|v| v.as_str())
                .unwrap_or("(not set)");
            format!("slug: {slug}")
        }
        "textField" | "textField2" => {
            let label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("(no label)");
            if label.len() > 60 {
                format!("{}…", &label[..60])
            } else {
                label.to_owned()
            }
        }
        "yesNo" => {
            let label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("(no label)");
            if label.len() > 60 {
                format!("{}…", &label[..60])
            } else {
                label.to_owned()
            }
        }
        "booleanChoice" | "radioChoice" => {
            let key = req
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("(no key)");
            let label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("(no label)");
            let label_short = if label.len() > 40 {
                format!("{}…", &label[..40])
            } else {
                label.to_owned()
            };
            let timing = if req.get("locked").and_then(|v| v.as_bool()).unwrap_or(false) {
                "Locked for runners"
            } else if scheduled_delay_key == Some(key) {
                "Locks when a live race is scheduled"
            } else {
                "Locks when a scheduling thread opens"
            };
            let no_preference = if req.get("allowNoPreference").and_then(|v| v.as_bool()).unwrap_or(false) {
                " · Allows No preference"
            } else {
                ""
            };
            format!("key={key}: {label_short}{no_preference} · {timing}")
        }
        "rules" => req
            .get("document")
            .and_then(|v| v.as_str())
            .map(|d| format!("Document: {d}"))
            .unwrap_or_else(|| "Links to event info page".to_owned()),
        "poll" => req
            .get("document")
            .and_then(|v| v.as_str())
            .map(|d| format!("Document: {d}"))
            .unwrap_or_else(|| "(no document set)".to_owned()),
        "restreamConsent" => {
            if req
                .get("optional")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "optional (opt-in/out)".to_owned()
            } else {
                "required".to_owned()
            }
        }
        "qualifier" => {
            let start = req
                .get("asyncStart")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let end = req.get("asyncEnd").and_then(|v| v.as_str()).unwrap_or("?");
            format!(
                "Async: {} – {}",
                to_datetime_input(start),
                to_datetime_input(end)
            )
        }
        "tripleQualifier" => "3 qualifier windows".to_owned(),
        "qualifierPlacement" => {
            let n = req.get("numPlayers").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("Top {n} cutoff")
        }
        "external" => {
            if req
                .get("blocksSubmit")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
            {
                "blocks submit".to_owned()
            } else {
                "informational only".to_owned()
            }
        }
        _ => String::new(),
    }
}

fn to_datetime_input(dt_str: &str) -> &str {
    if dt_str.len() >= 16 {
        &dt_str[..16]
    } else {
        dt_str
    }
}

fn parse_datetime_input(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%dT%H:%M")
        .ok()
        .map(|dt| dt.and_utc())
}

async fn load_flow_json(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
) -> Result<serde_json::Value, sqlx::Error> {
    let flow: Option<serde_json::Value> = sqlx::query!(
        r#"
        SELECT enter_flow AS "enter_flow: serde_json::Value",
               rando_version AS "rando_version: serde_json::Value",
               seed_gen_type,
               seed_config AS "seed_config: serde_json::Value"
        FROM events WHERE series = $1 AND event = $2
    "#,
        series as _,
        event
    )
    .fetch_one(&mut **transaction)
    .await
    .map(|row| row.enter_flow)?;
    Ok(flow.unwrap_or_else(|| json!({"requirements": []})))
}

async fn save_flow_json(
    transaction: &mut Transaction<'_, Postgres>,
    flow: serde_json::Value,
    series: Series,
    event: &str,
) -> Result<(), sqlx::Error> {
    super::stream_delay::lock_event(transaction, series, event).await?;
    let flow_json: Option<serde_json::Value> = Some(flow);
    sqlx::query!(
        r#"
                    UPDATE events
                    SET enter_flow = $1
                    WHERE series = $2 AND event = $3
                "#,
        flow_json as _,
        series as _,
        event,
    )
    .execute(&mut **transaction)
    .await?;
    super::stream_delay::refresh_configuration(transaction, series, event).await?;
    Ok(())
}

async fn enter_flow_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let content = if event.is_ended() {
        html! {
            article {
                p : "This event has ended and can no longer be configured.";
            }
        }
    } else if let Some(ref me) = me {
        if event.organizers(&mut transaction).await?.contains(me) || me.is_global_admin() {
            let flow = load_flow_json(&mut transaction, event.series, &event.event).await?;
            let requirements: Vec<serde_json::Value> = flow
                .get("requirements")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let opens_str = flow
                .get("opens")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let opens_input = to_datetime_input(opens_str);
            let closes_str = flow
                .get("closes")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let closes_input = to_datetime_input(closes_str);
            let req_count = requirements.len();
            let all_req_types = [
                "raceTime",
                "raceTimeInvite",
                "twitch",
                "discord",
                "discordGuild",
                "challonge",
                "startGG",
                "startGGEventSignup",
                "textField",
                "textField2",
                "yesNo",
                "booleanChoice",
                "streamDelayOptOut",
                "streamDelayOptIn",
                "radioChoice",
                "rules",
                "poll",
                "restreamConsent",
                "qualifier",
                "tripleQualifier",
                "qualifierPlacement",
                "rslLeaderboard",
                "external",
            ];
            let add_type_guide: Vec<(&str, &str, &str)> = all_req_types
                .iter()
                .map(|&t| (t, req_type_label(t), req_type_tooltip(t)))
                .collect();
            let js_entries: String = all_req_types
                .iter()
                .map(|&t| format!("  d[{:?}] = {:?};\n", t, req_type_tooltip(t)))
                .collect();
            let add_type_script = format!(
                "(function(){{\n  var d = {{}};\n{js_entries}  var sel = document.getElementById('req_type');\n  var desc = document.getElementById('req-type-desc');\n  var preference = document.getElementById('add-choice-preference');\n  function update(){{\n    desc.textContent = d[sel.value] || '';\n    var isChoice = ['booleanChoice', 'radioChoice', 'streamDelayOptIn', 'streamDelayOptOut'].includes(sel.value);\n    preference.hidden = !isChoice;\n    preference.disabled = !isChoice;\n  }}\n  sel.addEventListener('change', update);\n  update();\n}})();"
            );
            html! {
                h2 : "Configure Enter Flow";
                p : "Define what participants must fulfill to sign up for this event.";
                : super::setup::guides::enter_flow();

                h3 : "Sign-up window";
                : full_form(uri!(enter_flow_set_window(event.series, &*event.event)), csrf, html! {
                    fieldset {
                        label(for = "opens") : "Opens (UTC):";
                        input(type = "datetime-local", id = "opens", name = "opens", value = ctx.field_value("opens").unwrap_or(opens_input));
                        label(for = "closes") : "Closes (UTC):";
                        input(type = "datetime-local", id = "closes", name = "closes", value = ctx.field_value("closes").unwrap_or(closes_input));
                        label(class = "help") : "Leave Opens blank to allow immediate sign-up. Leave Closes blank to keep sign-ups open until the event ends.";
                    }
                }, ctx.errors().filter(|error| error.is_for("opens") || error.is_for("closes") || error.is_for("signup_window") || error.is_for("csrf")).collect(), "Save sign-up window");

                h3 : "Requirements";
                p : "Choose a section and edit order numbers, then save sections and order below. Swap two numbers to swap requirements, or use the arrows for immediate moves. Ungrouped requirements appear first; within each section, requirements follow their order numbers, followed by child sections. Arrow moves do not save pending field edits.";
                @let scheduled_delay_key = StreamDelayChoice::scheduled_for_event(&event).map(StreamDelayChoice::key);
                @if requirements.is_empty() {
                    p : "No requirements configured — all participants may sign up freely.";
                } else {
                    @for (i, req) in requirements.iter().enumerate() {
                        @let type_str = req.get("type").and_then(|v| v.as_str()).unwrap_or("unknown");
                        @let label = req_type_label(type_str);
                        @let tooltip = req_type_tooltip(type_str);
                        @let summary = req_summary(req, scheduled_delay_key);
                        div(style = "border: 1px solid var(--border); border-radius: 4px; padding: 10px 14px; margin-bottom: 8px; background: var(--bg-surface); display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 8px;") {
                            div {
                                strong {
                                    : label;
                                    : " ";
                                    span(class = "settings-link", data_tooltip = tooltip) : "[?]";
                                }
                                @if !summary.is_empty() {
                                    span(style = "margin-left: 10px; opacity: 0.7; font-size: 0.9em;") : summary;
                                }
                                : enter_flow_layout::requirement_fields(&flow, i, req, &ctx);
                            }
                            div(style = "display: flex; gap: 4px; flex-shrink: 0;") {
                                a(href = uri!(enter_flow_edit_get(event.series, &*event.event, i)), class = "button") : "Edit";
                                @if i > 0 {
                                    @let (_, btn) = button_form(uri!(enter_flow_move_up(event.series, &*event.event, i)), csrf, vec![], "↑");
                                    : btn;
                                }
                                @if i + 1 < req_count {
                                    @let (_, btn) = button_form(uri!(enter_flow_move_down(event.series, &*event.event, i)), csrf, vec![], "↓");
                                    : btn;
                                }
                                @let (_, btn) = button_form_confirm(uri!(enter_flow_remove(event.series, &*event.event, i)), csrf, vec![], "Remove", "Remove this requirement?");
                                : btn;
                            }
                        }
                    }
                }

                : enter_flow_layout::section_fields(&flow, &ctx);
                : enter_flow_layout::save_button(event.series, &event.event, csrf, &ctx);

                @let choice_suggestions = event.seed_gen_type.as_ref()
                    .map(|s| s.radio_choice_suggestions())
                    .unwrap_or_default();
                @if !choice_suggestions.is_empty() {
                    h3 : "Quick-add radio choices from seed config";
                    p(style = "margin-bottom: 8px; font-size: 0.9em; color: var(--muted-text, #888);") : "These choices are defined in this event's seed config. Click Add to create a radioChoice requirement for each one; the label and key are pre-filled from the seed config.";
                    @for (choice_key, choice_label) in &choice_suggestions {
                        @let already_added = event.has_custom_choice(choice_key);
                        div(style = "display: flex; align-items: center; gap: 10px; margin-bottom: 6px;") {
                            code(style = "min-width: 140px;") : choice_key;
                            span : choice_label;
                            @if already_added {
                                span(style = "font-size: 0.85em; color: var(--muted-text, #888);") : "(already added)";
                            } else {
                                : full_form(uri!(enter_flow_add_radio_choice(event.series, &*event.event)), csrf, html! {
                                    input(type = "hidden", name = "key", value = choice_key);
                                    input(type = "hidden", name = "label", value = choice_label);
                                    label {
                                        input(type = "checkbox", name = "allow_no_preference");
                                        : " Allow “No preference”";
                                    }
                                }, vec![], "Add");
                            }
                        }
                    }
                }

                h3 : "Add requirement";
                p : "For stream delay, choose one restream template. Set the duration in event Setup and in the ZSR export’s Delay (minutes) field.";
                : full_form(uri!(enter_flow_add(event.series, &*event.event)), csrf, html! {
                    fieldset {
                        label(for = "req_type") : "Type:";
                        select(id = "req_type", name = "req_type") {
                            optgroup(label = "Account connections") {
                                option(value = "raceTime") : "RaceTime Account";
                                option(value = "raceTimeInvite") : "Invite List";
                                option(value = "twitch") : "Twitch Account";
                                option(value = "discord") : "Discord Account";
                                option(value = "discordGuild") : "Discord Server Membership";
                                option(value = "challonge") : "Challonge Account";
                                option(value = "startGG") : "start.gg Account";
                                option(value = "startGGEventSignup") : "start.gg Event Signup";
                            }
                            optgroup(label = "Questions") {
                                option(value = "textField") : "Text Field";
                                option(value = "textField2") : "Text Field (2nd slot)";
                                option(value = "yesNo") : "Yes/No Question";
                                option(value = "booleanChoice") : "Boolean Choice";
                                option(value = "radioChoice") : "Radio Choice";
                            }
                            optgroup(label = "Restream templates") {
                                @for template in ["streamDelayOptOut", "streamDelayOptIn"] {
                                    option(value = template, disabled? = StreamDelayChoice::for_event(&event).is_some()) : req_type_label(template);
                                }
                            }
                            optgroup(label = "Agreements") {
                                option(value = "rules") : "Rules Agreement";
                                option(value = "poll") : "Poll";
                                option(value = "restreamConsent") : "Restream Consent";
                            }
                            optgroup(label = "Qualifying") {
                                option(value = "qualifier") : "Qualifier";
                                option(value = "tripleQualifier") : "Triple Qualifier";
                                option(value = "qualifierPlacement") : "Qualifier Placement";
                                option(value = "rslLeaderboard") : "RSL Leaderboard";
                            }
                            optgroup(label = "Other") {
                                option(value = "external") : "External Verification";
                            }
                        }
                        p(id = "req-type-desc", style = "margin: 6px 0 0; font-style: italic; color: var(--muted-text, #888); min-height: 1.4em;") {}
                        fieldset(id = "add-choice-preference") {
                            label {
                                input(type = "checkbox", name = "allow_no_preference");
                                : " Allow “No preference”";
                            }
                        }
                    }
                }, vec![], "Add");
                script { : RawHtml(&add_type_script); }
                noscript {
                    details {
                        summary(style = "cursor: pointer; margin-top: 12px;") : "Requirement type reference";
                        table(style = "margin-top: 8px; border-collapse: collapse; width: 100%;") {
                            @for (_, label, desc) in &add_type_guide {
                                tr(style = "border-bottom: 1px solid var(--border);") {
                                    td(style = "padding: 6px 12px 6px 0; font-weight: bold; white-space: nowrap; vertical-align: top;") : *label;
                                    td(style = "padding: 6px 0; color: var(--muted-text, #888);") : *desc;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            html! {
                article { p : "This page is for organizers of this event only."; }
            }
        }
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(enter_flow_get(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to configure this event.";
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Enter Flow — {}", event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/enter-flow")]
pub(crate) async fn enter_flow_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(enter_flow_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        data,
        Context::default(),
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EnterFlowWindowForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = String::new())]
    opens: String,
    #[field(default = String::new())]
    closes: String,
}

#[rocket::post("/event/<series>/<event>/configure/enter-flow/window", data = "<form>")]
pub(crate) async fn enter_flow_set_window(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, EnterFlowWindowForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
        let mut flow = load_flow_json(&mut transaction, series, event).await?;
        for (field, input) in [("opens", &value.opens), ("closes", &value.closes)] {
            let input = input.trim();
            if input.is_empty() {
                if let Some(obj) = flow.as_object_mut() {
                    obj.remove(field);
                }
            } else if let Some(dt) = parse_datetime_input(input) {
                flow[field] = json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            } else {
                form.context.push_error(
                    form::Error::validation("Enter a valid UTC date and time.").with_name(field),
                );
            }
        }
        if form.context.errors().next().is_none() {
            if let Err(error) = serde_json::from_value::<enter::Flow>(flow.clone()) {
                form.context.push_error(
                    form::Error::validation(format!("Invalid sign-up window: {error}"))
                        .with_name("signup_window"),
                );
            }
        }
        if form.context.errors().next().is_none() {
            save_flow_json(&mut transaction, flow, series, event).await?;
            transaction.commit().await?;
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
    }
    Ok(RedirectOrContent::Content(
        enter_flow_form(
            transaction,
            Some(me),
            uri,
            csrf.as_ref(),
            data,
            form.context,
        )
        .await?,
    ))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EnterFlowAddForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = String::new())]
    req_type: String,
    #[field(default = false)]
    allow_no_preference: bool,
}

#[rocket::post("/event/<series>/<event>/configure/enter-flow/add", data = "<form>")]
pub(crate) async fn enter_flow_add(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, EnterFlowAddForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
        let new_req = req_type_default_json(&value.req_type, value.allow_no_preference);
        if new_req.is_null()
            || (matches!(value.req_type.as_str(), "streamDelayOptIn" | "streamDelayOptOut")
                && StreamDelayChoice::for_event(&data).is_some())
        {
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
        let mut flow = load_flow_json(&mut transaction, series, event).await?;
        if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
            reqs.push(new_req);
        }
        if serde_json::from_value::<enter::Flow>(flow.clone()).is_ok() {
            save_flow_json(&mut transaction, flow, series, event).await?;
            transaction.commit().await?;
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        enter_flow_get(series, event)
    ))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EnterFlowAddRadioChoiceForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = String::new())]
    key: String,
    #[field(default = String::new())]
    label: String,
    #[field(default = false)]
    allow_no_preference: bool,
}

#[rocket::post(
    "/event/<series>/<event>/configure/enter-flow/add-radio-choice",
    data = "<form>"
)]
pub(crate) async fn enter_flow_add_radio_choice(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, EnterFlowAddRadioChoiceForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
        let key = value.key.trim();
        let label = value.label.trim();
        if !key.is_empty() && !label.is_empty() {
            let mut new_req =
                json!({"type": "radioChoice", "key": key, "label": label, "locked": false});
            if value.allow_no_preference {
                new_req["allowNoPreference"] = json!(true);
            }
            let mut flow = load_flow_json(&mut transaction, series, event).await?;
            if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
                reqs.push(new_req);
            }
            if serde_json::from_value::<enter::Flow>(flow.clone()).is_ok() {
                save_flow_json(&mut transaction, flow, series, event).await?;
                transaction.commit().await?;
            }
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        enter_flow_get(series, event)
    ))))
}

#[rocket::post(
    "/event/<series>/<event>/configure/enter-flow/<idx>/remove",
    data = "<form>"
)]
pub(crate) async fn enter_flow_remove(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    idx: usize,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.value.is_some() {
        if data.organizers(&mut transaction).await?.contains(&me) || me.is_global_admin() {
            let mut flow = load_flow_json(&mut transaction, series, event).await?;
            if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
                if idx < reqs.len() {
                    reqs.remove(idx);
                }
            }
            save_flow_json(&mut transaction, flow, series, event).await?;
            transaction.commit().await?;
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        enter_flow_get(series, event)
    ))))
}

#[rocket::post(
    "/event/<series>/<event>/configure/enter-flow/<idx>/move-up",
    data = "<form>"
)]
pub(crate) async fn enter_flow_move_up(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    idx: usize,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.value.is_some() {
        if data.organizers(&mut transaction).await?.contains(&me) || me.is_global_admin() {
            let mut flow = load_flow_json(&mut transaction, series, event).await?;
            if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
                if idx > 0 && idx < reqs.len() {
                    reqs.swap(idx - 1, idx);
                }
            }
            save_flow_json(&mut transaction, flow, series, event).await?;
            transaction.commit().await?;
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        enter_flow_get(series, event)
    ))))
}

#[rocket::post(
    "/event/<series>/<event>/configure/enter-flow/<idx>/move-down",
    data = "<form>"
)]
pub(crate) async fn enter_flow_move_down(
    pool: &State<PgPool>,
    me: User,
    _uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    idx: usize,
    form: Form<Contextual<'_, EmptyForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if form.value.is_some() {
        if data.organizers(&mut transaction).await?.contains(&me) || me.is_global_admin() {
            let mut flow = load_flow_json(&mut transaction, series, event).await?;
            if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
                if idx + 1 < reqs.len() {
                    reqs.swap(idx, idx + 1);
                }
            }
            save_flow_json(&mut transaction, flow, series, event).await?;
            transaction.commit().await?;
        }
    }
    Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
        enter_flow_get(series, event)
    ))))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EnterFlowEditForm {
    #[field(default = String::new())]
    csrf: String,
    section: Option<String>,
    #[field(default = String::new())]
    invites: String,
    #[field(default = String::new())]
    text: String,
    #[field(default = String::new())]
    error_text: String,
    #[field(default = String::new())]
    name: String,
    #[field(default = String::new())]
    role_id: String,
    #[field(default = false)]
    optional: bool,
    #[field(default = String::new())]
    event_slug: String,
    #[field(default = String::new())]
    label: String,
    #[field(default = false)]
    long: bool,
    #[field(default = String::new())]
    regex: String,
    #[field(default = String::new())]
    regex_error_messages: String,
    #[field(default = String::new())]
    fallback_error_message: String,
    #[field(default = String::new())]
    key: String,
    #[field(default = String::new())]
    prompt: String,
    #[field(default = false)]
    locked: bool,
    #[field(default = false)]
    allow_no_preference: bool,
    #[field(default = String::new())]
    lock_timing: String,
    #[field(default = String::new())]
    document: String,
    #[field(default = String::new())]
    note: String,
    #[field(default = String::new())]
    async_start: String,
    #[field(default = String::new())]
    async_end: String,
    #[field(default = String::new())]
    live_start: String,
    #[field(default = String::new())]
    async_start_0: String,
    #[field(default = String::new())]
    async_end_0: String,
    #[field(default = String::new())]
    live_start_0: String,
    #[field(default = String::new())]
    async_start_1: String,
    #[field(default = String::new())]
    async_end_1: String,
    #[field(default = String::new())]
    live_start_1: String,
    #[field(default = String::new())]
    async_start_2: String,
    #[field(default = String::new())]
    async_end_2: String,
    #[field(default = String::new())]
    live_start_2: String,
    #[field(default = String::new())]
    num_players: String,
    #[field(default = String::new())]
    min_races: String,
    #[field(default = false)]
    need_finish: bool,
    #[field(default = String::new())]
    qual_event: String,
    #[field(default = String::new())]
    exclude_players: String,
    #[field(default = String::new())]
    html_content: String,
    #[field(default = false)]
    blocks_submit: bool,
}

fn build_requirement_json(
    type_str: &str,
    v: &EnterFlowEditForm,
    errors: &mut Vec<(String, String)>,
) -> serde_json::Value {
    match type_str {
        "raceTime" => json!({"type": "raceTime"}),
        "twitch" => json!({"type": "twitch"}),
        "discord" => json!({"type": "discord"}),
        "challonge" => json!({"type": "challonge"}),
        "rslLeaderboard" => json!({"type": "rslLeaderboard"}),
        "raceTimeInvite" => {
            let invites: Vec<&str> = v
                .invites
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let mut obj = json!({"type": "raceTimeInvite", "invites": invites});
            if !v.text.trim().is_empty() {
                obj["text"] = json!(v.text.trim());
            }
            if !v.error_text.trim().is_empty() {
                obj["errorText"] = json!(v.error_text.trim());
            }
            obj
        }
        "discordGuild" => {
            let name = v.name.trim();
            if name.is_empty() {
                errors.push(("name".into(), "Server name is required.".into()));
            }
            let mut obj = json!({"type": "discordGuild", "name": name});
            let role_str = v.role_id.trim();
            if !role_str.is_empty() {
                match role_str.parse::<i64>() {
                    Ok(id) => {
                        obj["roleId"] = json!(id);
                    }
                    Err(_) => {
                        errors.push(("role_id".into(), "Role ID must be a valid number.".into()));
                    }
                }
            }
            obj
        }
        "startGG" => json!({"type": "startGG", "optional": v.optional}),
        "startGGEventSignup" => {
            let slug = v.event_slug.trim();
            if !event::configuration::valid_startgg_event_slug(slug) {
                errors.push(("event_slug".into(), "Enter a start.gg path including /event/, e.g. tournament/example/event/main.".into()));
            }
            let mut obj = json!({"type": "startGGEventSignup", "eventSlug": slug});
            if !v.text.trim().is_empty() {
                obj["text"] = json!(v.text.trim());
            }
            if !v.error_text.trim().is_empty() {
                obj["errorText"] = json!(v.error_text.trim());
            }
            obj
        }
        "textField" | "textField2" => {
            let label = v.label.trim();
            if label.is_empty() {
                errors.push(("label".into(), "Label is required.".into()));
            }
            let regex_str = v.regex.trim();
            if regex_str.is_empty() {
                errors.push(("regex".into(), "Regex is required.".into()));
            }
            let mut rem_obj = serde_json::Map::new();
            for line in v.regex_error_messages.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some((pat, msg)) = line.split_once('|') {
                    rem_obj.insert(pat.trim().to_owned(), json!(msg.trim()));
                } else {
                    errors.push((
                        "regex_error_messages".into(),
                        format!("Each line must be in \"pattern|message\" format. Got: {line}"),
                    ));
                }
            }
            json!({"type": type_str, "label": label, "long": v.long, "regex": regex_str, "regexErrorMessages": rem_obj, "fallbackErrorMessage": v.fallback_error_message.trim()})
        }
        "yesNo" => {
            let label = v.label.trim();
            if label.is_empty() {
                errors.push(("label".into(), "Label is required.".into()));
            }
            json!({"type": "yesNo", "label": label})
        }
        "booleanChoice" | "radioChoice" => {
            let key = v.key.trim();
            if key.is_empty() {
                errors.push(("key".into(), "Key is required.".into()));
            }
            let label = v.label.trim();
            if label.is_empty() {
                errors.push(("label".into(), "Label is required.".into()));
            }
            let mut obj = json!({"type": type_str, "key": key, "label": label, "locked": v.locked});
            if v.allow_no_preference {
                obj["allowNoPreference"] = json!(true);
            }
            match v.lock_timing.as_str() {
                "" | "schedulingThread" => {}
                "scheduledLiveRace" if StreamDelayChoice::is_key(key) => {
                    obj["lockTiming"] = json!("scheduledLiveRace");
                }
                _ => errors.push(("lock_timing".into(), "Choose a lock timing supported by this choice.".into())),
            }
            let prompt = v.prompt.trim();
            if !prompt.is_empty() {
                obj["prompt"] = json!(prompt);
            }
            obj
        }
        "rules" => {
            let mut obj = json!({"type": "rules"});
            let doc = v.document.trim();
            if !doc.is_empty() {
                obj["document"] = json!(doc);
            }
            obj
        }
        "poll" => {
            let mut obj = json!({"type": "poll"});
            let doc = v.document.trim();
            if !doc.is_empty() {
                obj["document"] = json!(doc);
            }
            obj
        }
        "restreamConsent" => {
            let mut obj = json!({"type": "restreamConsent", "optional": v.optional});
            if !v.note.trim().is_empty() {
                obj["note"] = json!(v.note.trim());
            }
            obj
        }
        "qualifier" => {
            let async_start = match parse_datetime_input(&v.async_start) {
                Some(dt) => json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                None => {
                    errors.push(("async_start".into(), "Invalid datetime.".into()));
                    serde_json::Value::Null
                }
            };
            let async_end = match parse_datetime_input(&v.async_end) {
                Some(dt) => json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                None => {
                    errors.push(("async_end".into(), "Invalid datetime.".into()));
                    serde_json::Value::Null
                }
            };
            let live_start = match parse_datetime_input(&v.live_start) {
                Some(dt) => json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                None => {
                    errors.push(("live_start".into(), "Invalid datetime.".into()));
                    serde_json::Value::Null
                }
            };
            json!({"type": "qualifier", "asyncStart": async_start, "asyncEnd": async_end, "liveStart": live_start})
        }
        "tripleQualifier" => {
            let starts = [
                (&v.async_start_0, "async_start_0"),
                (&v.async_start_1, "async_start_1"),
                (&v.async_start_2, "async_start_2"),
            ];
            let ends = [
                (&v.async_end_0, "async_end_0"),
                (&v.async_end_1, "async_end_1"),
                (&v.async_end_2, "async_end_2"),
            ];
            let lives = [
                (&v.live_start_0, "live_start_0"),
                (&v.live_start_1, "live_start_1"),
                (&v.live_start_2, "live_start_2"),
            ];
            let parse_dt_arr = |arr: [(&String, &str); 3],
                                errors: &mut Vec<(String, String)>|
             -> serde_json::Value {
                let vals: Vec<serde_json::Value> = arr
                    .iter()
                    .map(|(s, field)| match parse_datetime_input(s) {
                        Some(dt) => json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                        None => {
                            errors.push((field.to_string(), "Invalid datetime.".into()));
                            serde_json::Value::Null
                        }
                    })
                    .collect();
                json!(vals)
            };
            let async_starts = parse_dt_arr(starts, errors);
            let async_ends = parse_dt_arr(ends, errors);
            let live_starts = parse_dt_arr(lives, errors);
            json!({"type": "tripleQualifier", "asyncStarts": async_starts, "asyncEnds": async_ends, "liveStarts": live_starts})
        }
        "qualifierPlacement" => {
            let num_players = match v.num_players.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    errors.push(("num_players".into(), "Must be a positive integer.".into()));
                    0
                }
            };
            let min_races = match v.min_races.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    errors.push(("min_races".into(), "Must be a non-negative integer.".into()));
                    0
                }
            };
            let exclude_players = match v.exclude_players.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    errors.push((
                        "exclude_players".into(),
                        "Must be a non-negative integer.".into(),
                    ));
                    0
                }
            };
            let mut obj = json!({"type": "qualifierPlacement", "numPlayers": num_players, "minRaces": min_races, "needFinish": v.need_finish, "excludePlayers": exclude_players});
            let qe = v.qual_event.trim();
            if !qe.is_empty() {
                obj["event"] = json!(qe);
            }
            obj
        }
        "external" => {
            let mut obj = json!({"type": "external", "blocksSubmit": v.blocks_submit});
            if !v.html_content.trim().is_empty() {
                obj["html"] = json!(v.html_content.trim());
            }
            if !v.text.trim().is_empty() {
                obj["text"] = json!(v.text.trim());
            }
            obj
        }
        _ => serde_json::Value::Null,
    }
}

fn dt_field(
    field_name: &str,
    label_text: &str,
    ctx: &Context<'_>,
    current: &str,
    errors: &mut Vec<&form::Error<'_>>,
) -> RawHtml<String> {
    let val = ctx
        .field_value(field_name)
        .unwrap_or(to_datetime_input(current));
    form_field(
        field_name,
        errors,
        html! {
            label(for = field_name) : label_text;
            input(type = "datetime-local", id = field_name, name = field_name, value = val);
        },
    )
}

async fn enter_flow_edit_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: Data<'_>,
    idx: usize,
    req: serde_json::Value,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Configure, true)
        .await?;
    let type_str = req
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let label = req_type_label(type_str);
    let tooltip = req_type_tooltip(type_str);
    let mut errors = ctx.errors().collect_vec();

    let fields = match type_str {
        "raceTime" | "twitch" | "discord" | "challonge" | "rslLeaderboard" => html! {
            p : "This requirement type has no configurable fields.";
        },
        "raceTimeInvite" => {
            let cur_invites = req
                .get("invites")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let cur_text = req.get("text").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_error_text = req
                .get("errorText")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : form_field("invites", &mut errors, html! {
                    label(for = "invites") : "Invited racetime.gg user IDs (one per line):";
                    textarea(id = "invites", name = "invites", rows = "6", style = "font-family: monospace; width: 100%;") {
                        : ctx.field_value("invites").unwrap_or(&cur_invites);
                    }
                });
                : form_field("text", &mut errors, html! {
                    label(for = "text") : "Display text (optional, HTML allowed):";
                    input(type = "text", id = "text", name = "text", value = ctx.field_value("text").unwrap_or(cur_text), style = "width: 100%;");
                });
                : form_field("error_text", &mut errors, html! {
                    label(for = "error_text") : "Error message (optional):";
                    input(type = "text", id = "error_text", name = "error_text", value = ctx.field_value("error_text").unwrap_or(cur_error_text), style = "width: 100%;");
                });
            }
        }
        "discordGuild" => {
            let cur_name = req.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_role_id = req.get("roleId").map(|v| v.to_string()).unwrap_or_default();
            html! {
                : form_field("name", &mut errors, html! {
                    label(for = "name") : "Discord server name:";
                    input(type = "text", id = "name", name = "name", value = ctx.field_value("name").unwrap_or(cur_name), style = "width: 100%;");
                });
                : form_field("role_id", &mut errors, html! {
                    label(for = "role_id") : "Required role ID (optional):";
                    input(type = "text", id = "role_id", name = "role_id", value = ctx.field_value("role_id").unwrap_or(&cur_role_id), style = "width: 100%;");
                    label(class = "help") : "Leave blank to only require server membership.";
                });
            }
        }
        "startGG" => {
            let cur_optional = req
                .get("optional")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let checked = ctx
                .field_value("optional")
                .map_or(cur_optional, |v| v == "on");
            html! {
                : form_field("optional", &mut errors, html! {
                    input(type = "checkbox", id = "optional", name = "optional", checked? = checked.then_some(""));
                    label(for = "optional") : "Optional (participant can skip linking start.gg)";
                });
            }
        }
        "startGGEventSignup" => {
            let cur_slug = req
                .get("eventSlug")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_text = req.get("text").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_error_text = req
                .get("errorText")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : form_field("event_slug", &mut errors, html! {
                    label(for = "event_slug") : "start.gg event slug:";
                    input(type = "text", id = "event_slug", name = "event_slug", required, pattern = r"[^:?#\s]*/event/[^\/?#\s][^?#\s]*",
                        title = "Enter a start.gg path such as tournament/example/event/main",
                        value = ctx.field_value("event_slug").unwrap_or(cur_slug), style = "width: 100%;");
                    label(class = "help") : "The URL path portion, e.g. tournament/my-event/event/open-bracket";
                });
                : form_field("text", &mut errors, html! {
                    label(for = "text") : "Display text (optional, HTML allowed):";
                    input(type = "text", id = "text", name = "text", value = ctx.field_value("text").unwrap_or(cur_text), style = "width: 100%;");
                });
                : form_field("error_text", &mut errors, html! {
                    label(for = "error_text") : "Error message (optional):";
                    input(type = "text", id = "error_text", name = "error_text", value = ctx.field_value("error_text").unwrap_or(cur_error_text), style = "width: 100%;");
                });
            }
        }
        "textField" | "textField2" => {
            let cur_label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_long = req.get("long").and_then(|v| v.as_bool()).unwrap_or(false);
            let cur_regex = req
                .get("regex")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_rem = req
                .get("regexErrorMessages")
                .and_then(|v| v.as_object())
                .map(|obj| {
                    obj.iter()
                        .map(|(k, v)| format!("{}|{}", k, v.as_str().unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let cur_fem = req
                .get("fallbackErrorMessage")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let long_checked = ctx.field_value("long").map_or(cur_long, |v| v == "on");
            html! {
                : form_field("label", &mut errors, html! {
                    label(for = "label") : "Label (HTML allowed):";
                    input(type = "text", id = "label", name = "label", value = ctx.field_value("label").unwrap_or(cur_label), style = "width: 100%;");
                });
                : form_field("long", &mut errors, html! {
                    input(type = "checkbox", id = "long", name = "long", checked? = long_checked.then_some(""));
                    label(for = "long") : "Long (multi-line textarea)";
                });
                : form_field("regex", &mut errors, html! {
                    label(for = "regex") : "Validation regex:";
                    input(type = "text", id = "regex", name = "regex", value = ctx.field_value("regex").unwrap_or(cur_regex), style = "width: 100%; font-family: monospace;");
                });
                : form_field("regex_error_messages", &mut errors, html! {
                    label(for = "regex_error_messages") : "Regex-specific error messages (one per line, format: pattern|message):";
                    textarea(id = "regex_error_messages", name = "regex_error_messages", rows = "4", style = "font-family: monospace; width: 100%;") {
                        : ctx.field_value("regex_error_messages").unwrap_or(&cur_rem);
                    }
                });
                : form_field("fallback_error_message", &mut errors, html! {
                    label(for = "fallback_error_message") : "Fallback error message:";
                    input(type = "text", id = "fallback_error_message", name = "fallback_error_message", value = ctx.field_value("fallback_error_message").unwrap_or(cur_fem), style = "width: 100%;");
                });
            }
        }
        "yesNo" => {
            let cur_label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : form_field("label", &mut errors, html! {
                    label(for = "label") : "Question (HTML allowed):";
                    input(type = "text", id = "label", name = "label", value = ctx.field_value("label").unwrap_or(cur_label), style = "width: 100%;");
                });
            }
        }
        "booleanChoice" | "radioChoice" => {
            let cur_key = req.get("key").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_label = req
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_prompt = req
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_locked = req.get("locked").and_then(|v| v.as_bool()).unwrap_or(false);
            let locked_checked = ctx.field_value("locked").map_or(cur_locked, |v| v == "on");
            let allow_no_preference = if ctx.field_value("key").is_some() {
                ctx.field_value("allow_no_preference") == Some("on")
            } else {
                req.get("allowNoPreference").and_then(|v| v.as_bool()).unwrap_or(false)
            };
            let lock_timing = ctx.field_value("lock_timing").or_else(|| req.get("lockTiming").and_then(|v| v.as_str())).unwrap_or("schedulingThread");
            let help = if type_str == "radioChoice" {
                "Stored in the team's custom_choices map as never, random, or always. Use lowercase with underscores, e.g. hard_mode"
            } else {
                "Stored in the team's custom_choices map. Use lowercase with underscores, e.g. hard_mode"
            };
            html! {
                : form_field("key", &mut errors, html! {
                    label(for = "key") : "Storage key:";
                    input(type = "text", id = "key", name = "key", value = ctx.field_value("key").unwrap_or(cur_key), style = "width: 100%;");
                    label(class = "help") : help;
                });
                : form_field("label", &mut errors, html! {
                    label(for = "label") : "Column header in entrants table (HTML allowed):";
                    input(type = "text", id = "label", name = "label", value = ctx.field_value("label").unwrap_or(cur_label), style = "width: 100%;");
                });
                : form_field("prompt", &mut errors, html! {
                    label(for = "prompt") : "Signup form prompt (HTML allowed, optional):";
                    input(type = "text", id = "prompt", name = "prompt", value = ctx.field_value("prompt").unwrap_or(cur_prompt), style = "width: 100%;");
                    label(class = "help") : "Shown on the signup form instead of the label. Leave blank to use the label.";
                });
                : form_field("locked", &mut errors, html! {
                    input(type = "checkbox", id = "locked", name = "locked", checked? = locked_checked.then_some(""));
                    label(for = "locked") : "Keep this choice locked for runners";
                });
                : form_field("allow_no_preference", &mut errors, html! {
                    input(type = "checkbox", id = "allow_no_preference", name = "allow_no_preference", checked? = allow_no_preference);
                    label(for = "allow_no_preference") : "Allow “No preference”";
                });
                @if StreamDelayChoice::is_key(ctx.field_value("key").unwrap_or(cur_key)) {
                    : form_field("lock_timing", &mut errors, html! {
                        label(for = "lock_timing") : "Lock timing:";
                        select(id = "lock_timing", name = "lock_timing") {
                            option(value = "schedulingThread", selected? = lock_timing == "schedulingThread") : "When a scheduling thread opens";
                            option(value = "scheduledLiveRace", selected? = lock_timing == "scheduledLiveRace") : "When a live race is scheduled";
                        }
                        label(class = "help") : "Applies when Locked is unchecked. The choice reopens after your last scheduled live race in the event is complete.";
                    });
                }
            }
        }
        "rules" => {
            let cur_doc = req
                .get("document")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : form_field("document", &mut errors, html! {
                    label(for = "document") : "Custom rules document URL (optional):";
                    input(type = "url", id = "document", name = "document", value = ctx.field_value("document").unwrap_or(cur_doc), style = "width: 100%;");
                    label(class = "help") : "Leave blank to link to this event's info page.";
                });
            }
        }
        "poll" => {
            let cur_doc = req
                .get("document")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : form_field("document", &mut errors, html! {
                    label(for = "document") : "Poll document URL:";
                    input(type = "url", id = "document", name = "document", value = ctx.field_value("document").unwrap_or(cur_doc), style = "width: 100%;");
                });
            }
        }
        "restreamConsent" => {
            let cur_optional = req
                .get("optional")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cur_note = req.get("note").and_then(|v| v.as_str()).unwrap_or_default();
            let opt_checked = ctx
                .field_value("optional")
                .map_or(cur_optional, |v| v == "on");
            html! {
                : form_field("optional", &mut errors, html! {
                    input(type = "checkbox", id = "optional", name = "optional", checked? = opt_checked.then_some(""));
                    label(for = "optional") : "Optional (participants can opt in or out freely)";
                    label(class = "help") : "If unchecked, consent is required to enter.";
                });
                : form_field("note", &mut errors, html! {
                    label(for = "note") : "Additional note (optional, HTML allowed):";
                    input(type = "text", id = "note", name = "note", value = ctx.field_value("note").unwrap_or(cur_note), style = "width: 100%;");
                });
            }
        }
        "qualifier" => {
            let cur_as = req
                .get("asyncStart")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_ae = req
                .get("asyncEnd")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_ls = req
                .get("liveStart")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            html! {
                : dt_field("async_start", "Async window opens (UTC):", &ctx, cur_as, &mut errors);
                : dt_field("async_end", "Async window closes (UTC):", &ctx, cur_ae, &mut errors);
                : dt_field("live_start", "Live qualifier start (UTC):", &ctx, cur_ls, &mut errors);
            }
        }
        "tripleQualifier" => {
            let get_start = |i: usize| {
                req.get("asyncStarts")
                    .and_then(|v| v.get(i))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
            };
            let get_end = |i: usize| {
                req.get("asyncEnds")
                    .and_then(|v| v.get(i))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
            };
            let get_live = |i: usize| {
                req.get("liveStarts")
                    .and_then(|v| v.get(i))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
            };
            html! {
                h4 : "Round 1";
                : dt_field("async_start_0", "Async opens (UTC):", &ctx, get_start(0), &mut errors);
                : dt_field("async_end_0", "Async closes (UTC):", &ctx, get_end(0), &mut errors);
                : dt_field("live_start_0", "Live qualifier (UTC):", &ctx, get_live(0), &mut errors);
                h4 : "Round 2";
                : dt_field("async_start_1", "Async opens (UTC):", &ctx, get_start(1), &mut errors);
                : dt_field("async_end_1", "Async closes (UTC):", &ctx, get_end(1), &mut errors);
                : dt_field("live_start_1", "Live qualifier (UTC):", &ctx, get_live(1), &mut errors);
                h4 : "Round 3";
                : dt_field("async_start_2", "Async opens (UTC):", &ctx, get_start(2), &mut errors);
                : dt_field("async_end_2", "Async closes (UTC):", &ctx, get_end(2), &mut errors);
                : dt_field("live_start_2", "Live qualifier (UTC):", &ctx, get_live(2), &mut errors);
            }
        }
        "qualifierPlacement" => {
            let cur_np = req
                .get("numPlayers")
                .and_then(|v| v.as_u64())
                .unwrap_or(8)
                .to_string();
            let cur_mr = req
                .get("minRaces")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .to_string();
            let cur_nf = req
                .get("needFinish")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cur_ev = req
                .get("event")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cur_ep = req
                .get("excludePlayers")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .to_string();
            let nf_checked = ctx.field_value("need_finish").map_or(cur_nf, |v| v == "on");
            html! {
                : form_field("num_players", &mut errors, html! {
                    label(for = "num_players") : "Top N cutoff (number of players who qualify):";
                    input(type = "number", id = "num_players", name = "num_players", value = ctx.field_value("num_players").unwrap_or(&cur_np), min = "1");
                });
                : form_field("min_races", &mut errors, html! {
                    label(for = "min_races") : "Minimum qualifier races required (0 = no minimum):";
                    input(type = "number", id = "min_races", name = "min_races", value = ctx.field_value("min_races").unwrap_or(&cur_mr), min = "0");
                });
                : form_field("need_finish", &mut errors, html! {
                    input(type = "checkbox", id = "need_finish", name = "need_finish", checked? = nf_checked.then_some(""));
                    label(for = "need_finish") : "Require finish (DNFs don't count toward minimum races)";
                });
                : form_field("qual_event", &mut errors, html! {
                    label(for = "qual_event") : "Check a different event's qualifiers (optional — uses this event by default):";
                    input(type = "text", id = "qual_event", name = "qual_event", value = ctx.field_value("qual_event").unwrap_or(cur_ev), style = "width: 100%;");
                });
                : form_field("exclude_players", &mut errors, html! {
                    label(for = "exclude_players") : "Exclude top N players (0 = none, use for Challenge Cup brackets):";
                    input(type = "number", id = "exclude_players", name = "exclude_players", value = ctx.field_value("exclude_players").unwrap_or(&cur_ep), min = "0");
                });
            }
        }
        "external" => {
            let cur_html = req.get("html").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_text = req.get("text").and_then(|v| v.as_str()).unwrap_or_default();
            let cur_bs = req
                .get("blocksSubmit")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let bs_checked = ctx
                .field_value("blocks_submit")
                .map_or(cur_bs, |v| v == "on");
            html! {
                : form_field("html_content", &mut errors, html! {
                    label(for = "html_content") : "HTML displayed to participant (optional, takes precedence over plain text):";
                    textarea(id = "html_content", name = "html_content", rows = "4", style = "width: 100%;") {
                        : ctx.field_value("html_content").unwrap_or(cur_html);
                    }
                });
                : form_field("text", &mut errors, html! {
                    label(for = "text") : "Plain text fallback (optional):";
                    input(type = "text", id = "text", name = "text", value = ctx.field_value("text").unwrap_or(cur_text), style = "width: 100%;");
                });
                : form_field("blocks_submit", &mut errors, html! {
                    input(type = "checkbox", id = "blocks_submit", name = "blocks_submit", checked? = bs_checked.then_some(""));
                    label(for = "blocks_submit") : "Block submit until manually cleared by an organizer";
                });
            }
        }
        _ => html! { p : "Unknown requirement type."; },
    };

    let flow = load_flow_json(&mut transaction, event.series, &event.event).await?;
    let fields = html! {
        : form_field("section", &mut errors, html! {
            label(for = "section") : "Section:";
            : enter_flow_layout::section_select(&flow, "section", ctx.field_value("section").unwrap_or(req["section"].as_str().unwrap_or_default()), None);
        });
        : fields;
    };
    let back_link = uri!(enter_flow_get(event.series, &*event.event));
    let content = html! {
        h2 {
            : "Edit: ";
            : label;
            : " ";
            span(class = "settings-link", data_tooltip = tooltip) : "[?]";
        }
        p { a(href = &back_link.to_string()) : "← Back to enter flow"; }
        : super::setup::guides::enter_flow();
        : full_form(uri!(enter_flow_edit_post(event.series, &*event.event, idx)), csrf, fields, errors, "Save");
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Edit {} — {}", label, event.display_name),
        html! {
            : header;
            : content;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/configure/enter-flow/<idx>/edit")]
pub(crate) async fn enter_flow_edit_get(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
    idx: usize,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let flow = load_flow_json(&mut transaction, data.series, &data.event).await?;
    let requirements: Vec<serde_json::Value> = flow
        .get("requirements")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let req = requirements
        .into_iter()
        .nth(idx)
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(enter_flow_edit_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        data,
        idx,
        req,
        Context::default(),
    )
    .await?)
}

#[rocket::post(
    "/event/<series>/<event>/configure/enter-flow/<idx>/edit",
    data = "<form>"
)]
pub(crate) async fn enter_flow_edit_post(
    pool: &State<PgPool>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    idx: usize,
    form: Form<Contextual<'_, EnterFlowEditForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
            enter_flow_get(series, event)
        ))));
    }
    let mut flow = load_flow_json(&mut transaction, series, event).await?;
    let requirements = flow
        .get("requirements")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let req = match requirements.into_iter().nth(idx) {
        Some(r) => r,
        None => {
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                enter_flow_get(series, event)
            ))));
        }
    };
    let type_str = req
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if let Some(ref value) = form.value {
        let mut build_errors: Vec<(String, String)> = vec![];
        let mut new_req = build_requirement_json(&type_str, value, &mut build_errors);
        if !new_req.is_null() {
            enter_flow_layout::preserve_section(&req, &mut new_req, value.section.as_deref());
        }
        for (field, msg) in build_errors {
            form.context
                .push_error(form::Error::validation(msg).with_name(field));
        }
        if form.context.errors().next().is_none() && !new_req.is_null() {
            let new_req_validated = new_req.clone();
            if let Some(reqs) = flow.get_mut("requirements").and_then(|v| v.as_array_mut()) {
                if idx < reqs.len() {
                    reqs[idx] = new_req_validated;
                }
            }
            match serde_json::from_value::<enter::Flow>(flow.clone()) {
                Ok(parsed) if StreamDelayChoice::scheduled_for_flow(&parsed)
                    .is_some_and(|choice| choice.conflicts_with_seed(data.seed_gen_type.as_ref())) => {
                    form.context.push_error(form::Error::validation(
                        "Use a separate key for any seed settings controlled by this stream-delay choice.",
                    ).with_name("lock_timing"));
                }
                Ok(_) => {
                    save_flow_json(&mut transaction, flow, series, event).await?;
                    transaction.commit().await?;
                    return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                        enter_flow_get(series, event)
                    ))));
                }
                Err(e) => {
                    form.context.push_error(form::Error::validation(format!(
                        "Invalid configuration: {e}"
                    )));
                }
            }
        }
    }
    Ok(RedirectOrContent::Content(
        enter_flow_edit_form(
            transaction,
            Some(me),
            uri,
            csrf.as_ref(),
            data,
            idx,
            req,
            form.context,
        )
        .await?,
    ))
}
