use {
    crate::{
        admin, api, game, games, hth_info, legal,
        notification::{self, Notification},
        prelude::*,
        racetime_bot::SeedMetadata,
    },
    base64::engine::{Engine as _, general_purpose::STANDARD as BASE64},
    rocket::{
        Rocket, config::SecretKey, data::ToByteUnit as _, fs::FileServer,
        response::content::RawText,
    },
    rocket_oauth2::{OAuth2, OAuthConfig},
    rocket_util::Doctype,
};

include!(concat!(env!("OUT_DIR"), "/static_files.rs"));

pub(crate) use static_url_impl as static_url;

/// A keyboard- and touch-accessible explanation beside a form label.
pub(crate) fn setting_label(field: &str, title: &str, content: RawHtml<String>) -> RawHtml<String> {
    let panel_id = format!("setting-help-{field}");
    let heading_id = format!("{panel_id}-title");
    html! {
        span(class = "setting-label") {
            label(for = field) : title;
            button(type = "button", class = "setting-help-trigger", popovertarget = &panel_id,
                aria_label = format!("Help for {title}"), aria_haspopup = "dialog") : "(?)";
        }
        div(id = &panel_id, class = "setting-help", popover = "auto", role = "dialog", aria_labelledby = &heading_id) {
            div(class = "setting-help-header") {
                h4(id = heading_id) : title;
                button(type = "button", class = "setting-help-close", popovertarget = &panel_id,
                    popovertargetaction = "hide", aria_label = format!("Close help for {title}")) : "Close";
            }
            div(class = "setting-help-body", tabindex = "0", autofocus) { : content; }
        }
    }
}

#[derive(Responder)]
pub(crate) enum RedirectOrContent {
    Redirect(Redirect),
    Content(RawHtml<String>),
}

#[derive(Responder)]
pub(crate) enum StatusOrError<E> {
    Status(Status),
    Err(E),
}

pub(crate) fn favicon(url: &Url) -> RawHtml<String> {
    match url.host_str() {
        Some("multistre.am") => html! {
            img(class = "favicon", alt = "external link (multistre.am)", src = static_url!("multistream-favicon.jpg"));
        },
        Some("youtu.be") => html! {
            img(class = "favicon", alt = "external link (youtu.be)", srcset = "https://www.youtube.com/s/desktop/435d54f2/img/favicon.ico 16w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_32x32.png 32w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_48x48.png 48w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_96x96.png 96w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_144x144.png 144w");
        },
        Some("challonge.com" | "www.challonge.com") => html! {
            img(class = "favicon", alt = "external link (challonge.com)", srcset = "https://assets.challonge.com/favicon-16x16.png 16w, https://assets.challonge.com/favicon-32x32.png 32w");
        },
        Some("docs.google.com")
            if url.path_segments().into_iter().flatten().next() == Some("document") =>
        {
            html! {
                img(class = "favicon", alt = "external link (docs.google.com/document)", src = "https://ssl.gstatic.com/docs/documents/images/kix-favicon7.ico");
            }
        }
        Some("docs.google.com")
            if url.path_segments().into_iter().flatten().next() == Some("forms") =>
        {
            html! {
                img(class = "favicon", alt = "external link (docs.google.com/forms)", srcset = "https://ssl.gstatic.com/docs/spreadsheets/forms/favicon_qp2.png 16w, https://ssl.gstatic.com/docs/forms/device_home/android_192.png 192w");
            }
        }
        Some("docs.google.com")
            if url.path_segments().into_iter().flatten().next() == Some("spreadsheets") =>
        {
            html! {
                img(class = "favicon", alt = "external link (docs.google.com/spreadsheets)", src = "https://ssl.gstatic.com/docs/spreadsheets/favicon3.ico");
            }
        }
        Some("drive.google.com") => html! {
            img(class = "favicon", alt = "external link (drive.google.com)", src = "https://ssl.gstatic.com/docs/doclist/images/drive_2022q3_32dp.png");
        },
        Some("ootrandomizer.com" | "league.ootrandomizer.com") => html! {
            img(class = "favicon", alt = "external link (ootrandomizer.com)", srcset = "https://ootrandomizer.com/img/favicon-16x16.png 16w, https://ootrandomizer.com/img/favicon-32x32.png 32w");
        },
        Some("tiltify.com") => html! {
            img(class = "favicon", alt = "external link (tiltify.com)", srcset = "https://assets.tiltify.com/favicons/favicon-16x16.png 16w, https://assets.tiltify.com/favicons/favicon-32x32.png 32w, https://assets.tiltify.com/favicons/favicon-48x48.png 48w, https://assets.tiltify.com/favicons/favicon-64x64.png 64w, https://assets.tiltify.com/favicons/favicon-96x96.png 96w, https://assets.tiltify.com/favicons/favicon-128x128.png 128w, https://assets.tiltify.com/favicons/favicon-256x256.png 256w");
        },
        Some("youtube.com" | "www.youtube.com") => html! {
            img(class = "favicon", alt = "external link (youtube.com)", srcset = "https://www.youtube.com/s/desktop/435d54f2/img/favicon.ico 16w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_32x32.png 32w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_48x48.png 48w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_96x96.png 96w, https://www.youtube.com/s/desktop/435d54f2/img/favicon_144x144.png 144w");
        },
        Some("zeldaspeedruns.com" | "www.zeldaspeedruns.com" | "zsr.gg" | "www.zsr.gg") => html! {
            img(class = "favicon", alt = "external link (ZSR)", srcset = "https://www.zeldaspeedruns.com/favicon-16x16.png 16w, https://www.zeldaspeedruns.com/favicon-32x32.png 32w, https://www.zeldaspeedruns.com/favicon-96x96.png 96w, https://www.zeldaspeedruns.com/android-chrome-192x192.png 192w, https://www.zeldaspeedruns.com/favicon-194x194.png 194w");
        },
        Some("discord.gg") => html! {
            img(class = "favicon", alt = "external link (discord.gg)", src = static_url!("discord-favicon.ico"));
        },
        Some(
            "racetime.gg" | "racetime.midos.house" | "rtdev.zeldaspeedruns.com" | "rtdev.zsr.gg",
        ) => html! {
            img(class = "favicon", alt = "external link (racetime.gg)", src = static_url!("racetimeGG-favicon.svg"));
        },
        Some("start.gg" | "www.start.gg") => html! {
            img(class = "favicon", alt = "external link (start.gg)", src = "https://www.start.gg/__static/images/favicon/favicon.ico");
        },
        Some("twitch.tv" | "www.twitch.tv") => html! {
            img(class = "favicon", alt = "external link (twitch.tv)", srcset = "https://static.twitchcdn.net/assets/favicon-16-52e571ffea063af7a7f4.png 16w, https://static.twitchcdn.net/assets/favicon-32-e29e246c157142c94346.png 32w");
        },
        _ => html! {
            span(class = "fallback-favicon");
              : "🌐";
        },
    }
}

pub(crate) enum PageKind {
    Index,
    Banner,
    Center,
    Login,
    MyProfile,
    Notifications,
    Other,
}

pub(crate) struct PageStyle {
    pub(crate) kind: PageKind,
    #[allow(unused)] // HTH fork uses different logo
    pub(crate) chests: ChestAppearances,
}

impl Default for PageStyle {
    fn default() -> Self {
        Self {
            kind: PageKind::Other,
            chests: ChestAppearances::random(),
        }
    }
}

#[derive(Debug, thiserror::Error, rocket_util::Error)]
pub(crate) enum PageError {
    #[error(transparent)]
    Event(#[from] event::DataError),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("missing user data for Trezc0")]
    AdminUserData(u8),
}

impl<E: Into<PageError>> From<E> for StatusOrError<PageError> {
    fn from(e: E) -> Self {
        Self::Err(e.into())
    }
}

impl IsNetworkError for PageError {
    fn is_network_error(&self) -> bool {
        match self {
            Self::Event(_) => false,
            Self::Sql(_) => false,
            Self::Wheel(e) => e.is_network_error(),
            Self::AdminUserData(_) => false,
        }
    }
}

pub(crate) type PageResult = Result<RawHtml<String>, PageError>;

pub(crate) async fn page(
    mut transaction: Transaction<'_, Postgres>,
    me: &Option<User>,
    uri: &Origin<'_>,
    style: PageStyle,
    title: &str,
    content: impl ToHtml,
) -> PageResult {
    let content =
        apply_profile_timezone_fallbacks(content.to_html(), me.as_ref().and_then(|me| me.timezone));
    let notifications = if let Some(me) = me {
        if let PageKind::Notifications = style.kind {
            Vec::default()
        } else {
            Notification::get(&mut transaction, me).await?
        }
    } else {
        Vec::default()
    };
    let (banner_content, content) = if let PageKind::Banner = style.kind {
        (Some(content), None)
    } else {
        (None, Some(content))
    };
    let admin_user = User::primary_global_admin(&mut *transaction)
        .await?
        .ok_or(PageError::AdminUserData(1))?;
    transaction.commit().await?;
    Ok(html! {
        : Doctype;
        html {
            head {
                meta(charset = "utf-8");
                title : title;
                meta(name = "viewport", content = "width=device-width, initial-scale=1, shrink-to-fit=no");
                link(rel = "icon", sizes = "1024x1024", type = "image/png", href = "/static/favicon.png");
                link(rel = "stylesheet", href = static_url!("common.css"));
                script(defer, src = static_url!("common.js"));
            }
            body(class = matches!(style.kind, PageKind::Banner).then(|| "fullscreen")) {
                div {
                    nav(class? = matches!(style.kind, PageKind::Index).then(|| "index")) {
                        a(class = "nav", href? = (!matches!(style.kind, PageKind::Index)).then(|| uri!(index))) {
                            div(class = "logo") {
                                img(class = "logo", alt = "hth logo", src = static_url!("hth_logo.png"));
                            }
                            h1 : "Hyrule Town Hall";
                        }
                        div(id = "login") {
                            @if !matches!(style.kind, PageKind::Login) {
                                @if let Some(me) = me {
                                    : "Signed in as ";
                                    @if let PageKind::MyProfile = style.kind {
                                        bdi : me.display_name();
                                    } else {
                                        : me;
                                    }
                                    br;
                                    //TODO link to preferences
                                    @if me.is_global_admin() {
                                        a(href = uri!(admin::index)) : "Admin";
                                        br;
                                    }
                                    @if me.is_global_admin() {
                                        a(href = uri!(admin::game_management_overview)) : "Game Management";
                                        br;
                                    }
                                    a(href = uri!(auth::logout(Some(uri)))) : "Sign out";
                                } else {
                                    a(href = uri!(auth::login(Some(uri)))) : "Sign in / Create account";
                                }
                                @if !notifications.is_empty() {
                                    br;
                                }
                            }
                            @if !notifications.is_empty() {
                                a(href = uri!(notification::notifications)) {
                                    : notifications.len();
                                    @if notifications.len() == 1 {
                                        : " notification";
                                    } else {
                                        : " notifications";
                                    }
                                }
                            }
                        }
                    }
                    @if let Some(content) = content {
                        main(class? = matches!(style.kind, PageKind::Center).then(|| "center")) {
                            : content;
                        }
                    }
                }
                : banner_content;
                footer {
                    p {
                        : "hosted by ";
                        : admin_user;
                        : " • ";
                        a(href = "https://discord.gg/zsr", target = "_blank") : "ZSR Discord";
                        : " • ";
                        a(href = uri!(hth_info::get)) : "HTH Guide";
                        : " • ";
                        a(href = uri!(legal::legal_disclaimer)) : "Legal";
                        : " • ";
                        a(href = uri!(api::graphql_playground)) : "API";
                        : " • ";
                        a(href = "https://github.com/trezc0/hyrule-town-hall", target = "_blank") : "Source Code";
                    }
                }
            }
        }
    })
}

struct HomeEvent {
    data: event::Data<'static>,
    game: Option<game::Game>,
    start: Option<DateTime<Utc>>,
    is_ongoing: bool,
    is_unlisted: bool,
}

async fn home_events(
    transaction: &mut Transaction<'_, Postgres>,
    me: Option<&User>,
) -> Result<Vec<HomeEvent>, event::Error> {
    let me_id = me.map(|me| i64::from(me.id));
    let is_global_admin = me.is_some_and(User::is_global_admin);
    let rows = sqlx::query!(r#"
        WITH visible_events AS (
            SELECT
                e.series,
                e.event,
                e.start,
                e.listed,
                qualifier_async.max_delay,
                qualifier_async.num_qualified,
                qualifier_async.last_submission
            FROM events e
            LEFT JOIN LATERAL (
                SELECT
                    a.max_delay,
                    (
                        SELECT COUNT(*)
                        FROM teams t
                        JOIN async_teams at ON at.team = t.id
                        WHERE t.series = e.series
                          AND t.event = e.event
                          AND NOT t.resigned
                          AND at.async_id = a.id
                          AND at.submitted IS NOT NULL
                    ) AS num_qualified,
                    (
                        SELECT MAX(at.submitted)
                        FROM teams t
                        JOIN async_teams at ON at.team = t.id
                        WHERE t.series = e.series
                          AND t.event = e.event
                          AND NOT t.resigned
                          AND at.async_id = a.id
                          AND at.submitted IS NOT NULL
                    ) AS last_submission
                FROM asyncs a
                WHERE a.series = e.series
                  AND a.event = e.event
                  AND a.kind = 'qualifier'
                ORDER BY a.id LIMIT 1
            ) qualifier_async ON TRUE
            WHERE (e.end_time IS NULL OR e.end_time > NOW())
              AND (
                  e.listed
                  OR $2
                  OR ($1::bigint IS NOT NULL AND EXISTS (
                      SELECT 1
                      FROM organizers o
                      WHERE o.series = e.series
                        AND o.event = e.event
                        AND o.organizer = $1
                  ))
              )
        ), timed_events AS (
            SELECT
                visible_events.*,
                CASE
                    WHEN start IS NULL THEN NULL
                    WHEN max_delay IS NULL THEN start
                    WHEN num_qualified % 2 = 0 AND last_submission IS NOT NULL THEN GREATEST(start, last_submission)
                    WHEN num_qualified % 2 = 1 AND start <= NOW() THEN start + max_delay
                    ELSE start
                END AS adjusted_start
            FROM visible_events
        )
        SELECT
            e.series AS "series: Series",
            e.event,
            e.listed,
            e.adjusted_start,
            (
                COALESCE(e.adjusted_start <= NOW(), false)
                OR EXISTS (
                    SELECT 1 FROM weekly_schedules ws
                    WHERE ws.series = e.series AND ws.event = e.event AND ws.active
                )
                OR EXISTS (
                    SELECT 1 FROM races r
                    WHERE r.series = e.series
                      AND r.event = e.event
                      AND r.is_qualifier
                      AND r.start <= NOW()
                )
            ) AS "is_ongoing!",
            game.id AS "game_id?",
            game.name AS "game_name?",
            game.display_name AS "game_display_name?",
            game.description AS "game_description?",
            game.discord_guild AS "game_discord_guild?: PgSnowflake<GuildId>",
            game.created_at AS "game_created_at?",
            game.updated_at AS "game_updated_at?"
        FROM timed_events e
        LEFT JOIN LATERAL (
            SELECT g.id, g.name, g.display_name, g.description, g.discord_guild, g.created_at, g.updated_at
            FROM game_series gs
            JOIN games g ON g.id = gs.game_id
            WHERE gs.series = e.series
            ORDER BY g.id
            LIMIT 1
        ) game ON TRUE
        ORDER BY e.start ASC NULLS LAST
    "#, me_id, is_global_admin).fetch_all(&mut **transaction).await?;
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let data = event::Data::new(&mut *transaction, row.series, row.event)
            .await?
            .expect("event deleted during transaction");
        let game = row.game_id.map(|id| game::Game {
            id,
            name: row.game_name.expect("game name missing for mapped game"),
            display_name: row
                .game_display_name
                .expect("game display name missing for mapped game"),
            description: row.game_description,
            discord_guild: row.game_discord_guild.map(|PgSnowflake(id)| id),
            created_at: row
                .game_created_at
                .expect("game creation time missing for mapped game"),
            updated_at: row
                .game_updated_at
                .expect("game update time missing for mapped game"),
        });
        events.push(HomeEvent {
            is_unlisted: !row.listed,
            is_ongoing: row.is_ongoing,
            start: row.adjusted_start,
            data,
            game,
        });
    }
    Ok(events)
}

#[rocket::get("/")]
pub(crate) async fn index(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: Option<User>,
    uri: Origin<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let mut transaction = pool.begin().await?;
    let events = home_events(&mut transaction, me.as_ref()).await?;
    let event_data = events
        .iter()
        .filter(|event| !event.is_unlisted)
        .map(|event| event.data.clone())
        .collect::<Vec<_>>();
    let mut races = Race::for_homepage(&mut transaction, http_client, &event_data).await?;
    races.sort_unstable_by(|race1, race2| {
        let start1 = match race1.schedule {
            RaceSchedule::Unscheduled => None,
            RaceSchedule::Live { start, .. } => Some(start),
            RaceSchedule::Async { start1, start2, .. } => start1.max(start2),
        };
        let start2 = match race2.schedule {
            RaceSchedule::Unscheduled => None,
            RaceSchedule::Live { start, .. } => Some(start),
            RaceSchedule::Async { start1, start2, .. } => start1.max(start2),
        };
        // Sort scheduled races first (by start time), then unscheduled races
        match (start1, start2) {
            (None, None) => Equal,
            (None, Some(_)) => Greater, // Unscheduled comes after scheduled
            (Some(_), None) => Less,    // Scheduled comes before unscheduled
            (Some(s1), Some(s2)) => s1.cmp(&s2), // Compare scheduled times (soonest first)
        }
        .then_with(|| race1.series.slug().cmp(race2.series.slug()))
        .then_with(|| race1.event.cmp(&race2.event))
        .then_with(|| race1.phase.cmp(&race2.phase))
        .then_with(|| race1.round.cmp(&race2.round))
        .then_with(|| race1.source.cmp(&race2.source))
        .then_with(|| race1.game.cmp(&race2.game))
        .then_with(|| race1.id.cmp(&race2.id))
    });
    let chests_event = events
        .iter()
        .filter(|event| !event.is_unlisted)
        .map(|event| &event.data)
        .choose(&mut rng());
    let chests = if let Some(event) = chests_event {
        event.chests().await?
    } else {
        ChestAppearances::random()
    };
    let mut ongoing_by_game = Vec::new();
    let mut upcoming_by_game = Vec::new();
    for event in events {
        let HomeEvent {
            data,
            game,
            start,
            is_ongoing,
            is_unlisted,
        } = event;
        let groups = if is_ongoing {
            &mut ongoing_by_game
        } else {
            &mut upcoming_by_game
        };
        let key = game.as_ref().map(|game| game.id);
        if let Some(pos) =
            groups
                .iter()
                .position(|(group_game, _): &(Option<game::Game>, Vec<_>)| {
                    group_game.as_ref().map(|game| game.id) == key
                })
        {
            groups[pos].1.push((data, is_unlisted, start));
        } else {
            groups.push((game, vec![(data, is_unlisted, start)]));
        }
    }
    ongoing_by_game.sort_by(|(a, _), (b, _)| match (a.as_ref(), b.as_ref()) {
        (None, None) => Equal,
        (None, Some(_)) => Greater,
        (Some(_), None) => Less,
        (Some(ga), Some(gb)) => ga.display_name.cmp(&gb.display_name),
    });
    upcoming_by_game.sort_by(|(a, _), (b, _)| match (a.as_ref(), b.as_ref()) {
        (None, None) => Equal,
        (None, Some(_)) => Greater,
        (Some(_), None) => Less,
        (Some(ga), Some(gb)) => ga.display_name.cmp(&gb.display_name),
    });
    let page_content = html! {
        h1 : "Welcome to the Hyrule Town Hall!";
        p {
            : "This platform was created to allow easier and more automated organization of ";
            : "speedrunning and randomizer events like tournaments or community races. ";
            : "Hyrule Town Hall is a fork of ";
            a(href = "https://github.com/midoshouse/midos.house") : "Mido's House created by fenhl.";
        }
        p {
            : "With HTH, you can automate signups to tournaments, volunteer roles for restreams, ";
            : "syncing to known tournament platforms like Challonge and start.gg, race automation in racetime.gg, and more!";
        }
        p {
            : "Our service is tightly integrated with Discord to handle vital interactions in events like scheduling, async racing, and role management.";
        }
        div(class = "section-list") {
            div {
                h2 : "Games we host";
                @let games = game::Game::all(&mut transaction).await.map_err(event::Error::from)?;
                ul {
                    @if games.is_empty() {
                        i : "(none currently)";
                    } else {
                        @for game in &games {
                            li {
                                a(href = uri!(games::get(&game.name, _))) : &game.display_name;
                            }
                        }
                    }
                }
            }
            div {
                h2 : "Ongoing events";
                @if ongoing_by_game.is_empty() {
                    i : "(none currently)";
                } else {
                    ul {
                        @for (game, events) in ongoing_by_game {
                            li {
                                b : game.as_ref().map(|g| g.display_name.as_str()).unwrap_or("Other");
                                ul {
                                    @for (event, is_unlisted, _) in events {
                                        li {
                                            : event;
                                            @if is_unlisted {
                                                : " (not public)";
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            div {
                h2 : "Upcoming events";
                @if upcoming_by_game.is_empty() {
                    i : "(none currently)";
                } else {
                    ul {
                        @for (game, events) in upcoming_by_game {
                            li {
                                b : game.as_ref().map(|g| g.display_name.as_str()).unwrap_or("Other");
                                ul {
                                    @for (event, is_unlisted, start) in events {
                                        li {
                                            : event;
                                            @if is_unlisted {
                                                : " (not public)";
                                            }
                                            @if let Some(start) = start {
                                                : " — ";
                                                : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        p {
            a(href = uri!(archive(_))) : "Past events";
            : " • ";
            a(href = uri!(new_event)) : "Planning an event?";
        }
        h1 : "Ongoing/Upcoming races";
        p {
            : timezone_info_html();
            : " • ";
            a(href = uri!(cal::index_help)) : "Add to calendar";
        }
        @if races.is_empty() {
            i : "(none currently)";
        } else {
            : cal::race_table(&mut transaction, None, http_client, &uri, None, cal::RaceTableOptions { show_multistreams: false, can_edit: me.as_ref().is_some_and(|me| me.is_archivist), show_restream_consent: false, import_ctx: None, concluded_asyncs: &[] }, &races, me.as_ref(), None).await?;
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            kind: PageKind::Index,
            chests,
            ..PageStyle::default()
        },
        "Hyrule Town Hall",
        page_content,
    )
    .await?)
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Sequence, FromFormField, UriDisplayQuery)]
enum ArchiveSortKey {
    #[default]
    EndTime,
    Series,
    Game,
}

impl ArchiveSortKey {
    fn display_name(&self) -> &'static str {
        match self {
            Self::EndTime => "End Time",
            Self::Series => "Series",
            Self::Game => "Game",
        }
    }
}

#[rocket::get("/archive?<sort>")]
async fn archive(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    sort: Option<ArchiveSortKey>,
) -> Result<RawHtml<String>, event::Error> {
    let sort = sort.unwrap_or_default();
    let mut transaction = pool.begin().await?;
    let mut past_events = Vec::default();
    for row in sqlx::query!(r#"SELECT series AS "series: Series", event FROM events WHERE listed AND end_time IS NOT NULL AND end_time <= NOW() ORDER BY end_time DESC"#).fetch_all(&mut *transaction).await? {
        past_events.push(event::Data::new(&mut transaction, row.series, row.event).await?.expect("event deleted during transaction"));
    }
    let chests_event = past_events.choose(&mut rng());
    let chests = if let Some(event) = chests_event {
        event.chests().await?
    } else {
        ChestAppearances::random()
    };
    let page_content = html! {
        h1 : "Past events";
        p {
            : "Sort by: ";
            span(class = "button-row") {
                @for iter_sort in all::<ArchiveSortKey>() {
                    @if iter_sort == sort {
                        a(class = "button selected") : iter_sort.display_name();
                    } else {
                        a(class = "button", href = uri!(archive((iter_sort != ArchiveSortKey::default()).then_some(iter_sort)))) : iter_sort.display_name();
                    }
                }
            }
        }
        @if past_events.is_empty() {
            i : "(none currently)";
        } else {
            @let past_events = match sort {
                ArchiveSortKey::EndTime => past_events.into_iter().into_group_map_by(|event| event.end.expect("checked above").year())
                    .into_iter()
                    .sorted_unstable_by_key(|(year, _)| Reverse(*year))
                    .map(|(year, events)| (Cow::Owned(year.to_string()), events))
                    .collect::<Vec<(Cow<'_, str>, Vec<event::Data<'_>>)>>(),
                ArchiveSortKey::Series => past_events.into_iter().into_group_map_by(|event| event.series)
                    .into_iter()
                    .sorted_unstable_by_key(|(series, _)| series.display_name())
                    .map(|(series, events)| (Cow::Borrowed(series.display_name()), events))
                    .collect::<Vec<(Cow<'_, str>, Vec<event::Data<'_>>)>>(),
                ArchiveSortKey::Game => {
                    let mut groups: Vec<(Option<game::Game>, Vec<event::Data<'_>>)> = Vec::new();
                    for event in past_events {
                        let game = event.game(&mut transaction).await.map_err(event::Error::from)?;
                        let key = game.as_ref().map(|g| g.id);
                        if let Some(pos) = groups.iter().position(|(g, _)| g.as_ref().map(|g| g.id) == key) {
                            groups[pos].1.push(event);
                        } else {
                            groups.push((game, vec![event]));
                        }
                    }
                    groups.sort_by(|(a, _), (b, _)| match (a.as_ref(), b.as_ref()) {
                        (None, None) => Equal,
                        (None, Some(_)) => Greater,
                        (Some(_), None) => Less,
                        (Some(ga), Some(gb)) => ga.display_name.cmp(&gb.display_name),
                    });
                    groups.into_iter()
                        .map(|(game, events)| (Cow::Owned(game.map(|g| g.display_name).unwrap_or_else(|| "Other".to_string())), events))
                        .collect::<Vec<(Cow<'_, str>, Vec<event::Data<'_>>)>>()
                },
            };
            @for (heading, events) in past_events {
                h2 : heading;
                ul {
                    @for event in events {
                        li {
                            : event;
                            : " — ";
                            : format_date_range(event.start(&mut transaction).await?.expect("ended event with no start date"), event.end.expect("checked above"));
                        };
                    }
                }
            }
        }
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests,
            ..PageStyle::default()
        },
        "Event Archive — Hyrule Town Hall",
        page_content,
    )
    .await?)
}

#[rocket::get("/new")]
pub(crate) async fn new_event(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
) -> PageResult {
    let mut transaction = pool.begin().await?;
    let admin_user = User::primary_global_admin(&mut *transaction)
        .await?
        .ok_or(PageError::AdminUserData(2))?;
    page(transaction, &me, &uri, PageStyle::default(), "New Event — Hyrule Town Hall", html! {
        p {
            : "If you are planning a tournament, community race, or other event for the Zelda Speedrunning or randomizer community, or if you would like Hyrule Town Hall to archive data about a past event you organized, please contact ";
            : admin_user;
            : " to determine the specific needs of the event.";
        }
    }).await
}

#[rocket::get("/robots.txt")]
async fn robots_txt() -> RawText<&'static str> {
    RawText("User-agent: *\nDisallow: /seed/\nDisallow: /static/\n")
}

#[rocket::catch(400)]
async fn bad_request(request: &Request<'_>) -> PageResult {
    eprintln!("responding with 400 Bad Request to request {request:?}");
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    page(
        pool.begin().await?,
        &me,
        &uri,
        PageStyle {
            chests: ChestAppearances::SMALL_KEYS,
            ..PageStyle::default()
        },
        "Bad Request — Hyrule Town Hall",
        html! {
            h1 : "Error 400: Bad Request";
            p : "Login failed. If you need help, contact TreZ on Discord.";
        },
    )
    .await
}

#[rocket::catch(404)]
async fn not_found(request: &Request<'_>) -> PageResult {
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    page(pool.begin().await?, &me, &uri, PageStyle { kind: PageKind::Banner, chests: ChestAppearances::INVISIBLE, ..PageStyle::default() }, "Not Found — Hyrule Town Hall", html! {
        div(style = "flex-grow: 0;") {
            h1 : "Error 404: Not Found";
        }
        img(style = "flex-grow: 1;", class = "banner nearest-neighbor", src = "https://i.imgur.com/i4lJkiq.png");
    }).await
}

#[rocket::catch(422)]
async fn unprocessable_content(
    request: &Request<'_>,
) -> Result<(Status, RawHtml<String>), PageError> {
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    Ok((Status::NotFound, page(pool.begin().await?, &me, &uri, PageStyle { kind: PageKind::Banner, chests: ChestAppearances::INVISIBLE, ..PageStyle::default() }, "Not Found — Mido's House", html! {
        div(style = "flex-grow: 0;") {
            h1 : "Error 404: Not Found";
        }
        img(style = "flex-grow: 1;", class = "banner nearest-neighbor", src = "https://i.imgur.com/i4lJkiq.png");
    }).await?))
}

#[rocket::catch(500)]
async fn internal_server_error(request: &Request<'_>) -> PageResult {
    if let Environment::Production = Environment::default() {
        log::error!("internal server error");
    }
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    page(
        pool.begin().await?,
        &me,
        &uri,
        PageStyle {
            chests: ChestAppearances::TOKENS,
            ..PageStyle::default()
        },
        "Internal Server Error — Hyrule Town Hall",
        html! {
            h1 : "Error 500: Internal Server Error";
            p : "Sorry, something went wrong. Please notify TreZc0_ on Discord.";
        },
    )
    .await
}

#[rocket::catch(502)]
async fn bad_gateway(request: &Request<'_>) -> PageResult {
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    page(pool.begin().await?, &me, &uri, PageStyle { chests: ChestAppearances::TOKENS, ..PageStyle::default() }, "Bad Gateway — Hyrule Town Hall", html! {
        h1 : "Error 502: Bad Gateway";
        p : "Sorry, there was a network error. Please try again. If this error persists, please contact TreZ on Discord.";
    }).await
}

#[rocket::catch(default)]
async fn fallback_catcher(status: Status, request: &Request<'_>) -> PageResult {
    eprintln!(
        "responding with unexpected HTTP status code {} {} to request {request:?}",
        status.code,
        status.reason_lossy()
    );
    if let Environment::Production = Environment::default() {
        log::error!(
            "responding with unexpected HTTP status code: {} {}",
            status.code,
            status.reason_lossy()
        );
    }
    let pool = request
        .guard::<&State<PgPool>>()
        .await
        .expect("missing database pool");
    let me = request.guard::<User>().await.succeeded();
    let uri = request
        .guard::<Origin<'_>>()
        .await
        .succeeded()
        .unwrap_or_else(|| Origin(uri!(index)));
    page(
        pool.begin().await?,
        &me,
        &uri,
        PageStyle {
            chests: ChestAppearances::TOKENS,
            ..PageStyle::default()
        },
        &format!("{} — Hyrule Town Hall", status.reason_lossy()),
        html! {
            h1 {
                : "Error ";
                : status.code;
                : ": ";
                : status.reason_lossy();
            }
            p : "Sorry, something went wrong. Please notify TreZ on Discord.";
        },
    )
    .await
}

pub(crate) async fn rocket(
    pool: PgPool,
    discord_ctx: RwFuture<DiscordCtx>,
    http_client: reqwest::Client,
    config: Config,
    port: u16,
    seed_metadata: Arc<RwLock<HashMap<String, SeedMetadata>>>,
    ootr_api_client: Arc<ootr_legacy::ApiClient>,
) -> Result<Rocket<rocket::Build>, crate::Error> {
    Ok(rocket::custom(
        rocket::Config::figment()
            .merge(rocket::Config {
                secret_key: SecretKey::from(&BASE64.decode(&config.secret_key)?),
                log_level: Some(rocket::config::Level::ERROR),
                limits: rocket::data::Limits::default().limit("form", 4_u64.mebibytes()),
                ..rocket::Config::default()
            })
            .merge(("port", port)),
    ) //TODO report issue for lack of typed interface to set port, see https://github.com/rwf2/Rocket/commit/fd294049c784cb52680a423616fadc29d57fa25b
    .mount(
        "/",
        rocket::routes![
            index,
            archive,
            new_event,
            hth_info::get,
            robots_txt,
            api::graphql_request,
            api::graphql_query,
            api::graphql_playground,
            api::entrants_csv,
            api::qualifier_standings,
            api::swiss_standings_endpoint,
            api::racetime_goals,
            auth::racetime_callback,
            auth::discord_callback,
            auth::challonge_callback,
            auth::startgg_callback,
            auth::login,
            auth::logout,
            auth::racetime_login,
            auth::discord_login,
            auth::challonge_login,
            auth::startgg_login,
            auth::register_racetime,
            auth::register_discord,
            auth::merge_accounts,
            auth::unlink_racetime,
            auth::unlink_discord,
            auth::unlink_startgg,
            auth::unlink_challonge,
            cal::index_help,
            cal::index,
            cal::for_series,
            cal::for_event,
            cal::create_race,
            cal::create_race_post,
            cal::import_races,
            cal::import_races_confirm,
            cal::import_races_post,
            cal::import_races_status,
            cal::practice_seed,
            cal::detail::race_detail,
            cal::detail::add_missing_vod,
            cal::edit_race,
            cal::edit_race_post,
            cal::add_file_hash,
            cal::add_file_hash_post,
            event::info,
            event::races,
            event::status,
            event::status_post,
            event::find_team,
            event::find_team_post,
            event::confirm_signup,
            event::resign,
            event::resign_post,
            event::opt_out,
            event::opt_out_post,
            event::status_opt_out,
            event::manage_team,
            event::manage_team_post,
            event::manage_team_choices_post,
            event::set_startgg_id,
            event::manage_racetime_entrant,
            event::manage_racetime_entrant_post,
            event::request_async,
            event::request_pooled_async,
            event::declare_pooled_retry,
            event::submit_async,
            event::practice_seed,
            event::practice_seed_post,
            event::practice_seed_status,
            event::swiss_standings,
            event::enter::get,
            event::enter::post,
            event::teams::get,
            event::async_results::get,
            event::asyncs::get,
            event::asyncs::post,
            event::asyncs::batch,
            event::asyncs::delete,
            event::asyncs::generate,
            event::qualifiers::get,
            event::qualifiers::details::get_results,
            event::qualifiers::details::get_pool,
            event::qualifiers::details::get_live,
            event::qualifiers::post_race,
            event::qualifiers::post_settings,
            event::qualifiers::ranks::post,
            event::qualifiers::post_pooled_config,
            event::qualifiers::post_pooled_mode,
            event::qualifiers::post_pooled_result,
            event::qualifiers::post_pooled_generate,
            event::qualifiers::post_pooled_recover,
            event::qualifiers::post_notification_role,
            event::qualifiers::delete_notification_role,
            event::qualifiers::get_edit,
            event::qualifiers::post_edit_race,
            event::qualifiers::delete_race,
            event::qualifiers::post_seeding_race,
            event::qualifiers::delete_seeding_race,
            event::qualifiers::get_edit_seeding_race,
            event::qualifiers::post_edit_seeding_race,
            event::configure::get,
            event::configure::post,
            event::configure::restreamers_get,
            event::configure::add_restreamer,
            event::configure::remove_restreamer,
            event::configure::save_restream_coordinator_discord_role,
            event::configure::clear_restream_coordinator_discord_role,
            event::configure::update_restreamer_languages,
            event::configure::copy_restreamers,
            event::configure::weekly_schedules_get,
            event::configure::weekly_schedule_add,
            event::configure::weekly_schedule_delete,
            event::configure::weekly_schedule_toggle,
            event::configure::weekly_schedule_edit_get,
            event::configure::weekly_schedule_edit_post,
            event::configure::info_page_get,
            event::configure::info_page_post,
            event::configure::round_labels_get,
            event::configure::save_pool_names,
            event::configure::add_round_mapping,
            event::configure::remove_round_mapping,
            event::configure::apply_round_mapping,
            event::configure::rounds_get,
            event::configure::rounds_save,
            event::configure::rounds_apply_all,
            event::configure::rounds_apply_deadlines,
            event::configure::search_users,
            event::configure::restreamer_search,
            event::configure::video_url_suggestions,
            event::configure::enter_flow_get,
            event::configure::enter_flow_layout::save,
            event::configure::enter_flow_set_window,
            event::configure::enter_flow_add,
            event::configure::enter_flow_add_radio_choice,
            event::configure::enter_flow_remove,
            event::configure::enter_flow_move_up,
            event::configure::enter_flow_move_down,
            event::configure::enter_flow_edit_get,
            event::configure::enter_flow_edit_post,
            event::volunteer_managers::settings,
            event::volunteer_managers::add_manager,
            event::volunteer_managers::remove_manager,
            event::volunteer_managers::save_settings,
            event::volunteer_managers::copy_managers,
            event::volunteer_managers::review,
            event::roles::get,
            event::roles::add_role_binding,
            event::roles::edit_role_binding,
            event::roles::delete_role_binding,
            event::roles::approve_role_request,
            event::roles::reject_role_request,
            event::roles::apply_for_role,
            event::roles::forfeit_role,
            event::roles::volunteer_page_get,
            event::roles::signup_for_match,
            event::roles::manage_roster,
            event::roles::withdraw_signup,
            event::roles::withdraw_role_request,
            event::roles::revoke_signup,
            event::roles::revoke_role_request,
            event::roles::match_signup_page_get,
            event::roles::upsert_role_binding_override,
            event::roles::delete_role_binding_override,
            event::roles::disable_role_binding,
            event::roles::enable_role_binding,
            event::roles::copy_volunteers_from_event,
            event::roles::update_volunteer_request_settings,
            event::roles::trigger_volunteer_requests,
            event::roles::add_ping_workflow,
            event::roles::edit_ping_workflow,
            event::roles::delete_ping_workflow,
            event::roles::add_ping_workflow_lead_time,
            event::roles::delete_ping_workflow_lead_time,
            event::setup::create_get,
            event::setup::create_post,
            event::setup::get,
            event::setup::post,
            event::setup::add_organizer,
            event::setup::remove_organizer,
            event::setup::copy_organizers,
            event::setup::update_enter_flow,
            event::setup::search_users,
            favicon::favicon_ico,
            favicon::favicon_png,
            legal::legal_disclaimer,
            crate::mw::index,
            crate::mw::platforms,
            crate::mw::install_macos,
            notification::notifications,
            notification::dismiss,
            seed::get,
            user::profile,
            user::set_timezone,
            admin::index,
            admin::add_game_form,
            admin::add_game_post,
            admin::edit_game,
            admin::manage_game_admins,
            admin::add_game_admin,
            admin::remove_game_admin,
            admin::game_management_overview,
            games::series::get,
            games::series::post,
            games::racetime::get,
            games::racetime::post,
            games::list,
            games::get,
            games::manage_admins,
            games::add_game_admin,
            games::remove_game_admin,
            games::manage_roles,
            games::apply_for_game_role,
            games::forfeit_game_role,
            games::add_game_role_binding,
            games::edit_game_role_binding,
            games::remove_game_role_binding,
            games::approve_game_role_request,
            games::reject_game_role_request,
            games::revoke_game_role_request,
            games::manage_restreamers,
            games::add_game_restreamer,
            games::remove_game_restreamer,
            games::remove_game_restreamer_language,
            games::update_game_restreamer_languages,
            games::manage_notification_channels,
            games::add_notification_channel,
            games::remove_notification_channel,
            admin::add_game_ping_workflow,
            admin::edit_game_ping_workflow,
            admin::delete_game_ping_workflow,
            admin::add_game_ping_workflow_lead_time,
            admin::delete_game_ping_workflow_lead_time,
            admin::zsr_backends,
            admin::add_zsr_backend,
            admin::edit_zsr_backend,
            admin::update_zsr_backend,
            admin::delete_zsr_backend,
            admin::list_restream_channels,
            admin::create_restream_channel,
            admin::edit_restream_channel_form,
            admin::update_restream_channel,
            admin::delete_restream_channel,
            event::zsr_export::get,
            event::zsr_export::add_export,
            event::zsr_export::edit_export,
            event::zsr_export::update_export,
            event::zsr_export::delete_export,
            event::zsr_export::sync_export,
            event::zsr_export::sync_all,
            event::speedgaming_export::get,
            event::speedgaming_export::add_export,
            event::speedgaming_export::update_export,
            event::speedgaming_export::delete_export,
            event::speedgaming_export::resolve_issues,
            event::speedgaming_export::sync_all,
        ],
    )
    .mount("/static", FileServer::without_index("assets/static"))
    .register(
        "/",
        rocket::catchers![
            bad_request,
            not_found,
            unprocessable_content,
            internal_server_error,
            bad_gateway,
            fallback_catcher,
        ],
    )
    .attach(rocket_csrf::Fairing::default())
    .attach(OAuth2::<auth::RaceTime>::custom(
        rocket_oauth2::HyperRustlsAdapter::default(),
        OAuthConfig::new(
            rocket_oauth2::StaticProvider {
                auth_uri: format!("https://{}/o/authorize", racetime_host()).into(),
                token_uri: format!("https://{}/o/token", racetime_host()).into(),
            },
            config.racetime_oauth.client_id.clone(),
            config.racetime_oauth.client_secret.clone(),
            Some(uri!(base_uri(), auth::racetime_callback).to_string()),
        ),
    ))
    .attach(OAuth2::<auth::Discord>::custom(
        rocket_oauth2::HyperRustlsAdapter::default(),
        OAuthConfig::new(
            rocket_oauth2::StaticProvider::Discord,
            config.discord.client_id.to_string(),
            config.discord.client_secret.to_string(),
            Some(uri!(base_uri(), auth::discord_callback).to_string()),
        ),
    ))
    .attach(OAuth2::<auth::Challonge>::custom(
        rocket_oauth2::HyperRustlsAdapter::default(),
        OAuthConfig::new(
            rocket_oauth2::StaticProvider {
                auth_uri: "https://api.challonge.com/oauth/authorize".into(),
                token_uri: "https://api.challonge.com/oauth/token".into(),
            },
            config.challonge.client_id.to_string(),
            config.challonge.client_secret.to_string(),
            Some(uri!(base_uri(), auth::challonge_callback).to_string()),
        ),
    ))
    .attach(OAuth2::<auth::StartGG>::custom(
        rocket_oauth2::HyperRustlsAdapter::default(),
        OAuthConfig::new(
            rocket_oauth2::StaticProvider {
                auth_uri: "https://start.gg/oauth/authorize".into(),
                token_uri: "https://api.start.gg/oauth/access_token".into(),
            },
            config.startgg_oauth.client_id.to_string(),
            config.startgg_oauth.client_secret.to_string(),
            Some(uri!(base_uri(), auth::startgg_callback).to_string()),
        ),
    ))
    .manage(config)
    .manage(pool.clone())
    .manage(discord_ctx.clone())
    .manage(http_client)
    .manage(api::schema(pool, discord_ctx))
    .manage(seed_metadata)
    .manage(ootr_api_client))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn production_routes_ignite_together() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let oauth = serde_json::json!({"clientID": "test", "clientSecret": "test"});
        let config: Config = serde_json::from_value(serde_json::json!({
            "challonge": oauth,
            "challongeApiKey": "test",
            "discord": {"clientID": "1", "clientSecret": "test", "botToken": "test"},
            "leagueApiKey": "test",
            "ootrApiKey": "test",
            "ootrApiKeyEncryption": "test",
            "racetimeBot": oauth,
            "racetimeOAuth": oauth,
            "secretKey": BASE64.encode([42_u8; 64]),
            "startgg": "test",
            "startggOAuth": oauth
        }))
        .unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1/unused")
            .unwrap();
        let client = reqwest::Client::new();
        let discord = RwFuture::new(std::future::pending::<DiscordCtx>());
        let metadata = Arc::default();
        let ootr = Arc::new(ootr_legacy::ApiClient::new(
            client.clone(),
            config.ootr_api_key.clone(),
            config.ootr_api_key_encryption.clone(),
        ));
        let global_state = racetime_bot::GlobalState::new(
            Arc::default(),
            Arc::default(),
            config.racetime_bot.clone(),
            pool.clone(),
            client.clone(),
            client.clone(),
            config.league_api_key.clone(),
            config.startgg.clone(),
            Arc::clone(&ootr),
            discord.clone(),
            Arc::default(),
            Arc::clone(&metadata),
            None,
            None,
            None,
            None,
        )
        .await;
        // Ignite the same mounts as the server, without opening a listening socket.
        let app = rocket(pool, discord, client, config, 0, metadata, ootr)
            .await
            .unwrap()
            .manage(Arc::new(global_state))
            .manage(event::PracticeSeeds::default())
            .manage(cal::RaceImportJobs::default())
            .ignite()
            .await
            .expect("the full application router must pass Rocket's startup checks");
        assert!(
            app.routes().any(|route| {
                route.method == Some(rocket::http::Method::Post)
                    && route.uri == "/event/<series>/<event>/races/<id>/vod"
            }),
            "the organizer VOD endpoint must be mounted"
        );
    }
}
