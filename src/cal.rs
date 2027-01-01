pub(crate) use mhstatus::EventKind;
use {
    crate::id::RoleBindings,
    crate::{
        discord_bot,
        event::{Tab, stream_delay},
        event::roles::{EffectiveRoleBinding, Signup, VolunteerSignupStatus},
        hash_icon::SpoilerLog,
        hash_icon_db::HashIconData,
        prelude::*,
        racetime_bot, sheets, speedgaming_export,
        weekly::{WeeklySchedule, WeeklySchedules},
    },
    chrono::LocalResult,
    ics::{
        ICalendar,
        parameters::TzIDParam,
        properties::{Description, DtEnd, DtStart, RRule, Summary, URL},
    },
    racetime::model::RaceStatusValue,
    reqwest::StatusCode,
    rocket_util::Response,
    serenity::all::{
        ButtonStyle, CreateActionRow, CreateButton, CreateMessage, CreateSelectMenu,
        CreateSelectMenuKind, CreateSelectMenuOption, ScheduledEventId,
    },
    sqlx::types::Json,
};

#[cfg(test)]
mod room_opening_tests;
#[cfg(test)]
mod async_visibility_tests;
#[cfg(test)]
mod custom_mode_tests;
pub(crate) mod detail;
mod race_seed;
mod scheduling_order;
mod vods;

fn room_open_lead_time(
    kind: EventKind,
    live_minutes: i16,
    async_minutes: i16,
    weekly_minutes: Option<i16>,
) -> TimeDelta {
    let minutes = match kind {
        EventKind::Normal => weekly_minutes.unwrap_or(live_minutes),
        EventKind::Async1 | EventKind::Async2 | EventKind::Async3 => async_minutes,
    };
    TimeDelta::minutes(i64::from(minutes))
}

pub(crate) fn room_opening_due(start: DateTime<Utc>, now: DateTime<Utc>, lead_time: TimeDelta) -> bool {
    let until_start = start - now;
    until_start > TimeDelta::zero() && until_start <= lead_time
}

fn volunteer_signup_languages(
    signups: &[&Signup],
    role_bindings: &[EffectiveRoleBinding],
) -> Vec<Language> {
    let mut languages = role_bindings
        .iter()
        .filter(|binding| {
            signups
                .iter()
                .any(|signup| signup.role_binding_id == binding.id)
        })
        .map(|binding| binding.language)
        .collect::<Vec<_>>();
    languages.sort();
    languages.dedup();
    languages
}

fn schedule_room_urls(schedule: &RaceSchedule) -> Vec<Url> {
    match schedule {
        RaceSchedule::Unscheduled => Vec::default(),
        RaceSchedule::Live { room, .. } => room.iter().cloned().collect(),
        RaceSchedule::Async {
            room1,
            room2,
            room3,
            ..
        } => [room1, room2, room3]
            .into_iter()
            .filter_map(|room| room.clone())
            .collect(),
    }
}

async fn notify_racetime_bot_of_manual_room(global_state: &racetime_bot::GlobalState, room: &Url) {
    if room.host_str() != Some(racetime_host()) {
        return;
    }
    let Some(mut path_segments) = room.path_segments() else {
        return;
    };
    let Some(category_slug) = path_segments
        .next()
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let Some(race_slug) = path_segments
        .next()
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let extra_room_senders = &global_state.extra_room_senders;
    lock!(@read senders = extra_room_senders; {
        if let Some(sender) = senders.get(&category_slug) {
            match sender.try_send(race_slug) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(race_slug)) => {
                    let sender = sender.clone();
                    tokio::spawn(async move {
                        sender.send(race_slug).await.ok();
                    });
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(race_slug)) => {
                    eprintln!("Failed to notify racetime bot about manually added room {room}: sender for category {category_slug} is closed (room slug {race_slug})");
                }
            }
        } else {
            eprintln!("Failed to notify racetime bot about manually added room {room}: no bot registered for category {category_slug}");
        }
    });
}

fn volunteer_signup_tooltip(
    signups: &[&Signup],
    role_bindings: &[EffectiveRoleBinding],
    language: Language,
    user_cache: &HashMap<Id<Users>, Option<User>>,
) -> String {
    role_bindings
        .iter()
        .filter(|binding| binding.language == language)
        .filter_map(|binding| {
            let users = signups
                .iter()
                .filter(|signup| signup.role_binding_id == binding.id)
                .copied()
                .collect::<Vec<_>>();
            if users.is_empty() {
                None
            } else {
                Some(format!(
                    "{}: {}",
                    binding.role_type_name,
                    volunteer_signup_names(&users, user_cache)
                ))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn volunteer_signup_names(
    signups: &[&Signup],
    user_cache: &HashMap<Id<Users>, Option<User>>,
) -> String {
    signups
        .iter()
        .map(|signup| {
            user_cache
                .get(&signup.user_id)
                .and_then(|opt| opt.as_ref())
                .map_or_else(|| signup.user_id.to_string(), |u| u.to_string())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn confirmed_volunteer_signup_tooltip(
    confirmed_signups: &[&Signup],
    pending_signups: &[&Signup],
    role_bindings: &[EffectiveRoleBinding],
    language: Language,
    user_cache: &HashMap<Id<Users>, Option<User>>,
) -> String {
    role_bindings
        .iter()
        .filter(|binding| binding.language == language)
        .filter_map(|binding| {
            let confirmed_users = confirmed_signups
                .iter()
                .filter(|signup| signup.role_binding_id == binding.id)
                .copied()
                .collect::<Vec<_>>();
            if confirmed_users.is_empty() {
                None
            } else {
                let mut tooltip = format!(
                    "{}: {}",
                    binding.role_type_name,
                    volunteer_signup_names(&confirmed_users, user_cache)
                );
                let pending_users = pending_signups
                    .iter()
                    .filter(|signup| signup.role_binding_id == binding.id)
                    .copied()
                    .collect::<Vec<_>>();
                if !pending_users.is_empty() {
                    write!(
                        &mut tooltip,
                        "\nStill pending: {}",
                        volunteer_signup_names(&pending_users, user_cache)
                    )
                    .expect("writing to string");
                }
                Some(tooltip)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    Manual,
    Challonge { id: String },
    League { id: i32 },
    Sheet { timestamp: NaiveDateTime },
    StartGG { event: String, set: startgg::ID },
    SpeedGaming { id: i64 },
}

impl Source {
    fn bracket_match_id(&self) -> Option<&str> {
        match self {
            Self::Challonge { id } => Some(id),
            Self::StartGG { set, .. } => Some(&set.0),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Entrant {
    MidosHouseTeam(Team),
    Discord {
        id: UserId,
        racetime_id: Option<String>,
        twitch_username: Option<String>,
    },
    Named {
        name: String,
        racetime_id: Option<String>,
        twitch_username: Option<String>,
    },
}

impl Entrant {
    pub(crate) async fn name(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        discord_ctx: &DiscordCtx,
    ) -> Result<Option<Cow<'_, str>>, discord_bot::Error> {
        Ok(match self {
            Self::MidosHouseTeam(team) => team.name(transaction).await?,
            Self::Discord { id, .. } => {
                if let Some(user) = User::from_discord(&mut **transaction, *id).await? {
                    Some(Cow::Owned(user.discord.unwrap().display_name))
                } else {
                    let user = id.to_user(discord_ctx).await?;
                    Some(Cow::Owned(user.global_name.unwrap_or(user.name)))
                }
            }
            Self::Named { name, .. } => Some(Cow::Borrowed(name)),
        })
    }

    pub(crate) fn name_is_plural(&self) -> bool {
        match self {
            Self::MidosHouseTeam(team) => team.name_is_plural(),
            Self::Discord { .. } => false,
            Self::Named { .. } => false, // assume solo (e.g. League)
        }
    }

    pub(crate) async fn to_html(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        discord_ctx: &DiscordCtx,
        running_text: bool,
    ) -> Result<RawHtml<String>, discord_bot::Error> {
        self.to_html_with_optional_discord(transaction, Some(discord_ctx), None, running_text)
            .await
    }

    async fn to_html_with_optional_discord(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        discord_ctx: Option<&DiscordCtx>,
        team_html_cache: Option<&HashMap<Id<Teams>, String>>,
        running_text: bool,
    ) -> Result<RawHtml<String>, discord_bot::Error> {
        Ok(match self {
            Self::MidosHouseTeam(team) => {
                if let Some(html) = team_html_cache.and_then(|cache| cache.get(&team.id)) {
                    RawHtml(html.clone())
                } else {
                    team.to_html(transaction, running_text).await?
                }
            }
            Self::Discord {
                id, racetime_id, ..
            } => {
                let url = if let Some(racetime_id) = racetime_id {
                    format!("https://{}/user/{racetime_id}", racetime_host())
                } else {
                    format!("https://discord.com/users/{id}")
                };
                if let Some(user) = User::from_discord(&mut **transaction, *id).await? {
                    html! {
                        a(href = url) {
                            bdi : user.discord.unwrap().display_name;
                        }
                    }
                } else if let Some(discord_ctx) = discord_ctx {
                    let user = id.to_user(discord_ctx).await?;
                    html! {
                        a(href = url) {
                            bdi : user.global_name.unwrap_or(user.name);
                        }
                    }
                } else {
                    html! {
                        a(href = url) {
                            bdi : id.to_string();
                        }
                    }
                }
            }
            Self::Named {
                name,
                racetime_id: Some(racetime_id),
                ..
            } => html! {
                a(href = format!("https://{}/user/{racetime_id}", racetime_host())) {
                    bdi : name;
                }
            },
            Self::Named {
                name,
                racetime_id: None,
                ..
            } => html! {
                bdi : name;
            },
        })
    }
}

impl PartialEq for Entrant {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::MidosHouseTeam(lhs), Self::MidosHouseTeam(rhs)) => lhs == rhs,
            (Self::Discord { id: lhs, .. }, Self::Discord { id: rhs, .. }) => lhs == rhs,
            (Self::Named { name: lhs, .. }, Self::Named { name: rhs, .. }) => lhs == rhs,
            (Self::MidosHouseTeam(_), Self::Discord { .. } | Self::Named { .. })
            | (Self::Discord { .. }, Self::MidosHouseTeam(_) | Self::Named { .. })
            | (Self::Named { .. }, Self::MidosHouseTeam(_) | Self::Discord { .. }) => false,
        }
    }
}

impl Eq for Entrant {}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Entrants {
    Open,
    Count { total: u32, finished: u32 },
    Named(String),
    Two([Entrant; 2]),
    Three([Entrant; 3]),
    Many(Vec<Team>),
}

impl Entrants {
    fn to_db(
        &self,
    ) -> (
        [Option<Id<Teams>>; 3],
        [Option<&String>; 3],
        [Option<UserId>; 2],
        [Option<&String>; 2],
        [Option<&String>; 2],
        [Option<u32>; 2],
    ) {
        match *self {
            Entrants::Open => (
                [None; 3], [None; 3], [None; 2], [None; 2], [None; 2], [None; 2],
            ),
            Entrants::Count { total, finished } => (
                [None; 3],
                [None; 3],
                [None; 2],
                [None; 2],
                [None; 2],
                [Some(total), Some(finished)],
            ),
            Entrants::Named(ref entrants) => (
                [None; 3],
                [Some(entrants), None, None],
                [None; 2],
                [None; 2],
                [None; 2],
                [None; 2],
            ),
            Entrants::Two([ref p1, ref p2]) => {
                let (team1, p1, p1_discord, p1_racetime, p1_twitch) = match p1 {
                    Entrant::MidosHouseTeam(team) => (Some(team.id), None, None, None, None),
                    Entrant::Discord {
                        id,
                        racetime_id,
                        twitch_username,
                    } => (
                        None,
                        None,
                        Some(*id),
                        racetime_id.as_ref(),
                        twitch_username.as_ref(),
                    ),
                    Entrant::Named {
                        name,
                        racetime_id,
                        twitch_username,
                    } => (
                        None,
                        Some(name),
                        None,
                        racetime_id.as_ref(),
                        twitch_username.as_ref(),
                    ),
                };
                let (team2, p2, p2_discord, p2_racetime, p2_twitch) = match p2 {
                    Entrant::MidosHouseTeam(team) => (Some(team.id), None, None, None, None),
                    Entrant::Discord {
                        id,
                        racetime_id,
                        twitch_username,
                    } => (
                        None,
                        None,
                        Some(*id),
                        racetime_id.as_ref(),
                        twitch_username.as_ref(),
                    ),
                    Entrant::Named {
                        name,
                        racetime_id,
                        twitch_username,
                    } => (
                        None,
                        Some(name),
                        None,
                        racetime_id.as_ref(),
                        twitch_username.as_ref(),
                    ),
                };
                (
                    [team1, team2, None],
                    [p1, p2, None],
                    [p1_discord, p2_discord],
                    [p1_racetime, p2_racetime],
                    [p1_twitch, p2_twitch],
                    [None; 2],
                )
            }
            Entrants::Three([ref p1, ref p2, ref p3]) => {
                let (team1, p1) = match p1 {
                    Entrant::MidosHouseTeam(team) => (Some(team.id), None),
                    Entrant::Named {
                        name,
                        racetime_id: None,
                        twitch_username: None,
                    } => (None, Some(name)),
                    _ => unimplemented!(), //TODO
                };
                let (team2, p2) = match p2 {
                    Entrant::MidosHouseTeam(team) => (Some(team.id), None),
                    Entrant::Named {
                        name,
                        racetime_id: None,
                        twitch_username: None,
                    } => (None, Some(name)),
                    _ => unimplemented!(), //TODO
                };
                let (team3, p3) = match p3 {
                    Entrant::MidosHouseTeam(team) => (Some(team.id), None),
                    Entrant::Named {
                        name,
                        racetime_id: None,
                        twitch_username: None,
                    } => (None, Some(name)),
                    _ => unimplemented!(), //TODO
                };
                (
                    [team1, team2, team3],
                    [p1, p2, p3],
                    [None; 2],
                    [None; 2],
                    [None; 2],
                    [None; 2],
                )
            }
            Entrants::Many(_) => (
                [None; 3], [None; 3], [None; 2], [None; 2], [None; 2], [None; 2],
            ),
        }
    }
}

#[derive(Default, Clone)]
pub(crate) enum RaceSchedule {
    #[default]
    Unscheduled,
    Live {
        start: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
        room: Option<Url>,
    },
    Async {
        start1: Option<DateTime<Utc>>,
        start2: Option<DateTime<Utc>>,
        start3: Option<DateTime<Utc>>,
        end1: Option<DateTime<Utc>>,
        end2: Option<DateTime<Utc>>,
        end3: Option<DateTime<Utc>>,
        room1: Option<Url>,
        room2: Option<Url>,
        room3: Option<Url>,
    },
}

impl RaceSchedule {
    fn async_seed_is_public(&self, part_count: usize, received: [bool; 3]) -> bool {
        let Self::Async {
            end1, end2, end3, ..
        } = self
        else {
            return false;
        };
        matches!(part_count, 2 | 3)
            && [end1, end2, end3]
                .iter()
                .zip(received)
                .take(part_count)
                .all(|(end, received)| end.is_some() || received)
    }

    fn new(
        live_start: Option<DateTime<Utc>>,
        async_start1: Option<DateTime<Utc>>,
        async_start2: Option<DateTime<Utc>>,
        async_start3: Option<DateTime<Utc>>,
        live_end: Option<DateTime<Utc>>,
        async_end1: Option<DateTime<Utc>>,
        async_end2: Option<DateTime<Utc>>,
        async_end3: Option<DateTime<Utc>>,
        live_room: Option<Url>,
        async_room1: Option<Url>,
        async_room2: Option<Url>,
        async_room3: Option<Url>,
    ) -> Self {
        match (live_start, async_start1, async_start2, async_start3) {
            (None, None, None, None) => Self::Unscheduled,
            (Some(start), None, None, None) => Self::Live {
                end: live_end,
                room: live_room,
                start,
            },
            (None, start1, start2, start3) => Self::Async {
                end1: async_end1,
                end2: async_end2,
                end3: async_end3,
                room1: async_room1,
                room2: async_room2,
                room3: async_room3,
                start1,
                start2,
                start3,
            },
            (Some(_), _, _, _) => unreachable!(
                "both live and async starts included, should be prevented by SQL constraint"
            ),
        }
    }

    fn end_time(&self, entrants: &Entrants) -> Option<DateTime<Utc>> {
        match *self {
            Self::Unscheduled => None,
            Self::Live { end, .. } => end,
            Self::Async {
                end1, end2, end3, ..
            } => Some(if let Entrants::Three(_) = entrants {
                end1?.max(end2?).max(end3?)
            } else {
                end1?.max(end2?)
            }),
        }
    }

    #[allow(dead_code)]
    fn start_matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unscheduled, Self::Unscheduled) => true,
            (Self::Live { start: start_a, .. }, Self::Live { start: start_b, .. }) => {
                start_a == start_b
            }
            (
                Self::Async {
                    start1: start_a1,
                    start2: start_a2,
                    start3: start_a3,
                    ..
                },
                Self::Async {
                    start1: start_b1,
                    start2: start_b2,
                    start3: start_b3,
                    ..
                },
            ) => start_a1 == start_b1 && start_a2 == start_b2 && start_a3 == start_b3,
            (Self::Unscheduled, _) | (Self::Live { .. }, _) | (Self::Async { .. }, _) => false, // ensure compile error on missing variants by listing each left-hand side individually
        }
    }

    fn cmp(&self, entrants_a: &Entrants, other: &Self, entrants_b: &Entrants) -> Ordering {
        let (mut starts_a, end_a) = match *self {
            Self::Unscheduled => ([None; 3], None),
            Self::Live { start, end, .. } => ([Some(start); 3], end),
            Self::Async {
                start1,
                start2,
                start3,
                end1,
                end2,
                end3,
                ..
            } => (
                [start1, start2, start3],
                if let Entrants::Three(_) = entrants_a {
                    end1.and_then(|end1| Some(end1.max(end2?).max(end3?)))
                } else {
                    end1.and_then(|end1| Some(end1.max(end2?)))
                },
            ),
        };
        let (mut starts_b, end_b) = match *other {
            Self::Unscheduled => ([None; 3], None),
            Self::Live { start, end, .. } => ([Some(start); 3], end),
            Self::Async {
                start1,
                start2,
                start3,
                end1,
                end2,
                end3,
                ..
            } => (
                [start1, start2, start3],
                if let Entrants::Three(_) = entrants_b {
                    end1.and_then(|end1| Some(end1.max(end2?).max(end3?)))
                } else {
                    end1.and_then(|end1| Some(end1.max(end2?)))
                },
            ),
        };
        let mut ordering = end_a
            .is_none()
            .cmp(&end_b.is_none()) // races that have ended first
            .then_with(|| end_a.cmp(&end_b)); // races that ended earlier first
        if ordering.is_eq() {
            starts_a.sort_unstable();
            starts_b.sort_unstable();
            for (start_a, start_b) in starts_a.into_iter().zip_eq(starts_b) {
                ordering = ordering
                    .then_with(|| start_a.is_none().cmp(&start_b.is_none())) // races with more starting times first
                    .then_with(|| start_a.cmp(&start_b)); // races with parts starting earlier first
            }
        }
        ordering
    }

    pub(crate) fn set_live_start(&mut self, new_start: DateTime<Utc>) {
        match self {
            Self::Live { start, room, .. } => {
                *start = new_start;
                *room = None; // old room is invalid when rescheduling
            }
            _ => {
                *self = Self::Live {
                    start: new_start,
                    end: None,
                    room: None,
                }
            }
        }
    }

    pub(crate) fn set_async_start1(&mut self, new_start: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match *self {
            Self::Unscheduled => {
                *self = Self::Async {
                    start1: Some(new_start),
                    start2: None,
                    start3: None,
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                None
            }
            Self::Live { start, .. } => {
                *self = Self::Async {
                    start1: Some(new_start),
                    start2: None,
                    start3: None,
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                Some(start)
            }
            Self::Async { ref mut start1, .. } => start1.replace(new_start),
        }
    }

    pub(crate) fn set_async_start2(&mut self, new_start: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match *self {
            Self::Unscheduled => {
                *self = Self::Async {
                    start1: None,
                    start2: Some(new_start),
                    start3: None,
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                None
            }
            Self::Live { start, .. } => {
                *self = Self::Async {
                    start1: None,
                    start2: Some(new_start),
                    start3: None,
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                Some(start)
            }
            Self::Async { ref mut start2, .. } => start2.replace(new_start),
        }
    }

    pub(crate) fn set_async_start3(&mut self, new_start: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match *self {
            Self::Unscheduled => {
                *self = Self::Async {
                    start1: None,
                    start2: None,
                    start3: Some(new_start),
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                None
            }
            Self::Live { start, .. } => {
                *self = Self::Async {
                    start1: None,
                    start2: None,
                    start3: Some(new_start),
                    end1: None,
                    end2: None,
                    end3: None,
                    room1: None,
                    room2: None,
                    room3: None,
                };
                Some(start)
            }
            Self::Async { ref mut start3, .. } => start3.replace(new_start),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Race {
    pub(crate) id: Id<Races>,
    pub(crate) series: Series,
    pub(crate) event: String,
    pub(crate) source: Source,
    pub(crate) entrants: Entrants,
    pub(crate) is_qualifier: bool,
    pub(crate) qualifier_number: Option<i64>,
    pub(crate) phase: Option<String>,
    pub(crate) round: Option<String>,
    pub(crate) game: Option<i16>,
    pub(crate) scheduling_thread: Option<ChannelId>,
    pub(crate) schedule: RaceSchedule,
    pub(crate) schedule_updated_at: Option<DateTime<Utc>>,
    pub(crate) fpa_invoked: bool,
    pub(crate) breaks_used: bool,
    pub(crate) draft: Option<Draft>,
    pub(crate) seed: seed::Data,
    pub(crate) video_urls: HashMap<Language, Url>,
    pub(crate) restreamers: HashMap<Language, String>,
    pub(crate) last_edited_by: Option<Id<Users>>,
    pub(crate) last_edited_at: Option<DateTime<Utc>>,
    /// An ignored race is treated as if it didn't exist for most purposes, with the notable exception of auto-import.
    /// This allows a race to be “deleted” without being recreated automatically.
    pub(crate) ignored: bool,
    pub(crate) schedule_locked: bool,
    pub(crate) notified: bool,
    pub(crate) async_notified_1: bool,
    pub(crate) async_notified_2: bool,
    pub(crate) async_notified_3: bool,
    pub(crate) discord_scheduled_event_id: Option<PgSnowflake<ScheduledEventId>>,
    pub(crate) volunteer_request_sent: bool,
    pub(crate) volunteer_request_message_id: Option<PgSnowflake<MessageId>>,
    pub(crate) racetime_goal_slug: Option<String>,
    pub(crate) scheduling_deadline: Option<DateTime<Utc>>,
    pub(crate) restream_consent_required: bool,
    pub(crate) custom_title: Option<String>,
    pub(crate) custom_create_room: bool,
    /// Organizer-selected mode, stored in resolved_settings independently of draft progress.
    pub(crate) custom_baseline: Option<String>,
    /// Groups manually created games even before a Discord thread exists.
    pub(crate) custom_match_id: Option<Uuid>,
    pub(crate) companion_race_id: Option<Id<Races>>,
}

impl Race {
    pub(crate) fn completed_mode(&self, event: &event::Data<'_>) -> Option<String> {
        if self.custom_baseline.is_some() {
            return self.selected_mode(event);
        }
        event
            .draft_kind()?
            .completed_mode(self.draft.as_ref()?, self.game)
    }

    /// The race pages can show an assigned game before the rest of its draft is finished.
    fn selected_mode(&self, event: &event::Data<'_>) -> Option<String> {
        if let Some(key) = &self.custom_baseline {
            return Some(
                event.seed_gen_type.as_ref()
                    .and_then(racetime_bot::choice_resolution::config)
                    .and_then(|config| config.baselines.as_ref())
                    .and_then(|baselines| baselines.get(key))
                    .map_or_else(|| key.clone(), |baseline| baseline.label.clone()),
            );
        }
        let preset = self.draft.as_ref()?.settings
            .get(format!("game{}_preset", self.game.unwrap_or(1)).as_str())?;
        event.draft_kind()?.preset_display_name(preset.as_ref()).map(str::to_owned)
    }

    pub(crate) fn supports_async(&self) -> bool {
        matches!(self.entrants, Entrants::Two(_) | Entrants::Three(_))
    }

    pub(crate) fn is_custom(&self) -> bool {
        self.custom_title.is_some()
    }

    pub(crate) fn custom_title_with_event(&self, event_display_name: &str) -> Option<String> {
        self.custom_game_title()
            .map(|custom_title| format!("{event_display_name}: {custom_title}"))
    }

    pub(crate) fn custom_game_title(&self) -> Option<String> {
        self.custom_title.as_ref().map(|title| match self.game {
            Some(game) => format!("{title} (Game {game})"),
            None => title.clone(),
        })
    }

    pub(crate) async fn seeding_race_label(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> sqlx::Result<Option<String>> {
        if self.phase.as_deref() != Some("Seeding") {
            return Ok(None);
        }

        let numbered_race = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT position, total
            FROM (
                SELECT
                    id,
                    ROW_NUMBER() OVER (ORDER BY start NULLS LAST, id) AS position,
                    COUNT(*) OVER () AS total
                FROM races
                WHERE series = $1
                  AND event = $2
                  AND phase = 'Seeding'
                  AND ignored = false
            ) seeding_races
            WHERE id = $3
        "#,
        )
        .bind(self.series)
        .bind(&self.event)
        .bind(self.id)
        .fetch_optional(&mut **transaction)
        .await?;

        Ok(Some(match numbered_race {
            Some((position, total)) if total > 1 => format!("Seeding Race {position}"),
            _ => "Seeding Race".to_owned(),
        }))
    }

    pub(crate) async fn companion_primary_id(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> sqlx::Result<Option<Id<Races>>> {
        sqlx::query_scalar!(
            r#"SELECT id AS "id: Id<Races>" FROM races WHERE companion_race_id = $1"#,
            self.id as _,
        )
        .fetch_optional(&mut **transaction)
        .await
    }

    pub(crate) async fn matchup_label(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        discord_ctx: &DiscordCtx,
    ) -> Result<String, discord_bot::Error> {
        if let Some(custom_title) = self.custom_game_title() {
            return Ok(custom_title);
        }
        let mut label = String::new();
        if let Some(ref phase) = self.phase {
            label.push_str(phase);
            label.push(' ');
        }
        if let Some(ref round) = self.round {
            label.push_str(round);
            label.push(' ');
        }
        match self.entrants {
            Entrants::Two([ref entrant1, ref entrant2]) => {
                let name1 = entrant1
                    .name(&mut *transaction, discord_ctx)
                    .await?
                    .unwrap_or(Cow::Borrowed("TBD"));
                let name2 = entrant2
                    .name(&mut *transaction, discord_ctx)
                    .await?
                    .unwrap_or(Cow::Borrowed("TBD"));
                label.push_str(&format!("{name1} vs {name2}"));
            }
            Entrants::Three([ref entrant1, ref entrant2, ref entrant3]) => {
                let name1 = entrant1
                    .name(&mut *transaction, discord_ctx)
                    .await?
                    .unwrap_or(Cow::Borrowed("TBD"));
                let name2 = entrant2
                    .name(&mut *transaction, discord_ctx)
                    .await?
                    .unwrap_or(Cow::Borrowed("TBD"));
                let name3 = entrant3
                    .name(&mut *transaction, discord_ctx)
                    .await?
                    .unwrap_or(Cow::Borrowed("TBD"));
                label.push_str(&format!("{name1} vs {name2} vs {name3}"));
            }
            Entrants::Named(ref entrants) => label.push_str(entrants),
            Entrants::Open => label.push_str("(open)"),
            Entrants::Count { total, .. } => label.push_str(&format!("{total} entrants")),
            Entrants::Many(ref teams) => label.push_str(&format!("{} entrants", teams.len())),
        }
        if let Some(game) = self.game {
            label.push_str(&format!(" (game {game})"));
        }
        Ok(label.trim().to_owned())
    }

    pub(crate) async fn from_id(
        transaction: &mut Transaction<'_, Postgres>,
        _http_client: &reqwest::Client,
        id: Id<Races>,
    ) -> Result<Self, Error> {
        let mut team_cache = HashMap::new();
        Self::from_id_with_team_cache(transaction, id, &mut team_cache).await
    }

    async fn from_id_with_team_cache(
        transaction: &mut Transaction<'_, Postgres>,
        id: Id<Races>,
        team_cache: &mut HashMap<Id<Teams>, Team>,
    ) -> Result<Self, Error> {
        let row = sqlx::query!(r#"SELECT
            r.series AS "series: Series",
            r.event,
            challonge_match,
            league_id,
            sheet_timestamp,
            startgg_event,
            startgg_set AS "startgg_set: startgg::ID",
            speedgaming_id,
            game,
            team1 AS "team1: Id<Teams>",
            team2 AS "team2: Id<Teams>",
            team3 AS "team3: Id<Teams>",
            p1,
            p2,
            p3,
            p1_discord AS "p1_discord: PgSnowflake<UserId>",
            p2_discord AS "p2_discord: PgSnowflake<UserId>",
            p1_racetime,
            p2_racetime,
            p1_twitch,
            p2_twitch,
            total,
            finished,
            r.is_qualifier,
            r.qualifier_number,
            r.phase,
            r.round,
            scheduling_thread AS "scheduling_thread: PgSnowflake<ChannelId>",
            draft_state AS "draft_state: Json<Draft>",
            r.start,
            async_start1,
            async_start2,
            async_start3,
            r.end_time,
            async_end1,
            async_end2,
            async_end3,
            room,
            async_room1,
            async_room2,
            async_room3,
            schedule_updated_at,
            fpa_invoked,
            breaks_used,
            seed_data,
            hash1,
            hash2,
            hash3,
            hash4,
            hash5,
            seed_password,
            r.video_url,
            restreamer,
            video_url_fr,
            restreamer_fr,
            video_url_de,
            restreamer_de,
            video_url_pt,
            restreamer_pt,
            last_edited_by AS "last_edited_by: Id<Users>",
            last_edited_at,
            ignored,
            schedule_locked,
            notified,
            async_notified_1,
            async_notified_2,
            async_notified_3,
            discord_scheduled_event_id AS "discord_scheduled_event_id: PgSnowflake<ScheduledEventId>",
            volunteer_request_sent,
            volunteer_request_message_id AS "volunteer_request_message_id: PgSnowflake<MessageId>",
            e.racetime_goal_slug,
            r.scheduling_deadline,
            COALESCE(erc.restream_consent_required, false) AS "restream_consent_required!",
            custom_title,
            custom_create_room,
            companion_race_id AS "companion_race_id: Id<Races>"
        FROM races r
        LEFT JOIN events e ON r.series = e.series AND r.event = e.event
        LEFT JOIN event_round_configs erc
               ON erc.series = r.series
              AND erc.event  = r.event
              AND (erc.round = r.round OR r.round ILIKE '% ' || erc.round)
        WHERE r.id = $1"#, id as _).fetch_one(&mut **transaction).await?;
        let source = if let Some(id) = row.challonge_match {
            Source::Challonge { id }
        } else if let Some(id) = row.league_id {
            Source::League { id }
        } else if let Some(timestamp) = row.sheet_timestamp {
            Source::Sheet { timestamp }
        } else if let (Some(event), Some(set)) = (row.startgg_event, row.startgg_set) {
            Source::StartGG { event, set }
        } else if let Some(id) = row.speedgaming_id {
            Source::SpeedGaming { id }
        } else {
            Source::Manual
        };
        let entrants = {
            let p1 = if let Some(team1) = row.team1 {
                Some(Entrant::MidosHouseTeam(
                    if let Some(team) = team_cache.get(&team1) {
                        team.clone()
                    } else {
                        let team = Team::from_id(&mut *transaction, team1)
                            .await?
                            .ok_or(Error::UnknownTeam)?;
                        team_cache.insert(team1, team.clone());
                        team
                    },
                ))
            } else if let Some(PgSnowflake(id)) = row.p1_discord {
                Some(Entrant::Discord {
                    racetime_id: row.p1_racetime,
                    twitch_username: row.p1_twitch,
                    id,
                })
            } else if let Some(name) = row.p1 {
                Some(Entrant::Named {
                    racetime_id: row.p1_racetime,
                    twitch_username: row.p1_twitch,
                    name,
                })
            } else {
                None
            };
            let p2 = if let Some(team2) = row.team2 {
                Some(Entrant::MidosHouseTeam(
                    if let Some(team) = team_cache.get(&team2) {
                        team.clone()
                    } else {
                        let team = Team::from_id(&mut *transaction, team2)
                            .await?
                            .ok_or(Error::UnknownTeam)?;
                        team_cache.insert(team2, team.clone());
                        team
                    },
                ))
            } else if let Some(PgSnowflake(id)) = row.p2_discord {
                Some(Entrant::Discord {
                    racetime_id: row.p2_racetime,
                    twitch_username: row.p2_twitch,
                    id,
                })
            } else if let Some(name) = row.p2 {
                Some(Entrant::Named {
                    racetime_id: row.p2_racetime,
                    twitch_username: row.p2_twitch,
                    name,
                })
            } else {
                None
            };
            let p3 = if let Some(team3) = row.team3 {
                Some(Entrant::MidosHouseTeam(
                    if let Some(team) = team_cache.get(&team3) {
                        team.clone()
                    } else {
                        let team = Team::from_id(&mut *transaction, team3)
                            .await?
                            .ok_or(Error::UnknownTeam)?;
                        team_cache.insert(team3, team.clone());
                        team
                    },
                ))
            } else if let Some(name) = row.p3 {
                Some(Entrant::Named {
                    racetime_id: None,
                    twitch_username: None,
                    name,
                })
            } else {
                None
            };
            match [p1, p2, p3] {
                [Some(p1), Some(p2), Some(p3)] => Entrants::Three([p1, p2, p3]),
                [Some(p1), Some(p2), None] => Entrants::Two([p1, p2]),
                [Some(Entrant::Named { name, .. }), None, None] => Entrants::Named(name),
                [None, None, None] => {
                    let team_ids = sqlx::query_scalar::<_, i64>(
                        "SELECT team FROM race_entrants WHERE race = $1 ORDER BY position",
                    )
                    .bind(i64::from(id))
                    .fetch_all(&mut **transaction)
                    .await?;
                    if team_ids.is_empty() {
                        if let (Some(total), Some(finished)) = (row.total, row.finished) {
                            Entrants::Count {
                                total: total as u32,
                                finished: finished as u32,
                            }
                        } else {
                            Entrants::Open
                        }
                    } else {
                        let mut teams = Vec::with_capacity(team_ids.len());
                        for team_id in team_ids {
                            let team_id = Id::from(team_id as u64);
                            let team = if let Some(team) = team_cache.get(&team_id) {
                                team.clone()
                            } else {
                                let team = Team::from_id(&mut *transaction, team_id)
                                    .await?
                                    .ok_or(Error::UnknownTeam)?;
                                team_cache.insert(team_id, team.clone());
                                team
                            };
                            teams.push(team);
                        }
                        Entrants::Many(teams)
                    }
                }
                _ => panic!("unexpected configuration of entrants"),
            }
        };

        // Migration 101 keeps the legacy hash columns. Prefer hashes embedded
        // in canonical ALTTPR seed_data, but retain the column-backed value for
        // every other seed family and for older rows not yet canonicalized.
        let legacy_file_hash = match (row.hash1, row.hash2, row.hash3, row.hash4, row.hash5) {
            (Some(hash1), Some(hash2), Some(hash3), Some(hash4), Some(hash5)) => {
                Some([hash1, hash2, hash3, hash4, hash5])
            }
            (None, None, None, None, None) => None,
            _ => {
                unreachable!("only some hash icons present, should be prevented by SQL constraint")
            }
        };
        let mut seed = seed::Data::from_seed_data_only(
            row.seed_data,
            row.seed_password.as_deref(),
            false, // no official races with progression spoilers so far
        );
        if seed.file_hash.is_none() {
            seed.file_hash = legacy_file_hash;
        }
        let custom_settings: (Option<String>, Option<Uuid>) = sqlx::query_as(
            "SELECT resolved_settings->>'custom_baseline', (resolved_settings->>'custom_match_id')::uuid FROM races WHERE id = $1",
        ).bind(i64::from(id)).fetch_one(&mut **transaction).await?;

        Ok(Self {
            series: row.series,
            event: row.event,
            is_qualifier: row.is_qualifier,
            qualifier_number: row.qualifier_number,
            phase: row.phase,
            round: row.round,
            game: row.game,
            scheduling_thread: row.scheduling_thread.map(|PgSnowflake(id)| id),
            schedule: RaceSchedule::new(
                row.start,
                row.async_start1,
                row.async_start2,
                row.async_start3,
                row.end_time,
                row.async_end1,
                row.async_end2,
                row.async_end3,
                row.room.map(|room| room.parse()).transpose()?,
                row.async_room1.map(|room| room.parse()).transpose()?,
                row.async_room2.map(|room| room.parse()).transpose()?,
                row.async_room3.map(|room| room.parse()).transpose()?,
            ),
            schedule_updated_at: row.schedule_updated_at,
            fpa_invoked: row.fpa_invoked,
            breaks_used: row.breaks_used,
            draft: row.draft_state.map(|Json(draft)| draft),
            seed,
            video_urls: all()
                .filter_map(|language| {
                    match language {
                        English => row.video_url.clone(),
                        French => row.video_url_fr.clone(),
                        German => row.video_url_de.clone(),
                        Portuguese => row.video_url_pt.clone(),
                    }
                    .map(|video_url| Ok::<_, Error>((language, video_url.parse()?)))
                })
                .try_collect()?,
            restreamers: all()
                .filter_map(|language| {
                    match language {
                        English => row.restreamer.clone(),
                        French => row.restreamer_fr.clone(),
                        German => row.restreamer_de.clone(),
                        Portuguese => row.restreamer_pt.clone(),
                    }
                    .map(|restreamer| (language, restreamer))
                })
                .collect(),
            last_edited_by: row.last_edited_by,
            last_edited_at: row.last_edited_at,
            ignored: row.ignored,
            schedule_locked: row.schedule_locked,
            notified: row.notified,
            async_notified_1: row.async_notified_1,
            async_notified_2: row.async_notified_2,
            async_notified_3: row.async_notified_3,
            discord_scheduled_event_id: row
                .discord_scheduled_event_id
                .map(|PgSnowflake(id)| PgSnowflake(id)),
            volunteer_request_sent: row.volunteer_request_sent,
            volunteer_request_message_id: row
                .volunteer_request_message_id
                .map(|PgSnowflake(id)| PgSnowflake(id)),
            racetime_goal_slug: row.racetime_goal_slug,
            scheduling_deadline: row.scheduling_deadline,
            restream_consent_required: row.restream_consent_required,
            custom_title: row.custom_title,
            custom_create_room: row.custom_create_room,
            custom_baseline: custom_settings.0,
            custom_match_id: custom_settings.1,
            companion_race_id: row.companion_race_id,
            id,
            source,
            entrants,
        })
    }

    pub(crate) async fn for_event(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        event: &event::Data<'_>,
    ) -> Result<Vec<Self>, Error> {
        let mut races = Self::all_for_event(transaction, http_client, event).await?;
        races.retain(|race| !race.ignored || race.is_ended());
        Ok(races)
    }

    pub(crate) async fn all_for_event(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        event: &event::Data<'_>,
    ) -> Result<Vec<Self>, Error> {
        let mut races = Vec::default();
        for id in sqlx::query_scalar!(
            r#"SELECT id AS "id: Id<Races>" FROM races WHERE series = $1 AND event = $2"#,
            event.series as _,
            &event.event
        )
        .fetch_all(&mut **transaction)
        .await?
        {
            races.push(Self::from_id(&mut *transaction, http_client, id).await?);
        }
        races.sort_unstable();
        Ok(races)
    }

    pub(crate) async fn for_homepage(
        transaction: &mut Transaction<'_, Postgres>,
        _http_client: &reqwest::Client,
        events: &[event::Data<'_>],
    ) -> Result<Vec<Self>, Error> {
        if events.is_empty() {
            return Ok(Vec::default());
        }
        let series = events
            .iter()
            .map(|event| event.series.to_string())
            .collect::<Vec<_>>();
        let event_slugs = events
            .iter()
            .map(|event| event.event.to_string())
            .collect::<Vec<_>>();
        let rows = sqlx::query!(r#"SELECT
                id AS "id: Id<Races>",
                team1 AS "team1: Id<Teams>",
                team2 AS "team2: Id<Teams>",
                team3 AS "team3: Id<Teams>"
            FROM races
            WHERE (series, event) IN (
                SELECT selected_series::varchar, selected_event::varchar
                FROM UNNEST($1::text[], $2::text[]) AS selected(selected_series, selected_event)
            )
            AND NOT ignored
            AND (
                (start IS NULL AND async_start1 IS NULL AND async_start2 IS NULL AND async_start3 IS NULL)
                OR (start IS NOT NULL AND async_start1 IS NULL AND async_start2 IS NULL AND async_start3 IS NULL AND end_time IS NULL)
                OR (start IS NULL AND async_start1 IS NOT NULL AND async_start2 IS NOT NULL AND (async_end1 IS NULL OR async_end2 IS NULL))
            )"#, &series, &event_slugs)
            .fetch_all(&mut **transaction)
            .await?;
        let mut team_ids = rows
            .iter()
            .flat_map(|row| [row.team1, row.team2, row.team3])
            .flatten()
            .map(i64::from)
            .collect::<Vec<_>>();
        team_ids.sort_unstable();
        team_ids.dedup();
        let mut team_cache = Team::from_ids(&mut *transaction, &team_ids)
            .await?
            .into_iter()
            .map(|team| (team.id, team))
            .collect::<HashMap<_, _>>();
        let mut races = Vec::with_capacity(rows.len());
        for row in rows {
            races.push(
                Self::from_id_with_team_cache(&mut *transaction, row.id, &mut team_cache).await?,
            );
        }
        races.retain(|race| {
            !race.ignored
                && match race.schedule {
                    RaceSchedule::Unscheduled => true,
                    RaceSchedule::Live { end, .. } => end.is_none(),
                    RaceSchedule::Async {
                        start1,
                        start2,
                        end1,
                        end2,
                        ..
                    } => start1.is_some() && start2.is_some() && (end1.is_none() || end2.is_none()),
                }
        });
        races.sort_unstable();
        Ok(races)
    }

    pub(crate) async fn for_scheduling_channel(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        channel_id: ChannelId,
        game: Option<i16>,
        include_started: bool,
    ) -> Result<Vec<Self>, Error> {
        let mut races = Vec::default();
        let rows = match (game, include_started) {
            (None, false) => sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND scheduling_thread = $1 AND (start IS NULL OR start > NOW()) AND end_time IS NULL"#, PgSnowflake(channel_id) as _).fetch_all(&mut **transaction).await?,
            (None, true) => sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND scheduling_thread = $1"#, PgSnowflake(channel_id) as _).fetch_all(&mut **transaction).await?,
            (Some(game), false) => sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND scheduling_thread = $1 AND game = $2 AND (start IS NULL OR start > NOW()) AND end_time IS NULL"#, PgSnowflake(channel_id) as _, game).fetch_all(&mut **transaction).await?,
            (Some(game), true) => sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND scheduling_thread = $1 AND game = $2"#, PgSnowflake(channel_id) as _, game).fetch_all(&mut **transaction).await?,
        };
        for id in rows {
            races.push(Self::from_id(&mut *transaction, http_client, id).await?);
        }
        races.retain(|race| !race.ignored);
        races.sort_unstable();
        Ok(races)
    }

    pub(crate) async fn game_count(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<i16, Error> {
        if let Some(match_id) = self.custom_match_id {
            return Ok(sqlx::query_scalar("SELECT COALESCE(MAX(game), 1)::smallint FROM races WHERE NOT ignored AND series = $1 AND event = $2 AND resolved_settings->>'custom_match_id' = $3")
                .bind(self.series.slug()).bind(&self.event).bind(match_id.to_string())
                .fetch_one(&mut **transaction).await?);
        }
        if self.is_custom() {
            return Ok(1);
        }
        let (
            [team1, team2, team3],
            [p1, p2, p3],
            [p1_discord, p2_discord],
            [p1_racetime, p2_racetime],
            [p1_twitch, p2_twitch],
            [total, finished],
        ) = self.entrants.to_db();
        Ok(sqlx::query_scalar!(
            r#"SELECT game AS "game!" FROM races WHERE
            NOT ignored
            AND custom_title IS NULL
            AND series = $1
            AND event = $2
            AND phase IS NOT DISTINCT FROM $3
            AND round IS NOT DISTINCT FROM $4
            AND game IS NOT NULL
            AND team1 IS NOT DISTINCT FROM $5
            AND team2 IS NOT DISTINCT FROM $6
            AND team3 IS NOT DISTINCT FROM $7
            AND p1 IS NOT DISTINCT FROM $8
            AND p2 IS NOT DISTINCT FROM $9
            AND p3 IS NOT DISTINCT FROM $10
            AND p1_discord IS NOT DISTINCT FROM $11
            AND p2_discord IS NOT DISTINCT FROM $12
            AND p1_racetime IS NOT DISTINCT FROM $13
            AND p2_racetime IS NOT DISTINCT FROM $14
            AND p1_twitch IS NOT DISTINCT FROM $15
            AND p2_twitch IS NOT DISTINCT FROM $16
            AND total IS NOT DISTINCT FROM $17
            AND finished IS NOT DISTINCT FROM $18
            ORDER BY game DESC LIMIT 1
        "#,
            self.series as _,
            self.event,
            self.phase,
            self.round,
            team1 as _,
            team2 as _,
            team3 as _,
            p1,
            p2,
            p3,
            p1_discord.map(PgSnowflake) as _,
            p2_discord.map(PgSnowflake) as _,
            p1_racetime,
            p2_racetime,
            p1_twitch,
            p2_twitch,
            total.map(|total| total as i32),
            finished.map(|finished| finished as i32),
        )
        .fetch_optional(&mut **transaction)
        .await?
        .unwrap_or(1))
    }

    pub(crate) async fn next_game(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
    ) -> Result<Option<Self>, Error> {
        if self.is_custom() {
            let (Some(match_id), Some(game)) = (self.custom_match_id, self.game) else {
                return Ok(None);
            };
            let id: Option<i64> = sqlx::query_scalar("SELECT id FROM races WHERE NOT ignored AND series = $1 AND event = $2 AND resolved_settings->>'custom_match_id' = $3 AND game = $4")
                .bind(self.series.slug()).bind(&self.event).bind(match_id.to_string()).bind(game + 1)
                .fetch_optional(&mut **transaction).await?;
            return match id {
                Some(id) => Ok(Some(Self::from_id(transaction, http_client, id.into()).await?)),
                None => Ok(None),
            };
        }
        Ok(if_chain! {
            if let Some(game) = self.game;
            let ([team1, team2, team3], [p1, p2, p3], [p1_discord, p2_discord], [p1_racetime, p2_racetime], [p1_twitch, p2_twitch], [total, finished]) = self.entrants.to_db();
            if let Some(id) = sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE
                NOT ignored
                AND custom_title IS NULL
                AND series = $1
                AND event = $2
                AND phase IS NOT DISTINCT FROM $3
                AND round IS NOT DISTINCT FROM $4
                AND game = $5
                AND team1 IS NOT DISTINCT FROM $6
                AND team2 IS NOT DISTINCT FROM $7
                AND team3 IS NOT DISTINCT FROM $8
                AND p1 IS NOT DISTINCT FROM $9
                AND p2 IS NOT DISTINCT FROM $10
                AND p3 IS NOT DISTINCT FROM $11
                AND p1_discord IS NOT DISTINCT FROM $12
                AND p2_discord IS NOT DISTINCT FROM $13
                AND p1_racetime IS NOT DISTINCT FROM $14
                AND p2_racetime IS NOT DISTINCT FROM $15
                AND p1_twitch IS NOT DISTINCT FROM $16
                AND p2_twitch IS NOT DISTINCT FROM $17
                AND total IS NOT DISTINCT FROM $18
                AND finished IS NOT DISTINCT FROM $19
            "#,
                self.series as _,
                self.event,
                self.phase,
                self.round,
                game + 1,
                team1 as _,
                team2 as _,
                team3 as _,
                p1,
                p2,
                p3,
                p1_discord.map(PgSnowflake) as _,
                p2_discord.map(PgSnowflake) as _,
                p1_racetime,
                p2_racetime,
                p1_twitch,
                p2_twitch,
                total.map(|total| total as i32),
                finished.map(|finished| finished as i32),
            ).fetch_optional(&mut **transaction).await?;
            then {
                Some(Self::from_id(&mut *transaction, http_client, id).await?)
            } else {
                None
            }
        })
    }

    pub(crate) async fn copy_draft_to_remaining_games(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        draft: &Draft,
    ) -> Result<(), Error> {
        if let Some(match_id) = self.custom_match_id {
            sqlx::query("UPDATE races SET draft_state = $1 WHERE NOT ignored AND series = $2 AND event = $3 AND resolved_settings->>'custom_match_id' = $4")
                .bind(Json(draft)).bind(self.series.slug()).bind(&self.event).bind(match_id.to_string())
                .execute(&mut **transaction).await?;
            return Ok(());
        }
        if self.is_custom() {
            return Ok(());
        }
        if let Some(game) = self.game {
            let (
                [team1, team2, team3],
                [p1, p2, p3],
                [p1_discord, p2_discord],
                [p1_racetime, p2_racetime],
                [p1_twitch, p2_twitch],
                [total, finished],
            ) = self.entrants.to_db();
            sqlx::query!(
                r#"UPDATE races SET draft_state = $1 WHERE
                NOT ignored
                AND custom_title IS NULL
                AND series = $2
                AND event = $3
                AND phase IS NOT DISTINCT FROM $4
                AND round IS NOT DISTINCT FROM $5
                AND game > $6
                AND team1 IS NOT DISTINCT FROM $7
                AND team2 IS NOT DISTINCT FROM $8
                AND team3 IS NOT DISTINCT FROM $9
                AND p1 IS NOT DISTINCT FROM $10
                AND p2 IS NOT DISTINCT FROM $11
                AND p3 IS NOT DISTINCT FROM $12
                AND p1_discord IS NOT DISTINCT FROM $13
                AND p2_discord IS NOT DISTINCT FROM $14
                AND p1_racetime IS NOT DISTINCT FROM $15
                AND p2_racetime IS NOT DISTINCT FROM $16
                AND p1_twitch IS NOT DISTINCT FROM $17
                AND p2_twitch IS NOT DISTINCT FROM $18
                AND total IS NOT DISTINCT FROM $19
                AND finished IS NOT DISTINCT FROM $20
            "#,
                Json(draft) as _,
                self.series as _,
                self.event,
                self.phase,
                self.round,
                game,
                team1 as _,
                team2 as _,
                team3 as _,
                p1,
                p2,
                p3,
                p1_discord.map(PgSnowflake) as _,
                p2_discord.map(PgSnowflake) as _,
                p1_racetime,
                p2_racetime,
                p1_twitch,
                p2_twitch,
                total.map(|total| total as i32),
                finished.map(|finished| finished as i32),
            )
            .execute(&mut **transaction)
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn ignore_remaining_games(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<Vec<Id<Races>>, Error> {
        if self.is_custom() {
            let (Some(match_id), Some(game)) = (self.custom_match_id, self.game) else {
                return Ok(Vec::new());
            };
            let ids: Vec<i64> = sqlx::query_scalar("UPDATE races SET ignored = true WHERE NOT ignored AND series = $1 AND event = $2 AND resolved_settings->>'custom_match_id' = $3 AND game > $4 RETURNING id")
                .bind(self.series.slug()).bind(&self.event).bind(match_id.to_string()).bind(game)
                .fetch_all(&mut **transaction).await?;
            return Ok(ids.into_iter().map(Id::from).collect());
        }
        if let Some(game) = self.game {
            let (
                [team1, team2, team3],
                [p1, p2, p3],
                [p1_discord, p2_discord],
                [p1_racetime, p2_racetime],
                [p1_twitch, p2_twitch],
                [total, finished],
            ) = self.entrants.to_db();
            let ids = sqlx::query_scalar!(
                r#"UPDATE races SET ignored = true WHERE
                NOT ignored
                AND custom_title IS NULL
                AND series = $1
                AND event = $2
                AND phase IS NOT DISTINCT FROM $3
                AND round IS NOT DISTINCT FROM $4
                AND game > $5
                AND team1 IS NOT DISTINCT FROM $6
                AND team2 IS NOT DISTINCT FROM $7
                AND team3 IS NOT DISTINCT FROM $8
                AND p1 IS NOT DISTINCT FROM $9
                AND p2 IS NOT DISTINCT FROM $10
                AND p3 IS NOT DISTINCT FROM $11
                AND p1_discord IS NOT DISTINCT FROM $12
                AND p2_discord IS NOT DISTINCT FROM $13
                AND p1_racetime IS NOT DISTINCT FROM $14
                AND p2_racetime IS NOT DISTINCT FROM $15
                AND p1_twitch IS NOT DISTINCT FROM $16
                AND p2_twitch IS NOT DISTINCT FROM $17
                AND total IS NOT DISTINCT FROM $18
                AND finished IS NOT DISTINCT FROM $19
                RETURNING id AS "id: Id<Races>"
            "#,
                self.series as _,
                self.event,
                self.phase,
                self.round,
                game,
                team1 as _,
                team2 as _,
                team3 as _,
                p1,
                p2,
                p3,
                p1_discord.map(PgSnowflake) as _,
                p2_discord.map(PgSnowflake) as _,
                p1_racetime,
                p2_racetime,
                p1_twitch,
                p2_twitch,
                total.map(|total| total as i32),
                finished.map(|finished| finished as i32),
            )
            .fetch_all(&mut **transaction)
            .await?;
            Ok(ids)
        } else {
            Ok(vec![])
        }
    }

    pub(crate) async fn event(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<event::Data<'static>, event::DataError> {
        event::Data::new(transaction, self.series, self.event.clone())
            .await?
            .ok_or(event::DataError::Missing)
    }

    pub(crate) fn startgg_set_url(&self) -> Result<Option<Url>, url::ParseError> {
        Ok(
            if let Source::StartGG {
                ref event,
                set: startgg::ID(ref set),
                ..
            } = self.source
            {
                Some(format!("https://start.gg/{event}/set/{set}").parse()?)
            } else {
                None
            },
        )
    }

    pub(crate) fn cal_events(&self) -> impl Iterator<Item = Event> + Send + use<> {
        match self.schedule {
            RaceSchedule::Unscheduled => {
                Box::new(iter::empty()) as Box<dyn Iterator<Item = Event> + Send>
            }
            RaceSchedule::Live { .. } => Box::new(iter::once(Event {
                race: self.clone(),
                kind: EventKind::Normal,
            })),
            RaceSchedule::Async { .. } => {
                if let Entrants::Three(_) = self.entrants {
                    Box::new(
                        [
                            Event {
                                race: self.clone(),
                                kind: EventKind::Async1,
                            },
                            Event {
                                race: self.clone(),
                                kind: EventKind::Async2,
                            },
                            Event {
                                race: self.clone(),
                                kind: EventKind::Async3,
                            },
                        ]
                        .into_iter(),
                    ) as Box<dyn Iterator<Item = Event> + Send>
                } else {
                    Box::new(
                        [
                            Event {
                                race: self.clone(),
                                kind: EventKind::Async1,
                            },
                            Event {
                                race: self.clone(),
                                kind: EventKind::Async2,
                            },
                        ]
                        .into_iter(),
                    )
                }
            }
        }
    }

    /// Async seeds are public only after every entrant has finished or received the seed.
    pub(crate) async fn show_seed(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> sqlx::Result<bool> {
        if matches!(self.schedule, RaceSchedule::Async { .. }) {
            let part_count = match self.entrants {
                Entrants::Two(_) => 2,
                Entrants::Three(_) => 3,
                _ => return Ok(false),
            };
            if self.schedule.async_seed_is_public(part_count, [false; 3]) {
                return Ok(true);
            }
            // These flags are set only after seed delivery succeeds, never just on scheduling.
            let received: Option<(bool, bool, bool)> = sqlx::query_as(
                "SELECT async_seed1, async_seed2, async_seed3 FROM races WHERE id = $1",
            )
            .bind(self.id)
            .fetch_optional(&mut **transaction)
            .await?;
            return Ok(received.is_some_and(|(a, b, c)| {
                self.schedule.async_seed_is_public(part_count, [a, b, c])
            }));
        }
        Ok(match self.schedule {
            RaceSchedule::Live { start, end, .. } => {
                end.is_some() || start <= Utc::now() + TimeDelta::minutes(15)
            }
            RaceSchedule::Unscheduled | RaceSchedule::Async { .. } => false,
        })
    }

    pub(crate) fn is_ended(&self) -> bool {
        // Since the end time of a race isn't known in advance, we assume that if a race has an end time, that end time is in the past.
        self.schedule.end_time(&self.entrants).is_some()
    }

    pub(crate) fn rooms(&self) -> impl Iterator<Item = Url> + Send + use<> {
        // hide room of private async parts until public part finished
        //TODO show to the team that played the private async part
        let all_ended = self.cal_events().all(|event| event.end().is_some());
        self.cal_events()
            .filter(move |event| all_ended || !event.is_private_async_part())
            .filter_map(|event| event.room().cloned())
    }

    /// Returns an iterator over all entrants that are Mido's House teams, skipping any that aren't.
    pub(crate) fn teams(&self) -> impl Iterator<Item = &Team> + Send {
        match self.entrants {
            Entrants::Open | Entrants::Count { .. } | Entrants::Named(_) => {
                Box::new(iter::empty()) as Box<dyn Iterator<Item = &Team> + Send>
            }
            Entrants::Two([ref team1, ref team2]) => Box::new(
                [team1, team2]
                    .into_iter()
                    .filter_map(as_variant!(Entrant::MidosHouseTeam)),
            ),
            Entrants::Three([ref team1, ref team2, ref team3]) => Box::new(
                [team1, team2, team3]
                    .into_iter()
                    .filter_map(as_variant!(Entrant::MidosHouseTeam)),
            ),
            Entrants::Many(ref teams) => Box::new(teams.iter()),
        }
    }

    /// If all entrants are Mido's House teams, returns `Some` with an iterator over them.
    pub(crate) fn teams_opt(&self) -> Option<impl Iterator<Item = &Team> + Send> {
        match self.entrants {
            Entrants::Two(
                [
                    Entrant::MidosHouseTeam(ref team1),
                    Entrant::MidosHouseTeam(ref team2),
                ],
            ) => {
                Some(Box::new([team1, team2].into_iter()) as Box<dyn Iterator<Item = &Team> + Send>)
            }
            Entrants::Three(
                [
                    Entrant::MidosHouseTeam(ref team1),
                    Entrant::MidosHouseTeam(ref team2),
                    Entrant::MidosHouseTeam(ref team3),
                ],
            ) => Some(Box::new([team1, team2, team3].into_iter())),
            Entrants::Many(ref teams) => Some(Box::new(teams.iter())),
            Entrants::Open
            | Entrants::Count { .. }
            | Entrants::Named(_)
            | Entrants::Two(_)
            | Entrants::Three(_) => None,
        }
    }

    pub(crate) async fn multistream_url_prerace(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        event: &event::Data<'_>,
    ) -> Result<Option<Url>, Error> {
        async fn entrant_twitch_names<'a>(
            transaction: &mut Transaction<'_, Postgres>,
            http_client: &reqwest::Client,
            event: &event::Data<'_>,
            entrant: &'a Entrant,
        ) -> Result<Option<Vec<Cow<'a, str>>>, Error> {
            let mut channels = Vec::default();
            match entrant {
                Entrant::MidosHouseTeam(team) => {
                    for (member, role) in team.members_roles(&mut *transaction).await? {
                        if event.team_config.role_is_racing(role) {
                            if let Some(twitch_name) = member
                                .racetime_user_data(http_client)
                                .await?
                                .and_then(identity)
                                .and_then(|racetime_user_data| racetime_user_data.twitch_name)
                            {
                                channels.push(Cow::Owned(twitch_name));
                            } else {
                                return Ok(None);
                            }
                        }
                    }
                }
                Entrant::Discord {
                    twitch_username: Some(twitch_name),
                    ..
                }
                | Entrant::Named {
                    twitch_username: Some(twitch_name),
                    ..
                } => channels.push(Cow::Borrowed(&**twitch_name)),
                Entrant::Discord {
                    twitch_username: None,
                    racetime_id: Some(racetime_id),
                    ..
                }
                | Entrant::Named {
                    twitch_username: None,
                    racetime_id: Some(racetime_id),
                    ..
                } => {
                    let racetime_user_data =
                        racetime_bot::user_data(http_client, racetime_id).await?;
                    if let Some(twitch_name) = racetime_user_data
                        .and_then(|racetime_user_data| racetime_user_data.twitch_name)
                    {
                        channels.push(Cow::Owned(twitch_name));
                    } else {
                        return Ok(None);
                    }
                }
                Entrant::Discord {
                    twitch_username: None,
                    racetime_id: None,
                    id,
                } => if_chain! {
                    if let Some(user) = User::from_discord(&mut **transaction, *id).await?;
                    if let Some(Some(racetime_user_data)) = user.racetime_user_data(http_client).await?;
                    if let Some(twitch_name) = racetime_user_data.twitch_name;
                    then {
                        channels.push(Cow::Owned(twitch_name));
                    } else {
                        return Ok(None)
                    }
                },
                Entrant::Named {
                    twitch_username: None,
                    racetime_id: None,
                    ..
                } => return Ok(None),
            }
            Ok(Some(channels))
        }

        Ok(match self.entrants {
            Entrants::Open | Entrants::Count { .. } | Entrants::Named(_) | Entrants::Many(_) => {
                None
            }
            Entrants::Two(ref entrants) => {
                let mut channels = Vec::default();
                for entrant in entrants {
                    if let Some(twitch_names) =
                        entrant_twitch_names(&mut *transaction, http_client, event, entrant).await?
                    {
                        channels.extend(twitch_names);
                    } else {
                        return Ok(None);
                    }
                }
                let mut url = Url::parse("https://multistre.am/").unwrap();
                url.path_segments_mut()
                    .unwrap()
                    .extend(&channels)
                    .push(match channels.len() {
                        0 => return Ok(None),
                        2 => "layout4",
                        4 => "layout12",
                        6 => "layout18",
                        _ => unimplemented!(),
                    });
                Some(url)
            }
            Entrants::Three(ref entrants) => {
                let mut channels = Vec::default();
                for entrant in entrants {
                    if let Some(twitch_names) =
                        entrant_twitch_names(&mut *transaction, http_client, event, entrant).await?
                    {
                        channels.extend(twitch_names);
                    } else {
                        return Ok(None);
                    }
                }
                let mut url = Url::parse("https://multistre.am/").unwrap();
                url.path_segments_mut()
                    .unwrap()
                    .extend(&channels)
                    .push(match channels.len() {
                        0 => return Ok(None),
                        3 => "layout7",
                        6 => "layout17",
                        _ => unimplemented!(),
                    });
                Some(url)
            }
        })
    }

    pub(crate) async fn multistream_url(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        event: &event::Data<'_>,
    ) -> Result<Option<Url>, Error> {
        async fn entrant_twitch_names<'a>(
            transaction: &mut Transaction<'_, Postgres>,
            http_client: &reqwest::Client,
            event: &event::Data<'_>,
            entrant: &'a Entrant,
        ) -> Result<Option<Vec<Cow<'a, str>>>, Error> {
            let mut channels = Vec::default();
            match entrant {
                Entrant::MidosHouseTeam(team) => {
                    for (member, role) in team.members_roles(&mut *transaction).await? {
                        if event.team_config.role_is_racing(role) {
                            if let Some(twitch_name) = member
                                .racetime_user_data(http_client)
                                .await?
                                .and_then(identity)
                                .and_then(|racetime_user_data| racetime_user_data.twitch_name)
                            {
                                channels.push(Cow::Owned(twitch_name));
                            } else {
                                return Ok(None);
                            }
                        }
                    }
                }
                Entrant::Discord {
                    twitch_username: Some(twitch_name),
                    ..
                }
                | Entrant::Named {
                    twitch_username: Some(twitch_name),
                    ..
                } => channels.push(Cow::Borrowed(&**twitch_name)),
                Entrant::Discord {
                    twitch_username: None,
                    racetime_id: Some(racetime_id),
                    ..
                }
                | Entrant::Named {
                    twitch_username: None,
                    racetime_id: Some(racetime_id),
                    ..
                } => {
                    let racetime_user_data =
                        racetime_bot::user_data(http_client, racetime_id).await?;
                    if let Some(twitch_name) = racetime_user_data
                        .and_then(|racetime_user_data| racetime_user_data.twitch_name)
                    {
                        channels.push(Cow::Owned(twitch_name));
                    } else {
                        return Ok(None);
                    }
                }
                Entrant::Discord {
                    twitch_username: None,
                    racetime_id: None,
                    id,
                } => if_chain! {
                    if let Some(user) = User::from_discord(&mut **transaction, *id).await?;
                    if let Some(Some(racetime_user_data)) = user.racetime_user_data(http_client).await?;
                    if let Some(twitch_name) = racetime_user_data.twitch_name;
                    then {
                        channels.push(Cow::Owned(twitch_name));
                    } else {
                        return Ok(None)
                    }
                },
                Entrant::Named {
                    twitch_username: None,
                    racetime_id: None,
                    ..
                } => return Ok(None),
            }
            Ok(Some(channels))
        }

        Ok(
            if let RaceSchedule::Live { room: Some(_), .. } = self.schedule {
                match self.entrants {
                    Entrants::Open
                    | Entrants::Count { .. }
                    | Entrants::Named(_)
                    | Entrants::Many(_) => None,
                    Entrants::Two(ref entrants) => {
                        let mut channels = Vec::default();
                        for entrant in entrants {
                            if let Some(twitch_names) =
                                entrant_twitch_names(&mut *transaction, http_client, event, entrant)
                                    .await?
                            {
                                channels.extend(twitch_names);
                            } else {
                                return Ok(None);
                            }
                        }
                        let mut url = Url::parse("https://multistre.am/").unwrap();
                        url.path_segments_mut().unwrap().extend(&channels).push(
                            match channels.len() {
                                0 => return Ok(None),
                                2 => "layout4",
                                4 => "layout12",
                                6 => "layout18",
                                _ => unimplemented!(),
                            },
                        );
                        Some(url)
                    }
                    Entrants::Three(ref entrants) => {
                        let mut channels = Vec::default();
                        for entrant in entrants {
                            if let Some(twitch_names) =
                                entrant_twitch_names(&mut *transaction, http_client, event, entrant)
                                    .await?
                            {
                                channels.extend(twitch_names);
                            } else {
                                return Ok(None);
                            }
                        }
                        let mut url = Url::parse("https://multistre.am/").unwrap();
                        url.path_segments_mut().unwrap().extend(&channels).push(
                            match channels.len() {
                                0 => return Ok(None),
                                3 => "layout7",
                                6 => "layout17",
                                _ => unimplemented!(),
                            },
                        );
                        Some(url)
                    }
                }
            } else {
                None
            },
        )
    }

    pub(crate) fn has_any_room(&self) -> bool {
        match &self.schedule {
            RaceSchedule::Unscheduled => false,
            RaceSchedule::Live { room, .. } => room.is_some(),
            RaceSchedule::Async {
                room1,
                room2,
                room3,
                ..
            } => room1.is_some() || room2.is_some() || room3.is_some(),
        }
    }

    pub(crate) fn has_room_for(&self, team: &Team) -> bool {
        match &self.schedule {
            RaceSchedule::Unscheduled => false,
            RaceSchedule::Live { room, .. } => room.is_some(),
            RaceSchedule::Async {
                room1,
                room2,
                room3,
                ..
            } => match &self.entrants {
                Entrants::Open | Entrants::Count { .. } | Entrants::Named(_) => {
                    panic!("asynced race not with Entrants::Two or Entrants::Three")
                }
                Entrants::Two([team1, team2]) => {
                    if let Entrant::MidosHouseTeam(team1) = team1 {
                        if team == team1 {
                            return room1.is_some();
                        }
                    }
                    if let Entrant::MidosHouseTeam(team2) = team2 {
                        if team == team2 {
                            return room2.is_some();
                        }
                    }
                    false
                }
                Entrants::Three([team1, team2, team3]) => {
                    if let Entrant::MidosHouseTeam(team1) = team1 {
                        if team == team1 {
                            return room1.is_some();
                        }
                    }
                    if let Entrant::MidosHouseTeam(team2) = team2 {
                        if team == team2 {
                            return room2.is_some();
                        }
                    }
                    if let Entrant::MidosHouseTeam(team3) = team3 {
                        if team == team3 {
                            return room3.is_some();
                        }
                    }
                    false
                }
                Entrants::Many(_) => panic!("custom match cannot be scheduled asynchronously"),
            },
        }
    }

    pub(crate) fn stream_delay(&self, event: &event::Data<'_>) -> Duration {
        match self.entrants {
            Entrants::Open | Entrants::Count { .. } => event.open_stream_delay,
            Entrants::Two(_) | Entrants::Three(_) | Entrants::Many(_) | Entrants::Named(_) => {
                event.invitational_stream_delay
            }
        }
    }

    pub(crate) async fn single_settings(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<Option<seed::Settings>, Error> {
        let event = self.event(transaction).await?;
        Ok(if let Some(settings) = event.single_settings {
            Some(settings)
        } else if let Some(draft) = &self.draft {
            let Some(draft_kind) = event.draft_kind() else {
                return Ok(None);
            };
            match draft
                .next_step(&draft_kind, None, &mut draft::MessageContext::None)
                .await?
                .kind
            {
                draft::StepKind::Done(settings) => Some(settings),
                draft::StepKind::DoneRsl { .. } => None, //TODO
                draft::StepKind::GoFirst
                | draft::StepKind::Ban { .. }
                | draft::StepKind::Pick { .. }
                | draft::StepKind::BooleanChoice { .. }
                | draft::StepKind::PickPreset { .. } => None,
            }
        } else {
            None
        })
    }

    pub(crate) async fn save(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> sqlx::Result<()> {
        let event = self.event(transaction).await.map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let delay_choice = stream_delay::StreamDelayChoice::scheduled_for_event(&event);
        if delay_choice.is_some() {
            stream_delay::lock_event(transaction, self.series, &self.event).await?;
        }
        let (
            challonge_match,
            league_id,
            sheet_timestamp,
            startgg_event,
            startgg_set,
            speedgaming_id,
        ) = match self.source {
            Source::Manual => (None, None, None, None, None, None),
            Source::Challonge { ref id } => (Some(id), None, None, None, None, None),
            Source::League { id } => (None, Some(id), None, None, None, None),
            Source::Sheet { timestamp } => (None, None, Some(timestamp), None, None, None),
            Source::StartGG { ref event, ref set } => {
                (None, None, None, Some(event), Some(set), None)
            }
            Source::SpeedGaming { id } => (None, None, None, None, None, Some(id)),
        };
        let (
            [team1, team2, team3],
            [p1, p2, p3],
            [p1_discord, p2_discord],
            [p1_racetime, p2_racetime],
            [p1_twitch, p2_twitch],
            [total, finished],
        ) = self.entrants.to_db();
        let (
            start,
            [async_start1, async_start2, async_start3],
            end,
            [async_end1, async_end2, async_end3],
            room,
            [async_room1, async_room2, async_room3],
        ) = match self.schedule {
            RaceSchedule::Unscheduled => (None, [None; 3], None, [None; 3], None, [None; 3]),
            RaceSchedule::Live {
                start,
                end,
                ref room,
            } => (
                Some(start),
                [None; 3],
                end,
                [None; 3],
                room.as_ref(),
                [None; 3],
            ),
            RaceSchedule::Async {
                start1,
                start2,
                start3,
                end1,
                end2,
                end3,
                ref room1,
                ref room2,
                ref room3,
            } => (
                None,
                [start1, start2, start3],
                None,
                [end1, end2, end3],
                None,
                [room1.as_ref(), room2.as_ref(), room3.as_ref()],
            ),
        };
        // Preserve the race-level result timestamp when saving an async schedule.
        // Individual async completion times do not replace a confirmed race result.
        let seed_data = self.seed.to_seed_data();
        sqlx::query!("
            INSERT INTO races              (startgg_set, start, series, event, async_start2, async_start1, room, scheduling_thread, async_room1, async_room2, draft_state, async_end1, async_end2, end_time, team1, team2, hash1, hash2, hash3, hash4, hash5, game, id,  p1,  p2,  last_edited_by, last_edited_at, video_url, phase, round, ignored, p3,  startgg_event, total, finished, video_url_fr, restreamer, restreamer_fr, video_url_pt, restreamer_pt, p1_twitch, p2_twitch, p1_discord, p2_discord, schedule_locked, team3, schedule_updated_at, video_url_de, restreamer_de, sheet_timestamp, league_id, p1_racetime, p2_racetime, async_start3, async_room3, async_end3, challonge_match, seed_password, speedgaming_id, notified, fpa_invoked, breaks_used, async_notified_1, async_notified_2, async_notified_3, discord_scheduled_event_id, seed_data,   scheduling_deadline)
            VALUES                         ($1,          $2,    $3,     $4,    $5,           $6,           $7,   $8,                $9,          $10,         $11,         $12,        $13,        $14,      $15,   $16,   $17,   $18,   $19,   $20,   $21,   $22,  $23, $24, $25, $26,            $27,            $28,       $29,   $30,   $31,     $32, $33,           $34,   $35,      $36,          $37,        $38,           $39,          $40,           $41,       $42,       $43,        $44,        $45,             $46,   $47,                 $48,          $49,           $50,             $51,       $52,         $53,         $54,          $55,         $56,        $57,             $58,           $59,            $60,      $61,         $62,          $63,        $64,        $65,                       $66,       $67,         $68)
            ON CONFLICT (id) DO UPDATE SET (startgg_set, start, series, event, async_start2, async_start1, room, scheduling_thread, async_room1, async_room2, draft_state, async_end1, async_end2, end_time, team1, team2, hash1, hash2, hash3, hash4, hash5, game, id,  p1,  p2,  last_edited_by, last_edited_at, video_url, phase, round, ignored, p3,  startgg_event, total, finished, video_url_fr, restreamer, restreamer_fr, video_url_pt, restreamer_pt, p1_twitch, p2_twitch, p1_discord, p2_discord, schedule_locked, team3, schedule_updated_at, video_url_de, restreamer_de, sheet_timestamp, league_id, p1_racetime, p2_racetime, async_start3, async_room3, async_end3, challonge_match, seed_password, speedgaming_id, notified, fpa_invoked, breaks_used, async_notified_1, async_notified_2, async_notified_3, discord_scheduled_event_id, seed_data,   scheduling_deadline)
            =                              ($1,          $2,    $3,     $4,    $5,           $6,           $7,   $8,                $9,          $10,         $11,         $12,        $13,        CASE WHEN $2 IS NULL AND ($5 IS NOT NULL OR $6 IS NOT NULL OR $54 IS NOT NULL) THEN COALESCE($14, races.end_time) ELSE $14 END, $15,   $16,   $17,   $18,   $19,   $20,   $21,   $22,  $23, $24, $25, $26,            $27,            $28,       $29,   $30,   $31,     $32, $33,           $34,   $35,      $36,          $37,        $38,           $39,          $40,           $41,       $42,       $43,        $44,        $45,             $46,   $47,                 $48,          $49,           $50,             $51,       $52,         $53,         $54,          $55,         $56,        $57,             $58,           $59,            $60,      $61,         $62,          $63,        $64,        $65,                       $66,       $67,         $68)
        ",
            startgg_set as _,
            start,
            self.series as _,
            self.event,
            async_start2,
            async_start1,
            room.map(|url| url.to_string()),
            self.scheduling_thread.map(PgSnowflake) as _,
            async_room1.map(|url| url.to_string()),
            async_room2.map(|url| url.to_string()),
            self.draft.as_ref().map(Json) as _,
            async_end1,
            async_end2,
            end,
            team1 as _,
            team2 as _,
            self.seed.file_hash.as_ref().map(|[hash1, _, _, _, _]| hash1),
            self.seed.file_hash.as_ref().map(|[_, hash2, _, _, _]| hash2),
            self.seed.file_hash.as_ref().map(|[_, _, hash3, _, _]| hash3),
            self.seed.file_hash.as_ref().map(|[_, _, _, hash4, _]| hash4),
            self.seed.file_hash.as_ref().map(|[_, _, _, _, hash5]| hash5),
            self.game,
            self.id as _,
            p1,
            p2,
            self.last_edited_by as _,
            self.last_edited_at,
            self.video_urls.get(&English).map(|url| url.to_string()),
            self.phase,
            self.round,
            self.ignored,
            p3,
            startgg_event,
            total.map(|total| total as i32),
            finished.map(|finished| finished as i32),
            self.video_urls.get(&French).map(|url| url.to_string()),
            self.restreamers.get(&English),
            self.restreamers.get(&French),
            self.video_urls.get(&Portuguese).map(|url| url.to_string()),
            self.restreamers.get(&Portuguese),
            p1_twitch,
            p2_twitch,
            p1_discord.map(PgSnowflake) as _,
            p2_discord.map(PgSnowflake) as _,
            self.schedule_locked,
            team3 as _,
            self.schedule_updated_at,
            self.video_urls.get(&German).map(|url| url.to_string()),
            self.restreamers.get(&German),
            sheet_timestamp,
            league_id,
            p1_racetime,
            p2_racetime,
            async_start3,
            async_room3.map(|url| url.to_string()),
            async_end3,
            challonge_match,
            self.seed.password.map(|password| password.into_iter().map(char::from).collect::<String>()),
            speedgaming_id,
            self.notified,
            self.fpa_invoked,
            self.breaks_used,
            self.async_notified_1,
            self.async_notified_2,
            self.async_notified_3,
            self.discord_scheduled_event_id as _,
            seed_data.map(Json) as _,
            self.scheduling_deadline
        ).execute(&mut **transaction).await?;
        sqlx::query("UPDATE races SET is_qualifier = $1, qualifier_number = $2 WHERE id = $3")
            .bind(self.is_qualifier)
            .bind(self.qualifier_number)
            .bind(i64::from(self.id))
            .execute(&mut **transaction)
            .await?;
        sqlx::query("UPDATE races SET custom_title = $1, custom_create_room = $2, companion_race_id = $3, resolved_settings = CASE WHEN $5::jsonb = '{}'::jsonb THEN resolved_settings - 'custom_baseline' - 'custom_match_id' ELSE (COALESCE(resolved_settings, '{}'::jsonb) - 'custom_baseline' - 'custom_match_id') || $5::jsonb END WHERE id = $4")
            .bind(self.custom_title.as_deref())
            .bind(self.custom_create_room)
            .bind(self.companion_race_id.map(i64::from))
            .bind(i64::from(self.id))
            .bind(serde_json::Value::Object([
                self.custom_baseline.as_ref().map(|key| ("custom_baseline".into(), json!(key))),
                self.custom_match_id.map(|id| ("custom_match_id".into(), json!(id))),
            ].into_iter().flatten().collect()))
            .execute(&mut **transaction)
            .await?;
        if let Entrants::Many(ref teams) = self.entrants {
            for (index, team) in teams.iter().enumerate() {
                sqlx::query("INSERT INTO race_entrants (race, team, position) VALUES ($1, $2, $3) ON CONFLICT (race, position) DO UPDATE SET team = EXCLUDED.team")
                    .bind(i64::from(self.id))
                    .bind(i64::from(team.id))
                    .bind(i16::try_from(index + 1).expect("too many race entrants"))
                    .execute(&mut **transaction)
                    .await?;
            }
            sqlx::query("DELETE FROM race_entrants WHERE race = $1 AND position > $2")
                .bind(i64::from(self.id))
                .bind(i16::try_from(teams.len()).expect("too many race entrants"))
                .execute(&mut **transaction)
                .await?;
        } else {
            sqlx::query("DELETE FROM race_entrants WHERE race = $1")
                .bind(i64::from(self.id))
                .execute(&mut **transaction)
                .await?;
        }
        if let Some(choice) = delay_choice {
            stream_delay::synchronize(transaction, &event, choice).await?;
        }
        // Resolve creation-time choices for every insertion path, including imported and
        // additional games. Existing snapshots are validated and never overwritten.
        if let Some(config) = event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config) {
            racetime_bot::choice_resolution::ensure(transaction, self, config, racetime_bot::choice_resolution::Timing::RaceCreation).await?;
        }
        Ok(())
    }

    pub(crate) async fn notification_description(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> sqlx::Result<String> {
        if let Some(custom_title) = self.custom_game_title() {
            return Ok(custom_title);
        }
        if self.is_qualifier || self.phase.as_deref() == Some("Seeding") {
            return Ok(match (&self.round, &self.phase) {
                (Some(round), _) => round.clone(),
                (None, Some(phase)) => phase.clone(),
                (None, None) => "Qualifier".to_string(),
            });
        }
        Ok(match &self.entrants {
            Entrants::Two([team1, team2]) => format!(
                "{} vs {}",
                match team1 {
                    Entrant::MidosHouseTeam(team) => team
                        .name(&mut *transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into())
                        .into_owned(),
                    Entrant::Named { name, .. } => name.clone(),
                    Entrant::Discord { .. } => "Discord User".to_string(),
                },
                match team2 {
                    Entrant::MidosHouseTeam(team) => team
                        .name(&mut *transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into())
                        .into_owned(),
                    Entrant::Named { name, .. } => name.clone(),
                    Entrant::Discord { .. } => "Discord User".to_string(),
                }
            ),
            Entrants::Three([team1, team2, team3]) => format!(
                "{} vs {} vs {}",
                match team1 {
                    Entrant::MidosHouseTeam(team) => team
                        .name(&mut *transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into())
                        .into_owned(),
                    Entrant::Named { name, .. } => name.clone(),
                    Entrant::Discord { .. } => "Discord User".to_string(),
                },
                match team2 {
                    Entrant::MidosHouseTeam(team) => team
                        .name(&mut *transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into())
                        .into_owned(),
                    Entrant::Named { name, .. } => name.clone(),
                    Entrant::Discord { .. } => "Discord User".to_string(),
                },
                match team3 {
                    Entrant::MidosHouseTeam(team) => team
                        .name(&mut *transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into())
                        .into_owned(),
                    Entrant::Named { name, .. } => name.clone(),
                    Entrant::Discord { .. } => "Discord User".to_string(),
                }
            ),
            _ => self
                .round
                .clone()
                .or_else(|| self.phase.clone())
                .unwrap_or_else(|| "Race".to_string()),
        })
    }
}

impl PartialEq for Race {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Equal
    }
}

impl Eq for Race {}

impl PartialOrd for Race {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Race {
    fn cmp(&self, other: &Self) -> Ordering {
        self.schedule
            .cmp(&self.entrants, &other.schedule, &other.entrants)
            .then_with(|| self.series.slug().cmp(other.series.slug()))
            .then_with(|| self.event.cmp(&other.event))
            .then_with(|| self.phase.cmp(&other.phase))
            .then_with(|| self.round.cmp(&other.round))
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.game.cmp(&other.game))
            .then_with(|| self.id.cmp(&other.id))
    }
}

#[derive(Clone)]
pub(crate) struct Event {
    pub(crate) race: Race,
    pub(crate) kind: EventKind,
}

impl Event {
    pub(crate) async fn from_room(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        room: Url,
    ) -> Result<Option<Self>, Error> {
        if let Some(id) = sqlx::query_scalar!(
            r#"SELECT id AS "id: Id<Races>" FROM races WHERE room = $1 AND start IS NOT NULL"#,
            room.to_string()
        )
        .fetch_optional(&mut **transaction)
        .await?
        {
            return Ok(Some(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Normal,
            }));
        }
        if let Some(id) = sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE async_room1 = $1 AND async_start1 IS NOT NULL"#, room.to_string()).fetch_optional(&mut **transaction).await? {
            return Ok(Some(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async1,
            }))
        }
        if let Some(id) = sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE async_room2 = $1 AND async_start2 IS NOT NULL"#, room.to_string()).fetch_optional(&mut **transaction).await? {
            return Ok(Some(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async2,
            }))
        }
        if let Some(id) = sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE async_room3 = $1 AND async_start3 IS NOT NULL"#, room.to_string()).fetch_optional(&mut **transaction).await? {
            return Ok(Some(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async3,
            }))
        }
        Ok(None)
    }

    pub(crate) async fn rooms_to_open(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
    ) -> Result<Vec<Self>, Error> {
        let mut candidates = Vec::new();
        // Both event lead times and weekly overrides are at most 60 minutes.
        for id in sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND room IS NULL AND start IS NOT NULL AND start > NOW() AND (custom_title IS NULL OR custom_create_room) AND NOT EXISTS (SELECT 1 FROM races r2 WHERE r2.companion_race_id = races.id) AND (start <= NOW() + TIME '01:00:00' OR (team1 IS NULL AND p1_discord IS NULL AND p1 IS NULL AND (series != 's' OR event != 'w') AND start <= NOW() + TIME '01:00:00'))"#).fetch_all(&mut **transaction).await? {
            candidates.push(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Normal,
            });
        }
        for id in sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND async_room1 IS NULL AND async_notified_1 IS NOT TRUE AND async_start1 IS NOT NULL AND async_start1 > NOW() AND async_start1 <= NOW() + TIME '01:00:00'"#).fetch_all(&mut **transaction).await? {
            candidates.push(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async1,
            });
        }
        for id in sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND async_room2 IS NULL AND async_notified_2 IS NOT TRUE AND async_start2 IS NOT NULL AND async_start2 > NOW() AND async_start2 <= NOW() + TIME '01:00:00'"#).fetch_all(&mut **transaction).await? {
            candidates.push(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async2,
            });
        }
        for id in sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE NOT ignored AND async_room3 IS NULL AND async_notified_3 IS NOT TRUE AND async_start3 IS NOT NULL AND async_start3 > NOW() AND async_start3 <= NOW() + TIME '01:00:00'"#).fetch_all(&mut **transaction).await? {
            candidates.push(Self {
                race: Race::from_id(&mut *transaction, http_client, id).await?,
                kind: EventKind::Async3,
            });
        }
        let mut events = Vec::new();
        for candidate in candidates {
            let event = candidate.race.event(&mut *transaction).await?;
            let lead_time = candidate
                .room_open_lead_time(&mut *transaction, &event)
                .await?;
            if candidate
                .start()
                .is_some_and(|start| room_opening_due(start, Utc::now(), lead_time))
            {
                events.push(candidate);
            }
        }
        Ok(events)
    }

    /// The same lead time applies to automatic opening, short-notice scheduling,
    /// and checks for overlapping racetime maintenance.
    pub(crate) async fn room_open_lead_time(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        event: &event::Data<'_>,
    ) -> Result<TimeDelta, sqlx::Error> {
        let weekly_minutes = if self.kind == EventKind::Normal && self.race.phase.is_none() {
            if let Some(round) = self.race.round.as_deref().and_then(|r| r.strip_suffix(" Weekly")) {
                WeeklySchedule::for_round(transaction, self.race.series, &self.race.event, round)
                    .await?
                    .map(|schedule| schedule.room_open_minutes_before)
            } else {
                None
            }
        } else {
            None
        };
        Ok(room_open_lead_time(
            self.kind,
            event.live_room_open_minutes_before,
            event.async_room_open_minutes_before,
            weekly_minutes,
        ))
    }

    pub(crate) fn active_teams(&self) -> impl Iterator<Item = &Team> + Send {
        match self.race.entrants {
            Entrants::Open | Entrants::Count { .. } | Entrants::Named(_) => {
                Box::new(iter::empty()) as Box<dyn Iterator<Item = &Team> + Send>
            }
            Entrants::Two([ref team1, ref team2]) => Box::new(
                [
                    matches!(self.kind, EventKind::Normal | EventKind::Async1).then_some(team1),
                    matches!(self.kind, EventKind::Normal | EventKind::Async2).then_some(team2),
                ]
                .into_iter()
                .filter_map(identity)
                .filter_map(as_variant!(Entrant::MidosHouseTeam)),
            ),
            Entrants::Three([ref team1, ref team2, ref team3]) => Box::new(
                [
                    matches!(self.kind, EventKind::Normal | EventKind::Async1).then_some(team1),
                    matches!(self.kind, EventKind::Normal | EventKind::Async2).then_some(team2),
                    matches!(self.kind, EventKind::Normal | EventKind::Async3).then_some(team3),
                ]
                .into_iter()
                .filter_map(identity)
                .filter_map(as_variant!(Entrant::MidosHouseTeam)),
            ),
            Entrants::Many(ref teams) => {
                if let EventKind::Normal = self.kind {
                    Box::new(teams.iter()) as Box<dyn Iterator<Item = &Team> + Send>
                } else {
                    Box::new(iter::empty())
                }
            }
        }
    }

    pub(crate) async fn racetime_users_to_invite(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        discord_ctx: &DiscordCtx,
        event: &event::Data<'_>,
    ) -> Result<Vec<Result<String, String>>, discord_bot::Error> {
        let mut buf = Vec::default();
        let entrants = match self.race.entrants {
            Entrants::Open | Entrants::Count { .. } | Entrants::Named(_) => Vec::new(),
            Entrants::Two([ref team1, ref team2]) => [
                matches!(self.kind, EventKind::Normal | EventKind::Async1).then_some(team1),
                matches!(self.kind, EventKind::Normal | EventKind::Async2).then_some(team2),
            ]
            .into_iter()
            .filter_map(identity)
            .cloned()
            .collect(),
            Entrants::Three([ref team1, ref team2, ref team3]) => [
                matches!(self.kind, EventKind::Normal | EventKind::Async1).then_some(team1),
                matches!(self.kind, EventKind::Normal | EventKind::Async2).then_some(team2),
                matches!(self.kind, EventKind::Normal | EventKind::Async3).then_some(team3),
            ]
            .into_iter()
            .filter_map(identity)
            .cloned()
            .collect(),
            Entrants::Many(ref teams) => {
                if let EventKind::Normal = self.kind {
                    teams.iter().cloned().map(Entrant::MidosHouseTeam).collect()
                } else {
                    Vec::new()
                }
            }
        };
        for entrant in &entrants {
            match entrant {
                Entrant::MidosHouseTeam(team) => {
                    for (member, role) in team.members_roles(&mut *transaction).await? {
                        if event.team_config.role_is_racing(role) {
                            buf.push(if let Some(member) = member.racetime {
                            Ok(member.id)
                        } else {
                            Err(format!(
                                "Warning: {member} could not be invited because {subj} {has_not} linked {poss} racetime.gg account to {poss} Hyrule Town Hall account. Please contact an organizer to invite {obj} manually for now.",
                                subj = member.subjective_pronoun(),
                                has_not = if member.subjective_pronoun_uses_plural_form() { "haven't" } else { "hasn't" },
                                poss = member.possessive_determiner(),
                                obj = member.objective_pronoun(),
                            ))
                        });
                        }
                    }
                }
                Entrant::Discord { racetime_id, .. } | Entrant::Named { racetime_id, .. } => {
                    assert!(matches!(event.team_config, TeamConfig::Solo));
                    buf.push(if let Some(racetime_id) = racetime_id {
                        Ok(racetime_id.clone())
                    } else {
                        Err(format!("Warning: {} could not be invited. Please contact an organizer to invite them manually.", entrant.name(&mut *transaction, discord_ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)"))))
                    });
                }
            }
        }
        Ok(buf)
    }

    pub(crate) fn room(&self) -> Option<&Url> {
        match self.race.schedule {
            RaceSchedule::Unscheduled => None,
            RaceSchedule::Live { ref room, .. } => room.as_ref(),
            RaceSchedule::Async {
                ref room1,
                ref room2,
                ref room3,
                ..
            } => match self.kind {
                EventKind::Normal => unreachable!(),
                EventKind::Async1 => room1.as_ref(),
                EventKind::Async2 => room2.as_ref(),
                EventKind::Async3 => room3.as_ref(),
            },
        }
    }

    pub(crate) fn start(&self) -> Option<DateTime<Utc>> {
        match self.race.schedule {
            RaceSchedule::Unscheduled => None,
            RaceSchedule::Live { start, .. } => Some(start),
            RaceSchedule::Async {
                start1,
                start2,
                start3,
                ..
            } => match self.kind {
                EventKind::Normal => unreachable!(),
                EventKind::Async1 => start1,
                EventKind::Async2 => start2,
                EventKind::Async3 => start3,
            },
        }
    }

    pub(crate) fn end(&self) -> Option<DateTime<Utc>> {
        match self.race.schedule {
            RaceSchedule::Unscheduled => None,
            RaceSchedule::Live { end, .. } => end,
            RaceSchedule::Async {
                end1, end2, end3, ..
            } => match self.kind {
                EventKind::Normal => unreachable!(),
                EventKind::Async1 => end1,
                EventKind::Async2 => end2,
                EventKind::Async3 => end3,
            },
        }
    }

    pub(crate) fn is_private_async_part(&self) -> bool {
        match self.race.schedule {
            RaceSchedule::Unscheduled | RaceSchedule::Live { .. } => false,
            RaceSchedule::Async {
                start1,
                start2,
                start3,
                ..
            } => match self.race.entrants {
                Entrants::Two(_) => match self.kind {
                    EventKind::Async1 => {
                        start1.is_some_and(|start1| start2.is_none_or(|start2| start1 <= start2))
                    }
                    EventKind::Async2 => {
                        start2.is_some_and(|start2| start1.is_none_or(|start1| start2 < start1))
                    }
                    EventKind::Normal | EventKind::Async3 => unreachable!(),
                },
                Entrants::Three(_) => match self.kind {
                    EventKind::Async1 => start1.is_some_and(|start1| {
                        start2.is_none_or(|start2| start1 <= start2)
                            || start3.is_none_or(|start3| start1 <= start3)
                    }),
                    EventKind::Async2 => start2.is_some_and(|start2| {
                        start1.is_none_or(|start1| start2 < start1)
                            || start3.is_none_or(|start3| start2 <= start3)
                    }),
                    EventKind::Async3 => start3.is_some_and(|start3| {
                        start1.is_none_or(|start1| start3 < start1)
                            || start2.is_none_or(|start2| start3 < start2)
                    }),
                    EventKind::Normal => unreachable!(),
                },
                Entrants::Open
                | Entrants::Count { .. }
                | Entrants::Named(_)
                | Entrants::Many(_) => false,
            },
        }
    }

    pub(crate) fn is_public_async_part(&self) -> bool {
        match self.race.schedule {
            RaceSchedule::Unscheduled | RaceSchedule::Live { .. } => false,
            RaceSchedule::Async { .. } => !self.is_private_async_part(),
        }
    }

    pub(crate) async fn should_create_room(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        event: &event::Data<'_>,
    ) -> Result<RaceHandleMode, event::DataError> {
        if self.race.is_custom() && !self.race.custom_create_room {
            return Ok(RaceHandleMode::None);
        }
        if self.race.companion_primary_id(transaction).await?.is_some() {
            return Ok(RaceHandleMode::None);
        }
        Ok(if event.racetime_goal_slug.is_some() {
            if_chain! {
                if event.is_live_event;
                if let Some(race_start) = self.start();
                if event.start(transaction).await?.is_some_and(|event_start| event_start <= race_start);
                then {
                    // don't create racetime.gg rooms for in-person races
                    RaceHandleMode::Notify
                } else {
                    if matches!(self.kind, EventKind::Normal) || event.team_config.is_racetime_team_format() {
                        RaceHandleMode::RaceTime
                    } else {
                        // racetime.gg doesn't support single-entrant races
                        RaceHandleMode::Discord
                    }
                }
            }
        } else {
            // the organizers of this event didn't request for Mido to handle official races, so we ignore this race even if it would otherwise not be handled on racetime.gg
            RaceHandleMode::None
        })
    }
}

pub(crate) enum RaceHandleMode {
    None,
    Notify,
    RaceTime,
    Discord,
}

#[derive(Debug, thiserror::Error, rocket_util::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    ChronoParse(#[from] chrono::format::ParseError),
    #[error(transparent)]
    Discord(#[from] discord_bot::Error),
    #[error(transparent)]
    Draft(#[from] draft::Error),
    #[error(transparent)]
    Event(#[from] event::DataError),
    #[error(transparent)]
    OotrLegacy(#[from] ootr_legacy::Error),
    #[error(transparent)]
    ParseInt(#[from] std::num::ParseIntError),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    SeedData(#[from] seed::ExtraDataError),
    #[error(transparent)]
    Challonge(#[from] challonge::client::Error),
    #[error(transparent)]
    Sheets(#[from] sheets::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    StartGG(#[from] startgg::Error),
    #[error(transparent)]
    TimeFromLocal(#[from] wheel::traits::TimeFromLocalError<DateTime<Tz>>),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("anonymized entrant in race without hidden entrants")]
    AnonymizedEntrant,
    #[error(
        "attempted to rewrite start.gg phase/round name with pool placeholder, but start.gg didn't report a pool name"
    )]
    PoolPlaceholder,
    #[error("no team with this ID")]
    UnknownTeam,
    #[error("start.gg team ID {0} is not associated with a Hyrule Town Hall team")]
    UnknownTeamStartGG(startgg::ID),
}

impl From<racetime::model::AnonymousError> for Error {
    fn from(racetime::model::AnonymousError: racetime::model::AnonymousError) -> Self {
        Self::AnonymizedEntrant
    }
}

impl<E: Into<Error>> From<E> for StatusOrError<Error> {
    fn from(e: E) -> Self {
        Self::Err(e.into())
    }
}

impl IsNetworkError for Error {
    fn is_network_error(&self) -> bool {
        match self {
            Self::Challonge(e) => e.is_network_error(),
            Self::ChronoParse(_) => false,
            Self::Discord(_) => false,
            Self::Draft(e) => e.is_network_error(),
            Self::Event(_) => false,
            Self::OotrLegacy(e) => e.is_network_error(),
            Self::ParseInt(_) => false,
            Self::Reqwest(e) => e.is_network_error(),
            Self::SeedData(e) => e.is_network_error(),
            Self::Sheets(e) => e.is_network_error(),
            Self::Sql(_) => false,
            Self::StartGG(e) => e.is_network_error(),
            Self::TimeFromLocal(_) => false,
            Self::Url(_) => false,
            Self::Wheel(e) => e.is_network_error(),
            Self::AnonymizedEntrant => false,
            Self::PoolPlaceholder => false,
            Self::UnknownTeam => false,
            Self::UnknownTeamStartGG(_) => false,
        }
    }
}

trait IntoIcsTzid {
    fn into_tzid(self) -> TzIDParam<'static>;
}

impl IntoIcsTzid for Utc {
    fn into_tzid(self) -> TzIDParam<'static> {
        TzIDParam::new("Etc/UTC")
    }
}

impl IntoIcsTzid for Tz {
    fn into_tzid(self) -> TzIDParam<'static> {
        TzIDParam::new(self.name())
    }
}

fn dtstamp(datetime: DateTime<Utc>) -> String {
    datetime.to_utc().format("%Y%m%dT%H%M%SZ").to_string()
}

fn dtstart<Z: TimeZone + IntoIcsTzid>(datetime: DateTime<Z>) -> DtStart<'static> {
    let mut dtstart = DtStart::new(datetime.naive_local().format("%Y%m%dT%H%M%S").to_string());
    dtstart.add(datetime.timezone().into_tzid());
    dtstart
}

fn dtend<Z: TimeZone + IntoIcsTzid>(datetime: DateTime<Z>) -> DtEnd<'static> {
    let mut dtend = DtEnd::new(datetime.naive_local().format("%Y%m%dT%H%M%S").to_string());
    dtend.add(datetime.timezone().into_tzid());
    dtend
}

async fn add_event_races(
    transaction: &mut Transaction<'_, Postgres>,
    discord_ctx: &DiscordCtx,
    http_client: &reqwest::Client,
    cal: &mut ICalendar<'_>,
    event: &event::Data<'_>,
    delay: bool,
) -> Result<(), Error> {
    let now = Utc::now();
    let mut latest_instantiated_weeklies: HashMap<Id<WeeklySchedules>, DateTime<Utc>> =
        HashMap::new();
    for race in Race::for_event(transaction, http_client, event)
        .await?
        .into_iter()
    {
        for race_event in race.cal_events() {
            if let Some(start) = race_event.start() {
                let mut cal_event = ics::Event::new(
                    format!(
                        "{}{}@midos.house",
                        race.id,
                        match race_event.kind {
                            EventKind::Normal => "",
                            EventKind::Async1 => "-1",
                            EventKind::Async2 => "-2",
                            EventKind::Async3 => "-3",
                        },
                    ),
                    dtstamp(now),
                );
                let summary_prefix =
                    if let Some(custom_title) = race.custom_title_with_event(&event.display_name) {
                        custom_title
                    } else {
                        match (&race.phase, &race.round) {
                            (Some(phase), Some(round)) => {
                                format!("{} {phase} {round}", event.short_name())
                            }
                            (Some(phase), None) => format!("{} {phase}", event.short_name()),
                            (None, Some(round)) => format!("{} {round}", event.short_name()),
                            (None, None) => event.display_name.clone(),
                        }
                    };
                let summary_prefix = match race.entrants {
                    Entrants::Open | Entrants::Count { .. } => summary_prefix,
                    Entrants::Named(ref entrants) => match race_event.kind {
                        EventKind::Normal => format!("{summary_prefix}: {entrants}"),
                        EventKind::Async1 | EventKind::Async2 | EventKind::Async3 => {
                            format!("{summary_prefix} (async): {entrants}")
                        }
                    },
                    Entrants::Two([ref team1, ref team2]) => match race_event.kind {
                        EventKind::Normal => format!(
                            "{summary_prefix}: {} vs {}",
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async1 => format!(
                            "{summary_prefix} (async): {} vs {}",
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async2 => format!(
                            "{summary_prefix} (async): {} vs {}",
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async3 => unreachable!(),
                    },
                    Entrants::Three([ref team1, ref team2, ref team3]) => match race_event.kind {
                        EventKind::Normal => format!(
                            "{summary_prefix}: {} vs {} vs {}",
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team3
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async1 => format!(
                            "{summary_prefix} (async): {} vs {} vs {}",
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team3
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async2 => format!(
                            "{summary_prefix} (async): {} vs {} vs {}",
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team3
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                        EventKind::Async3 => format!(
                            "{summary_prefix} (async): {} vs {} vs {}",
                            team3
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team1
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                            team2
                                .name(&mut *transaction, discord_ctx)
                                .await?
                                .unwrap_or(Cow::Borrowed("(unnamed)")),
                        ),
                    },
                    Entrants::Many(_) => summary_prefix,
                };
                cal_event.push(Summary::new(ics::escape_text(
                    if let Some(game) = race.game {
                        format!("{summary_prefix}, game {game}")
                    } else {
                        summary_prefix
                    },
                )));
                cal_event.push(dtstart(
                    start
                        + if delay {
                            race.stream_delay(event)
                        } else {
                            Duration::default()
                        },
                ));
                cal_event.push(dtend(
                    race_event
                        .end()
                        .filter(|_| {
                            !race_event.is_private_async_part()
                                || race.cal_events().all(|event| event.end().is_some())
                        })
                        .unwrap_or_else(|| start + event.series.default_race_duration())
                        + if delay {
                            race.stream_delay(event)
                        } else {
                            Duration::default()
                        },
                ));
                let mut urls = Vec::default();
                for (language, video_url) in &race.video_urls {
                    urls.push((
                        Cow::Owned(format!("{language} restream")),
                        video_url.clone(),
                    ));
                }
                if let Some(room) = race_event.room() {
                    urls.push((Cow::Borrowed("race room"), room.clone()));
                }
                if let Some(set_url) = race.startgg_set_url()? {
                    urls.push((Cow::Borrowed("start.gg set"), set_url));
                }
                if let Some((_, url)) = urls.get(0) {
                    cal_event.push(URL::new(url.to_string()));
                    urls.remove(0);
                    if !urls.is_empty() {
                        cal_event.push(Description::new(
                            urls.into_iter()
                                .map(|(description, url)| format!("{description}: {url}"))
                                .join("\n"),
                        ));
                    }
                } else {
                    cal_event.push(URL::new(
                        uri!(base_uri(), event::info(event.series, &*event.event)).to_string(),
                    ));
                }
                cal.add_event(cal_event);
                // Track latest instantiated weekly by schedule
                if let Some(round) = &race.round {
                    if round.ends_with(" Weekly") {
                        let weekly_name = round.trim_end_matches(" Weekly");
                        if let Some(schedule) = WeeklySchedule::for_round(
                            &mut *transaction,
                            race.series,
                            &race.event,
                            weekly_name,
                        )
                        .await?
                        {
                            let entry = latest_instantiated_weeklies
                                .entry(schedule.id)
                                .or_insert(start.to_utc());
                            if start.to_utc() > *entry {
                                *entry = start.to_utc();
                            }
                        }
                    }
                }
            }
        }
    }
    // Add recurring calendar events for active weekly schedules
    let weekly_schedules =
        WeeklySchedule::for_event(&mut *transaction, event.series, &event.event).await?;
    for schedule in weekly_schedules.into_iter().filter(|s| s.active) {
        // Find when to start the recurring event (after last instantiated race)
        let start = if let Some(&last) = latest_instantiated_weeklies.get(&schedule.id) {
            schedule.next_after(last)
        } else {
            schedule.next_after(now)
        };

        let mut cal_event =
            ics::Event::new(format!("weekly-{}@midos.house", schedule.id), dtstamp(now));
        cal_event.push(Summary::new(ics::escape_text(format!(
            "{} {} Weekly",
            event.short_name(),
            schedule.name
        ))));
        cal_event.push(dtstart(start));
        cal_event.push(dtend(start + event.series.default_race_duration()));
        cal_event.push(RRule::new(format!(
            "FREQ=DAILY;INTERVAL={}",
            schedule.frequency_days
        )));
        cal.add_event(cal_event);
    }
    Ok(())
}

#[rocket::get("/calendar")]
pub(crate) async fn index_help(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
) -> PageResult {
    page(pool.begin().await?, &me, &uri, PageStyle::default(), "Calendar — Hyrule Town Hall", html! {
        p : "There are two calendars for all races across all events:";
        ul {
            li {
                code : uri!(base_uri(), index(false));
                : " uses the scheduled starting times";
            }
            li {
                code : uri!(base_uri(), index(true));
                : " adjusts for stream delay";
            }
        }
        p : "By pasting one of these links into your calendar app's “subscribe” feature, you can get automatic updates as races are scheduled:";
        ul {
            li {
                : "In Google Calendar, select ";
                a(href = "https://calendar.google.com/calendar/u/0/r/settings/addbyurl") : "Add calendar → From URL";
            }
            li {
                : "In Apple Calendar, press ";
                kbd : "⌥";
                kbd : "⌘";
                kbd : "S";
                : " or select File → New Calendar Subscription";
            }
            li : "In Mozilla Thunderbird, select New Calendar → On the Network. Paste the link into the \"Location\" field and click \"Find Calendars\", then \"Properties\". Enable \"Read Only\" and click \"OK\", then \"Subscribe\".";
        }
        //p : "You can also find calendar links for individual events on their pages."; //TODO
    }).await
}

#[rocket::get("/calendar.ics?<delay>")]
pub(crate) async fn index(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    delay: bool,
) -> Result<Response<ICalendar<'static>>, Error> {
    let mut transaction = pool.begin().await?;
    let mut cal = ICalendar::new("2.0", concat!("midos.house/", env!("CARGO_PKG_VERSION")));
    for row in sqlx::query!(r#"SELECT series AS "series: Series", event FROM events WHERE listed"#)
        .fetch_all(&mut *transaction)
        .await?
    {
        let event = event::Data::new(&mut transaction, row.series, row.event)
            .await?
            .expect("event deleted during calendar load");
        add_event_races(
            &mut transaction,
            &*discord_ctx.read().await,
            http_client,
            &mut cal,
            &event,
            delay,
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(Response(cal))
}

#[rocket::get("/series/<series>/calendar.ics?<delay>")]
pub(crate) async fn for_series(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    series: Series,
    delay: bool,
) -> Result<Response<ICalendar<'static>>, Error> {
    let mut transaction = pool.begin().await?;
    let mut cal = ICalendar::new("2.0", concat!("midos.house/", env!("CARGO_PKG_VERSION")));
    for event in sqlx::query_scalar!(
        r#"SELECT event FROM events WHERE listed AND series = $1"#,
        series as _
    )
    .fetch_all(&mut *transaction)
    .await?
    {
        let event = event::Data::new(&mut transaction, series, event)
            .await?
            .expect("event deleted during calendar load");
        add_event_races(
            &mut transaction,
            &*discord_ctx.read().await,
            http_client,
            &mut cal,
            &event,
            delay,
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(Response(cal))
}

#[rocket::get("/event/<series>/<event>/calendar.ics?<delay>")]
pub(crate) async fn for_event(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    series: Series,
    event: &str,
    delay: bool,
) -> Result<Response<ICalendar<'static>>, StatusOrError<Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut cal = ICalendar::new("2.0", concat!("midos.house/", env!("CARGO_PKG_VERSION")));
    add_event_races(
        &mut transaction,
        &*discord_ctx.read().await,
        http_client,
        &mut cal,
        &event,
        delay,
    )
    .await?;
    transaction.commit().await?;
    Ok(Response(cal))
}

fn validate_custom_baseline(
    config: Option<&racetime_bot::seed_gen_type::OwrEventConfig>,
    is_custom: bool,
    key: &str,
) -> Result<Option<String>, String> {
    if !is_custom {
        return if key.is_empty() {
            Ok(None)
        } else {
            Err("A fixed mode can only be selected for a custom race.".into())
        };
    }
    if key.is_empty() {
        return Ok(None);
    }
    match config.and_then(|config| config.baselines.as_ref()) {
        Some(baselines) if baselines.contains_key(key) => Ok(Some(key.to_owned())),
        _ if !key.is_empty() => Err("Choose one of this event's configured modes.".into()),
        _ => Ok(None),
    }
}

fn validate_custom_modes(
    config: Option<&racetime_bot::seed_gen_type::OwrEventConfig>,
    is_custom: bool,
    games: i16,
    keys: &[String],
) -> Result<Vec<Option<String>>, String> {
    if !is_custom {
        return if keys.is_empty() { Ok(Vec::new()) } else {
            Err("Fixed modes can only be selected for a custom race.".into())
        };
    }
    if !(1..=255).contains(&games) {
        return Err("Choose between 1 and 255 games.".into());
    }
    if config.is_some_and(|config| config.baselines.is_some()) {
        if keys.len() > games as usize {
            return Err("More mode selections were supplied than games in this match.".into());
        }
        (0..games as usize).map(|index| {
            validate_custom_baseline(config, true, keys.get(index).map_or("", String::as_str))
                .map_err(|error| format!("Game {}: {error}", index + 1))
        }).collect()
    } else if keys.is_empty() {
        Ok(vec![None; games as usize])
    } else {
        Err("This event does not have selectable modes.".into())
    }
}

async fn custom_match_games(
    transaction: &mut Transaction<'_, Postgres>,
    template: Race,
    modes: Vec<Option<String>>,
) -> sqlx::Result<Vec<Race>> {
    let count = modes.len();
    let match_id = Uuid::new_v4();
    let mut races = Vec::with_capacity(count);
    for (index, mode) in modes.into_iter().enumerate() {
        let mut race = template.clone();
        if index > 0 {
            race.id = Id::<Races>::new(transaction).await?;
        }
        race.game = (count > 1).then_some(index as i16 + 1);
        race.custom_baseline = mode;
        race.custom_match_id = Some(match_id);
        races.push(race);
    }
    Ok(races)
}

pub(crate) async fn create_race_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: event::Data<'_>,
    ctx: Context<'_>,
    is_3p: bool,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Races, true)
        .await?;
    let form = if me.is_some() {
        let teams = Team::for_event(&mut transaction, event.series, &event.event).await?;
        let mut team_data = Vec::with_capacity(teams.len());
        for team in teams {
            let name = if let Some(name) = team.name(&mut transaction).await? {
                name.into_owned()
            } else {
                format!(
                    "unnamed team ({})",
                    English
                        .join_str_opt(team.members(&mut transaction).await?)
                        .unwrap_or_else(|| format!("no members"))
                )
            };
            team_data.push((team.id.to_string(), name));
        }
        team_data.sort_by_cached_key(|(id, name)| (name.to_lowercase(), id.clone()));
        let phase_round_options = sqlx::query!(
            "SELECT phase, round FROM phase_round_options WHERE series = $1 AND event = $2",
            event.series as _,
            &event.event
        )
        .fetch_all(&mut *transaction)
        .await?;
        let selected_multi_teams = ctx.field_values("multi_teams").collect::<HashSet<_>>();
        let selected_modes = ctx.field_values("custom_baselines").collect_vec();
        let mode_count = ctx.field_value("game_count").and_then(|count| count.parse::<usize>().ok())
            .unwrap_or(event.default_game_count as usize).clamp(1, 255);
        let mut errors = ctx.errors().collect_vec();
        full_form(
            uri!(create_race_post(event.series, &*event.event)),
            csrf,
            html! {
                fieldset {
                    legend : "Custom race";
                    : form_field("custom_title", &mut errors, html! {
                        label(for = "custom_title") : "Custom title:";
                        input(type = "text", name = "custom_title", value? = ctx.field_value("custom_title"));
                        label(class = "help") : "With two or more entrants selected below, this names a schedulable custom match. Otherwise it creates an open custom race and ignores the team fields below.";
                    });
                    @if let Some(baselines) = event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config).and_then(|config| config.baselines.as_ref()) {
                        : form_field("custom_baselines", &mut errors, html! {
                            div(id = "custom-mode-fields") {
                                @for game in 1..=mode_count {
                                    div(class = "custom-mode-field") {
                                        label(for = format!("custom_baseline_{game}")) : format!("Game {game} mode:");
                                        select(id = format!("custom_baseline_{game}"), name = "custom_baselines") {
                                            option(value = "", selected? = selected_modes.get(game - 1).is_none_or(|key| key.is_empty())) : if event.draft_kind().is_some() { "Use event settings (draft)" } else { "Use event settings" };
                                            @for (key, baseline) in baselines.iter().sorted_by_key(|(key, baseline)| (&baseline.label, *key)) {
                                                option(value = key, selected? = selected_modes.get(game - 1).copied() == Some(key.as_str())) : &baseline.label;
                                            }
                                        }
                                    }
                                }
                            }
                            label(class = "help") : "Each game uses the event settings by default. You may select a fixed mode for any game; it overrides that game's draft result. The event draft runs normally for the other games. Modes may repeat.";
                        });
                    }
                    : form_field("start_date", &mut errors, html! {
                        label(for = "start_date") : "Start date (YYYY-MM-DD HH:MM in your timezone):";
                        input(type = "text", name = "start_date", value? = ctx.field_value("start_date"));
                        label(class = "help") : "Required for an open custom race. Custom matches start unscheduled.";
                    });
                    input(type = "hidden", name = "timezone", id = "timezone-field", value? = me.as_ref().and_then(|me| me.timezone).map(|timezone| timezone.name()));
                    : form_field("custom_create_room", &mut errors, html! {
                        input(type = "checkbox", id = "custom_create_room", name = "custom_create_room", checked? = ctx.field_value("custom_create_room").map_or(ctx.field_value("custom_title").is_none(), |value| value == "on"));
                        label(for = "custom_create_room") : "Create racetime.gg room automatically";
                    });
                }
                fieldset {
                    legend : "Custom match";
                    : form_field("multi_teams", &mut errors, html! {
                        label(for = "multi_teams") {
                            @if let TeamConfig::Solo = event.team_config {
                                : "Players:";
                            } else {
                                : "Teams:";
                            }
                        }
                        select(id = "multi_teams", name = "multi_teams", multiple, size = team_data.len().clamp(2, 16)) {
                            @for (id, name) in &team_data {
                                option(value = id, selected? = selected_multi_teams.contains(id.as_str())) : name;
                            }
                        }
                        label(class = "help") : "Select two or more entrants and choose the number of games below. All games share one scheduling thread. Two entrants use normal match scheduling and drafting; larger matches are live-only and require fixed modes when the event has a draft.";
                    });
                }
                : form_field("team1", &mut errors, html! {
                    label(for = "team1") {
                        @if let TeamConfig::Solo = event.team_config {
                            : "Player A:";
                        } else {
                            : "Team A:";
                        }
                    }
                    select(name = "team1") {
                        option(value = "", selected? = ctx.field_value("team1").is_none()) : "";
                        @for (id, name) in &team_data {
                            option(value = id, selected? = ctx.field_value("team1") == Some(id)) : name;
                        }
                    }
                });
                : form_field("team2", &mut errors, html! {
                    label(for = "team2") {
                        @if let TeamConfig::Solo = event.team_config {
                            : "Player B:";
                        } else {
                            : "Team B:";
                        }
                    }
                    select(name = "team2") {
                        option(value = "", selected? = ctx.field_value("team2").is_none()) : "";
                        @for (id, name) in &team_data {
                            option(value = id, selected? = ctx.field_value("team2") == Some(id)) : name;
                        }
                    }
                });
                @if is_3p {
                    : form_field("team3", &mut errors, html! {
                        label(for = "team3") {
                            @if let TeamConfig::Solo = event.team_config {
                                : "Player C:";
                            } else {
                                : "Team C:";
                            }
                        }
                        select(name = "team3") {
                            @for (id, name) in team_data {
                                option(value = id, selected? = ctx.field_value("team3") == Some(&id)) : name;
                            }
                        }
                    });
                }
                : form_field("is_qualifier", &mut errors, html! {
                    input(type = "checkbox", name = "is_qualifier", id = "is_qualifier", checked? = ctx.field_value("is_qualifier") == Some("on"));
                    label(for = "is_qualifier") : "Counts as a qualifier";
                    label(class = "help") : "Applies qualifier scoring and qualifier controls, independently of the phase name.";
                });
                : form_field("qualifier_number", &mut errors, html! {
                    label(for = "qualifier_number") : "Qualifier number (for qualifier races)";
                    input(type = "number", min = "1", name = "qualifier_number", value = ctx.field_value("qualifier_number").unwrap_or("1"));
                });
                @if phase_round_options.is_empty() {
                    : form_field("phase", &mut errors, html! {
                        label(for = "phase") : "Phase:";
                        input(type = "text", name = "phase", value? = ctx.field_value("phase"));
                    });
                    : form_field("round", &mut errors, html! {
                        label(for = "round") : "Round:";
                        input(type = "text", name = "round", value? = ctx.field_value("round"));
                    });
                } else {
                    : form_field("phase_round", &mut errors, html! {
                        label(for = "phase_round") : "Round:";
                        select(name = "phase_round") {
                            @for row in phase_round_options {
                                @let option = format!("{} {}", row.phase, row.round);
                                option(value = &option, selected? = ctx.field_value("phase_round") == Some(&option)) : option;
                            }
                        }
                    });
                }
                : form_field("game_count", &mut errors, html! {
                    label(for = "game_count") : "Number of games in this match:";
                    input(type = "number", min = "1", max = "255", name = "game_count", value = ctx.field_value("game_count").map_or_else(|| event.default_game_count.to_string(), |game_count| game_count.to_owned()));
                    label(class = "help") {
                        : "(If some games end up not being necessary, use ";
                        code : "/delete-after";
                        : " in the scheduling thread to delete them.)";
                    }
                });
                script(src = static_url!("race-create.js")) {}
            },
            errors,
            "Create",
        )
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(create_race(event.series, &*event.event, Some(NonZero::<u8>::new(if ctx.field_value("team3").is_some() { 3 } else { 2 }).unwrap()))))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to create a race.";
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
        &format!("New Race — {}", event.display_name),
        html! {
            : header;
            h2 : "Create race";
            : form;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/races/new?<players>")]
pub(crate) async fn create_race(
    pool: &State<PgPool>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
    players: Option<NonZero<u8>>,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let is_3p = match players
        .unwrap_or_else(|| NonZero::<u8>::new(2).unwrap())
        .get()
    {
        2 => false,
        3 => true,
        _ => return Err(StatusOrError::Status(Status::NotImplemented)),
    };
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(create_race_form(
        transaction,
        me,
        uri,
        csrf.as_ref(),
        event,
        Context::default(),
        is_3p,
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct CreateRaceForm {
    #[field(default = String::new())]
    csrf: String,
    team1: Option<Id<Teams>>,
    team2: Option<Id<Teams>>,
    team3: Option<Id<Teams>>,
    #[field(default = Vec::new())]
    multi_teams: Vec<Id<Teams>>,
    #[field(default = String::new())]
    phase: String,
    #[field(default = String::new())]
    round: String,
    #[field(default = String::new())]
    phase_round: String,
    #[field(default = false)]
    is_qualifier: bool,
    #[field(default = 1, validate = range(1..))]
    qualifier_number: i64,
    #[field(default = 1, validate = range(1..=255))]
    game_count: i16,
    #[field(default = String::new())]
    custom_title: String,
    #[field(default = Vec::new())]
    custom_baselines: Vec<String>,
    #[field(default = String::new())]
    start_date: String,
    #[field(default = String::new())]
    timezone: String,
    #[field(default = false)]
    custom_create_room: bool,
}

#[rocket::post("/event/<series>/<event>/races/new", data = "<form>")]
pub(crate) async fn create_race_post(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    http_client: &State<reqwest::Client>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, CreateRaceForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !event.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        form.context.push_error(form::Error::validation(
            "You must be an organizer of this event to add a race.",
        ));
    }
    Ok(if let Some(ref value) = form.value {
        let custom_title = value.custom_title.trim();
        let is_custom = !custom_title.is_empty() || !value.multi_teams.is_empty();
        if !is_custom {
            if let Err(error) = racetime_bot::baselines::validate_match(&event, value.game_count) {
                form.context.push_error(form::Error::validation(error).with_name("game_count"));
            }
        }
        let custom_baselines = match validate_custom_modes(
            event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config),
            is_custom,
            if value.multi_teams.is_empty() { 1 } else { value.game_count },
            &value.custom_baselines,
        ) {
            Ok(baseline) => baseline,
            Err(error) => {
                form.context.push_error(form::Error::validation(error).with_name("custom_baselines"));
                Vec::new()
            }
        };
        let inherits_settings = is_custom && custom_baselines.iter().any(Option::is_none);
        if inherits_settings {
            if event.draft_kind().is_some() {
                if value.multi_teams.len() != 2 {
                    form.context.push_error(form::Error::validation(
                        "The event draft requires exactly two entrants. Choose fixed modes for an open or multi-entrant race."
                    ).with_name("custom_baselines"));
                }
                if let Err(error) = racetime_bot::baselines::validate_match(&event, value.game_count) {
                    form.context.push_error(form::Error::validation(error).with_name("game_count"));
                }
            } else if event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config)
                .is_some_and(|config| config.baselines.is_some() && config.default_baseline.is_none()) {
                form.context.push_error(form::Error::validation(
                    "This event has no default mode. Select a mode for each game."
                ).with_name("custom_baselines"));
            }
        }
        if custom_baselines.iter().any(Option::is_some) && value.is_qualifier && event.qualifier_mode == "pooled_by_mode" {
            form.context.push_error(form::Error::validation(
                "Create pooled qualifiers from the qualifier controls so their mode and scoring are linked."
            ).with_name("is_qualifier"));
        }
        if !value.multi_teams.is_empty() {
            if custom_title.is_empty() {
                form.context.push_error(
                    form::Error::validation("Custom matches need a custom title.")
                        .with_name("custom_title"),
                );
            }
            if custom_title.chars().count() > 100 {
                form.context.push_error(
                    form::Error::validation("Custom match titles are limited to 100 characters.")
                        .with_name("custom_title"),
                );
            }
            if value.multi_teams.len() < 2 {
                form.context.push_error(
                    form::Error::validation("Select at least two entrants for a custom match.")
                        .with_name("multi_teams"),
                );
            }
            let mut selected_ids = HashSet::new();
            if value
                .multi_teams
                .iter()
                .any(|team_id| !selected_ids.insert(*team_id))
            {
                form.context.push_error(
                    form::Error::validation("Each entrant can only be selected once.")
                        .with_name("multi_teams"),
                );
            }
            let available_teams = Team::for_event(&mut transaction, event.series, &event.event)
                .await?
                .into_iter()
                .map(|team| (team.id, team))
                .collect::<HashMap<_, _>>();
            let mut teams = Vec::with_capacity(value.multi_teams.len());
            for team_id in &value.multi_teams {
                if let Some(team) = available_teams.get(team_id) {
                    teams.push(team.clone());
                } else {
                    form.context.push_error(
                        form::Error::validation(
                            "Every selected entrant must be an active entrant in this event.",
                        )
                        .with_name("multi_teams"),
                    );
                    break;
                }
            }
            if form.context.errors().next().is_some() {
                return Ok(RedirectOrContent::Content(
                    create_race_form(
                        transaction,
                        Some(me),
                        uri,
                        csrf.as_ref(),
                        event,
                        form.context,
                        value.team3.is_some(),
                    )
                    .await?,
                ));
            }
            let (phase, round) = if value.phase_round.is_empty() {
                (
                    (!value.phase.is_empty()).then(|| value.phase.clone()),
                    (!value.round.is_empty()).then(|| value.round.clone()),
                )
            } else {
                sqlx::query!(
                    "SELECT phase, round FROM phase_round_options WHERE series = $1 AND event = $2",
                    event.series as _,
                    &event.event
                )
                .fetch_all(&mut *transaction)
                .await?
                .into_iter()
                .find(|row| format!("{} {}", row.phase, row.round) == value.phase_round)
                .map(|row| (Some(row.phase), Some(row.round)))
                .unwrap_or_else(|| (None, Some(value.phase_round.clone())))
            };
            let scheduling_deadline = if let Some(ref round) = round {
                sqlx::query_scalar!(
                    "SELECT scheduling_deadline FROM event_round_configs WHERE series = $1 AND event = $2 AND round = $3",
                    event.series as _, &event.event, round
                ).fetch_optional(&mut *transaction).await?.flatten()
            } else {
                None
            };
            let draft = if inherits_settings && teams.len() == 2 {
                if let Some(kind) = event.draft_kind() {
                    Some(Draft::for_game1(&mut transaction, http_client, &kind, &event, phase.as_deref(), [&teams[0], &teams[1]]).await?)
                } else {
                    None
                }
            } else {
                None
            };
            let entrants = if teams.len() == 2 {
                Entrants::Two([Entrant::MidosHouseTeam(teams[0].clone()), Entrant::MidosHouseTeam(teams[1].clone())])
            } else {
                Entrants::Many(teams)
            };
            let race = Race {
                is_qualifier: value.is_qualifier,
                qualifier_number: value.is_qualifier.then_some(value.qualifier_number),
                id: Id::<Races>::new(&mut transaction).await?,
                series: event.series,
                event: event.event.to_string(),
                source: Source::Manual,
                entrants,
                phase,
                round,
                game: None,
                scheduling_thread: None,
                schedule: RaceSchedule::Unscheduled,
                schedule_updated_at: None,
                fpa_invoked: false,
                breaks_used: false,
                draft,
                seed: seed::Data::default(),
                racetime_goal_slug: None,
                video_urls: HashMap::default(),
                restreamers: HashMap::default(),
                last_edited_by: Some(me.id),
                last_edited_at: Some(Utc::now()),
                ignored: false,
                schedule_locked: false,
                notified: false,
                async_notified_1: false,
                async_notified_2: false,
                async_notified_3: false,
                discord_scheduled_event_id: None,
                volunteer_request_sent: false,
                volunteer_request_message_id: None,
                scheduling_deadline,
                restream_consent_required: false,
                custom_title: Some(custom_title.to_owned()),
                custom_create_room: value.custom_create_room,
                custom_baseline: None,
                custom_match_id: None,
                companion_race_id: None,
            };
            let mut races = custom_match_games(&mut transaction, race, custom_baselines).await?;
            transaction = discord_bot::create_scheduling_thread(
                &*discord_ctx.read().await,
                transaction,
                &mut races,
                value.game_count,
            )
            .await?;
            transaction.commit().await?;
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                event::races(event.series, &*event.event)
            ))));
        }
        if !custom_title.is_empty() {
            let start = if value.start_date.is_empty() {
                form.context.push_error(
                    form::Error::validation("Custom races need a start date.")
                        .with_name("start_date"),
                );
                None
            } else {
                match NaiveDateTime::parse_from_str(&value.start_date, "%Y-%m-%d %H:%M") {
                    Ok(naive_datetime) => {
                        if value.timezone.is_empty() {
                            Some(DateTime::<Utc>::from_naive_utc_and_offset(
                                naive_datetime,
                                Utc,
                            ))
                        } else {
                            match value.timezone.parse::<Tz>() {
                                Ok(tz) => match tz.from_local_datetime(&naive_datetime) {
                                    LocalResult::Single(dt) => Some(dt.with_timezone(&Utc)),
                                    LocalResult::Ambiguous(dt1, _) => Some(dt1.with_timezone(&Utc)),
                                    LocalResult::None => {
                                        form.context.push_error(
                                            form::Error::validation(format!(
                                                "Invalid datetime for timezone {}: {}",
                                                value.timezone, value.start_date
                                            ))
                                            .with_name("start_date"),
                                        );
                                        None
                                    }
                                },
                                Err(_) => {
                                    form.context.push_error(form::Error::validation(format!("Invalid timezone: {}. Use format like America/New_York or Europe/London", value.timezone)).with_name("timezone"));
                                    None
                                }
                            }
                        }
                    }
                    Err(_) => {
                        form.context.push_error(
                            form::Error::validation(
                                "Start date must be in format YYYY-MM-DD HH:MM",
                            )
                            .with_name("start_date"),
                        );
                        None
                    }
                }
            };
            if form.context.errors().next().is_some() {
                return Ok(RedirectOrContent::Content(
                    create_race_form(
                        transaction,
                        Some(me),
                        uri,
                        csrf.as_ref(),
                        event,
                        form.context,
                        value.team3.is_some(),
                    )
                    .await?,
                ));
            }
            let race = Race {
                is_qualifier: value.is_qualifier,
                qualifier_number: value.is_qualifier.then_some(value.qualifier_number),
                id: Id::<Races>::new(&mut transaction).await?,
                series: event.series,
                event: event.event.to_string(),
                source: Source::Manual,
                entrants: Entrants::Open,
                phase: None,
                round: None,
                game: None,
                scheduling_thread: None,
                schedule: RaceSchedule::Live {
                    start: start.expect("validated"),
                    end: None,
                    room: None,
                },
                schedule_updated_at: Some(Utc::now()),
                fpa_invoked: false,
                breaks_used: false,
                draft: None,
                seed: seed::Data::default(),
                video_urls: HashMap::default(),
                restreamers: HashMap::default(),
                last_edited_by: Some(me.id),
                last_edited_at: Some(Utc::now()),
                ignored: false,
                schedule_locked: false,
                notified: false,
                async_notified_1: false,
                async_notified_2: false,
                async_notified_3: false,
                discord_scheduled_event_id: None,
                volunteer_request_sent: false,
                volunteer_request_message_id: None,
                scheduling_deadline: None,
                restream_consent_required: false,
                racetime_goal_slug: None,
                custom_title: Some(custom_title.to_owned()),
                custom_create_room: value.custom_create_room,
                custom_baseline: custom_baselines.into_iter().next().flatten(),
                custom_match_id: None,
                companion_race_id: None,
            };
            race.save(&mut transaction).await?;
            transaction.commit().await?;
            return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                event::races(event.series, &*event.event)
            ))));
        }
        let team1 = if let Some(team1) = value.team1 {
            Team::from_id(&mut transaction, team1).await?
        } else {
            form.context
                .push_error(form::Error::validation("Please choose a team.").with_name("team1"));
            None
        };
        if let Some(team1) = &team1 {
            if team1.series != event.series || team1.event != event.event {
                form.context.push_error(
                    form::Error::validation("This team is for a different event.")
                        .with_name("team1"),
                );
            }
        } else {
            form.context.push_error(
                form::Error::validation("There is no team with this ID.").with_name("team1"),
            );
        }
        let team2 = if let Some(team2) = value.team2 {
            Team::from_id(&mut transaction, team2).await?
        } else {
            form.context
                .push_error(form::Error::validation("Please choose a team.").with_name("team2"));
            None
        };
        if let Some(team2) = &team2 {
            if team2.series != event.series || team2.event != event.event {
                form.context.push_error(
                    form::Error::validation("This team is for a different event.")
                        .with_name("team2"),
                );
            }
        } else {
            form.context.push_error(
                form::Error::validation("There is no team with this ID.").with_name("team2"),
            );
        }
        if team1 == team2 {
            form.context.push_error(
                form::Error::validation("Can't choose the same team twice.").with_name("team2"),
            );
        }
        let team3 = if let Some(team3) = value.team3 {
            let team3 = Team::from_id(&mut transaction, team3).await?;
            if let Some(team3) = &team3 {
                if team3.series != event.series || team3.event != event.event {
                    form.context.push_error(
                        form::Error::validation("This team is for a different event.")
                            .with_name("team3"),
                    );
                }
            } else {
                form.context.push_error(
                    form::Error::validation("There is no team with this ID.").with_name("team3"),
                );
            }
            if team1 == team3 || team2 == team3 {
                form.context.push_error(
                    form::Error::validation("Can't choose the same team twice.").with_name("team3"),
                );
            }
            team3
        } else {
            None
        };
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                create_race_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    event,
                    form.context,
                    team3.is_some(),
                )
                .await?,
            )
        } else {
            let (phase, round) = if value.phase_round.is_empty() {
                (
                    (!value.phase.is_empty()).then(|| value.phase.clone()),
                    (!value.round.is_empty()).then(|| value.round.clone()),
                )
            } else {
                sqlx::query!(
                    "SELECT phase, round FROM phase_round_options WHERE series = $1 AND event = $2",
                    event.series as _,
                    &event.event
                )
                .fetch_all(&mut *transaction)
                .await?
                .into_iter()
                .find(|row| format!("{} {}", row.phase, row.round) == value.phase_round)
                .map(|row| (Some(row.phase), Some(row.round)))
                .unwrap_or_else(|| (None, Some(value.phase_round.clone())))
            };
            let [team1, team2] = [team1, team2].map(|team| team.expect("validated"));
            let draft = if team3.is_some() {
                None
            } else if let Some(draft_kind) = event.draft_kind() {
                Some(
                    Draft::for_game1(
                        &mut transaction,
                        http_client,
                        &draft_kind,
                        &event,
                        phase.as_deref(),
                        [&team1, &team2],
                    )
                    .await?,
                )
            } else {
                None
            };
            let phase_deadline = if let Some(ref round) = round {
                sqlx::query_scalar!(
                    "SELECT scheduling_deadline FROM event_round_configs WHERE series = $1 AND event = $2 AND round = $3",
                    event.series as _, &event.event, round
                ).fetch_optional(&mut *transaction).await?.flatten()
            } else {
                None
            };
            let mut races = Vec::new();
            for game in 1..=value.game_count {
                let race = Race {
                    is_qualifier: value.is_qualifier,
                    qualifier_number: value.is_qualifier.then_some(value.qualifier_number),
                    id: Id::<Races>::new(&mut transaction).await?,
                    series: event.series,
                    event: event.event.to_string(),
                    source: Source::Manual,
                    entrants: if let Some(ref team3) = team3 {
                        Entrants::Three([
                            Entrant::MidosHouseTeam(team1.clone()),
                            Entrant::MidosHouseTeam(team2.clone()),
                            Entrant::MidosHouseTeam(team3.clone()),
                        ])
                    } else {
                        Entrants::Two([
                            Entrant::MidosHouseTeam(team1.clone()),
                            Entrant::MidosHouseTeam(team2.clone()),
                        ])
                    },
                    phase: phase.clone(),
                    round: round.clone(),
                    game: (value.game_count > 1).then_some(game),
                    schedule: RaceSchedule::Unscheduled,
                    schedule_updated_at: None,
                    fpa_invoked: false,
                    breaks_used: false,
                    draft: draft.clone(),
                    seed: seed::Data::default(),
                    video_urls: HashMap::default(),
                    restreamers: HashMap::default(),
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
                    scheduling_deadline: phase_deadline,
                    restream_consent_required: false,
                    custom_title: None,
                    custom_create_room: true,
                    custom_baseline: None,
                    custom_match_id: None,
                    companion_race_id: None,
                    scheduling_thread: None,
                };
                races.push(race);
            }
            transaction = discord_bot::create_scheduling_thread(
                &*discord_ctx.read().await, transaction, &mut races, value.game_count,
            ).await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(event::races(
                event.series,
                &*event.event
            ))))
        }
    } else {
        let is_3p = form.context.field_value("team3").is_some();
        RedirectOrContent::Content(
            create_race_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                event,
                form.context,
                is_3p,
            )
            .await?,
        )
    })
}

pub(crate) async fn canceled_races(
    transaction: &mut Transaction<'_, Postgres>,
    uri: &Origin<'_>,
    event: &event::Data<'_>,
    races: &mut [Race],
) -> Result<RawHtml<String>, event::Error> {
    let game_id = event.game(transaction).await?.map_or(1, |game| game.id);
    let start = |race: &Race| match race.schedule {
        RaceSchedule::Live { start, .. } => Some(start),
        RaceSchedule::Async { start1, start2, start3, .. } => {
            [start1, start2, start3].into_iter().flatten().min()
        }
        RaceSchedule::Unscheduled => None,
    };
    races.sort_by_key(|race| Reverse(start(race)));
    Ok(html! {
        details(class = "canceled-races") {
            summary : format!("Canceled races ({})", races.len());
            div {
                table {
                    thead {
                        tr {
                            th : "Scheduled";
                            th : "Race";
                            th : "Live room";
                            th : "Seed & hash";
                            th : "Actions";
                        }
                    }
                    tbody {
                        @for race in races {
                            tr {
                                td {
                                    @if let Some(time) = start(race) {
                                        : format_datetime(time, DateTimeFormat { long: false, running_text: false });
                                    } else {
                                        : "Unscheduled";
                                    }
                                }
                                td {
                                    @if let Some(title) = race.custom_game_title() {
                                        : title;
                                    } else {
                                        : race.phase.as_deref().unwrap_or("");
                                        : " ";
                                        : race.round.as_deref().unwrap_or("");
                                        @if let Some(game) = race.game {
                                            : format!(" (Game {game})");
                                        }
                                        br;
                                        @match &race.entrants {
                                            Entrants::Named(name) => : name;
                                            Entrants::Open => : "Open";
                                            Entrants::Count { total, .. } => : format!("{total} entrants");
                                            Entrants::Many(teams) => : format!("{} entrants", teams.len());
                                            Entrants::Two(_) | Entrants::Three(_) => {
                                                @for (index, entrant) in detail::entrants(race).iter().enumerate() {
                                                    @if index > 0 { : " vs "; }
                                                    : entrant.to_html_with_optional_discord(transaction, None, None, false).await?;
                                                }
                                            }
                                        }
                                    }
                                }
                                td {
                                    @if let RaceSchedule::Live { room: Some(room), .. } = &race.schedule {
                                        a(href = room.as_str()) : "Room";
                                    } else {
                                        : "—";
                                    }
                                }
                                td {
                                    @if race.show_seed(transaction).await? && (race.seed.files().is_some() || race.seed.file_hash.is_some()) {
                                        : seed::table_cell(Utc::now(), &race.seed, seed::TableLinks::SeedOnly, None, transaction, game_id, None).await?;
                                    } else {
                                        : "—";
                                    }
                                }
                                td {
                                    a(class = "clean_button", href = uri!(edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

pub(crate) struct RaceTableOptions<'a> {
    pub(crate) show_multistreams: bool,
    pub(crate) can_edit: bool,
    pub(crate) show_restream_consent: bool,
    pub(crate) import_ctx: Option<Context<'a>>,
    pub(crate) concluded_asyncs: &'a [event::asyncs::ConcludedAsync],
}

pub(crate) async fn race_table(
    transaction: &mut Transaction<'_, Postgres>,
    discord_ctx: Option<&DiscordCtx>,
    http_client: &reqwest::Client,
    uri: &Origin<'_>,
    event: Option<&event::Data<'_>>,
    options: RaceTableOptions<'_>,
    races: &[Race],
    user: Option<&User>,
    approved_role_binding_ids: Option<&[Id<RoleBindings>]>,
) -> Result<RawHtml<String>, Error> {
    let mut event_cache = HashMap::new();
    if let Some(event) = event {
        event_cache.insert((event.series, &*event.event), event.clone());
    }
    let phase_round_options = if_chain! {
        if let Some(event) = event;
        if options.import_ctx.is_some();
        if matches!(event.match_source(), MatchSource::Challonge { .. });
        then {
            Some(sqlx::query!("SELECT phase, round FROM phase_round_options WHERE series = $1 AND event = $2", event.series as _, &event.event).fetch_all(&mut **transaction).await?)
        } else {
            None
        }
    };
    let has_games = options.import_ctx.is_some() || races.iter().any(|race| race.game.is_some());
    let has_seeds = options.concluded_asyncs.iter().any(|row| row.seed.is_some()) || 'has_seeds: {
        for race in races {
            if race.custom_baseline.is_some() {
                break 'has_seeds true;
            }
            if race.show_seed(&mut *transaction).await? {
                if race.seed.file_hash.is_some() || race.seed.files().is_some() {
                    break 'has_seeds true;
                }
            } else {
                let event = match event_cache.entry((race.series, &race.event)) {
                    hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    hash_map::Entry::Vacant(entry) => {
                        entry.insert(race.event(&mut *transaction).await?)
                    }
                };
                if event.single_settings.is_none()
                    && race.single_settings(&mut *transaction).await?.is_some()
                {
                    break 'has_seeds true;
                }
                if race.draft.as_ref().is_some_and(|d| {
                    d.settings
                        .contains_key(&*format!("game{}_preset", race.game.unwrap_or(1)))
                }) {
                    break 'has_seeds true;
                }
            }
        }
        false
    };

    // The Settings column can also contain a race's selected mode.
    let has_settings = 'has_settings: {
        for race in races {
            let event = match event_cache.entry((race.series, &race.event)) {
                hash_map::Entry::Occupied(entry) => entry.into_mut(),
                hash_map::Entry::Vacant(entry) => {
                    entry.insert(race.event(&mut *transaction).await?)
                }
            };
            if event
                .seed_gen_type
                .as_ref()
                .is_some_and(|sgt| sgt.has_display_settings())
                || race.selected_mode(event).is_some()
            {
                break 'has_settings true;
            }
        }
        false
    };
    let root_table = event.is_none();
    let can_manage_races = match (event, user) {
        (Some(event), Some(user)) if options.import_ctx.is_none() => {
            event.can_manage_races(transaction, user).await?
        }
        _ => false,
    };
    let has_buttons = !root_table
        && (options.can_edit || can_manage_races || user.is_some_and(User::is_global_admin));
    let now = Utc::now();
    let displayed_race_ids = races
        .iter()
        .map(|race| i64::from(race.id))
        .collect::<Vec<_>>();
    // Import previews and synthetic async rows do not yet have addressable race records.
    let persisted_race_ids = sqlx::query_scalar::<_, Id<Races>>("SELECT id FROM races WHERE id = ANY($1)")
        .bind(&displayed_race_ids)
        .fetch_all(&mut **transaction)
        .await?
        .into_iter()
        .collect::<HashSet<_>>();
    let shared_rooms = if displayed_race_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query!(
            r#"SELECT companion_race_id AS "companion_race_id: Id<Races>", room
            FROM races
            WHERE companion_race_id = ANY($1)
              AND room IS NOT NULL"#,
            &displayed_race_ids,
        )
        .fetch_all(&mut **transaction)
        .await?
        .into_iter()
        .filter_map(|row| Some((row.companion_race_id?, row.room?.parse().ok()?)))
        .collect::<HashMap<_, Url>>()
    };
    let mut companion_display_starts = HashMap::new();
    let mut combined_race_links = HashMap::new();
    let mut primary_races_by_companion = HashMap::new();
    let mut combined_delay_teams = HashMap::new();
    if !displayed_race_ids.is_empty() {
        let combined_rows = sqlx::query!(
            r#"SELECT id AS "primary_id: Id<Races>", companion_race_id AS "companion_race_id: Id<Races>", start AS "start!"
            FROM races
            WHERE (id = ANY($1) OR companion_race_id = ANY($1))
              AND companion_race_id IS NOT NULL
              AND start IS NOT NULL"#,
            &displayed_race_ids,
        )
        .fetch_all(&mut **transaction)
        .await?;
        for row in combined_rows {
            let Some(companion_race_id) = row.companion_race_id else {
                continue;
            };
            let primary_race =
                if let Some(primary) = races.iter().find(|race| race.id == row.primary_id) {
                    (*primary).clone()
                } else {
                    Race::from_id(transaction, http_client, row.primary_id).await?
                };
            let companion_race =
                if let Some(companion) = races.iter().find(|race| race.id == companion_race_id) {
                    (*companion).clone()
                } else {
                    Race::from_id(transaction, http_client, companion_race_id).await?
                };
            let primary_title = if let Some(discord_ctx) = discord_ctx {
                primary_race.matchup_label(transaction, discord_ctx).await?
            } else {
                "linked race".to_owned()
            };
            let companion_title = if let Some(discord_ctx) = discord_ctx {
                companion_race
                    .matchup_label(transaction, discord_ctx)
                    .await?
            } else {
                "linked race".to_owned()
            };
            let teams = stream_delay::matchup_team_ids(&primary_race, Some(&companion_race));
            combined_delay_teams.insert(row.primary_id, teams.clone());
            combined_delay_teams.insert(companion_race_id, teams);
            if displayed_race_ids.contains(&i64::from(companion_race_id)) {
                companion_display_starts.insert(
                    companion_race_id,
                    (row.primary_id, row.start, primary_title.clone()),
                );
                combined_race_links.insert(companion_race_id, (row.primary_id, primary_title));
                primary_races_by_companion.insert(companion_race_id, primary_race);
            }
            if displayed_race_ids.contains(&i64::from(row.primary_id)) {
                combined_race_links.insert(row.primary_id, (companion_race_id, companion_title));
            }
        }
    }
    let mut displayed_races = races.iter().collect::<Vec<_>>();
    if !companion_display_starts.is_empty() && displayed_races.iter().any(|race| !race.is_ended()) {
        displayed_races.sort_by(|race_a, race_b| {
            let mut schedule_a = race_a.schedule.clone();
            if let (Some((_, synced_start, _)), RaceSchedule::Live { start, .. }) =
                (companion_display_starts.get(&race_a.id), &mut schedule_a)
            {
                *start = *synced_start;
            }
            let mut schedule_b = race_b.schedule.clone();
            if let (Some((_, synced_start, _)), RaceSchedule::Live { start, .. }) =
                (companion_display_starts.get(&race_b.id), &mut schedule_b)
            {
                *start = *synced_start;
            }
            schedule_a
                .cmp(&race_a.entrants, &schedule_b, &race_b.entrants)
                .then_with(|| race_a.series.slug().cmp(race_b.series.slug()))
                .then_with(|| race_a.event.cmp(&race_b.event))
                .then_with(|| race_a.phase.cmp(&race_b.phase))
                .then_with(|| race_a.round.cmp(&race_b.round))
                .then_with(|| race_a.source.cmp(&race_b.source))
                .then_with(|| race_a.game.cmp(&race_b.game))
                .then_with(|| race_a.id.cmp(&race_b.id))
        });
    }
    let frozen_delays = stream_delay::frozen_decisions(transaction, &displayed_race_ids).await?;
    let mut table_delays = HashMap::new();
    let mut delay_choices = Vec::new();
    for &race in &displayed_races {
        if options.import_ctx.is_some()
            || !matches!(race.schedule, RaceSchedule::Live { .. })
            || matches!(race.entrants, Entrants::Open | Entrants::Count { .. })
        {
            continue;
        }
        let event = match event_cache.entry((race.series, &race.event)) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) => entry.insert(race.event(transaction).await?),
        };
        let delay = event.invitational_stream_delay;
        if delay.is_zero() {
            continue;
        }
        if let Some(&uses_delay) = frozen_delays.get(&race.id) {
            if uses_delay {
                table_delays.insert(race.id, delay);
            }
        } else if let Some(choice) = stream_delay::StreamDelayChoice::for_event(event) {
            let teams = combined_delay_teams
                .remove(&race.id)
                .unwrap_or_else(|| stream_delay::matchup_team_ids(race, None));
            delay_choices.push((race.id, delay, choice, teams, event.allows_no_preference(choice.key())));
        } else {
            table_delays.insert(race.id, delay);
        }
    }
    if !delay_choices.is_empty() {
        let ids = delay_choices
            .iter()
            .flat_map(|(_, _, _, teams, _)| teams.iter().copied())
            .unique()
            .map(i64::from)
            .collect_vec();
        let answers = stream_delay::load_answers(transaction, &ids).await?;
        for (race_id, delay, choice, teams, allow_no_preference) in delay_choices {
            if choice.teams_use_delay(&teams, &answers, allow_no_preference) {
                table_delays.insert(race_id, delay);
            }
        }
    }
    let mut displayed_teams = HashMap::new();
    for team in displayed_races.iter().flat_map(|race| race.teams()) {
        displayed_teams.entry(team.id).or_insert(team);
    }
    let team_ids = displayed_teams
        .keys()
        .copied()
        .map(i64::from)
        .collect::<Vec<_>>();
    let mut team_members = HashMap::<Id<Teams>, Vec<(Id<Users>, String)>>::new();
    if !team_ids.is_empty() {
        for row in sqlx::query!(
            r#"SELECT
                tm.team AS "team: Id<Teams>",
                u.id AS "user_id: Id<Users>",
                CASE u.display_source
                    WHEN 'racetime' THEN u.racetime_display_name
                    WHEN 'discord' THEN u.discord_display_name
                END AS "display_name!"
            FROM team_members tm
            JOIN users u ON u.id = tm.member
            WHERE tm.team = ANY($1)
            ORDER BY tm.team, tm.role"#,
            &team_ids
        )
        .fetch_all(&mut **transaction)
        .await?
        {
            team_members
                .entry(row.team)
                .or_default()
                .push((row.user_id, row.display_name));
        }
    }
    let team_html_cache = displayed_teams
        .into_iter()
        .map(|(id, team)| {
            let members = team_members.get(&id).map(Vec::as_slice).unwrap_or_default();
            let member = members
                .first()
                .filter(|_| members.len() == 1)
                .map(|(id, name)| (*id, name.as_str()));
            (id, team.to_html_with_single_member(member, false).0)
        })
        .collect::<HashMap<_, _>>();
    let player_vods = vods::for_races(transaction, &displayed_race_ids).await?;
    #[derive(Clone, Copy, Default)]
    struct VolunteerAccess {
        is_organizer: bool,
        can_edit_restream: bool,
        can_view_signups: bool,
        can_decide_signups: bool,
    }
    let mut event_permissions = HashMap::<(Series, String), VolunteerAccess>::new();
    if let Some(user) = user {
        let mut event_keys = displayed_races
            .iter()
            .map(|race| (race.series, race.event.clone()))
            .collect::<Vec<_>>();
        event_keys.sort_unstable();
        event_keys.dedup();
        let event_series = event_keys
            .iter()
            .map(|(series, _)| series.to_string())
            .collect::<Vec<_>>();
        let event_slugs = event_keys
            .iter()
            .map(|(_, event)| event.clone())
            .collect::<Vec<_>>();
        if !event_keys.is_empty() {
            for row in sqlx::query!(
                r#"SELECT
                    e.series AS "series: Series",
                    e.event,
                    EXISTS (
                        SELECT 1 FROM organizers o
                        WHERE o.series = e.series AND o.event = e.event AND o.organizer = $3
                    ) AS "is_organizer!",
                    (
                        EXISTS (
                            SELECT 1 FROM organizers o
                            WHERE o.series = e.series AND o.event = e.event AND o.organizer = $3
                        )
                        OR EXISTS (
                            SELECT 1 FROM restreamers r
                            WHERE r.series = e.series AND r.event = e.event AND r.restreamer = $3
                        )
                        OR EXISTS (
                            SELECT 1
                            FROM game_series gs
                            JOIN game_restreamers gr ON gr.game_id = gs.game_id
                            WHERE gs.series = e.series AND gr.restreamer = $3
                        )
                    ) AS "can_manage_volunteers!",
                    EXISTS (
                        SELECT 1 FROM event_volunteer_managers vm
                        WHERE vm.series = e.series AND vm.event = e.event AND vm.user_id = $3
                    ) AS "is_volunteer_manager!",
                    e.volunteer_managers_can_manage_signups
                FROM events e
                WHERE (e.series, e.event) IN (
                    SELECT selected_series::varchar, selected_event::varchar
                    FROM UNNEST($1::text[], $2::text[]) AS selected(selected_series, selected_event)
                )"#,
                &event_series,
                &event_slugs,
                user.id as _
            )
            .fetch_all(&mut **transaction)
            .await?
            {
                event_permissions.insert(
                    (row.series, row.event),
                    VolunteerAccess {
                        is_organizer: row.is_organizer,
                        can_edit_restream: row.can_manage_volunteers || user.is_global_admin(),
                        can_view_signups: row.can_manage_volunteers
                            || user.is_global_admin()
                            || row.is_volunteer_manager,
                        can_decide_signups: row.can_manage_volunteers
                            || user.is_global_admin()
                            || (row.is_volunteer_manager
                                && row.volunteer_managers_can_manage_signups),
                    },
                );
            }
        }
    }
    Ok(html! {
        table {
            thead {
                tr {
                    @if options.import_ctx.is_some() {
                        th : "Import as ignored";
                    }
                    th : "Start";
                    @if event.is_none() {
                        th : "Event";
                    }
                    @if phase_round_options.as_ref().is_some_and(|phase_round_options| phase_round_options.is_empty()) {
                        th : "Phase";
                    }
                    th : "Round";
                    @if has_games {
                        @if options.import_ctx.is_some() {
                            th : "Best of";
                        } else {
                            th : "Game";
                        }
                    }
                    th(colspan = "6") : "Entrants";
                    th : "Links";
                    @if has_seeds {
                        th : "Seed";
                    }
                    @if !has_seeds && has_settings {
                        th : "Settings";
                    }
                    @if options.show_restream_consent {
                        th : "Restream Consent";
                    }
                    @if has_buttons {
                        th {}
                    }
                    th : "Volunteers";
                }
            }
            tbody {
                @for race in displayed_races {
                    tr {
                        @let (event, show_event) = if let Some(event) = event {
                            (event, false)
                        } else {
                            (&*match event_cache.entry((race.series, &race.event)) {
                                hash_map::Entry::Occupied(entry) => entry.into_mut(),
                                hash_map::Entry::Vacant(entry) => entry.insert(race.event(&mut *transaction).await?),
                            }, true)
                        };
                        @if let Some(ctx) = &options.import_ctx {
                            td {
                                @if let Some(id) = race.source.bracket_match_id() {
                                    @let name = format!("ignored[{id}]");
                                    input(type = "checkbox", name = &name, aria_label = format!("Import match {id} as ignored"), checked? = ctx.field_value(&*name) == Some("on"));
                                }
                            }
                        }
                        @let restream_race = primary_races_by_companion.get(&race.id).unwrap_or(race);
                        @let volunteer_race_id = companion_display_starts.get(&race.id).map(|(primary_id, _, _)| *primary_id).unwrap_or(race.id);
                        td {
                            @match race.schedule {
                                RaceSchedule::Unscheduled => {}
                                RaceSchedule::Live { start, .. } => {
                                    @let companion_display_start = companion_display_starts.get(&race.id);
                                    : format_datetime(companion_display_start.map(|(_, start, _)| *start).unwrap_or(start), DateTimeFormat { long: false, running_text: false });
                                    @if let Some((_, _, primary_title)) = companion_display_start {
                                        span(title = format!("Synced with {primary_title}. Original start: {} UTC.", start.format("%Y-%m-%d %H:%M"))) : " 🔗";
                                    }
                                    @if let Some(&delay) = table_delays.get(&race.id) {
                                        br;
                                        small {
                                            : "+ ";
                                            : unparse_duration(delay);
                                            : " stream delay";
                                        }
                                    }
                                }
                                RaceSchedule::Async { .. } => : "(async)";
                            }
                        }
                        @if show_event {
                            td(class = "small-table-content") {
                                a(href = uri!(event::info(event.series, &*event.event))) : event.short_name();
                            }
                            td(class = "large-table-content") : event;
                        }
                        @if let (Some(ctx), Some(phase_round_options), Source::Challonge { id: challonge_id }) = (&options.import_ctx, &phase_round_options, &race.source) {
                            @if phase_round_options.is_empty() {
                                : form_table_cell(&format!("phase[{challonge_id}]"), &mut Vec::default(), html! {
                                    input(type = "text", name = format!("phase[{challonge_id}]"), value? = ctx.field_value(&*format!("phase[{challonge_id}]")));
                                    : qualifier_import_fields(ctx, challonge_id);
                                });
                                : form_table_cell(&format!("round[{challonge_id}]"), &mut Vec::default(), html! {
                                    input(type = "text", name = format!("round[{challonge_id}]"), value? = ctx.field_value(&*format!("round[{challonge_id}]")));
                                });
                            } else {
                                : form_table_cell(&format!("phase_round[{challonge_id}]"), &mut Vec::default(), html! {
                                    select(name = format!("phase_round[{challonge_id}]")) {
                                        @for row in phase_round_options {
                                            @let option = format!("{} {}", row.phase, row.round);
                                            option(value = &option, selected? = ctx.field_value(&*format!("phase_round[{challonge_id}]")) == Some(&option)) : option;
                                        }
                                    }
                                    : qualifier_import_fields(ctx, challonge_id);
                                });
                            }
                        } else {
                            td {
                                : race.phase;
                                : " ";
                                : race.round;
                            }
                        }
                        @if has_games {
                            @if let (Some(ctx), Source::Challonge { id: challonge_id }) = (&options.import_ctx, &race.source) {
                                : form_table_cell(&format!("game_count[{challonge_id}]"), &mut Vec::default(), html! {
                                    input(type = "number", min = "1", max = "255", name = format!("game_count[{challonge_id}]"), value = ctx.field_value(&*format!("game_count[{challonge_id}]")).map_or_else(|| event.default_game_count.to_string(), |game_count| game_count.to_owned()));
                                });
                            } else {
                                td {
                                    @if let Some(game) = race.game {
                                        : game;
                                    }
                                }
                            }
                        }
                        @match race.entrants {
                            Entrants::Open => td(colspan = "6") {
                                @if let Some(custom_title) = &race.custom_title {
                                    : custom_title;
                                } else {
                                    : "(open)";
                                }
                            }
                            Entrants::Count { total, finished } => td(colspan = "6") {
                                : total;
                                : " (";
                                : finished;
                                : " finishers)";
                            }
                            Entrants::Named(ref entrants) => td(colspan = "6") {
                                bdi : entrants;
                            }
                            Entrants::Two([ref team1, ref team2]) => {
                                td(class = "vs1", colspan = "3") {
                                    : team1.to_html_with_optional_discord(&mut *transaction, discord_ctx, Some(&team_html_cache), false).await?;
                                    @if let RaceSchedule::Async { start1: Some(start), .. } = race.schedule {
                                        br;
                                        small {
                                            : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                        }
                                    }
                                }
                                td(class = "vs2", colspan = "3") {
                                    : team2.to_html_with_optional_discord(&mut *transaction, discord_ctx, Some(&team_html_cache), false).await?;
                                    @if let RaceSchedule::Async { start2: Some(start), .. } = race.schedule {
                                        br;
                                        small {
                                            : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                        }
                                    }
                                }
                            }
                            Entrants::Three([ref team1, ref team2, ref team3]) => {
                                td(colspan = "2") {
                                    : team1.to_html_with_optional_discord(&mut *transaction, discord_ctx, Some(&team_html_cache), false).await?;
                                    @if let RaceSchedule::Async { start1: Some(start), .. } = race.schedule {
                                        br;
                                        small {
                                            : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                        }
                                    }
                                }
                                td(colspan = "2") {
                                    : team2.to_html_with_optional_discord(&mut *transaction, discord_ctx, Some(&team_html_cache), false).await?;
                                    @if let RaceSchedule::Async { start2: Some(start), .. } = race.schedule {
                                        br;
                                        small {
                                            : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                        }
                                    }
                                }
                                td(colspan = "2") {
                                    : team3.to_html_with_optional_discord(&mut *transaction, discord_ctx, Some(&team_html_cache), false).await?;
                                    @if let RaceSchedule::Async { start3: Some(start), .. } = race.schedule {
                                        br;
                                        small {
                                            : format_datetime(start, DateTimeFormat { long: false, running_text: false });
                                        }
                                    }
                                }
                            }
                            Entrants::Many(ref teams) => td(colspan = "6") {
                                @if let Some(custom_title) = &race.custom_title {
                                    strong : custom_title;
                                    br;
                                }
                                @for (index, team) in teams.iter().enumerate() {
                                    @if index > 0 { : ", "; }
                                    : team.to_html(&mut *transaction, false).await?;
                                }
                            }
                        }
                        td {
                            div(class = "favicon-container") {
                                @if race.id != Id::dummy() && persisted_race_ids.contains(&race.id) {
                                    a(class = "favicon race-info-link", title = "Race details", aria_label = "Race details", href = uri!(detail::race_detail(race.series, &*race.event, race.id))) : "ⓘ";
                                }
                                @for (language, video_url) in &restream_race.video_urls {
                                    a(class = "favicon", title = format!("{language} restream"), href = video_url.to_string(), target = "_blank") : favicon(video_url);
                                }
                                @if options.show_multistreams && restream_race.video_urls.is_empty() {
                                    @if let Some(multistream_url) = restream_race.multistream_url(&mut *transaction, http_client, &event).await? {
                                        a(class = "favicon", title = "multistream", href = multistream_url.to_string(), target = "_blank") : favicon(&multistream_url);
                                    }
                                }
                                @for (player_name, video_url) in player_vods.get(&race.id).into_iter().flat_map(|vods| &vods.videos) {
                                    @let label = format!("{player_name}'s VOD");
                                    a(class = "favicon", title = &label, aria_label = &label, href = video_url.as_str(), target = "_blank") : favicon(video_url);
                                }
                                @if let Some(startgg_url) = race.startgg_set_url()? {
                                    a(class = "favicon", title = "start.gg set", href = startgg_url.to_string(), target = "_blank") : favicon(&startgg_url);
                                }
                                @for room in race.rooms() {
                                    a(class = "favicon", title = "race room", href = room.to_string(), target = "_blank") : favicon(&room);
                                }
                                @if let Some(room) = shared_rooms.get(&race.id) {
                                    a(class = "favicon", title = "shared race room", href = room.to_string(), target = "_blank") : favicon(room);
                                }
                                @if let Some((linked_race_id, linked_title)) = combined_race_links.get(&race.id) {
                                    a(class = "favicon", title = format!("Combined with {linked_title}"), href = uri!(edit_race(race.series, &*race.event, *linked_race_id, Some(uri))).to_string()) : "🔗";
                                }
                                // Volunteer button for upcoming live races
                                @let is_upcoming_live = match race.schedule {
                                    RaceSchedule::Live { end, .. } => end.is_none(),
                                    _ => false,
                                };
                                @if is_upcoming_live {
                                    @let scheduled = match race.schedule {
                                        RaceSchedule::Unscheduled => false,
                                        RaceSchedule::Live { end, .. } => end.is_none_or(|end_time| end_time > Utc::now()),
                                        RaceSchedule::Async { .. } => false, // asyncs not eligible
                                    };
                                    @let all_teams_consented = restream_race.restream_consent_required || restream_race.teams_opt().map_or(true, |mut teams| teams.all(|team| team.restream_consent));
                                    @if scheduled && all_teams_consented {
                                        @if let Some(user) = user {
                                            @let is_admin = user.is_global_admin();
                                            @let access = event_permissions
                                                .get(&(race.series, race.event.clone()))
                                                .copied()
                                                .unwrap_or_default();
                                            @let can_inline_edit = show_event && (options.can_edit || is_admin || access.is_organizer || access.can_edit_restream);
                                            @if access.can_view_signups {
                                                a(class = "clean_button", href = uri!(crate::event::roles::match_signup_page_get(race.series, &race.event, volunteer_race_id, _))) : if access.can_decide_signups { "Manage Volunteers" } else { "View Volunteer Signups" };
                                                @if can_inline_edit {
                                                    : " | ";
                                                    a(class = "clean_button", href = uri!(crate::cal::edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                                }
                                            } else if let Some(approved_roles) = approved_role_binding_ids {
                                                @if !approved_roles.is_empty() {
                                                    a(class = "clean_button", href = uri!(crate::event::roles::match_signup_page_get(race.series, &race.event, volunteer_race_id, _))) : "Volunteer";
                                                    @if can_inline_edit {
                                                        : " | ";
                                                        a(class = "clean_button", href = uri!(crate::cal::edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                                    }
                                                } else if can_inline_edit {
                                                    a(class = "clean_button", href = uri!(crate::cal::edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                                }
                                            } else if can_inline_edit {
                                                a(class = "clean_button", href = uri!(crate::cal::edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        @let settings_generator = event.seed_gen_type.as_ref().filter(|sgt| sgt.has_display_settings());
                        @if has_seeds {
                            @let show_seed = race.show_seed(&mut *transaction).await?;
                            td {
                                @if show_seed {
                                    @let game_id = event.game(&mut *transaction).await?.map(|g| g.id).unwrap_or(1);
                                    // Only show "Add Hash" for games that support hashes (not TWWR)
                                    @let supports_hash = !matches!(event.rando_version, Some(racetime_bot::VersionedBranch::Tww { .. }));
                                    @let can_edit_hash = user.is_some_and(|user| user.is_archivist)
                                        || event_permissions.get(&(race.series, race.event.clone())).is_some_and(|access| access.is_organizer);
                                    @let add_hash_url = (supports_hash && options.can_edit && can_edit_hash).then(|| uri!(cal::add_file_hash(race.series, &*race.event, race.id)));
                                    @let draft_mode = race.selected_mode(event);
                                    : seed::table_cell(now, &race.seed, seed::TableLinks::WithSpoilerLog, add_hash_url, &mut *transaction, game_id, draft_mode.as_deref()).await?;
                                } else {
                                    // hide seed if unfinished async
                                    //TODO show to the team that played the 1st async half
                                    @if event.game(&mut *transaction).await?.map(|g| g.name == "ootr").unwrap_or(false) && event.single_settings.is_none() && race.single_settings(&mut *transaction).await?.is_some() {
                                        a(class = "clean_button", href = uri!(practice_seed(event.series, &*event.event, race.id))) {
                                            : favicon(&Url::parse("https://ootrandomizer.com/").unwrap()); //TODO adjust based on seed host
                                            : "Practice";
                                        }
                                    }
                                    @if let Some(mode) = race.selected_mode(event) {
                                        div(class = "draft-mode") {
                                            : mode;
                                        }
                                    }
                                }

                                // Add Settings link for races with per-race player-chosen settings
                                @if let Some(sgt) = settings_generator {
                                    @if let Some(summary) = sgt.settings_display_str(&mut **transaction, race, &event.choice_requirements(), stream_delay::StreamDelayChoice::scheduled_for_event(event)).await {
                                        span(class = "settings-link", data_tooltip = summary) {
                                            : " -Hover for Settings- ";
                                        }
                                    }
                                }
                            }
                        }
                        @if !has_seeds && has_settings {
                            td {
                                @if let Some(sgt) = settings_generator {
                                    @if let Some(summary) = sgt.settings_display_str(&mut **transaction, race, &event.choice_requirements(), stream_delay::StreamDelayChoice::scheduled_for_event(event)).await {
                                        span(class = "settings-link", data_tooltip = summary) {
                                            : "-Hover for Settings-";
                                        }
                                    }
                                }
                                @if let Some(mode) = race.selected_mode(event) {
                                    div(class = "draft-mode") {
                                        : mode;
                                    }
                                }
                            }
                        }
                        @if options.show_restream_consent {
                            td {
                                @if race.restream_consent_required {
                                    : "Required";
                                } else if let Some(mut teams) = race.teams_opt() {
                                    @if teams.all(|team| team.restream_consent) {
                                        : "✓";
                                    } else {
                                        : "✗";
                                    }
                                }
                            }
                        }
                        @if has_buttons {
                            td {
                                @if let Some(user) = user {
                                    @let is_admin = user.is_global_admin();
                                    @let is_organizer = event_permissions.get(&(race.series, race.event.clone())).is_some_and(|access| access.is_organizer);
                                    @if can_manage_races || is_admin || is_organizer {
                                        a(class = "clean_button", href = uri!(crate::cal::edit_race(race.series, &race.event, race.id, Some(uri)))) : "Edit";
                                    } else if options.can_edit {
                                        @match race.schedule {
                                            RaceSchedule::Live { .. } => {
                                                @let all_teams_consented = restream_race.restream_consent_required || restream_race.teams_opt().map_or(true, |mut teams| teams.all(|team| team.restream_consent));
                                                @if all_teams_consented {
                                                    a(class = "clean_button", href = uri!(crate::cal::edit_race(restream_race.series, &restream_race.event, restream_race.id, Some(uri)))) : "Edit Restreams";
                                                }
                                            }
                                            RaceSchedule::Async { .. } | RaceSchedule::Unscheduled => {
                                                a(class = "clean_button", href = uri!(crate::cal::edit_race(restream_race.series, &restream_race.event, restream_race.id, Some(uri)))) : "Edit Restreams";
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        td {
                            @if race.is_ended() {
                                @match race.schedule {
                                    RaceSchedule::Live { .. } => {
                                        @let all_teams_consented = restream_race.restream_consent_required || restream_race.teams_opt().map_or(true, |mut teams| teams.all(|team| team.restream_consent));
                                        @if all_teams_consented && !restream_race.video_urls.is_empty() {
                                            @let signups = Signup::for_race(&mut *transaction, volunteer_race_id).await?;
                                            @let role_bindings = EffectiveRoleBinding::for_event(&mut *transaction, race.series, &race.event).await?;
                                            @let confirmed_signups = signups.iter()
                                                .filter(|signup| matches!(signup.status, VolunteerSignupStatus::Confirmed))
                                                .filter(|signup| role_bindings.iter().any(|binding| {
                                                    binding.id == signup.role_binding_id && restream_race.video_urls.contains_key(&binding.language)
                                                }))
                                                .collect::<Vec<_>>();

                                            @if !confirmed_signups.is_empty() {
                                                // Group bindings by language and check which languages have volunteers
                                                @let languages_with_volunteers = volunteer_signup_languages(&confirmed_signups, &role_bindings);

                                                // Pre-fetch all users into a HashMap for use in tooltips
                                                @let user_cache = {
                                                    let mut cache = HashMap::new();
                                                    let unique_user_ids = confirmed_signups.iter().map(|s| s.user_id).collect::<HashSet<_>>();
                                                    for user_id in unique_user_ids {
                                                        let user = User::from_id(&mut **transaction, user_id).await.ok().flatten();
                                                        cache.insert(user_id, user);
                                                    }
                                                    cache
                                                };

                                                @if languages_with_volunteers.len() == 1 {
                                                    // Single language: show volunteers with language abbreviation
                                                    @let language = *languages_with_volunteers.iter().next().unwrap();
                                                    @for binding in &role_bindings {
                                                        @if binding.language == language {
                                                            @let binding_signups = confirmed_signups.iter().filter(|s| s.role_binding_id == binding.id).collect::<Vec<_>>();
                                                            @if !binding_signups.is_empty() {
                                                                : binding.role_type_name;
                                                                : " (";
                                                                : language.short_code();
                                                                : ")";
                                                                : ": ";
                                                                @for (i, signup) in binding_signups.iter().enumerate() {
                                                                    @if i > 0 { : ", "; }
                                                                    : user_cache.get(&signup.user_id)
                                                                        .and_then(|opt| opt.as_ref())
                                                                        .map_or_else(|| signup.user_id.to_string(), |u| u.to_string());
                                                                }
                                                                br;
                                                            }
                                                        }
                                                    }
                                                } else if languages_with_volunteers.len() > 1 {
                                                    // Multiple languages: show languages as hoverable links
                                                    @for (lang_idx, language) in languages_with_volunteers.iter().enumerate() {
                                                        @if lang_idx > 0 { : ", "; }

                                                        @let tooltip_content = volunteer_signup_tooltip(&confirmed_signups, &role_bindings, *language, &user_cache);

                                                        span(class = "settings-link", data_tooltip = tooltip_content) {
                                                            : language.to_string();
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            : "no restream";
                                        }
                                    }
                                    RaceSchedule::Async { .. } => {
                                        : "no restream";
                                    }
                                    RaceSchedule::Unscheduled => {
                                        // Unscheduled live races: show nothing (empty)
                                    }
                                }
                            } else {
                                @match race.schedule {
                                    RaceSchedule::Live { .. } => {
                                        @let all_teams_consented = restream_race.restream_consent_required || restream_race.teams_opt().map_or(true, |mut teams| teams.all(|team| team.restream_consent));
                                        @if all_teams_consented {
                                            @let signups = Signup::for_race(&mut *transaction, volunteer_race_id).await?;
                                            @let pending_signups = signups.iter().filter(|s| matches!(s.status, VolunteerSignupStatus::Pending)).collect::<Vec<_>>();
                                            @let confirmed_signups = signups.iter().filter(|s| matches!(s.status, VolunteerSignupStatus::Confirmed)).collect::<Vec<_>>();

                                            @if !confirmed_signups.is_empty() || !pending_signups.is_empty() {
                                                @let role_bindings = EffectiveRoleBinding::for_event(&mut *transaction, race.series, &race.event).await?;

                                                // Group bindings by language and check which languages have volunteers
                                                @let languages_with_volunteers = volunteer_signup_languages(&confirmed_signups, &role_bindings);
                                                @let pending_open_signups = pending_signups.iter()
                                                    .copied()
                                                    .filter(|pending_signup| !confirmed_signups.iter().any(|confirmed_signup| confirmed_signup.role_binding_id == pending_signup.role_binding_id))
                                                    .collect::<Vec<_>>();
                                                @let pending_languages = volunteer_signup_languages(&pending_open_signups, &role_bindings);

                                                // Pre-fetch all users into a HashMap for use in tooltips
                                                @let user_cache = {
                                                    let mut cache = HashMap::new();
                                                    let unique_user_ids = confirmed_signups.iter().chain(pending_signups.iter()).map(|s| s.user_id).collect::<HashSet<_>>();
                                                    for user_id in unique_user_ids {
                                                        let user = User::from_id(&mut **transaction, user_id).await.ok().flatten();
                                                        cache.insert(user_id, user);
                                                    }
                                                    cache
                                                };

                                                @if languages_with_volunteers.len() == 1 {
                                                    // Single language: show volunteers with language abbreviation
                                                    @let language = *languages_with_volunteers.iter().next().unwrap();
                                                    @for binding in &role_bindings {
                                                        @if binding.language == language {
                                                            @let binding_signups = confirmed_signups.iter().filter(|s| s.role_binding_id == binding.id).collect::<Vec<_>>();
                                                            @if !binding_signups.is_empty() {
                                                                @let pending_binding_signups = pending_signups.iter().copied().filter(|s| s.role_binding_id == binding.id).collect::<Vec<_>>();
                                                                @if pending_binding_signups.is_empty() {
                                                                    : binding.role_type_name;
                                                                } else {
                                                                    span(class = "settings-link pending-link", data_tooltip = format!("Still pending: {}", volunteer_signup_names(&pending_binding_signups, &user_cache))) {
                                                                        : binding.role_type_name;
                                                                    }
                                                                }
                                                                : " (";
                                                                : language.short_code();
                                                                : "): ";
                                                                @for (i, signup) in binding_signups.iter().enumerate() {
                                                                    @if i > 0 { : ", "; }
                                                                    : user_cache.get(&signup.user_id)
                                                                        .and_then(|opt| opt.as_ref())
                                                                        .map_or_else(|| signup.user_id.to_string(), |u| u.to_string());
                                                                }
                                                                br;
                                                            }
                                                        }
                                                    }
                                                } else if languages_with_volunteers.len() > 1 {
                                                    // Multiple languages: show languages as hoverable links
                                                    @for (lang_idx, language) in languages_with_volunteers.iter().enumerate() {
                                                        @if lang_idx > 0 { : ", "; }

                                                        @let tooltip_content = confirmed_volunteer_signup_tooltip(&confirmed_signups, &pending_signups, &role_bindings, *language, &user_cache);

                                                        span(class = "settings-link", data_tooltip = tooltip_content) {
                                                            : language.to_string();
                                                        }
                                                    }
                                                }

                                                @for (lang_idx, language) in pending_languages.iter().enumerate() {
                                                    @if languages_with_volunteers.contains(language) {
                                                        @let pending_language_bindings = role_bindings.iter()
                                                            .filter(|binding| binding.language == *language)
                                                            .filter(|binding| pending_open_signups.iter().any(|signup| signup.role_binding_id == binding.id))
                                                            .collect::<Vec<_>>();
                                                        @for (binding_idx, binding) in pending_language_bindings.iter().enumerate() {
                                                            @if lang_idx > 0 || binding_idx > 0 || languages_with_volunteers.len() > 1 {
                                                                br;
                                                            }
                                                            @let pending_binding_signups = pending_open_signups.iter().copied().filter(|s| s.role_binding_id == binding.id).collect::<Vec<_>>();
                                                            span(class = "settings-link pending-link", data_tooltip = format!("Pending: {}", volunteer_signup_names(&pending_binding_signups, &user_cache))) {
                                                                : binding.role_type_name;
                                                                : " (";
                                                                : language.short_code();
                                                                : ") pending";
                                                            }
                                                        }
                                                    } else {
                                                        @if lang_idx > 0 || languages_with_volunteers.len() > 1 {
                                                            br;
                                                        }
                                                        @let pending_tooltip = volunteer_signup_tooltip(&pending_open_signups, &role_bindings, *language, &user_cache);
                                                        span(class = "settings-link pending-link", data_tooltip = pending_tooltip) {
                                                            : language.short_code().to_uppercase();
                                                            : " pending";
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            : "no restream";
                                        }
                                    }
                                    RaceSchedule::Async { .. } => {
                                        : "no restream";
                                    }
                                    RaceSchedule::Unscheduled => {
                                        // Unscheduled live races: show nothing (empty)
                                    }
                                }
                            }
                        }
                    }
                }
                @for row in options.concluded_asyncs {
                    tr {
                        td : "(async)";
                        td : &row.name;
                        @if has_games { td {} }
                        td(colspan = "6") : "(open)";
                        td {}
                        @if has_seeds || has_settings { td : &row.seed; }
                        @if has_buttons { td {} }
                        td : "no restream";
                    }
                }
            }
        }
    })
}

/// Progress of a race-import job started via [`import_races_post`], tracked in [`RaceImportJobs`]
/// so the triggering request can return immediately instead of blocking on the whole batch (which
/// can involve many sequential Discord API calls, one per match) and the client can poll for status.
#[derive(Clone)]
pub(crate) enum RaceImportStatus {
    Preparing(tokio::sync::watch::Receiver<String>),
    Review {
        races: Vec<Race>,
        skipped: Vec<(String, String)>,
    },
    Failed(String),
    Running {
        total: usize,
        completed: usize,
        failed: Vec<(String, String)>,
    },
    Done {
        total: usize,
        completed: usize,
        failed: Vec<(String, String)>,
        skipped: Vec<(String, String)>,
    },
}

impl RaceImportStatus {
    fn discovered(races: Vec<Race>, skipped: Vec<(String, String)>) -> Self {
        if races.is_empty() {
            Self::Done {
                total: 0,
                completed: 0,
                failed: Vec::new(),
                skipped,
            }
        } else {
            Self::Review { races, skipped }
        }
    }
}

#[derive(Clone)]
pub(crate) struct RaceImportJob {
    series: Series,
    event: String,
    status: RaceImportStatus,
}

impl RaceImportJob {
    fn for_event(&self, series: Series, event: &str) -> bool {
        self.series == series && self.event == event
    }

    /// Claim the reviewed batch before spawning work so repeated confirmations cannot start it twice.
    fn confirm(
        &mut self,
        series: Series,
        event: &str,
    ) -> Result<Option<(Vec<Race>, Vec<(String, String)>)>, Status> {
        if !self.for_event(series, event) {
            return Err(Status::NotFound);
        }
        let RaceImportStatus::Review { races, .. } = &self.status else {
            return Ok(None);
        };
        let running = RaceImportStatus::Running {
            total: races.len(),
            completed: 0,
            failed: Vec::new(),
        };
        let RaceImportStatus::Review { races, skipped } = mem::replace(&mut self.status, running)
        else {
            unreachable!()
        };
        Ok(Some((races, skipped)))
    }
}

/// In-memory job map for background race imports, analogous to `event::PracticeSeeds`. Entries are
/// retained for the process lifetime so repeated status-page reloads after completion stay safe.
pub(crate) type RaceImportJobs = Arc<tokio::sync::RwLock<HashMap<Uuid, RaceImportJob>>>;

const IGNORED_IMPORT_HELP: &str = "Check “Import as ignored” to save every game in that match without creating a Discord scheduling thread or notifying players. Unchecked matches import normally.";

pub(crate) async fn import_races_form(
    mut transaction: Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    discord_ctx: &DiscordCtx,
    config: &Config,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: event::Data<'_>,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Races, true)
        .await?;
    let form = match event.match_source() {
        MatchSource::Manual => html! {
            article {
                p : "This event has no source for importing races configured.";
            }
        },
        MatchSource::Challonge {
            community,
            tournament,
        } => {
            if event.auto_import {
                html! {
                    article {
                        p : "Races for this event are imported automatically every 5 minutes.";
                    }
                }
            } else if me.is_some() {
                let (races, skips) = challonge::races_to_import(
                    &mut transaction,
                    http_client,
                    config,
                    &event,
                    community,
                    tournament,
                )
                .await?;
                if races.is_empty() {
                    html! {
                        article {
                            @if skips.is_empty() {
                                p : "Challonge did not list any matches for this event.";
                            } else {
                                p : "There are no races to import. The following matches have been skipped:";
                                table {
                                    thead {
                                        tr {
                                            th : "Challonge match ID";
                                            th : "Reason";
                                        }
                                    }
                                    tbody {
                                        @for (set_id, reason) in skips {
                                            tr {
                                                td : set_id;
                                                td : reason.to_string();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let table = race_table(
                        &mut transaction,
                        Some(discord_ctx),
                        http_client,
                        &uri,
                        Some(&event),
                        RaceTableOptions {
                            show_multistreams: false,
                            can_edit: false,
                            show_restream_consent: false,
                            import_ctx: Some(ctx.clone()),
                            concluded_asyncs: &[],
                        },
                        &races,
                        None,
                        None,
                    )
                    .await?;
                    let errors = ctx.errors().collect_vec();
                    full_form(
                        uri!(import_races_post(event.series, &*event.event)),
                        csrf,
                        html! {
                            p : IGNORED_IMPORT_HELP;
                            : table;
                            p {
                                : "If some games of a multi-game match end up not being necessary, use ";
                                code : "/delete-after";
                                : " in the scheduling thread to delete them.";
                            }
                        },
                        errors,
                        "Import",
                    )
                }
            } else {
                html! {
                    article {
                        p {
                            a(href = uri!(auth::login(Some(uri!(import_races(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                            : " to import races.";
                        }
                    }
                }
            }
        }
        MatchSource::League => html! {
            article {
                p {
                    : "Races for this event are automatically imported from ";
                    a(href = "https://league.ootrandomizer.com/") : "league.ootrandomizer.com";
                    : ".";
                }
            }
        },
        MatchSource::StartGG(_) => {
            if event.auto_import {
                html! { article { p : "Races for this event are imported automatically every 5 minutes."; } }
            } else if me.is_some() {
                full_form(
                    uri!(import_races_post(event.series, &*event.event)),
                    csrf,
                    html! { p : "Load new matches from start.gg for review. Races and scheduling threads will only be created after you confirm the import."; },
                    ctx.errors().collect_vec(),
                    "Load matches",
                )
            } else {
                html! {
                    article {
                        p {
                            a(href = uri!(auth::login(Some(uri!(import_races(event.series, &*event.event)))))) : "Sign in or create a Hyrule Town Hall account";
                            : " to import races.";
                        }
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
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Import Races — {}", event.display_name),
        html! {
            : header;
            h2 : "Import races";
            : form;
        },
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/races/import")]
pub(crate) async fn import_races(
    config: &State<Config>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: String,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(import_races_form(
        transaction,
        http_client,
        &*discord_ctx.read().await,
        config,
        me,
        uri,
        csrf.as_ref(),
        event,
        Context::default(),
    )
    .await?)
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct ImportRacesForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = HashMap::new())]
    ignored: HashMap<String, bool>,
    #[field(default = HashMap::new())]
    is_qualifier: HashMap<String, bool>,
    #[field(default = HashMap::new())]
    qualifier_number: HashMap<String, i64>,
    #[field(default = HashMap::new())]
    phase: HashMap<String, String>,
    #[field(default = HashMap::new())]
    round: HashMap<String, String>,
    #[field(default = HashMap::new())]
    phase_round: HashMap<String, String>,
    #[field(default = HashMap::new())]
    game_count: HashMap<String, i16>,
}

impl ImportRacesForm {
    fn import_as_ignored(&self, source: &Source) -> bool {
        source
            .bracket_match_id()
            .is_some_and(|id| self.ignored.get(id) == Some(&true))
    }
}

#[rocket::post("/event/<series>/<event>/races/import", data = "<form>")]
pub(crate) async fn import_races_post(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    config: &State<Config>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    global_state: &State<Arc<racetime_bot::GlobalState>>,
    race_import_jobs: &State<RaceImportJobs>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, ImportRacesForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event.to_owned())
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if !event.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        form.context.push_error(form::Error::validation(
            "You must be an organizer to import races.",
        ));
    }
    // Reject invalid submissions before starting an import job.
    if form.context.errors().next().is_some() || form.value.is_none() {
        return Ok(RedirectOrContent::Content(
            import_races_form(
                transaction,
                http_client,
                &*discord_ctx.read().await,
                config,
                Some(me),
                uri,
                csrf.as_ref(),
                event,
                form.context,
            )
            .await?,
        ));
    }
    if let MatchSource::StartGG(event_slug) = event.match_source() {
        let event_slug = event_slug.to_owned();
        transaction.commit().await?;
        let job_id = Uuid::new_v4();
        let (progress, status) =
            tokio::sync::watch::channel("Preparing start.gg import…".to_owned());
        race_import_jobs.write().await.insert(
            job_id,
            RaceImportJob {
                series: event.series,
                event: event.event.to_string(),
                status: RaceImportStatus::Preparing(status),
            },
        );
        let pool = pool.inner().clone();
        let http_client = http_client.inner().clone();
        let config = config.inner().clone();
        let jobs = Arc::clone(race_import_jobs.inner());
        let redirect = Redirect::to(uri!(import_races_status(
            event.series,
            &*event.event,
            job_id.to_string()
        )));
        tokio::spawn(async move {
            let discovery = async {
                progress.send_replace("Waiting to fetch fresh start.gg matches…".to_owned());
                startgg::invalidate_event_sets(&event_slug).await;
                let mut transaction = pool.begin().await?;
                let (races, skips) = startgg::races_to_import(
                    &mut transaction,
                    &http_client,
                    &config,
                    &event,
                    &event_slug,
                    Some(&progress),
                )
                .await?;
                transaction.commit().await?;
                Ok::<_, Error>((
                    races,
                    skips
                        .into_iter()
                        .map(|(id, reason)| (id.to_string(), reason.to_string()))
                        .collect(),
                ))
            }
            .await;
            match discovery {
                Ok((races, skips)) => {
                    if let Some(job) = jobs.write().await.get_mut(&job_id) {
                        job.status = RaceImportStatus::discovered(races, skips);
                    }
                }
                Err(error) => {
                    log::warn!("start.gg race import discovery failed: {error}");
                    if let Some(job) = jobs.write().await.get_mut(&job_id) {
                        job.status = RaceImportStatus::Failed(error.to_string());
                    }
                }
            }
        });
        return Ok(RedirectOrContent::Redirect(redirect));
    }
    Ok(if let Some(ref value) = form.value {
        let races = match event.match_source() {
            MatchSource::Manual => {
                form.context.push_error(form::Error::validation(
                    "This event has no source for importing races configured.",
                ));
                Vec::default()
            }
            MatchSource::Challonge {
                community,
                tournament,
            } => {
                let (mut races, skips) = challonge::races_to_import(
                    &mut transaction,
                    http_client,
                    config,
                    &event,
                    community,
                    tournament,
                )
                .await?;
                if races.is_empty() {
                    if skips.is_empty() {
                        form.context.push_error(form::Error::validation(
                            "Challonge did not list any matches for this event.",
                        ));
                    } else {
                        form.context.push_error(form::Error::validation(
                            "There are no races to import. Some matches have been skipped.",
                        ));
                    }
                }
                for race in &mut races {
                    let Source::Challonge { ref id } = race.source else {
                        unreachable!("received non-Challonge race from challonge::races_to_import")
                    };
                    (race.phase, race.round) = if value
                        .phase_round
                        .get(id)
                        .is_none_or(|phase_round| phase_round.is_empty())
                    {
                        (
                            value
                                .phase
                                .get(id)
                                .filter(|phase| !phase.is_empty())
                                .map(|phase| phase.clone()),
                            value
                                .round
                                .get(id)
                                .filter(|round| !round.is_empty())
                                .map(|round| round.clone()),
                        )
                    } else {
                        sqlx::query!("SELECT phase, round FROM phase_round_options WHERE series = $1 AND event = $2", event.series as _, &event.event).fetch_all(&mut *transaction).await?
                            .into_iter()
                            .find(|row| format!("{} {}", row.phase, row.round) == value.phase_round[id])
                            .map(|row| (Some(row.phase), Some(row.round)))
                            .unwrap_or_else(|| (None, Some(value.phase_round[id].clone())))
                    };
                    race.ignored = value.import_as_ignored(&race.source);
                    race.is_qualifier = value.is_qualifier.get(id).copied().unwrap_or(false);
                    race.qualifier_number = race
                        .is_qualifier
                        .then(|| value.qualifier_number.get(id).copied().unwrap_or(1));
                    if race.qualifier_number.is_some_and(|number| number < 1) {
                        form.context.push_error(
                            form::Error::validation("Qualifier numbers must be positive.")
                                .with_name(format!("qualifier_number[{id}]")),
                        );
                    }
                    race.game = value.game_count.get(id).copied();
                }
                races
            }
            MatchSource::League => {
                form.context.push_error(form::Error::validation("Races for this event are automatically imported from league.ootrandomizer.com."));
                Vec::default()
            }
            MatchSource::StartGG(_) => unreachable!("start.gg discovery runs in the background"),
        };
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                import_races_form(
                    transaction,
                    http_client,
                    &*discord_ctx.read().await,
                    config,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    event,
                    form.context,
                )
                .await?,
            )
        } else {
            // Nothing written to `transaction` beyond this point, so release it before starting
            // the (potentially long-running, one-Discord-call-per-match) import work below.
            transaction.commit().await?;
            let job_id = Uuid::new_v4();
            race_import_jobs.write().await.insert(
                job_id,
                RaceImportJob {
                    series: event.series,
                    event: event.event.to_string(),
                    status: RaceImportStatus::Running {
                        total: races.len(),
                        completed: 0,
                        failed: Vec::default(),
                    },
                },
            );
            let pool = pool.inner().clone();
            let discord_ctx = discord_ctx.inner().clone();
            let race_import_lock = global_state.race_import_lock();
            let jobs = Arc::clone(race_import_jobs.inner());
            tokio::spawn(async move {
                run_race_import(
                    &pool,
                    &discord_ctx,
                    &race_import_lock,
                    &jobs,
                    job_id,
                    races,
                    Vec::new(),
                )
                .await;
            });
            let job_id = job_id.to_string();
            RedirectOrContent::Redirect(Redirect::to(uri!(import_races_status(
                event.series,
                &*event.event,
                job_id.as_str()
            ))))
        }
    } else {
        RedirectOrContent::Content(
            import_races_form(
                transaction,
                http_client,
                &*discord_ctx.read().await,
                config,
                Some(me),
                uri,
                csrf.as_ref(),
                event,
                form.context,
            )
            .await?,
        )
    })
}

#[rocket::get("/event/<series>/<event>/races/import/status/<job_id>")]
pub(crate) async fn import_races_status(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    race_import_jobs: &State<RaceImportJobs>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    job_id: &str,
) -> Result<RawHtml<String>, StatusOrError<event::Error>> {
    let job_id = Uuid::parse_str(job_id).map_err(|_| StatusOrError::Status(Status::NotFound))?;
    let job = race_import_jobs
        .read()
        .await
        .get(&job_id)
        .filter(|job| job.for_event(series, event))
        .cloned()
        .ok_or(StatusOrError::Status(Status::NotFound))?;

    let mut transaction = pool.begin().await?;
    let data = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    let header = data
        .header(&mut transaction, Some(&me), Tab::Races, true)
        .await?;
    let chests = data.chests().await?;
    let content = html! {
        : header;
        : race_import_status_content(&job.status);
        @if let RaceImportStatus::Review { ref races, .. } = job.status {
            form(action = uri!(import_races_confirm(series, event, job_id.to_string())), method = "post") {
                : csrf.as_ref();
                : race_table(
                    &mut transaction,
                    None,
                    http_client,
                    &uri,
                    Some(&data),
                    RaceTableOptions {
                        show_multistreams: false,
                        can_edit: false,
                        show_restream_consent: false,
                        import_ctx: Some(Context::default()),
                        concluded_asyncs: &[],
                    },
                    races,
                    None,
                    None,
                ).await?;
                div(class = "button-row race-actions") {
                    input(class = "button", type = "submit", value = "Confirm import");
                    a(class = "button", href = uri!(event::races(series, event))) : "Cancel";
                }
            }
        } else {
            div(class = "button-row race-actions") {
                a(class = "button", href = uri!(event::races(series, event))) : "Back to races";
            }
        }
    };
    Ok(page(
        transaction,
        &Some(me),
        &uri,
        PageStyle {
            chests,
            ..PageStyle::default()
        },
        "Import Races",
        content,
    )
    .await?)
}

#[rocket::post(
    "/event/<series>/<event>/races/import/confirm/<job_id>",
    data = "<form>"
)]
pub(crate) async fn import_races_confirm(
    pool: &State<PgPool>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    global_state: &State<Arc<racetime_bot::GlobalState>>,
    race_import_jobs: &State<RaceImportJobs>,
    me: User,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    job_id: &str,
    form: Form<Contextual<'_, ImportRacesForm>>,
) -> Result<Redirect, StatusOrError<event::Error>> {
    let job_id = Uuid::parse_str(job_id).map_err(|_| StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    let Some(value) = form.value.filter(|_| form.context.errors().next().is_none()) else {
        return Err(StatusOrError::Status(Status::Forbidden));
    };
    let mut transaction = pool.begin().await?;
    let data = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    if !data.organizers(&mut transaction).await?.contains(&me) && !me.is_global_admin() {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    transaction.commit().await?;
    let batch = {
        let mut jobs = race_import_jobs.write().await;
        let job = jobs
            .get_mut(&job_id)
            .ok_or(StatusOrError::Status(Status::NotFound))?;
        job.confirm(series, event).map_err(StatusOrError::Status)?
    };
    if let Some((mut races, skipped)) = batch {
        for race in &mut races {
            race.ignored = value.import_as_ignored(&race.source);
        }
        let pool = pool.inner().clone();
        let discord_ctx = discord_ctx.inner().clone();
        let race_import_lock = global_state.race_import_lock();
        let jobs = Arc::clone(race_import_jobs.inner());
        tokio::spawn(async move {
            run_race_import(
                &pool,
                &discord_ctx,
                &race_import_lock,
                &jobs,
                job_id,
                races,
                skipped,
            )
            .await;
        });
    }
    Ok(Redirect::to(uri!(import_races_status(
        series,
        event,
        job_id.to_string()
    ))))
}

fn race_import_status_content(status: &RaceImportStatus) -> RawHtml<String> {
    html! {
        @if matches!(status, RaceImportStatus::Preparing(_) | RaceImportStatus::Running { .. }) {
            script { : "setTimeout(function(){ location.reload(); }, 2000);"; }
        }
        article {
            @match status {
                RaceImportStatus::Preparing(progress) => {
                    h2 : "Loading matches…";
                    progress(aria_label = "Preparing race import") {}
                    p(role = "status") : progress.borrow().clone();
                    p : "You will be able to review the matches before confirming the import. No races or scheduling threads have been created.";
                    p : "This page will refresh automatically.";
                }
                RaceImportStatus::Review { races, skipped } => {
                    h2 : "Review race import";
                    p : format!("{} new matches are ready to import.", races.len());
                    p : IGNORED_IMPORT_HELP;
                    @if !skipped.is_empty() {
                        details {
                            summary : format!("{} matches skipped", skipped.len());
                            ul {
                                @for (label, reason) in skipped {
                                    li : format!("{label}: {reason}");
                                }
                            }
                        }
                    }
                }
                RaceImportStatus::Failed(error) => {
                    h2 : "Race Import Failed";
                    p : error;
                    p : "No races were imported. Return to the races tab to try again.";
                }
                RaceImportStatus::Running { total, completed, failed } => {
                    h2 : "Importing Races…";
                    progress(value = (completed + failed.len()).to_string(), max = (*total).max(1).to_string(), aria_label = "Importing matches") {}
                    p(role = "status") : format!("{completed} of {total} matches imported; {} failed.", failed.len());
                    p : "This page will refresh automatically.";
                }
                RaceImportStatus::Done { total, completed, failed, skipped } => {
                    h2 : if *total == 0 { "No new matches to import" } else { "Race Import Complete" };
                    p : format!("{completed} of {total} matches imported.");
                    @if *total == 0 && skipped.is_empty() {
                        p : "The bracket provider did not list any matches for this event.";
                    }
                    @if !failed.is_empty() {
                        p : "The following matches could not be imported:";
                        ul {
                            @for (label, error) in failed {
                                li : format!("{label}: {error}");
                            }
                        }
                        p : "You can try importing again — matches that already imported successfully will be skipped.";
                    }
                    @if !skipped.is_empty() {
                        details {
                            summary : format!("{} matches skipped", skipped.len());
                            ul {
                                @for (label, reason) in skipped {
                                    li : format!("{label}: {reason}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn run_race_import(
    pool: &PgPool,
    discord_ctx: &RwFuture<DiscordCtx>,
    race_import_lock: &Arc<Mutex<()>>,
    jobs: &RaceImportJobs,
    job_id: Uuid,
    races: Vec<Race>,
    skipped: Vec<(String, String)>,
) {
    if races.is_empty() {
        if let Some(job) = jobs.write().await.get_mut(&job_id) {
            job.status = RaceImportStatus::Done {
                total: 0,
                completed: 0,
                failed: Vec::new(),
                skipped,
            };
        }
        return;
    }
    lock!(race_import_lock = race_import_lock; {
        if let Some(job) = jobs.write().await.get_mut(&job_id) {
            job.status = RaceImportStatus::Running {
                total: races.len(), completed: 0, failed: Vec::new(),
            };
        }
        for race in races {
            let label = format!("{:?}", race.source);
            let result = import_race(pool, discord_ctx, race).await;
            let mut jobs = jobs.write().await;
            if let Some(RaceImportJob { status: RaceImportStatus::Running { completed, failed, .. }, .. }) = jobs.get_mut(&job_id) {
                match result {
                    Ok(()) => *completed += 1,
                    Err(e) => failed.push((label, e.to_string())),
                }
            }
        }
    });
    let mut jobs = jobs.write().await;
    if let Some(RaceImportJob { status, .. }) = jobs.get_mut(&job_id)
        && let RaceImportStatus::Running {
            total,
            completed,
            failed,
        } = status
    {
        *status = RaceImportStatus::Done {
            total: *total,
            completed: *completed,
            failed: mem::take(failed),
            skipped,
        };
    }
}

/// Imports a single match (and all of its games) in its own transaction, committing as soon as
/// this match is saved. This keeps a failure partway through a larger batch from rolling back
/// matches that already imported successfully, and lets already-imported matches be visible
/// (and usable by race room commands) without waiting for the rest of the batch.
async fn import_race(
    pool: &PgPool,
    discord_ctx: &RwFuture<DiscordCtx>,
    race: Race,
) -> Result<(), event::Error> {
    let mut transaction = pool.begin().await?;
    // Race discovery happens before background manual jobs acquire race_import_lock. Recheck under
    // that lock before creating the Discord thread so a queued job cannot import a stale result.
    let already_imported = match &race.source {
        Source::Challonge { id } => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM races WHERE challonge_match = $1)",
            )
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?
        }
        Source::StartGG { set, .. } => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM races WHERE startgg_set = $1)",
            )
            .bind(set)
            .fetch_one(&mut *transaction)
            .await?
        }
        Source::Manual
        | Source::League { .. }
        | Source::Sheet { .. }
        | Source::SpeedGaming { .. } => false,
    };
    if already_imported {
        transaction.commit().await?;
        return Ok(());
    }
    let game_count = race.game.unwrap_or(1);
    if game_count < 1 {
        return Err(sqlx::Error::Protocol("A match must have at least one game.".into()).into());
    }
    let mut races = Vec::new();
    for game in 1..=game_count {
        races.push(Race {
            id: Id::<Races>::new(&mut transaction).await?,
            game: (game_count > 1).then_some(game),
            draft: race.draft.as_ref().filter(|_| game == 1).cloned(),
            scheduling_thread: None,
            ..race.clone()
        });
    }
    if race.ignored {
        for game in &races {
            game.save(&mut transaction).await?;
        }
    } else {
        transaction = discord_bot::create_scheduling_thread(
            &*discord_ctx.read().await,
            transaction,
            &mut races,
            game_count,
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AutoImportError {
    #[error(transparent)]
    Calendar(#[from] Error),
    #[error(transparent)]
    Discord(#[from] discord_bot::Error),
    #[error(transparent)]
    Event(#[from] event::Error),
    #[error(transparent)]
    EventData(#[from] event::DataError),
    #[error(transparent)]
    Serenity(#[from] serenity::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    StartGG(#[from] startgg::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("HTTP error{}: {}", if let Some(url) = .0.url() { format!(" at {url}") } else { String::default() }, .0)]
    Http(#[from] reqwest::Error),
}

impl IsNetworkError for AutoImportError {
    fn is_network_error(&self) -> bool {
        match self {
            Self::Calendar(e) => e.is_network_error(),
            Self::Discord(_) => false,
            Self::Event(e) => e.is_network_error(),
            Self::EventData(_) => false,
            Self::Serenity(_) => false,
            Self::Sql(_) => false,
            Self::StartGG(e) => e.is_network_error(),
            Self::Url(_) => false,
            Self::Wheel(e) => e.is_network_error(),
            Self::Http(e) => e.is_network_error(),
        }
    }
}

fn record_startgg_preload(
    failed: &mut HashSet<(String, bool)>,
    (event_slug, phase_seeds): (String, bool),
    result: Result<(), startgg::Error>,
) -> Result<(), startgg::Error> {
    if let Err(e) = result {
        if e.is_network_error() {
            return Err(e);
        }
        log::warn!("skipping start.gg import for slug {event_slug:?}: {e}");
        failed.insert((event_slug, phase_seeds));
    }
    Ok(())
}

async fn auto_import_races_inner(
    db_pool: PgPool,
    http_client: reqwest::Client,
    config: Config,
    mut shutdown: rocket::Shutdown,
    discord_ctx: RwFuture<DiscordCtx>,
    new_room_lock: Arc<Mutex<()>>,
    race_import_lock: Arc<Mutex<()>>,
) -> Result<(), AutoImportError> {
    loop {
        // Refresh potentially slow, rate-limited start.gg pages before serializing imports. This
        // only warms the query cache, so it cannot race to create duplicate scheduling threads.
        let startgg_event_slugs = {
            let mut transaction = db_pool.begin().await?;
            let events = sqlx::query!(
                r#"
                SELECT url AS "url!", startgg_bracket_draft_seeding
                FROM events
                WHERE auto_import AND (end_time IS NULL OR end_time > NOW()) AND url IS NOT NULL
            "#
            )
            .fetch_all(&mut *transaction)
            .await?;
            transaction.commit().await?;
            events.into_iter()
                .map(|row| Url::parse(&row.url).map(|url| (url, row.startgg_bracket_draft_seeding)))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|(url, _)| matches!(url.host_str(), Some("start.gg" | "www.start.gg")))
                .map(|(url, phase_seeds)| (url.path()[1..].to_owned(), phase_seeds))
                .collect::<HashSet<_>>()
        };
        let mut failed_preloads = HashSet::new();
        for (event_slug, phase_seeds) in startgg_event_slugs {
            let result = startgg::preload_event_sets(&http_client, &config, &event_slug, phase_seeds).await;
            record_startgg_preload(&mut failed_preloads, (event_slug, phase_seeds), result)?;
        }

        lock!(race_import_lock = race_import_lock; {
            let mut transaction = db_pool.begin().await?;
            for row in sqlx::query!(
                r#"SELECT series, event FROM events WHERE (auto_import OR $1) AND (end_time IS NULL OR end_time > NOW())"#,
                speedgaming_export::LEGACY_IMPORT_ENABLED,
            ).fetch_all(&mut *transaction).await? {
                let series = match row.series.parse::<Series>() {
                    Ok(s) => s,
                    Err(()) => {
                        log::warn!("skipping event with unknown series {:?}: {}", row.series, row.event);
                        continue
                    }
                };
                let event = event::Data::new(&mut transaction, series, row.event).await?.expect("event deleted during transaction");
                if event.auto_import {
                    match event.match_source() {
                        MatchSource::Manual => {}
                        MatchSource::Challonge { community, tournament } => {
                            let (races, _) = challonge::races_to_import(&mut transaction, &http_client, &config, &event, community, tournament).await?;
                            for race in races {
                                import_race(&db_pool, &discord_ctx, race).await?;
                            }
                        }
                        MatchSource::League => if event.is_started(&mut transaction).await? {
                            lock!(new_room_lock = new_room_lock; {
                            let mut races = Vec::default();
                            for id in sqlx::query_scalar!(r#"SELECT id AS "id: Id<Races>" FROM races WHERE series = $1 AND event = $2"#, event.series as _, &event.event).fetch_all(&mut *transaction).await? {
                                races.push(Race::from_id(&mut transaction, &http_client, id).await?);
                            }
                            let schedule = http_client.get("https://league.ootrandomizer.com/scheduleJson")
                                .send().await?
                                .detailed_error_for_status().await?
                                .json_with_text_in_error::<league::Schedule>().await?;
                            for match_data in schedule.matches {
                                if match_data.id <= 938 { continue } // seasons 5 to 8
                                let mut new_race = Race {
                                    is_qualifier: false,
                                    qualifier_number: None,
                                    id: Id::dummy(),
                                    series: event.series,
                                    event: event.event.to_string(),
                                    source: Source::League { id: match_data.id },
                                    entrants: Entrants::Two([
                                        match_data.player_a.into_entrant(&http_client).await?,
                                        match_data.player_b.into_entrant(&http_client).await?,
                                    ]),
                                    phase: None,
                                    round: Some(match_data.division),
                                    game: None,
                                    scheduling_thread: None,
                                    schedule: RaceSchedule::Live {
                                        start: match_data.time_utc,
                                        end: None,
                                        room: None,
                                    },
                                    schedule_updated_at: None,
                                    fpa_invoked: false,
                                    breaks_used: false,
                                    draft: None,
                                    seed: seed::Data::default(),
                                    video_urls: if let Ok(twitch_username) = match_data.restreamers.iter().filter_map(|restreamer| restreamer.twitch_username.as_ref()).exactly_one() { //TODO notify on multiple restreams
                                        iter::once((match_data.restream_language.unwrap_or(English), Url::parse(&format!("https://twitch.tv/{twitch_username}"))?)).collect()
                                    } else {
                                        HashMap::default()
                                    },
                                    restreamers: if_chain! {
                                        if let Ok(restreamer) = match_data.restreamers.into_iter().exactly_one(); //TODO notify on multiple restreams
                                        if let Some(racetime_id) = restreamer.racetime_id(&http_client).await?;
                                        then {
                                            iter::once((match_data.restream_language.unwrap_or(English), racetime_id)).collect()
                                        } else {
                                            HashMap::default()
                                        }
                                    },
                                    last_edited_by: None,
                                    last_edited_at: None,
                                    ignored: match match_data.status {
                                        league::MatchStatus::Canceled => true,
                                        league::MatchStatus::Confirmed => false,
                                    },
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
                                };
                                if let Some(race) = races.iter_mut().find(|race| if let Source::League { id } = race.source { id == match_data.id } else { false }) {
                                    if !race.schedule_locked {
                                        let is_upcoming = !race.has_any_room(); // stop automatically updating certain fields once a room is open
                                        *race = Race {
                                            is_qualifier: race.is_qualifier,
                                            qualifier_number: race.qualifier_number,
                                            id: race.id,
                                            schedule: if is_upcoming { new_race.schedule } else { mem::take(&mut race.schedule) },
                                            schedule_updated_at: race.schedule_updated_at,
                                            seed: mem::take(&mut race.seed),
                                            video_urls: if is_upcoming { new_race.video_urls } else { mem::take(&mut race.video_urls) },
                                            restreamers: if is_upcoming { new_race.restreamers } else { mem::take(&mut race.restreamers) },
                                            last_edited_at: race.last_edited_at,
                                            last_edited_by: race.last_edited_by,
                                            notified: race.notified,
                                            ..new_race
                                        };
                                    }
                                    race
                                } else {
                                    new_race.id = Id::<Races>::new(&mut transaction).await?;
                                    races.push(new_race);
                                    races.last_mut().expect("just pushed")
                                }.save(&mut transaction).await?;
                            }
                            transaction.commit().await?;
                            });
                            transaction = db_pool.begin().await?;
                        },
                        // Retry failed queries on the next pass, outside the import lock.
                        MatchSource::StartGG(slug) if failed_preloads.contains(&(slug.to_owned(), event.startgg_bracket_draft_seeding)) => {}
                        MatchSource::StartGG(event_slug) => loop {
                            let import_started_at = Instant::now();
                            match startgg::races_to_import(&mut transaction, &http_client, &config, &event, event_slug, None).await {
                                Ok((races, skips)) => {
                                    let set_count = races.len() + skips.len();
                                    let new_race_count = races.len();
                                    for race in races {
                                        import_race(&db_pool, &discord_ctx, race).await?;
                                    }
                                    let import_duration = import_started_at.elapsed();
                                    if import_duration >= Duration::from_secs(10) {
                                        eprintln!("automatic start.gg race import for {}/{} ({event_slug}) processed {set_count} sets ({new_race_count} new) in {}", event.series.slug(), &event.event, English.format_duration(import_duration, true));
                                    }
                                    break
                                }
                                Err(Error::UnknownTeamStartGG(entrant)) => {
                                    let entrant_display = entrant.to_string();
                                    let notification_msg: Option<String> = 'resolve: {
                                        let response = startgg::query_cached::<startgg::TeamMembersQuery>(&http_client, &config.startgg, startgg::team_members_query::Variables { entrant: entrant.clone() }).await?;
                                        let startgg::team_members_query::ResponseData {
                                            entrant: Some(startgg::team_members_query::TeamMembersQueryEntrant {
                                                name: entrant_name,
                                                participants: Some(participants),
                                            }),
                                        } = response else {
                                            break 'resolve Some(format!("start.gg team ID {entrant_display} is not associated with a Hyrule Town Hall team (event {}/{}, slug: {event_slug})", event.series.slug(), &event.event));
                                        };
                                        let gamer_tags = participants.iter().flatten()
                                            .filter_map(|p| p.gamer_tag.clone())
                                            .collect::<Vec<_>>();
                                        let team_info = {
                                            let tags = gamer_tags.join(", ");
                                            match entrant_name.as_deref() {
                                                Some(n) if !tags.is_empty() => format!("{n} ({tags})"),
                                                Some(n) => n.to_owned(),
                                                None if !tags.is_empty() => tags,
                                                None => entrant_display.clone(),
                                            }
                                        };
                                        let make_msg = || format!("start.gg team {team_info} (ID: {entrant_display}) is not associated with a Hyrule Town Hall team (event {}/{}, slug: {event_slug})", event.series.slug(), &event.event);
                                        let Ok(startgg::team_members_query::TeamMembersQueryEntrantParticipants {
                                            gamer_tag: _,
                                            user: Some(startgg::team_members_query::TeamMembersQueryEntrantParticipantsUser { //TODO if user is None, this is a participant without a start.gg account, match on display name or DM Fenhl about connecting manually, don't return error
                                                id: Some(user_id),
                                            }),
                                        }) = participants.into_iter().filter_map(identity).exactly_one() else { break 'resolve Some(make_msg()) };
                                        let Some(user) = User::from_startgg(&mut *transaction, user_id).await? else { break 'resolve Some(make_msg()) };
                                        let Some(team) = Team::from_event_and_member(&mut transaction, event.series, &event.event, user.id).await? else { break 'resolve Some(make_msg()) };
                                        sqlx::query!("UPDATE teams SET startgg_id = $1 WHERE id = $2", entrant as _, team.id as _).execute(&mut *transaction).await?;
                                        transaction.commit().await?;
                                        transaction = db_pool.begin().await?;
                                        None
                                    };
                                    if let Some(msg) = notification_msg {
                                        eprintln!("midos-house: {msg}");
                                        if let Ok(dm) = discord_bot::ADMIN_USER.create_dm_channel(&*discord_ctx.read().await).await {
                                            let _ = dm.say(&*discord_ctx.read().await, &msg).await;
                                        }
                                        break
                                    }
                                }
                                Err(e) => {
                                    let e = AutoImportError::from(e);
                                    if e.is_network_error() { return Err(e) }
                                    log::warn!("skipping start.gg import for {}/{} ({}): {e}", event.series.slug(), &event.event, event_slug);
                                    break
                                }
                            }
                        }
                    }
                }
                if speedgaming_export::LEGACY_IMPORT_ENABLED && let Some(ref speedgaming_slug) = event.speedgaming_slug {
                    lock!(new_room_lock = new_room_lock; {
                    let schedule = match sgl::schedule(&http_client, speedgaming_slug).await {
                        Ok(s) => s,
                        Err(e) => {
                            let e = AutoImportError::from(e);
                            if e.is_network_error() { return Err(e) }
                            log::warn!("skipping speedgaming import for {}/{} ({}): {e}", event.series.slug(), &event.event, speedgaming_slug);
                            continue;
                        }
                    };
                    let races = Race::for_event(&mut transaction, &http_client, &event).await?;
                    let (mut existing_races, mut unassigned_races) = races.into_iter().partition::<Vec<_>, _>(|race| matches!(race.source, Source::SpeedGaming { .. }));
                    existing_races.sort_unstable_by_key(|race| {
                        let Source::SpeedGaming { id } = race.source else { unreachable!("partitioned above") };
                        id
                    });
                    let disambiguation_messages = sqlx::query_scalar!(
                        "SELECT speedgaming_id FROM speedgaming_disambiguation_messages WHERE speedgaming_id = ANY($1) ORDER BY speedgaming_id ASC",
                        &schedule.iter().flat_map(|restream| restream.matches()).map(|restream_match| restream_match.id).collect_vec(),
                    ).fetch_all(&mut *transaction).await?;
                    for restream in schedule {
                        for restream_match in restream.matches() {
                            if let Ok(idx) = existing_races.binary_search_by_key(&restream_match.id, |race| {
                                let Source::SpeedGaming { id } = race.source else { unreachable!("partitioned above") };
                                id
                            }) {
                                // this match is already assigned to a race, update it in case it got rescheduled or its restream info got changed
                                let race = &mut existing_races[idx];
                                restream.update_race(race, restream_match.id)?;
                                race.save(&mut transaction).await?;
                            } else if disambiguation_messages.binary_search(&restream_match.id).is_ok() {
                                // this match is pending manual assignment, ignore it for now
                            } else {
                                let mut matching_races = Vec::default();
                                for (idx, race) in unassigned_races.iter().enumerate() {
                                    if restream_match.matches(&mut transaction, &http_client, race).await? {
                                        matching_races.push((idx, race));
                                    }
                                }
                                match matching_races.into_iter().at_most_one() {
                                    Ok(None) => {
                                        if let Some(organizer_channel) = event.discord_organizer_channel {
                                            let msg = MessageBuilder::default()
                                                .push("could not find any races matching SpeedGaming match ")
                                                .push_mono(restream_match.id.to_string())
                                                .push(" (")
                                                .push_safe(restream_match.to_string())
                                                .push(')')
                                                //TODO instructions for how to fix?
                                                .build();
                                            let notification = organizer_channel.say(&*discord_ctx.read().await, msg).await?;
                                            sqlx::query!(
                                                "INSERT INTO speedgaming_disambiguation_messages (speedgaming_id, message_id) VALUES ($1, $2)",
                                                restream_match.id, PgSnowflake(notification.id) as _,
                                            ).execute(&mut *transaction).await?;
                                        }
                                    }
                                    Ok(Some((idx, _))) => {
                                        let mut race = unassigned_races.swap_remove(idx);
                                        restream.update_race(&mut race, restream_match.id)?;
                                        race.save(&mut transaction).await?;
                                    }
                                    Err(races) => {
                                        if let Some(organizer_channel) = event.discord_organizer_channel {
                                            let msg = MessageBuilder::default()
                                                .push("found multiple races matching SpeedGaming match ")
                                                .push_mono(restream_match.id.to_string())
                                                .push(" (")
                                                .push_safe(restream_match.to_string())
                                                .push("), please select one to assign it to:")
                                                .build();
                                            let mut options = Vec::with_capacity(races.size_hint().0);
                                            for (_, race) in races {
                                                let info_prefix = format!("{}{}{}",
                                                    race.phase.as_deref().unwrap_or(""),
                                                    if race.phase.is_none() || race.round.is_none() { "" } else { " " },
                                                    race.round.as_deref().unwrap_or(""),
                                                );
                                                let summary = match race.entrants {
                                                    Entrants::Open | Entrants::Count { .. } => if info_prefix.is_empty() { format!("Untitled Race") } else { info_prefix },
                                                    Entrants::Named(ref entrants) => format!("{info_prefix}{}{entrants}", if info_prefix.is_empty() { "" } else { ": " }),
                                                    Entrants::Two([ref team1, ref team2]) => format!(
                                                        "{info_prefix}{}{} vs {}",
                                                        if info_prefix.is_empty() { "" } else { ": " },
                                                        team1.name(&mut transaction, &*discord_ctx.read().await).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                                                        team2.name(&mut transaction, &*discord_ctx.read().await).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                                                    ),
                                                    Entrants::Three([ref team1, ref team2, ref team3]) => format!(
                                                        "{info_prefix}{}{} vs {} vs {}",
                                                        if info_prefix.is_empty() { "" } else { ": " },
                                                        team1.name(&mut transaction, &*discord_ctx.read().await).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                                                        team2.name(&mut transaction, &*discord_ctx.read().await).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                                                        team3.name(&mut transaction, &*discord_ctx.read().await).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                                                    ),
                                                    Entrants::Many(ref teams) => format!("{info_prefix}{}{} entrants", if info_prefix.is_empty() { "" } else { ": " }, teams.len()),
                                                };
                                                options.push(CreateSelectMenuOption::new(if let Some(game) = race.game {
                                                    format!("{summary}, game {game}")
                                                } else {
                                                    summary
                                                }, race.id.to_string()));
                                            }
                                            let notification = organizer_channel.send_message(&*discord_ctx.read().await, CreateMessage::default()
                                                .content(msg)
                                                .select_menu(
                                                    CreateSelectMenu::new(format!("sgdisambig_{}", restream_match.id), CreateSelectMenuKind::String { options })
                                                        .placeholder("Select Race")
                                                )
                                            ).await?;
                                            sqlx::query!(
                                                "INSERT INTO speedgaming_disambiguation_messages (speedgaming_id, message_id) VALUES ($1, $2)",
                                                restream_match.id, PgSnowflake(notification.id) as _,
                                            ).execute(&mut *transaction).await?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    transaction.commit().await?;
                    });
                    transaction = db_pool.begin().await?;
                }
            }
            transaction.commit().await?;
        });
        select! {
            () = &mut shutdown => break,
            () = sleep(Duration::from_secs(60)) => {}
        }
    }
    Ok(())
}

/// Ensures that races exist for the next two occurrences of each active weekly schedule.
///
/// This is called both from the `weekly_race_manager` background task
/// (to create races proactively before the room-opening window).
pub(crate) async fn ensure_weekly_races(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Race>, Error> {
    let weekly_schedules = WeeklySchedule::for_event(&mut *transaction, series, event).await?;
    let mut created = Vec::new();
    for ws in weekly_schedules.iter().filter(|s| s.active) {
        let next_weekly = ws.next_after(now);
        let weekly_after = ws.next_after(next_weekly);
        let frequency_label = match ws.frequency_days {
            7 => "Weekly",
            14 => "Biweekly",
            28 | 30 => "Monthly",
            _ => "Weekly",
        };
        let round = format!("{} {frequency_label}", ws.name);
        for weekly_time in [next_weekly, weekly_after] {
            let start = weekly_time.to_utc();
            let exists = sqlx::query_scalar!(
                r#"SELECT EXISTS(SELECT 1 FROM races WHERE series = $1 AND event = $2 AND start = $3 AND round = $4) AS "exists!""#,
                series as _,
                event,
                start,
                round,
            )
            .fetch_one(&mut **transaction)
            .await?;
            if !exists {
                let schedule = RaceSchedule::Live {
                    start,
                    end: None,
                    room: None,
                };
                let race = Race {
                    is_qualifier: false,
                    qualifier_number: None,
                    id: Id::new(&mut *transaction).await?,
                    series,
                    event: event.to_owned(),
                    source: Source::Manual,
                    entrants: Entrants::Open,
                    phase: None,
                    round: Some(round.clone()),
                    game: None,
                    scheduling_thread: None,
                    schedule_updated_at: None,
                    fpa_invoked: false,
                    breaks_used: false,
                    draft: None,
                    seed: seed::Data::default(),
                    video_urls: HashMap::default(),
                    restreamers: HashMap::default(),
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
                    schedule,
                };
                race.save(&mut *transaction).await?;
                created.push(race);
            }
        }
    }
    Ok(created)
}

/// Handles a weekly racetime.gg room being auto-cancelled due to no entrants joining.
pub(crate) async fn auto_ignore_past_weekly_races(
    transaction: &mut Transaction<'_, Postgres>,
    series: Series,
    event: &str,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let cutoff = now - series.default_race_duration() - TimeDelta::hours(6);
    let weekly_schedules = WeeklySchedule::for_event(&mut *transaction, series, event).await?;
    for schedule in weekly_schedules.iter().filter(|s| s.active) {
        let round = schedule.round_name();
        sqlx::query!(
            "UPDATE races SET ignored = true \
             WHERE series = $1 AND event = $2 AND round = $3 \
             AND start IS NOT NULL AND start < $4 \
             AND end_time IS NULL AND NOT ignored",
            series as _,
            event,
            round,
            cutoff,
        )
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

/// Auto-ignores past custom title races that don't open a room, since they have no racetime.gg
/// bot lifecycle to trigger cleanup. Uses an 8-hour cutoff after start to cover the longest races.
pub(crate) async fn auto_ignore_past_custom_races(
    transaction: &mut Transaction<'_, Postgres>,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let cutoff = now - TimeDelta::hours(8);
    sqlx::query!(
        "UPDATE races SET ignored = true, end_time = start + INTERVAL '8 hours' \
         WHERE custom_title IS NOT NULL AND NOT custom_create_room \
         AND start IS NOT NULL AND start < $1 \
         AND end_time IS NULL AND NOT ignored",
        cutoff,
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Records terminal racetime.gg timestamps for generated weekly races.
///
/// Other races are finalized by their room bot. In particular, a cancelled
/// tournament room may need to be restarted and must remain otherwise untouched.
pub(crate) async fn reconcile_weekly_racetime_room_statuses(
    db_pool: &PgPool,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    let rooms = sqlx::query!(
        r#"
        SELECT races.id AS "id: Id<Races>", races.room AS "room!"
        FROM races
        WHERE NOT races.ignored
        AND races.room IS NOT NULL
        AND races.end_time IS NULL
        AND races.start <= NOW()
        AND EXISTS (
            SELECT 1
            FROM weekly_schedules ws
            WHERE ws.series = races.series
            AND ws.event = races.event
            AND races.round = ws.name || ' ' || CASE ws.frequency_days
                WHEN 14 THEN 'Biweekly'
                WHEN 28 THEN 'Monthly'
                WHEN 30 THEN 'Monthly'
                ELSE 'Weekly'
            END
        )
    "#
    )
    .fetch_all(db_pool)
    .await?;
    for room in rooms {
        let response = match http_client
            .get(format!("{}/data", room.room))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                log::warn!("failed to refresh racetime room {}: {error}", room.room);
                continue;
            }
        };
        let response = match response.detailed_error_for_status().await {
            Ok(response) => response,
            Err(error) => {
                log::warn!("failed to refresh racetime room {}: {error}", room.room);
                continue;
            }
        };
        let data = match response.json_with_text_in_error::<RaceData>().await {
            Ok(data) => data,
            Err(error) => {
                log::warn!("failed to decode racetime room {}: {error}", room.room);
                continue;
            }
        };
        if !matches!(
            data.status.value,
            RaceStatusValue::Cancelled | RaceStatusValue::Finished
        ) {
            continue;
        }
        let terminal_at = data.ended_at.unwrap_or_else(Utc::now);
        sqlx::query!(
            "UPDATE races SET end_time = $1 WHERE id = $2 AND end_time IS NULL",
            terminal_at,
            room.id as _,
        )
        .execute(db_pool)
        .await?;
    }
    Ok(())
}

pub(crate) async fn auto_import_races(
    db_pool: PgPool,
    http_client: reqwest::Client,
    config: Config,
    shutdown: rocket::Shutdown,
    discord_ctx: RwFuture<DiscordCtx>,
    new_room_lock: Arc<Mutex<()>>,
    race_import_lock: Arc<Mutex<()>>,
) -> Result<(), AutoImportError> {
    let mut last_crash = Instant::now();
    let mut wait_time = Duration::from_secs(1);
    loop {
        match auto_import_races_inner(
            db_pool.clone(),
            http_client.clone(),
            config.clone(),
            shutdown.clone(),
            discord_ctx.clone(),
            new_room_lock.clone(),
            race_import_lock.clone(),
        )
        .await
        {
            Ok(()) => break Ok(()),
            Err(AutoImportError::Discord(discord_bot::Error::UninitializedDiscordGuild(
                guild_id,
            ))) => {
                let wait_time = Duration::from_secs(60);
                eprintln!(
                    "failed to auto-import races for uninitialized Discord guild {guild_id} (retrying in {})",
                    English.format_duration(wait_time, true)
                );
                sleep(wait_time).await;
            }
            Err(e) if e.is_network_error() => {
                if last_crash.elapsed() >= Duration::from_secs(60 * 60 * 24) {
                    wait_time = Duration::from_secs(1); // reset wait time after no crash for a day
                } else {
                    wait_time *= 2; // exponential backoff
                }
                if wait_time >= Duration::from_secs(2 * 60) {
                    eprintln!(
                        "failed to auto-import races (retrying in {}): {e} ({e:?})",
                        English.format_duration(wait_time, true)
                    );
                    if wait_time >= Duration::from_secs(10 * 60) {
                        log::error!(
                            "failed to auto-import races (retrying in {}): {e} ({e:?})",
                            English.format_duration(wait_time, true)
                        );
                    }
                }
                sleep(wait_time).await;
                last_crash = Instant::now();
            }
            Err(e) => {
                log::error!("failed to auto-import races: {e} ({e:?})");
                break Err(e);
            }
        }
    }
}

#[rocket::get("/event/<series>/<event>/races/<id>/practice")]
pub(crate) async fn practice_seed(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    ootr_api_client: &State<Arc<ootr_legacy::ApiClient>>,
    series: Series,
    event: &str,
    id: Id<Races>,
) -> Result<Redirect, StatusOrError<Error>> {
    let _ = (series, event);
    let mut transaction = pool.begin().await?;
    let race = Race::from_id(&mut transaction, http_client, id).await?;
    let rando_version = race
        .event(&mut transaction)
        .await?
        .rando_version
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let settings = race
        .single_settings(&mut transaction)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    transaction.commit().await?;
    let world_count = settings.get("world_count").map_or(1, |world_count| {
        world_count
            .as_u64()
            .expect("world_count setting wasn't valid u64")
            .try_into()
            .expect("too many worlds")
    });
    let web_version = ootr_api_client
        .can_roll_on_web(None, &rando_version, world_count, UnlockSpoilerLog::Now)
        .await
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let id = Arc::clone(ootr_api_client)
        .roll_practice_seed(web_version, false, settings)
        .await?;
    Ok(Redirect::to(format!(
        "https://ootrandomizer.com/seed/get?id={id}"
    )))
}

pub(crate) async fn edit_race_form(
    mut transaction: Transaction<'_, Postgres>,
    discord_ctx: &DiscordCtx,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: event::Data<'_>,
    race: Race,
    can_manage: bool,
    redirect_to: Option<Origin<'_>>,
    ctx: Option<Context<'_>>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Races, true)
        .await?;
    let admin_user = User::primary_global_admin(&mut *transaction)
        .await?
        .ok_or(PageError::AdminUserData(0))?;

    let is_organizer = if let Some(me) = &me {
        event.is_organizer(&mut transaction, me).await?
    } else {
        false
    };
    let is_admin = me.as_ref().is_some_and(User::is_global_admin);
    let can_edit_race_room = is_organizer || is_admin
        || (can_manage && !matches!(race.schedule, RaceSchedule::Async { .. }));
    let companion_primary_restream = if let Some(primary_id) =
        race.companion_primary_id(&mut transaction).await?
    {
        let primary = Race::from_id(&mut transaction, &reqwest::Client::new(), primary_id).await?;
        let primary_label = primary.matchup_label(&mut transaction, discord_ctx).await?;
        Some((
            primary_id,
            primary_label,
            primary.video_urls.clone(),
            primary.restreamers.clone(),
        ))
    } else {
        None
    };
    let companion_options = if (is_organizer || is_admin)
        && matches!(race.schedule, RaceSchedule::Live { .. })
    {
        let start = match race.schedule {
            RaceSchedule::Live { start, .. } => Some(start),
            RaceSchedule::Unscheduled | RaceSchedule::Async { .. } => None,
        };
        if let Some(start) = start {
            let mut ids: Vec<Id<Races>> = sqlx::query_scalar!(
                r#"SELECT id AS "id: Id<Races>"
                FROM races
                WHERE series = $1
                  AND event = $2
                  AND id != $3
                  AND start IS NOT NULL
                  AND async_start1 IS NULL
                  AND start BETWEEN $4::timestamptz - INTERVAL '30 minutes' AND $4::timestamptz + INTERVAL '30 minutes'
                  AND companion_race_id IS NULL
                  AND NOT EXISTS (SELECT 1 FROM races r2 WHERE r2.companion_race_id = races.id)
                  AND NOT ignored
                ORDER BY start ASC"#,
                race.series as _,
                &race.event,
                race.id as _,
                start,
            )
            .fetch_all(&mut *transaction)
            .await?;
            if let Some(companion_race_id) = race.companion_race_id {
                if !ids.contains(&companion_race_id) {
                    ids.push(companion_race_id);
                }
            }
            let mut options = Vec::new();
            for id in ids {
                if let Ok(companion) =
                    Race::from_id(&mut transaction, &reqwest::Client::new(), id).await
                {
                    let start_suffix = if let RaceSchedule::Live { start, .. } = companion.schedule
                    {
                        format!(" @ {}", start.format("%H:%M UTC"))
                    } else {
                        String::new()
                    };
                    options.push((
                        id,
                        format!(
                            "{} / {} - {}{}",
                            companion.series.slug(),
                            companion.event,
                            companion
                                .matchup_label(&mut transaction, discord_ctx)
                                .await?,
                            start_suffix
                        ),
                    ));
                }
            }
            options
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let current_companion_no_longer_eligible = race.companion_race_id.is_some()
        && !companion_options
            .iter()
            .any(|(id, _)| Some(*id) == race.companion_race_id);

    let mut errors = ctx
        .as_ref()
        .map(|ctx| ctx.errors().collect())
        .unwrap_or_default();
    let form = if me.is_some() {
        full_form(
            uri!(edit_race_post(
                event.series,
                &*event.event,
                race.id,
                redirect_to
            )),
            csrf,
            html! {
                @if is_organizer || is_admin {
                    fieldset {
                        legend : "Qualification";
                        input(type = "hidden", name = "qualification_settings", value = "true");
                        : form_field("is_qualifier", &mut errors, html! {
                            input(type = "checkbox", id = "is_qualifier", name = "is_qualifier", checked? = ctx.as_ref().map_or(race.is_qualifier, |ctx| ctx.field_value("is_qualifier") == Some("on")));
                            label(for = "is_qualifier") : "Counts as a qualifier";
                            label(class = "help") : "Applies qualifier scoring and qualifier controls independently of the phase name.";
                        });
                        : form_field("qualifier_number", &mut errors, html! {
                            label(for = "qualifier_number") : "Qualifier number";
                            input(type = "number", min = "1", id = "qualifier_number", name = "qualifier_number", value = ctx.as_ref().and_then(|ctx| ctx.field_value("qualifier_number")).map(str::to_owned).unwrap_or_else(|| race.qualifier_number.unwrap_or(1).to_string()));
                        });
                    }
                }
                @if (is_organizer || is_admin) && race.is_custom() {
                    fieldset {
                        legend : "Custom race";
                        : form_field("custom_title", &mut errors, html! {
                            label(for = "custom_title") : "Custom title:";
                            input(type = "text", name = "custom_title", value = if let Some(ref ctx) = ctx {
                                ctx.field_value("custom_title").unwrap_or_default()
                            } else {
                                race.custom_title.as_deref().unwrap_or_default()
                            });
                        });
                        : form_field("custom_create_room", &mut errors, html! {
                            input(type = "checkbox", id = "custom_create_room", name = "custom_create_room", checked? = if let Some(ref ctx) = ctx {
                                ctx.field_value("custom_create_room").map_or(false, |value| value == "on")
                            } else {
                                race.custom_create_room
                            });
                            label(for = "custom_create_room") : "Create racetime.gg room automatically";
                        });
                    }
                }
                @if can_edit_race_room {
                    @match race.schedule {
                        RaceSchedule::Unscheduled | RaceSchedule::Live { .. } => fieldset {
                            legend : "Live race";
                            @if let RaceSchedule::Live { start, .. } = race.schedule {
                                p {
                                    : "Current start: ";
                                    : format_datetime(start, DateTimeFormat { long: true, running_text: false });
                                }
                            }
                            : form_field("start_date", &mut errors, html! {
                                label(for = "start_date") : "Start date (YYYY-MM-DD HH:MM in your timezone)";
                                input(type = "text", name = "start_date", id = "start_date", value? = ctx.as_ref().and_then(|ctx| ctx.field_value("start_date")));
                                small : " Leave blank to keep the current schedule.";
                            });
                            input(type = "hidden", name = "timezone", id = "timezone-field", value? = me.as_ref().and_then(|me| me.timezone).map(|tz| tz.name()));
                            : form_field("room", &mut errors, html! {
                                label(for = "room") : "racetime.gg room";
                                @let current = match &race.schedule {
                                    RaceSchedule::Live { room: Some(room), .. } => room.as_str(),
                                    _ => "",
                                };
                                input(type = "url", id = "room", name = "room", value = ctx.as_ref().and_then(|ctx| ctx.field_value("room")).unwrap_or(current));
                            });
                        }
                        RaceSchedule::Async { ref room1, ref room2, ref room3, .. } => {
                            : form_field("async_room1", &mut errors, html! {
                                label(for = "async_room1") : "racetime.gg room (team A):";
                                input(type = "text", name = "async_room1", value? = if let Some(ref ctx) = ctx {
                                    ctx.field_value("async_room1").map(|room| room.to_string())
                                } else {
                                    room1.as_ref().map(|room| room.to_string())
                                });
                            });
                            : form_field("async_room2", &mut errors, html! {
                                label(for = "async_room2") : "racetime.gg room (team B):";
                                input(type = "text", name = "async_room2", value? = if let Some(ref ctx) = ctx {
                                    ctx.field_value("async_room2").map(|room| room.to_string())
                                } else {
                                    room2.as_ref().map(|room| room.to_string())
                                });
                            });
                            @if let Entrants::Three(_) = race.entrants {
                                : form_field("async_room3", &mut errors, html! {
                                    label(for = "async_room3") : "racetime.gg room (team C):";
                                    input(type = "text", name = "async_room3", value? = if let Some(ref ctx) = ctx {
                                        ctx.field_value("async_room3").map(|room| room.to_string())
                                    } else {
                                        room3.as_ref().map(|room| room.to_string())
                                    });
                                });
                            }
                        }
                    }
                }
                @if let Some((primary_id, primary_label, primary_video_urls, primary_restreamers)) = &companion_primary_restream {
                    fieldset {
                        legend : "Restream settings";
                        p(class = "help") {
                            : "This race uses the shared restream setup from ";
                            a(href = uri!(edit_race(race.series, &*race.event, *primary_id, Some(uri.clone())))) : primary_label;
                            : ". Edit restream URLs, restreamers, and volunteer coverage on the primary race.";
                        }
                        @if primary_video_urls.is_empty() && primary_restreamers.is_empty() {
                            p : "No restream has been assigned on the primary race yet.";
                        } else {
                            table {
                                thead {
                                    tr {
                                        th;
                                        th : "Restream URL";
                                        th : "Restreamer";
                                    }
                                }
                                tbody {
                                    @for language in all::<Language>() {
                                        @if primary_video_urls.contains_key(&language) || primary_restreamers.contains_key(&language) {
                                            tr {
                                                th : language;
                                                td {
                                                    @if let Some(video_url) = primary_video_urls.get(&language) {
                                                        a(href = video_url.to_string(), target = "_blank") : video_url;
                                                    }
                                                }
                                                td {
                                                    @if let Some(restreamer) = primary_restreamers.get(&language) {
                                                        : restreamer;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if race.series == Series::League && !race.has_any_room() {
                    // restream data entered here would be automatically overwritten
                    fieldset {
                        label : "To edit restream data, please use the League website.";
                    }
                } else {
                    table {
                        thead {
                            tr {
                                th;
                                th {
                                    : "Restream URL";
                                    br;
                                    small(style = "font-weight: normal;") : "Please use the first available out of the following: Permanent Twitch highlight, YouTube or other video, Twitch past broadcast, Twitch channel.";
                                }
                                //TODO hide restreamers column if the race room exists
                                th {
                                    : "Restreamer";
                                    br;
                                    small(style = "font-weight: normal;") : "racetime.gg profile URL, racetime.gg user ID, or Hyrule Town Hall user ID. Enter \"me\" to assign yourself.";
                                }
                            }
                        }
                        tbody {
                            @for language in all::<Language>() {
                                tr {
                                    th : language;
                                    @let field_name = format!("video_urls.{}", language.short_code());
                                    : form_table_cell(&field_name, &mut errors, html! {
                                        div(class = "autocomplete-container") {
                                            input(
                                                type = "text",
                                                name = &field_name,
                                                autocomplete = "off",
                                                value? = if let Some(ref ctx) = ctx {
                                                    ctx.field_value(&*field_name).map(|room| room.to_string())
                                                } else {
                                                    race.video_urls.get(&language).map(|video_url| video_url.to_string())
                                                }
                                            );
                                            div(
                                                id = format!("suggestions-{}", field_name.replace(".", "-")),
                                                class = "suggestions",
                                                style = "display: none;"
                                            ) {}
                                        }
                                    });
                                    //TODO hide restreamers column if the race room exists
                                    @let field_name = format!("restreamers.{}", language.short_code());
                                    : form_table_cell(&field_name, &mut errors, html! {
                                        div(class = "autocomplete-container") {
                                            input(
                                                type = "text",
                                                name = &field_name,
                                                autocomplete = "off",
                                                value? = if let Some(ref ctx) = ctx {
                                                    ctx.field_value(&*field_name)
                                                } else if me.as_ref().and_then(|me| me.racetime.as_ref()).is_some_and(|racetime| race.restreamers.get(&language).is_some_and(|restreamer| *restreamer == racetime.id)) {
                                                    Some("me")
                                                } else {
                                                    race.restreamers.get(&language).map(|restreamer| restreamer.as_str()) //TODO display as racetime.gg profile URL
                                                }
                                            );
                                            div(
                                                id = format!("suggestions-{}", field_name.replace(".", "-")),
                                                class = "suggestions",
                                                style = "display: none;"
                                            ) {}
                                        }
                                    });
                                }
                            }
                        }
                    }
                }

                @if can_manage {
                    : race_seed::fields(&mut transaction, &event, &race, ctx.as_ref(), &mut errors).await?;
                    fieldset {
                        legend : "Race management";
                        @if race.ignored {
                            : form_field("restore", &mut errors, html! {
                                input(type = "checkbox", id = "restore", name = "restore", checked? = ctx.as_ref().and_then(|ctx| ctx.field_value("restore")) == Some("on"));
                                label(for = "restore") : "Restore race";
                                p(class = "help") : "Leave unchecked to save changes and keep this race canceled.";
                            });
                        } else {
                            : form_field("is_canceled", &mut errors, html! {
                                input(type = "checkbox", id = "is_canceled", name = "is_canceled", checked? = ctx.as_ref().and_then(|ctx| ctx.field_value("is_canceled")) == Some("on"));
                                label(for = "is_canceled") : "Cancel race";
                                p(class = "help") : "To postpone a race, use /reset-race with schedule:True or /schedule-remove in its scheduling thread.";
                            });
                        }
                    }
                }
                @if (is_organizer || is_admin) && matches!(race.schedule, RaceSchedule::Live { .. }) {
                    fieldset {
                        legend : "Shared race room";
                        p(class = "help") : "Use this when two scheduled 1v1 races should be run in one racetime.gg room for restream coverage. This race becomes the primary race: its start time drives the shared room opening and is shown as the synced time on the companion race.";
                        p(class = "help") : "The companion race will not get its own racetime room, Discord scheduled event, ZSR export row, or volunteer post. Both matchups share the room, seed, restream volunteer workflow, and room announcement; tournament results are still reported separately for each original matchup.";
                        : form_field("companion_race_id", &mut errors, html! {
                            label(for = "companion_race_id") : "Companion race:";
                            select(name = "companion_race_id", id = "companion_race_id") {
                                option(value = "", selected? = if let Some(ref ctx) = ctx {
                                    ctx.field_value("companion_race_id").is_none_or(str::is_empty)
                                } else {
                                    race.companion_race_id.is_none()
                                }) : "None";
                                @for (id, label) in &companion_options {
                                    option(value = id.to_string(), selected? = if let Some(ref ctx) = ctx {
                                        ctx.field_value("companion_race_id").is_some_and(|value| value == id.to_string())
                                    } else {
                                        race.companion_race_id == Some(*id)
                                    }) : label;
                                }
                            }
                        });
                        @if current_companion_no_longer_eligible {
                            p(class = "help") : "Current companion is no longer eligible. Clear this field to unlink it.";
                        }
                    }
                }

            },
            errors.clone(),
            "Save",
        )
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(edit_race(event.series, &*event.event, race.id, redirect_to)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to edit this race.";
                }
            }
        }
    };
    let content = html! {
        : header;
        h2 : "Edit race";
        @if let Some(custom_title) = race.custom_title_with_event(&event.display_name) {
            p {
                : "Custom race: ";
                : custom_title;
            }
            p {
                : "Automatic racetime.gg room creation: ";
                : if race.custom_create_room { "enabled" } else { "disabled" };
            }
            @if let Some(mode) = race.completed_mode(&event) {
                p : format!("Mode: {mode}");
            }
        }
        @match race.source {
            Source::Manual => p : "Source: Manually added";
            Source::Challonge { id } => p {
                : "Challonge match: ";
                : id;
            }
            Source::League { id } => p {
                : "league.ootrandomizer.com match ID: ";
                : id;
            }
            Source::Sheet { timestamp } => p {
                : "Google Form submission timestamp: ";
                : timestamp.format("%d/%m/%Y %H:%M:%S").to_string();
                : " (unknown time zone)";
            }
            Source::StartGG { event, set: startgg::ID(set) } => {
                p {
                    : "start.gg event: ";
                    : event;
                }
                p {
                    : "start.gg match: ";
                    : set;
                }
            }
            Source::SpeedGaming { id } => p {
                : "SpeedGaming match: ";
                : id;
            }
        }
        @match race.entrants {
            Entrants::Open => p : "Open entry";
            Entrants::Count { total, finished } => p {
                : total;
                : " entrants, ";
                : finished;
                : " finishers";
            }
            Entrants::Named(ref entrants) => p {
                : "Entrants: ";
                bdi : entrants;
            }
            Entrants::Two([ref p1, ref p2]) => {
                p : "Entrants:";
                ol {
                    li : p1.to_html(&mut transaction, discord_ctx, false).await?;
                    li : p2.to_html(&mut transaction, discord_ctx, false).await?;
                }
            }
            Entrants::Three([ref p1, ref p2, ref p3]) => {
                p : "Entrants:";
                ol {
                    li : p1.to_html(&mut transaction, discord_ctx, false).await?;
                    li : p2.to_html(&mut transaction, discord_ctx, false).await?;
                    li : p3.to_html(&mut transaction, discord_ctx, false).await?;
                }
            }
            Entrants::Many(ref teams) => {
                p : "Entrants:";
                ol {
                    @for team in teams {
                        li : team.to_html(&mut transaction, false).await?;
                    }
                }
            }
        }
        @if let Some(phase) = race.phase {
            p {
                : "Phase: ";
                : phase;
            }
        }
        @if let Some(round) = race.round {
            p {
                : "Round: ";
                : round;
            }
        }
        @if let Some(game) = race.game {
            p {
                : "Game: ";
                : game;
            }
        }
        @if let Some(ref me) = me {
            @if can_edit_race_room {
                @if let RaceSchedule::Async { start1, start2, start3, .. } = race.schedule {
                    fieldset {
                        legend : "Race Schedule";
                        @if let Some(start1) = start1 {
                            p {
                                : "Current start (team A): ";
                                : format_datetime(start1, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team A not yet started";
                        }
                        : form_field("async_start1_date", &mut errors, html! {
                            label(for = "async_start1_date") : "New start (team A) (YYYY-MM-DD HH:MM in your timezone):";
                            input(type = "text", name = "async_start1_date", data_utc_ms? = start1.map(|s| s.timestamp_millis().to_string()), value? = if let Some(ref ctx) = ctx {
                                ctx.field_value("async_start1_date").map(|date| date.to_string())
                            } else {
                                None::<String>
                            });
                            small : "input in your local time (name of timezone)";
                        });
                        @if let Some(start2) = start2 {
                            p {
                                : "Current start (team B): ";
                                : format_datetime(start2, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team B not yet started";
                        }
                        : form_field("async_start2_date", &mut errors, html! {
                            label(for = "async_start2_date") : "New start (team B) (YYYY-MM-DD HH:MM in your timezone):";
                            input(type = "text", name = "async_start2_date", data_utc_ms? = start2.map(|s| s.timestamp_millis().to_string()), value? = if let Some(ref ctx) = ctx {
                                ctx.field_value("async_start2_date").map(|date| date.to_string())
                            } else {
                                None::<String>
                            });
                            small : "input in your local time (name of timezone)";
                        });
                        @if let Entrants::Three(_) = race.entrants {
                            @if let Some(start3) = start3 {
                                p {
                                    : "Current start (team C): ";
                                    : format_datetime(start3, DateTimeFormat { long: true, running_text: false });
                                }
                            } else {
                                p : "Team C not yet started";
                            }
                            : form_field("async_start3_date", &mut errors, html! {
                                label(for = "async_start3_date") : "New start (team C) (YYYY-MM-DD HH:MM in your timezone):";
                                input(type = "text", name = "async_start3_date", data_utc_ms? = start3.map(|s| s.timestamp_millis().to_string()), value? = if let Some(ref ctx) = ctx {
                                    ctx.field_value("async_start3_date").map(|date| date.to_string())
                                } else {
                                    None::<String>
                                });
                                small : "input in your local time (name of timezone)";
                            });
                        }
                    }
                }
            } else {
                @match race.schedule {
                    RaceSchedule::Unscheduled => p : "Not yet scheduled";
                    RaceSchedule::Live { start, end: _, room: _ } => {
                        p {
                            : "Start: ";
                            : format_datetime(start, DateTimeFormat { long: true, running_text: false });
                        }
                    }
                    RaceSchedule::Async { start1, start2, start3, end1: _, end2: _, end3: _, room1: _, room2: _, room3: _ } => {
                        @if let Some(start1) = start1 {
                            p {
                                : "Start (team A): ";
                                : format_datetime(start1, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team A not yet started";
                        }
                        @if let Some(start2) = start2 {
                            p {
                                : "Start (team B): ";
                                : format_datetime(start2, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team B not yet started";
                        }
                        @if let Entrants::Three(_) = race.entrants {
                            @if let Some(start3) = start3 {
                                p {
                                    : "Start (team C): ";
                                    : format_datetime(start3, DateTimeFormat { long: true, running_text: false });
                                }
                            } else {
                                p : "Team C not yet started";
                            }
                        }
                    }
                }
                p {
                    : "The data above is currently not editable for technical reasons. Please contact ";
                    : admin_user;
                    : " if you've spotted an error in it.";
                }
            }
        } else {
            @match race.schedule {
                RaceSchedule::Unscheduled => p : "Not yet scheduled";
                RaceSchedule::Live { start, end, room: _ } => {
                    p {
                        : "Start: ";
                        : format_datetime(start, DateTimeFormat { long: true, running_text: false });
                    }
                    @if let Some(end) = end {
                        p {
                            : "End: ";
                            : format_datetime(end, DateTimeFormat { long: true, running_text: false });
                        }
                    } else {
                        p : "Not yet ended (will be updated automatically from the racetime.gg room, if any)";
                    }
                }
                RaceSchedule::Async { start1, start2, start3, end1, end2, end3, room1: _, room2: _, room3: _ } => {
                    @if let Some(start1) = start1 {
                        p {
                            : "Start (team A): ";
                            : format_datetime(start1, DateTimeFormat { long: true, running_text: false });
                        }
                    } else {
                        p : "Team A not yet started";
                    }
                    @if let Some(start2) = start2 {
                        p {
                            : "Start (team B): ";
                            : format_datetime(start2, DateTimeFormat { long: true, running_text: false });
                        }
                    } else {
                        p : "Team B not yet started";
                    }
                    @if let Entrants::Three(_) = race.entrants {
                        @if let Some(start3) = start3 {
                            p {
                                : "Start (team C): ";
                                : format_datetime(start3, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team C not yet started";
                        }
                    }
                    @if let Some(end1) = end1 {
                        p {
                            : "End (team A): ";
                            : format_datetime(end1, DateTimeFormat { long: true, running_text: false });
                        }
                    } else {
                        p : "Team A not yet ended (will be updated automatically from the racetime.gg room, if any)";
                    }
                    @if let Some(end2) = end2 {
                        p {
                            : "End (team B): ";
                            : format_datetime(end2, DateTimeFormat { long: true, running_text: false });
                        }
                    } else {
                        p : "Team B not yet ended (will be updated automatically from the racetime.gg room, if any)";
                    }
                    @if let Entrants::Three(_) = race.entrants {
                        @if let Some(end3) = end3 {
                            p {
                                : "End (team C): ";
                                : format_datetime(end3, DateTimeFormat { long: true, running_text: false });
                            }
                        } else {
                            p : "Team C not yet ended (will be updated automatically from the racetime.gg room, if any)";
                        }
                    }
                }
            }
            p {
                : "The data above is currently not editable for technical reasons. Please contact ";
                : admin_user;
                : " if you've spotted an error in it.";
            }
        }
        : form;
        script(src = static_url!("restream-autocomplete.js")) {}
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Edit Race — {}", event.display_name),
        content,
    )
    .await?)
}

async fn notify_companion_race_change(
    pool: &PgPool,
    discord_ctx: &DiscordCtx,
    http_client: &reqwest::Client,
    race_id: Id<Races>,
    old_companion_race_id: Option<Id<Races>>,
    new_companion_race_id: Option<Id<Races>>,
) -> Result<(), Error> {
    if old_companion_race_id == new_companion_race_id {
        return Ok(());
    }
    let Some(companion_race_id) = new_companion_race_id.or(old_companion_race_id) else {
        return Ok(());
    };
    let mut transaction = pool.begin().await?;
    let race = Race::from_id(&mut transaction, http_client, race_id).await?;
    let companion = Race::from_id(&mut transaction, http_client, companion_race_id).await?;
    let race_label = race.matchup_label(&mut transaction, discord_ctx).await?;
    let companion_label = companion
        .matchup_label(&mut transaction, discord_ctx)
        .await?;
    let race_start = match race.schedule {
        RaceSchedule::Live { start, .. } => {
            Some(format!("<t:{0}:F> (<t:{0}:R>)", start.timestamp()))
        }
        RaceSchedule::Unscheduled | RaceSchedule::Async { .. } => None,
    };
    let race_start_suffix = race_start
        .map(|start| format!("\n\nStart time: {start}"))
        .unwrap_or_default();
    transaction.commit().await?;

    let (race_msg, companion_msg) = if new_companion_race_id.is_some() {
        (
            format!(
                "This race will be run in a shared race room together with {companion_label} for restream purposes.{race_start_suffix}\n\nPlease note: only the result of your individual matchup will count for each runner's tournament progression."
            ),
            format!(
                "This race will be run in a shared race room together with {race_label} for restream purposes.{race_start_suffix}\n\nPlease note: only the result of your individual matchup will count for each runner's tournament progression."
            ),
        )
    } else {
        (
            format!(
                "The shared race room arrangement with {companion_label} has been cancelled. This race will have its own dedicated room."
            ),
            format!(
                "The shared race room arrangement with {race_label} has been cancelled. This race will have its own dedicated room."
            ),
        )
    };
    if let Some(thread) = race.scheduling_thread {
        if let Err(e) = thread.say(discord_ctx, race_msg).await {
            eprintln!(
                "Failed to send companion race notice to primary thread for race {}: {}",
                race.id, e
            );
        }
    }
    if let Some(thread) = companion.scheduling_thread {
        if let Err(e) = thread.say(discord_ctx, companion_msg).await {
            eprintln!(
                "Failed to send companion race notice to companion thread for race {}: {}",
                companion.id, e
            );
        }
    }
    Ok(())
}

#[rocket::get("/event/<series>/<event>/races/<id>/edit?<redirect_to>")]
pub(crate) async fn edit_race(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    id: Id<Races>,
    redirect_to: Option<Origin<'_>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let race = Race::from_id(&mut transaction, http_client, id).await?;
    if race.series != event.series || race.event != event.event {
        return Ok(RedirectOrContent::Redirect(Redirect::permanent(uri!(
            edit_race(race.series, race.event, id, redirect_to)
        ))));
    }
    let can_manage = if let Some(me) = &me {
        event.can_manage_races(&mut transaction, me).await?
    } else {
        false
    };
    if race.ignored && !can_manage {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    Ok(RedirectOrContent::Content(
        edit_race_form(
            transaction,
            &*discord_ctx.read().await,
            me,
            uri,
            csrf.as_ref(),
            event,
            race,
            can_manage,
            redirect_to,
            None,
        )
        .await?,
    ))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EditRaceForm {
    #[field(default = String::new())]
    csrf: String,
    #[field(default = String::new())]
    room: String,
    #[field(default = String::new())]
    async_room1: String,
    #[field(default = String::new())]
    async_room2: String,
    #[field(default = String::new())]
    async_room3: String,
    #[field(default = HashMap::new())]
    video_urls: HashMap<Language, String>,
    #[field(default = HashMap::new())]
    restreamers: HashMap<Language, String>,
    #[field(default = false)]
    is_canceled: bool,
    restore: bool,
    seed_reference: Option<String>,
    seed_icons: Vec<String>,
    seed_hash: Option<String>,
    #[field(default = String::new())]
    start_date: String,
    #[field(default = String::new())]
    async_start1_date: String,
    #[field(default = String::new())]
    async_start2_date: String,
    #[field(default = String::new())]
    async_start3_date: String,
    #[field(default = String::new())]
    timezone: String,
    #[field(default = String::new())]
    custom_title: String,
    #[field(default = false)]
    custom_create_room: bool,
    #[field(default = false)]
    qualification_settings: bool,
    #[field(default = false)]
    is_qualifier: bool,
    qualifier_number: Option<i64>,
    companion_race_id: Option<Id<Races>>,
}

#[rocket::post(
    "/event/<series>/<event>/races/<id>/edit?<redirect_to>",
    data = "<form>"
)]
pub(crate) async fn edit_race_post(
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    global_state: &State<Arc<racetime_bot::GlobalState>>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    id: Id<Races>,
    redirect_to: Option<Origin<'_>>,
    form: Form<Contextual<'_, EditRaceForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut race = Race::from_id(&mut transaction, http_client, id).await?;
    let old_companion_race_id = race.companion_race_id;
    let old_room_urls = schedule_room_urls(&race.schedule)
        .into_iter()
        .collect::<HashSet<_>>();
    let mut form = form.into_inner();
    form.verify(&csrf);
    if race.series != event.series || race.event != event.event {
        return Err(StatusOrError::Status(Status::NotFound));
    }
    let is_admin = me.is_global_admin();
    let is_organizer = event.is_organizer(&mut transaction, &me).await?;
    let can_manage = event.can_manage_races(&mut transaction, &me).await?;
    if !can_manage
        && (race.ignored
            || (!me.is_archivist && !event.is_restream_coordinator(&mut transaction, &me).await?))
    {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    Ok(if let Some(ref value) = form.value {
        let can_edit_race_room = is_organizer || is_admin
            || (can_manage && !matches!(race.schedule, RaceSchedule::Async { .. }));
        if !can_manage
            && (value.restore || value.is_canceled || value.seed_reference.is_some()
                || value.seed_hash.is_some() || !value.seed_icons.is_empty())
        {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
        if value.qualification_settings {
            if !is_organizer && !is_admin {
                form.context.push_error(
                    form::Error::validation(
                        "Only organizers and global admins can change qualification settings.",
                    )
                    .with_name("is_qualifier"),
                );
            }
            if value.is_qualifier && value.qualifier_number.is_none_or(|number| number < 1) {
                form.context.push_error(
                    form::Error::validation("Enter a positive qualifier number.")
                        .with_name("qualifier_number"),
                );
            }
        }
        let uses_primary_restream_settings =
            race.companion_primary_id(&mut transaction).await?.is_some();

        if (is_organizer || is_admin) && race.is_custom() && value.custom_title.trim().is_empty() {
            form.context.push_error(
                form::Error::validation("Custom races need a title.").with_name("custom_title"),
            );
        }

        let new_companion_race_id = if is_organizer || is_admin {
            value.companion_race_id
        } else {
            race.companion_race_id
        };
        if new_companion_race_id != old_companion_race_id {
            if let Some(primary_id) = race.companion_primary_id(&mut transaction).await? {
                form.context.push_error(form::Error::validation(format!("This race is already a companion of race {primary_id}; unlink it there first.")).with_name("companion_race_id"));
            }
            if let RaceSchedule::Live { start, .. } = &race.schedule {
                if *start <= Utc::now() && !is_admin {
                    form.context.push_error(form::Error::validation("Shared race room links can only be changed after the start by a global admin.").with_name("companion_race_id"));
                }
            }
        }
        if new_companion_race_id != old_companion_race_id
            && let Some(companion_race_id) = new_companion_race_id
        {
            if companion_race_id == race.id {
                form.context.push_error(
                    form::Error::validation("Race cannot be its own companion.")
                        .with_name("companion_race_id"),
                );
            } else {
                match Race::from_id(&mut transaction, http_client, companion_race_id).await {
                    Ok(companion) => {
                        if companion.series != race.series
                            || companion.event != race.event
                            || companion.game != race.game
                        {
                            form.context.push_error(
                                form::Error::validation(
                                    "Companion must be from the same event and game.",
                                )
                                .with_name("companion_race_id"),
                            );
                        }
                        if companion.companion_race_id.is_some() {
                            form.context.push_error(
                                form::Error::validation(
                                    "That race already has a companion of its own.",
                                )
                                .with_name("companion_race_id"),
                            );
                        }
                        if let Some(primary_id) =
                            companion.companion_primary_id(&mut transaction).await?
                        {
                            if primary_id != race.id {
                                form.context.push_error(
                                    form::Error::validation(
                                        "That race is already a companion of another race.",
                                    )
                                    .with_name("companion_race_id"),
                                );
                            }
                        }
                        match (&race.schedule, &companion.schedule) {
                            (RaceSchedule::Live { start, end: None, room: None }, RaceSchedule::Live { start: companion_start, end: None, room: None }) => {
                                if (*start - *companion_start).num_minutes().abs() > 30 {
                                    form.context.push_error(form::Error::validation("Companion must start within 30 minutes of this race.").with_name("companion_race_id"));
                                }
                            }
                            _ => form.context.push_error(form::Error::validation("Both races must be live, not ended, and must not already have a room.").with_name("companion_race_id")),
                        }
                        let entrants_are_1v1 = matches!(race.entrants, Entrants::Two(_))
                            && matches!(companion.entrants, Entrants::Two(_));
                        if !entrants_are_1v1 {
                            form.context.push_error(
                                form::Error::validation("Both races must be 1v1 races.")
                                    .with_name("companion_race_id"),
                            );
                        }
                        if entrants_are_1v1 {
                            let entrant_keys = |entrants: &Entrants| -> Vec<String> {
                                match entrants {
                                    Entrants::Two([entrant1, entrant2]) => [entrant1, entrant2]
                                        .into_iter()
                                        .filter_map(|entrant| match entrant {
                                            Entrant::MidosHouseTeam(team) => {
                                                Some(format!("team:{}", team.id))
                                            }
                                            Entrant::Discord {
                                                racetime_id: Some(racetime_id),
                                                ..
                                            }
                                            | Entrant::Named {
                                                racetime_id: Some(racetime_id),
                                                ..
                                            } => Some(format!("rt:{racetime_id}")),
                                            Entrant::Discord { id, .. } => {
                                                Some(format!("discord:{id}"))
                                            }
                                            Entrant::Named { .. } => None,
                                        })
                                        .collect(),
                                    _ => Vec::new(),
                                }
                            };
                            let race_keys = entrant_keys(&race.entrants);
                            if let Some(overlap) = entrant_keys(&companion.entrants)
                                .into_iter()
                                .find(|key| race_keys.contains(key))
                            {
                                form.context.push_error(form::Error::validation(format!("Entrant {overlap} appears in both races; runners must not overlap.")).with_name("companion_race_id"));
                            }
                        }
                    }
                    Err(_) => form.context.push_error(
                        form::Error::validation("Companion race not found.")
                            .with_name("companion_race_id"),
                    ),
                }
            }
        }

        // Parse and validate start dates if user is an organizer or global admin
        let mut new_start_date = None;
        let mut new_async_start1_date = None;
        let mut new_async_start2_date = None;
        let mut new_async_start3_date = None;

        if can_edit_race_room {
            // Parse live race start date
            if !value.start_date.is_empty() {
                if let Ok(naive_datetime) =
                    NaiveDateTime::parse_from_str(&value.start_date, "%Y-%m-%d %H:%M")
                {
                    if value.timezone.is_empty() {
                        new_start_date = Some(DateTime::<Utc>::from_naive_utc_and_offset(
                            naive_datetime,
                            Utc,
                        ));
                    } else {
                        match value.timezone.parse::<Tz>() {
                            Ok(tz) => match tz.from_local_datetime(&naive_datetime) {
                                LocalResult::Single(dt) => {
                                    new_start_date = Some(dt.with_timezone(&Utc))
                                }
                                LocalResult::None => {
                                    form.context.push_error(
                                        form::Error::validation(format!(
                                            "Invalid datetime for timezone {}: {}",
                                            value.timezone, value.start_date
                                        ))
                                        .with_name("start_date"),
                                    );
                                }
                                LocalResult::Ambiguous(dt1, _) => {
                                    new_start_date = Some(dt1.with_timezone(&Utc));
                                }
                            },
                            Err(_) => {
                                form.context.push_error(form::Error::validation(format!("Invalid timezone: {}. Use format like America/New_York or Europe/London", value.timezone)).with_name("timezone"));
                            }
                        }
                    }
                } else {
                    form.context.push_error(
                        form::Error::validation("Start date must be in format YYYY-MM-DD HH:MM")
                            .with_name("start_date"),
                    );
                }
            }

            // Parse async race start dates
            if !value.async_start1_date.is_empty() {
                if let Ok(naive_datetime) =
                    NaiveDateTime::parse_from_str(&value.async_start1_date, "%Y-%m-%d %H:%M")
                {
                    if value.timezone.is_empty() {
                        new_async_start1_date = Some(DateTime::<Utc>::from_naive_utc_and_offset(
                            naive_datetime,
                            Utc,
                        ));
                    } else {
                        match value.timezone.parse::<Tz>() {
                            Ok(tz) => match tz.from_local_datetime(&naive_datetime) {
                                LocalResult::Single(dt) => {
                                    new_async_start1_date = Some(dt.with_timezone(&Utc))
                                }
                                LocalResult::None => {
                                    form.context.push_error(
                                        form::Error::validation(format!(
                                            "Invalid datetime for timezone {}: {}",
                                            value.timezone, value.async_start1_date
                                        ))
                                        .with_name("async_start1_date"),
                                    );
                                }
                                LocalResult::Ambiguous(dt1, _) => {
                                    new_async_start1_date = Some(dt1.with_timezone(&Utc));
                                }
                            },
                            Err(_) => {
                                form.context.push_error(form::Error::validation(format!("Invalid timezone: {}. Use format like America/New_York or Europe/London", value.timezone)).with_name("timezone"));
                            }
                        }
                    }
                } else {
                    form.context.push_error(
                        form::Error::validation(
                            "Async start 1 date must be in format YYYY-MM-DD HH:MM",
                        )
                        .with_name("async_start1_date"),
                    );
                }
            }

            if !value.async_start2_date.is_empty() {
                if let Ok(naive_datetime) =
                    NaiveDateTime::parse_from_str(&value.async_start2_date, "%Y-%m-%d %H:%M")
                {
                    if value.timezone.is_empty() {
                        new_async_start2_date = Some(DateTime::<Utc>::from_naive_utc_and_offset(
                            naive_datetime,
                            Utc,
                        ));
                    } else {
                        match value.timezone.parse::<Tz>() {
                            Ok(tz) => match tz.from_local_datetime(&naive_datetime) {
                                LocalResult::Single(dt) => {
                                    new_async_start2_date = Some(dt.with_timezone(&Utc))
                                }
                                LocalResult::None => {
                                    form.context.push_error(
                                        form::Error::validation(format!(
                                            "Invalid datetime for timezone {}: {}",
                                            value.timezone, value.async_start2_date
                                        ))
                                        .with_name("async_start2_date"),
                                    );
                                }
                                LocalResult::Ambiguous(dt1, _) => {
                                    new_async_start2_date = Some(dt1.with_timezone(&Utc));
                                }
                            },
                            Err(_) => {
                                form.context.push_error(form::Error::validation(format!("Invalid timezone: {}. Use format like America/New_York or Europe/London", value.timezone)).with_name("timezone"));
                            }
                        }
                    }
                } else {
                    form.context.push_error(
                        form::Error::validation(
                            "Async start 2 date must be in format YYYY-MM-DD HH:MM",
                        )
                        .with_name("async_start2_date"),
                    );
                }
            }

            if !value.async_start3_date.is_empty() {
                if let Ok(naive_datetime) =
                    NaiveDateTime::parse_from_str(&value.async_start3_date, "%Y-%m-%d %H:%M")
                {
                    if value.timezone.is_empty() {
                        new_async_start3_date = Some(DateTime::<Utc>::from_naive_utc_and_offset(
                            naive_datetime,
                            Utc,
                        ));
                    } else {
                        match value.timezone.parse::<Tz>() {
                            Ok(tz) => match tz.from_local_datetime(&naive_datetime) {
                                LocalResult::Single(dt) => {
                                    new_async_start3_date = Some(dt.with_timezone(&Utc))
                                }
                                LocalResult::None => {
                                    form.context.push_error(
                                        form::Error::validation(format!(
                                            "Invalid datetime for timezone {}: {}",
                                            value.timezone, value.async_start3_date
                                        ))
                                        .with_name("async_start3_date"),
                                    );
                                }
                                LocalResult::Ambiguous(dt1, _) => {
                                    new_async_start3_date = Some(dt1.with_timezone(&Utc));
                                }
                            },
                            Err(_) => {
                                form.context.push_error(form::Error::validation(format!("Invalid timezone: {}. Use format like America/New_York or Europe/London", value.timezone)).with_name("timezone"));
                            }
                        }
                    }
                } else {
                    form.context.push_error(
                        form::Error::validation(
                            "Async start 3 date must be in format YYYY-MM-DD HH:MM",
                        )
                        .with_name("async_start3_date"),
                    );
                }
            }
        }

        let mut valid_room_urls = HashMap::new();
        if can_edit_race_room {
            match race.schedule {
                RaceSchedule::Unscheduled | RaceSchedule::Live { .. } => {
                    if matches!(race.schedule, RaceSchedule::Unscheduled) && new_start_date.is_none() && !value.room.is_empty() {
                        form.context.push_error(form::Error::validation("Enter a start date to add a live race room.").with_name("start_date"));
                    } else if !value.room.is_empty() {
                        match Url::parse(&value.room) {
                            Ok(room) => {
                                if let Some(host) = room.host_str() {
                                    if host == racetime_host() && room.scheme() == "https" {
                                        valid_room_urls.insert("room", room);
                                    } else {
                                        form.context.push_error(
                                            form::Error::validation(
                                                "Race room must be a racetime.gg URL.",
                                            )
                                            .with_name("room"),
                                        );
                                    }
                                } else {
                                    form.context.push_error(
                                        form::Error::validation(
                                            "Race room must be a racetime.gg URL.",
                                        )
                                        .with_name("room"),
                                    );
                                }
                            }
                            Err(e) => form.context.push_error(
                                form::Error::validation(format!(
                                    "Failed to parse race room URL: {e}"
                                ))
                                .with_name("room"),
                            ),
                        }
                    }
                    if !value.async_room1.is_empty() {
                        form.context.push_error(form::Error::validation("The race room can't be added yet because the race isn't scheduled.").with_name("async_room1"));
                    }
                    if !value.async_room2.is_empty() {
                        form.context.push_error(form::Error::validation("The race room can't be added yet because the race isn't scheduled.").with_name("async_room2"));
                    }
                    if !value.async_room3.is_empty() {
                        form.context.push_error(form::Error::validation("The race room can't be added yet because the race isn't scheduled.").with_name("async_room3"));
                    }
                }
                RaceSchedule::Async { .. } => {
                    if !value.room.is_empty() {
                        form.context.push_error(form::Error::validation("The race room can't be added yet because the race isn't scheduled.").with_name("room"));
                    }
                    if !value.async_room1.is_empty() {
                        match Url::parse(&value.async_room1) {
                            Ok(room) => {
                                if let Some(host) = room.host_str() {
                                    if host == racetime_host() {
                                        valid_room_urls.insert("async_room1", room);
                                    } else {
                                        form.context.push_error(
                                            form::Error::validation(
                                                "Race room must be a racetime.gg URL.",
                                            )
                                            .with_name("async_room1"),
                                        );
                                    }
                                } else {
                                    form.context.push_error(
                                        form::Error::validation(
                                            "Race room must be a racetime.gg URL.",
                                        )
                                        .with_name("async_room1"),
                                    );
                                }
                            }
                            Err(e) => form.context.push_error(
                                form::Error::validation(format!(
                                    "Failed to parse race room URL: {e}"
                                ))
                                .with_name("async_room1"),
                            ),
                        }
                    }
                    if !value.async_room2.is_empty() {
                        match Url::parse(&value.async_room2) {
                            Ok(room) => {
                                if let Some(host) = room.host_str() {
                                    if host == racetime_host() {
                                        valid_room_urls.insert("async_room2", room);
                                    } else {
                                        form.context.push_error(
                                            form::Error::validation(
                                                "Race room must be a racetime.gg URL.",
                                            )
                                            .with_name("async_room2"),
                                        );
                                    }
                                } else {
                                    form.context.push_error(
                                        form::Error::validation(
                                            "Race room must be a racetime.gg URL.",
                                        )
                                        .with_name("async_room2"),
                                    );
                                }
                            }
                            Err(e) => form.context.push_error(
                                form::Error::validation(format!(
                                    "Failed to parse race room URL: {e}"
                                ))
                                .with_name("async_room2"),
                            ),
                        }
                    }
                    if !value.async_room3.is_empty() {
                        match Url::parse(&value.async_room3) {
                            Ok(room) => {
                                if let Some(host) = room.host_str() {
                                    if host == racetime_host() {
                                        valid_room_urls.insert("async_room3", room);
                                    } else {
                                        form.context.push_error(
                                            form::Error::validation(
                                                "Race room must be a racetime.gg URL.",
                                            )
                                            .with_name("async_room3"),
                                        );
                                    }
                                } else {
                                    form.context.push_error(
                                        form::Error::validation(
                                            "Race room must be a racetime.gg URL.",
                                        )
                                        .with_name("async_room3"),
                                    );
                                }
                            }
                            Err(e) => form.context.push_error(
                                form::Error::validation(format!(
                                    "Failed to parse race room URL: {e}"
                                ))
                                .with_name("async_room3"),
                            ),
                        }
                    }
                }
            }
        } else {
            for (field_name, value) in [
                ("room", &value.room),
                ("async_room1", &value.async_room1),
                ("async_room2", &value.async_room2),
                ("async_room3", &value.async_room3),
            ] {
                if !value.is_empty() {
                    form.context.push_error(form::Error::validation("Only event organizers or global admins can edit racetime.gg race rooms.").with_name(field_name));
                }
            }
        }
        let mut file_hash: Option<[String; 5]> = None;
        let mut web_id = None;
        let mut web_gen_time = None;
        let mut file_stem = None;
        for (field_name, room) in valid_room_urls {
            if old_room_urls.contains(&room) || form.context.errors().next().is_some() {
                continue;
            }
            if let Some(row) = sqlx::query!(
                r#"SELECT
                file_stem,
                web_id,
                web_gen_time,
                hash1,
                hash2,
                hash3,
                hash4,
                hash5
            FROM rsl_seeds WHERE room = $1"#,
                room.to_string()
            )
            .fetch_optional(&mut *transaction)
            .await?
            {
                file_hash = Some([row.hash1, row.hash2, row.hash3, row.hash4, row.hash5]);
                if let Some(new_web_id) = row.web_id {
                    web_id = Some(new_web_id);
                }
                if let Some(new_web_gen_time) = row.web_gen_time {
                    web_gen_time = Some(new_web_gen_time);
                }
                file_stem = Some(row.file_stem);
            } else {
                match http_client.get(format!("{room}/data")).send().await {
                    Ok(response) => match response.detailed_error_for_status().await {
                        Ok(response) => {
                            match response.json_with_text_in_error::<RaceData>().await {
                                Ok(race_data) => {
                                    if let Some(info_bot) = race_data.info_bot {
                                        if let Some((
                                            _,
                                            hash1,
                                            hash2,
                                            hash3,
                                            hash4,
                                            hash5,
                                            info_file_stem,
                                        )) = regex_captures!(
                                            "^(?:.+\n)?([^ ]+) ([^ ]+) ([^ ]+) ([^ ]+) ([^ ]+)(?: \\| (?:Password: )?[^ ]+ [^ ]+ [^ ]+ [^ ]+ [^ ]+ [^ ]+)?\nhttps://midos\\.house/seed/([0-9A-Za-z_-]+)(?:\\.zpfz?)?$",
                                            &info_bot
                                        ) {
                                            let game_id = event
                                                .game(&mut transaction)
                                                .await?
                                                .map(|g| g.id)
                                                .unwrap_or(1);
                                            let Some(hash1) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash1,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash2) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash2,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash3) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash3,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash4) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash4,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash5) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash5,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            file_hash = Some([hash1, hash2, hash3, hash4, hash5]);
                                            file_stem = Some(info_file_stem.to_owned());
                                            break;
                                        } else if let Some((
                                            _,
                                            hash1,
                                            hash2,
                                            hash3,
                                            hash4,
                                            hash5,
                                            web_id_str,
                                        )) = regex_captures!(
                                            "^(?:.+\n)?([^ ]+) ([^ ]+) ([^ ]+) ([^ ]+) ([^ ]+)(?: \\| (?:Password: )?[^ ]+ [^ ]+ [^ ]+ [^ ]+ [^ ]+ [^ ]+)?\nhttps://ootrandomizer\\.com/seed/get\\?id=([0-9]+)$",
                                            &info_bot
                                        ) {
                                            let game_id = event
                                                .game(&mut transaction)
                                                .await?
                                                .map(|g| g.id)
                                                .unwrap_or(1);
                                            let Some(hash1) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash1,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash2) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash2,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash3) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash3,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash4) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash4,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            let Some(hash5) = racetime_emoji_to_hash_icon(
                                                &mut transaction,
                                                game_id,
                                                hash5,
                                            )
                                            .await?
                                            else {
                                                continue;
                                            };
                                            file_hash = Some([hash1, hash2, hash3, hash4, hash5]);
                                            web_id = Some(web_id_str.parse().expect("found race room linking to out-of-range web seed ID"));
                                            match http_client.get("https://ootrandomizer.com/patch/get").query(&[("id", web_id)]).send().await {
                                        Ok(patch_response) => match patch_response.detailed_error_for_status().await {
                                            Ok(patch_response) => if let Some(content_disposition) = patch_response.headers().get(reqwest::header::CONTENT_DISPOSITION) {
                                                match content_disposition.to_str() {
                                                    Ok(content_disposition) => if let Some((_, patch_file_name)) = regex_captures!("^attachment; filename=(.+)$", content_disposition) {
                                                        let patch_file_name = patch_file_name.to_owned();
                                                        if let Some((_, patch_file_stem)) = regex_captures!(r"^(.+)\.zpfz?$", &patch_file_name) {
                                                            file_stem = Some(patch_file_stem.to_owned());
                                                            match File::create(Path::new(seed::DIR).join(&patch_file_name)).await {
                                                                Ok(mut file) => if let Err(e) = io::copy_buf(&mut StreamReader::new(patch_response.bytes_stream().map_err(io_error_from_reqwest)), &mut file).await {
                                                                    form.context.push_error(form::Error::validation(format!("Error saving patch file from room data: {e}")).with_name(field_name))
                                                                },
                                                                Err(e) => form.context.push_error(form::Error::validation(format!("Error saving patch file from room data: {e}")).with_name(field_name)),
                                                            }
                                                        } else {
                                                            form.context.push_error(form::Error::validation("Couldn't parse patch file name from room data").with_name(field_name));
                                                        }
                                                    } else {
                                                        form.context.push_error(form::Error::validation("Couldn't parse patch file name from room data").with_name(field_name));
                                                    },
                                                    Err(e) => form.context.push_error(form::Error::validation(format!("Couldn't parse patch file name from room data: {e}")).with_name(field_name)),
                                                }
                                            } else {
                                                form.context.push_error(form::Error::validation("Couldn't parse patch file name from room data").with_name(field_name));
                                            }
                                            Err(wheel::Error::ResponseStatus { inner, text, .. }) if inner.status() == Some(StatusCode::NOT_FOUND) && text.as_ref().is_ok_and(|text| text == "The indicated id is either invalid or has expired") => continue,
                                            Err(e) => form.context.push_error(form::Error::validation(format!("Error getting patch file from room data: {e}")).with_name(field_name)),
                                        },
                                        Err(e) => form.context.push_error(form::Error::validation(format!("Error getting patch file from room data: {e}")).with_name(field_name)),
                                    }
                                            if let Some(ref file_stem) = file_stem {
                                                match http_client.get("https://ootrandomizer.com/spoilers/get").query(&[("id", web_id)]).send().await {
                                            Ok(spoiler_response) => if spoiler_response.status() != StatusCode::BAD_REQUEST { // returns error 400 if no spoiler log has been generated
                                                match spoiler_response.detailed_error_for_status().await {
                                                    Ok(spoiler_response) => {
                                                        let spoiler_filename = format!("{file_stem}_Spoiler.json");
                                                        let spoiler_path = Path::new(seed::DIR).join(&spoiler_filename);
                                                        match File::create(&spoiler_path).await {
                                                            Ok(mut file) => match io::copy_buf(&mut StreamReader::new(spoiler_response.bytes_stream().map_err(io_error_from_reqwest)), &mut file).await {
                                                                Ok(_) => if file_hash.is_none() {
                                                                    match fs::read(spoiler_path).await {
                                                                        Ok(buf) => match serde_json::from_slice::<SpoilerLog>(&buf) {
                                                                            Ok(spoiler_log) => file_hash = Some(spoiler_log.file_hash),
                                                                            Err(e) => form.context.push_error(form::Error::validation(format!("Error reading spoiler log from room data: {e}")).with_name(field_name)),
                                                                        },
                                                                        Err(e) => form.context.push_error(form::Error::validation(format!("Error reading spoiler log from room data: {e}")).with_name(field_name)),
                                                                    }
                                                                },
                                                                Err(e) => form.context.push_error(form::Error::validation(format!("Error saving spoiler log from room data: {e}")).with_name(field_name)),
                                                            },
                                                            Err(e) => form.context.push_error(form::Error::validation(format!("Error saving spoiler log from room data: {e}")).with_name(field_name)),
                                                        }
                                                    }
                                                    Err(e) => form.context.push_error(form::Error::validation(format!("Error getting spoiler log from room data: {e}")).with_name(field_name)),
                                                }
                                            },
                                            Err(e) => form.context.push_error(form::Error::validation(format!("Error getting spoiler log from room data: {e}")).with_name(field_name)),
                                        }
                                            }
                                            break;
                                        }
                                    }
                                }
                                Err(e) => form.context.push_error(
                                    form::Error::validation(format!(
                                        "Error getting room data: {e}"
                                    ))
                                    .with_name(field_name),
                                ),
                            }
                        }
                        Err(e) => form.context.push_error(
                            form::Error::validation(format!("Error getting room data: {e}"))
                                .with_name(field_name),
                        ),
                    },
                    Err(e) => form.context.push_error(
                        form::Error::validation(format!("Error getting room data: {e}"))
                            .with_name(field_name),
                    ),
                }
            }
        }
        let mut restreamers = HashMap::new();
        if !uses_primary_restream_settings {
            for language in all() {
                if let Some(video_url) = value.video_urls.get(&language) {
                    if !video_url.is_empty() {
                        if let Err(e) = Url::parse(video_url) {
                            form.context.push_error(
                                form::Error::validation(format!("Failed to parse URL: {e}"))
                                    .with_name(format!("video_urls.{}", language.short_code())),
                            );
                        }
                        if let Some(restreamer) = value.restreamers.get(&language) {
                            if !restreamer.is_empty() {
                                if restreamer == "me" {
                                    if let Some(ref racetime) = me.racetime {
                                        restreamers.insert(language, racetime.id.clone());
                                    } else {
                                        form.context.push_error(form::Error::validation("A racetime.gg account is required to restream races. Go to your profile and select \"Connect a racetime.gg account\".").with_name(format!("restreamers.{}", language.short_code()))); //TODO direct link
                                    }
                                } else {
                                    match racetime_bot::parse_user(&mut transaction, http_client, restreamer).await {
                                        Ok(racetime_id) => { restreamers.insert(language, racetime_id); }
                                        Err(e @ (racetime_bot::ParseUserError::Format | racetime_bot::ParseUserError::IdNotFound | racetime_bot::ParseUserError::InvalidUrl | racetime_bot::ParseUserError::MidosHouseId | racetime_bot::ParseUserError::MidosHouseUserNoRacetime | racetime_bot::ParseUserError::UrlNotFound)) => {
                                            form.context.push_error(form::Error::validation(e.to_string()).with_name(format!("restreamers.{}", language.short_code())));
                                        }
                                        Err(racetime_bot::ParseUserError::Reqwest(e)) => return Err(e.into()),
                                        Err(racetime_bot::ParseUserError::Sql(e)) => return Err(e.into()),
                                        Err(racetime_bot::ParseUserError::Wheel(e)) => return Err(e.into()),
                                    }
                                }
                            }
                        }
                    } else {
                        if value
                            .restreamers
                            .get(&language)
                            .is_some_and(|restreamer| !restreamer.is_empty())
                        {
                            form.context.push_error(
                                form::Error::validation(
                                    "Please either add a restream URL or remove the restreamer.",
                                )
                                .with_name(format!("restreamers.{}", language.short_code())),
                            );
                        }
                    }
                }
            }
        }
        if can_edit_race_room
            && !matches!(race.schedule, RaceSchedule::Async { .. })
            && let Some(start) = new_start_date
            && !matches!(race.schedule, RaceSchedule::Live { start: old_start, .. } if old_start == start)
            && let Some(error) = race.live_schedule_order_error(&mut transaction, start).await?
        {
            form.context.push_error(form::Error::validation(error).with_name("start_date"));
        }
        if can_manage && form.context.errors().next().is_none()
            && let Err(error) = race_seed::apply(&event, &mut race.seed, value)
        {
            form.context.push_error(form::Error::validation(error).with_name("seed_reference"));
        }
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                edit_race_form(
                    transaction,
                    &*discord_ctx.read().await,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    event,
                    race,
                    can_manage,
                    redirect_to,
                    Some(form.context),
                )
                .await?,
            )
        } else {
            let old_schedule_start = match &race.schedule {
                RaceSchedule::Live { start, .. } => Some(*start),
                _ => None,
            };

            if can_edit_race_room {
                match &mut race.schedule {
                    RaceSchedule::Unscheduled => {
                        if let Some(new_start) = new_start_date {
                            race.schedule = RaceSchedule::Live {
                                start: new_start,
                                end: None,
                                room: (!value.room.is_empty()).then(|| Url::parse(&value.room).expect("validated")),
                            };
                            race.schedule_updated_at = Some(Utc::now());
                        }
                    }
                    RaceSchedule::Live {
                        start,
                        end: _,
                        room,
                    } => {
                        if let Some(new_start) = new_start_date {
                            *start = new_start;
                            race.schedule_updated_at = Some(Utc::now());
                        }
                        *room = (!value.room.is_empty())
                            .then(|| Url::parse(&value.room).expect("validated"));
                    }
                    RaceSchedule::Async {
                        start1,
                        start2,
                        start3,
                        end1: _,
                        end2: _,
                        end3: _,
                        room1,
                        room2,
                        room3,
                    } => {
                        if let Some(new_start) = new_async_start1_date {
                            *start1 = Some(new_start);
                            race.schedule_updated_at = Some(Utc::now());
                        }
                        if let Some(new_start) = new_async_start2_date {
                            *start2 = Some(new_start);
                            race.schedule_updated_at = Some(Utc::now());
                        }
                        if let Some(new_start) = new_async_start3_date {
                            *start3 = Some(new_start);
                            race.schedule_updated_at = Some(Utc::now());
                        }
                        *room1 = (!value.async_room1.is_empty())
                            .then(|| Url::parse(&value.async_room1).expect("validated"));
                        *room2 = (!value.async_room2.is_empty())
                            .then(|| Url::parse(&value.async_room2).expect("validated"));
                        *room3 = (!value.async_room3.is_empty())
                            .then(|| Url::parse(&value.async_room3).expect("validated"));
                    }
                }
            }
            race.last_edited_by = Some(me.id);
            race.last_edited_at = Some(Utc::now());
            let was_ignored = race.ignored;
            if can_manage {
                race.ignored = value.is_canceled || (was_ignored && !value.restore);
            }
            let original_custom_title = race.custom_title.clone();
            if (is_organizer || is_admin) && race.is_custom() {
                race.custom_title = Some(value.custom_title.trim().to_owned());
                race.custom_create_room = value.custom_create_room;
            }
            if is_organizer || is_admin {
                race.companion_race_id = new_companion_race_id;
            }

            // Save original video URLs to check if they changed
            let original_video_urls = race.video_urls.clone();

            if !uses_primary_restream_settings
                && (race.series != Series::League || race.has_any_room())
            {
                race.video_urls = value
                    .video_urls
                    .iter()
                    .filter(|(_, video_url)| !video_url.is_empty())
                    .map(|(language, video_url)| {
                        (*language, Url::parse(video_url).expect("validated"))
                    })
                    .collect();
                race.restreamers = restreamers;
            }
            // Room discovery only fills missing data. Explicit corrections take precedence.
            if race.seed.seed_data.is_none() && race.seed.file_hash.is_none() {
                race.seed.file_hash = file_hash;
            }
            if race.seed.seed_data.is_none()
                && let (Some(id), Some(gen_time), Some(file_stem)) = (web_id, web_gen_time, file_stem)
            {
                race.seed.seed_data = Some(
                    seed::Files::OotrLegacy {
                        id,
                        gen_time,
                        file_stem: Cow::Owned(file_stem),
                    }
                    .to_seed_data_base(),
                );
            }
            let manually_added_room_urls = schedule_room_urls(&race.schedule)
                .into_iter()
                .filter(|room| !old_room_urls.contains(room))
                .collect_vec();
            if value.qualification_settings {
                race.is_qualifier = value.is_qualifier;
                race.qualifier_number = value.qualifier_number.filter(|_| value.is_qualifier);
            }
            race.save(&mut transaction).await?;

            // Send cancel DMs to confirmed volunteers if race was just canceled
            if !was_ignored && race.ignored {
                // Explicit cancellation is distinct from historical housekeeping.
                sqlx::query("UPDATE speedgaming_race_exports SET operation='delete',
                    state=CASE WHEN state='in_progress' THEN state ELSE 'pending' END,
                    last_attempt_at=NULL,last_error=NULL WHERE race_id=$1 AND episode_id IS NOT NULL")
                    .bind(i64::from(race.id)).execute(&mut *transaction).await?;
                if let Ok(description) = race.notification_description(&mut transaction).await {
                    let signups = Signup::for_race(&mut transaction, race.id)
                        .await
                        .unwrap_or_default();
                    let discord_ctx = discord_ctx.read().await;
                    for signup in signups
                        .iter()
                        .filter(|s| matches!(s.status, VolunteerSignupStatus::Confirmed))
                    {
                        if let Ok(Some(user)) =
                            User::from_id(&mut *transaction, signup.user_id).await
                        {
                            if let Some(discord) = user.discord {
                                let discord_user_id = UserId::new(discord.id.get());
                                let mut msg = MessageBuilder::default();
                                msg.push("**Race Canceled**\n\nThe race ");
                                msg.push_mono(&description);
                                msg.push(" in ");
                                msg.push(&event.display_name);
                                msg.push(" has been canceled.");
                                if let Ok(dm) =
                                    discord_user_id.create_dm_channel(&*discord_ctx).await
                                {
                                    let _ = dm.say(&*discord_ctx, msg.build()).await;
                                }
                            }
                        }
                    }
                }
            }

            // Send reschedule DMs to pending+confirmed volunteers if organizer changed the start time
            let new_schedule_start = match &race.schedule {
                RaceSchedule::Live { start, .. } => Some(*start),
                _ => None,
            };
            if (is_organizer || is_admin)
                && !race.ignored
                && new_schedule_start.is_some()
                && new_schedule_start != old_schedule_start
            {
                let start = new_schedule_start.unwrap();
                if let Ok(description) = race.notification_description(&mut transaction).await {
                    let signups = Signup::for_race(&mut transaction, race.id)
                        .await
                        .unwrap_or_default();
                    let discord_ctx = discord_ctx.read().await;
                    for signup in signups.iter().filter(|s| {
                        matches!(
                            s.status,
                            VolunteerSignupStatus::Pending | VolunteerSignupStatus::Confirmed
                        )
                    }) {
                        if let Ok(Some(user)) =
                            User::from_id(&mut *transaction, signup.user_id).await
                        {
                            if let Some(discord) = user.discord {
                                let discord_user_id = UserId::new(discord.id.get());
                                let mut msg = MessageBuilder::default();
                                msg.push("**Race Rescheduled**\n\nThe race ");
                                msg.push_mono(&description);
                                msg.push(" in ");
                                msg.push(&event.display_name);
                                msg.push(
                                    " has been rescheduled.\n\n**New time (in your timezone):** ",
                                );
                                msg.push_timestamp(
                                    start,
                                    serenity_utils::message::TimestampStyle::LongDateTime,
                                );
                                msg.push(" (");
                                msg.push_timestamp(
                                    start,
                                    serenity_utils::message::TimestampStyle::Relative,
                                );
                                msg.push(")\n\nIf you're no longer available, you can withdraw your signup here: <");
                                msg.push(&format!(
                                    "{}/event/{}/{}/races/{}/signups",
                                    base_uri(),
                                    race.series.slug(),
                                    race.event,
                                    u64::from(race.id)
                                ));
                                msg.push(">");
                                let button = CreateButton::new(format!(
                                    "volunteer_withdraw_{}",
                                    u64::from(signup.id)
                                ))
                                .label("Withdraw Signup")
                                .style(ButtonStyle::Danger);
                                let row = CreateActionRow::Buttons(vec![button]);
                                if let Ok(dm) =
                                    discord_user_id.create_dm_channel(&*discord_ctx).await
                                {
                                    let _ = dm
                                        .send_message(
                                            &*discord_ctx,
                                            CreateMessage::new()
                                                .content(msg.build())
                                                .components(vec![row]),
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                }
            }

            // Update Discord scheduled event if restream URLs or race name changed
            if race.video_urls != original_video_urls || race.custom_title != original_custom_title
            {
                if let Err(e) = crate::discord_scheduled_events::update_discord_scheduled_event(
                    &*discord_ctx.read().await,
                    &mut transaction,
                    &race,
                    &event,
                    http_client.inner(),
                )
                .await
                {
                    eprintln!(
                        "Failed to update Discord scheduled event for race {}: {}",
                        race.id, e
                    );
                }
            }
            if race.companion_race_id != old_companion_race_id {
                if let Err(e) = crate::discord_scheduled_events::create_discord_scheduled_event(
                    &*discord_ctx.read().await,
                    &mut transaction,
                    &mut race,
                    &event,
                    http_client.inner(),
                )
                .await
                {
                    eprintln!(
                        "Failed to update Discord scheduled event for companion race primary {}: {}",
                        race.id, e
                    );
                }
                if let Some(old_companion_race_id) = old_companion_race_id {
                    if Some(old_companion_race_id) != race.companion_race_id {
                        match Race::from_id(&mut transaction, http_client, old_companion_race_id)
                            .await
                        {
                            Ok(mut old_companion) => {
                                if let Err(e) =
                                    crate::discord_scheduled_events::create_discord_scheduled_event(
                                        &*discord_ctx.read().await,
                                        &mut transaction,
                                        &mut old_companion,
                                        &event,
                                        http_client.inner(),
                                    )
                                    .await
                                {
                                    eprintln!(
                                        "Failed to restore Discord scheduled event for old companion race {}: {}",
                                        old_companion.id, e
                                    );
                                }
                                if let Err(e) = old_companion.save(&mut transaction).await {
                                    eprintln!(
                                        "Failed to save old companion race {} after Discord event update: {}",
                                        old_companion.id, e
                                    );
                                }
                            }
                            Err(e) => eprintln!(
                                "Failed to load old companion race {} for Discord event update: {}",
                                old_companion_race_id, e
                            ),
                        }
                    }
                }
                if let Some(new_companion_race_id) = race.companion_race_id {
                    match Race::from_id(&mut transaction, http_client, new_companion_race_id).await
                    {
                        Ok(mut new_companion) => {
                            if let Err(e) =
                                crate::discord_scheduled_events::create_discord_scheduled_event(
                                    &*discord_ctx.read().await,
                                    &mut transaction,
                                    &mut new_companion,
                                    &event,
                                    http_client.inner(),
                                )
                                .await
                            {
                                eprintln!(
                                    "Failed to suppress Discord scheduled event for new companion race {}: {}",
                                    new_companion.id, e
                                );
                            }
                            if let Err(e) = new_companion.save(&mut transaction).await {
                                eprintln!(
                                    "Failed to save new companion race {} after Discord event update: {}",
                                    new_companion.id, e
                                );
                            }
                        }
                        Err(e) => eprintln!(
                            "Failed to load new companion race {} for Discord event update: {}",
                            new_companion_race_id, e
                        ),
                    }
                }
            }

            // Send DM notifications to confirmed volunteers when restream URLs are newly assigned or changed
            if !race.video_urls.is_empty() && race.video_urls != original_video_urls {
                let new_languages: Vec<_> = race
                    .video_urls
                    .keys()
                    .filter(|lang| !original_video_urls.contains_key(*lang))
                    .collect();
                let changed_languages: Vec<_> = race
                    .video_urls
                    .keys()
                    .filter(|lang| {
                        original_video_urls
                            .get(*lang)
                            .is_some_and(|old| old != race.video_urls.get(*lang).unwrap())
                    })
                    .collect();

                if !new_languages.is_empty() || !changed_languages.is_empty() {
                    let race_description = race.notification_description(&mut transaction).await?;

                    if let RaceSchedule::Live {
                        start: race_start_time,
                        ..
                    } = race.schedule
                    {
                        let signups = Signup::for_race(&mut transaction, race.id).await?;
                        let role_bindings = EffectiveRoleBinding::for_event(
                            &mut transaction,
                            event.series,
                            &event.event,
                        )
                        .await?;

                        let discord_ctx = discord_ctx.read().await;

                        for signup in signups
                            .iter()
                            .filter(|s| matches!(s.status, VolunteerSignupStatus::Confirmed))
                        {
                            if let Some(binding) = role_bindings
                                .iter()
                                .find(|b| b.id == signup.role_binding_id)
                            {
                                if let Some(video_url) = race.video_urls.get(&binding.language) {
                                    let is_new = new_languages.contains(&&binding.language);
                                    let is_changed = changed_languages.contains(&&binding.language);
                                    if !is_new && !is_changed {
                                        continue;
                                    }

                                    let discord_invite = {
                                        let pattern = crate::admin::normalize_restream_url_pattern(
                                            &video_url.to_string(),
                                        );
                                        sqlx::query_scalar!(
                                            "SELECT discord_invite_url FROM restream_channels WHERE url_pattern = $1",
                                            pattern
                                        )
                                        .fetch_optional(&mut *transaction)
                                        .await
                                        .ok()
                                        .flatten()
                                        .flatten()
                                    };

                                    if let Ok(Some(user)) =
                                        User::from_id(&mut *transaction, signup.user_id).await
                                    {
                                        if let Some(discord) = user.discord {
                                            let discord_user_id = UserId::new(discord.id.get());

                                            let mut msg = MessageBuilder::default();
                                            if is_new {
                                                msg.push(
                                                    "A restream channel has been assigned for ",
                                                );
                                            } else {
                                                msg.push("The restream channel for ");
                                            }
                                            msg.push_mono(&race_description);
                                            msg.push(" in ");
                                            msg.push(&event.display_name);
                                            if is_new {
                                                msg.push("!\n\n");
                                            } else {
                                                msg.push(" has been updated.\n\n");
                                            }
                                            msg.push("**Restream (");
                                            msg.push(&binding.language.to_string());
                                            msg.push("):** <");
                                            msg.push(&video_url.to_string());
                                            msg.push(">\n");
                                            if let Some(ref invite) = discord_invite {
                                                msg.push("**Restream Discord:** <");
                                                msg.push(invite);
                                                msg.push(">\nPlease make sure to join the Discord server before the race!\n");
                                            }
                                            msg.push("**When:** ");
                                            msg.push_timestamp(race_start_time, serenity_utils::message::TimestampStyle::LongDateTime);

                                            if let Ok(dm_channel) = discord_user_id
                                                .create_dm_channel(&*discord_ctx)
                                                .await
                                            {
                                                if let Err(e) =
                                                    dm_channel.say(&*discord_ctx, msg.build()).await
                                                {
                                                    eprintln!(
                                                        "Failed to send restream notification DM: {}",
                                                        e
                                                    );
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

            let new_companion_race_id = race.companion_race_id;
            transaction.commit().await?;
            if !race.ignored {
                for room in &manually_added_room_urls {
                    notify_racetime_bot_of_manual_room(global_state, room).await;
                }
            }
            if old_companion_race_id != new_companion_race_id {
                if let Err(e) = notify_companion_race_change(
                    pool,
                    &*discord_ctx.read().await,
                    http_client,
                    race.id,
                    old_companion_race_id,
                    new_companion_race_id,
                )
                .await
                {
                    eprintln!(
                        "Failed to send companion race notification for race {}: {}",
                        race.id, e
                    );
                }
            }

            // Update the volunteer info post to reflect restream or race name changes
            // (Must be done after commit so the new transaction can see the changes)
            if race.video_urls != original_video_urls || race.custom_title != original_custom_title
            {
                if let Err(e) = crate::volunteer_requests::update_volunteer_post_for_race(
                    pool,
                    &*discord_ctx.read().await,
                    race.id,
                )
                .await
                {
                    eprintln!(
                        "Failed to update volunteer info post for race {} after restream URL change: {}",
                        race.id, e
                    );
                }
            }

            // Trigger ZSR volunteer API when a restream URL changes to or within a zeldaspeedruns channel
            if race.video_urls.iter().any(|(lang, url)| {
                url.as_str().contains("zeldaspeedruns")
                    && original_video_urls.get(lang).map_or(true, |old| old != url)
            }) {
                crate::zsr_export::schedule_volunteer_api_call(
                    pool.inner().clone(),
                    http_client.inner().clone(),
                    race.id,
                );
            }
            RedirectOrContent::Redirect(Redirect::to(
                redirect_to
                    .map(|Origin(uri)| uri.into_owned())
                    .unwrap_or_else(|| uri!(event::races(event.series, &*event.event))),
            ))
        }
    } else {
        RedirectOrContent::Content(
            edit_race_form(
                transaction,
                &*discord_ctx.read().await,
                Some(me),
                uri,
                csrf.as_ref(),
                event,
                race,
                can_manage,
                redirect_to,
                Some(form.context),
            )
            .await?,
        )
    })
}

pub(crate) async fn add_file_hash_form(
    mut transaction: Transaction<'_, Postgres>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    event: event::Data<'_>,
    race: Race,
    ctx: Context<'_>,
) -> Result<RawHtml<String>, event::Error> {
    let header = event
        .header(&mut transaction, me.as_ref(), Tab::Races, true)
        .await?;
    let form = if me.is_some() {
        let mut errors = ctx.errors().collect();
        full_form(
            uri!(add_file_hash_post(event.series, &*event.event, race.id)),
            csrf,
            html! {
                //TODO preview selected icons using CSS/JS?
                : form_field("hash1", &mut errors, html! {
                    label(for = "hash1") : "Hash Icon 1:";
                    select(name = "hash1") {
                        @for hash_icon_data in HashIconData::all_for_game(&mut transaction, 1).await? {
                            option(value = hash_icon_data.name, selected? = ctx.field_value("hash1") == Some(&hash_icon_data.name)) : hash_icon_data.name;
                        }
                    }
                });
                : form_field("hash2", &mut errors, html! {
                    label(for = "hash2") : "Hash Icon 2:";
                    select(name = "hash2") {
                        @for hash_icon_data in HashIconData::all_for_game(&mut transaction, 1).await? {
                            option(value = hash_icon_data.name, selected? = ctx.field_value("hash2") == Some(&hash_icon_data.name)) : hash_icon_data.name;
                        }
                    }
                });
                : form_field("hash3", &mut errors, html! {
                    label(for = "hash3") : "Hash Icon 3:";
                    select(name = "hash3") {
                        @for hash_icon_data in HashIconData::all_for_game(&mut transaction, 1).await? {
                            option(value = hash_icon_data.name, selected? = ctx.field_value("hash3") == Some(&hash_icon_data.name)) : hash_icon_data.name;
                        }
                    }
                });
                : form_field("hash4", &mut errors, html! {
                    label(for = "hash4") : "Hash Icon 4:";
                    select(name = "hash4") {
                        @for hash_icon_data in HashIconData::all_for_game(&mut transaction, 1).await? {
                            option(value = hash_icon_data.name, selected? = ctx.field_value("hash4") == Some(&hash_icon_data.name)) : hash_icon_data.name;
                        }
                    }
                });
                : form_field("hash5", &mut errors, html! {
                    label(for = "hash5") : "Hash Icon 5:";
                    select(name = "hash5") {
                        @for hash_icon_data in HashIconData::all_for_game(&mut transaction, 1).await? {
                            option(value = hash_icon_data.name, selected? = ctx.field_value("hash5") == Some(&hash_icon_data.name)) : hash_icon_data.name;
                        }
                    }
                });
            },
            errors,
            "Save",
        )
    } else {
        html! {
            article {
                p {
                    a(href = uri!(auth::login(Some(uri!(add_file_hash(event.series, &*event.event, race.id)))))) : "Sign in or create a Hyrule Town Hall account";
                    : " to edit this race.";
                }
            }
        }
    };
    let content = html! {
        : header;
        h2 : "Add file hash";
        @match race.schedule {
            RaceSchedule::Unscheduled => p : "Not yet scheduled";
            RaceSchedule::Live { room, .. } => @if let Some(room) = room {
                p {
                    a(href = room.to_string()) : "Race room";
                }
            } else {
                p : "Race room not yet assigned";
            }
            RaceSchedule::Async { room1, room2, room3, .. } => {
                @if let Some(room1) = room1 {
                    p {
                        a(href = room1.to_string()) : "Race room 1";
                    }
                } else {
                    p : "Race room 1 not yet assigned";
                }
                @if let Some(room2) = room2 {
                    p {
                        a(href = room2.to_string()) : "Race room 2";
                    }
                } else {
                    p : "Race room 2 not yet assigned";
                }
                @if let Entrants::Three(_) = race.entrants {
                    @if let Some(room3) = room3 {
                        p {
                            a(href = room3.to_string()) : "Race room 3";
                        }
                    } else {
                        p : "Race room 3 not yet assigned";
                    }
                }
            }
        }
        : form;
    };
    Ok(page(
        transaction,
        &me,
        &uri,
        PageStyle {
            chests: event.chests().await?,
            ..PageStyle::default()
        },
        &format!("Edit Race — {}", event.display_name),
        content,
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/races/<id>/edit-hash")]
pub(crate) async fn add_file_hash(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    id: Id<Races>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let race = Race::from_id(&mut transaction, http_client, id).await?;
    if race.series != event.series || race.event != event.event {
        return Ok(RedirectOrContent::Redirect(Redirect::permanent(uri!(
            add_file_hash(race.series, race.event, id)
        ))));
    }
    if race.ignored {
        let user = me.as_ref().ok_or(StatusOrError::Status(Status::Forbidden))?;
        if !event.can_manage_races(&mut transaction, user).await? {
            return Err(StatusOrError::Status(Status::Forbidden));
        }
    }
    Ok(RedirectOrContent::Content(
        add_file_hash_form(
            transaction,
            me,
            uri,
            csrf.as_ref(),
            event,
            race,
            Context::default(),
        )
        .await?,
    ))
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct AddFileHashForm {
    #[field(default = String::new())]
    csrf: String,
    hash1: String,
    hash2: String,
    hash3: String,
    hash4: String,
    hash5: String,
}

#[rocket::post("/event/<series>/<event>/races/<id>/edit-hash", data = "<form>")]
pub(crate) async fn add_file_hash_post(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    id: Id<Races>,
    form: Form<Contextual<'_, AddFileHashForm>>,
) -> Result<RedirectOrContent, StatusOrError<event::Error>> {
    let mut transaction = pool.begin().await?;
    let event = event::Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let race = Race::from_id(&mut transaction, http_client, id).await?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if race.series != event.series || race.event != event.event {
        return Err(StatusOrError::Status(Status::NotFound));
    }
    if (race.ignored || !me.is_archivist) && !event.can_manage_races(&mut transaction, &me).await? {
        return Err(StatusOrError::Status(Status::Forbidden));
    }
    Ok(if let Some(ref value) = form.value {
        let hash1 = if !value.hash1.is_empty() {
            Some(&value.hash1)
        } else {
            form.context
                .push_error(form::Error::validation("Hash icon 1 is required.").with_name("hash1"));
            None
        };
        let hash2 = if !value.hash2.is_empty() {
            Some(&value.hash2)
        } else {
            form.context
                .push_error(form::Error::validation("Hash icon 2 is required.").with_name("hash2"));
            None
        };
        let hash3 = if !value.hash3.is_empty() {
            Some(&value.hash3)
        } else {
            form.context
                .push_error(form::Error::validation("Hash icon 3 is required.").with_name("hash3"));
            None
        };
        let hash4 = if !value.hash4.is_empty() {
            Some(&value.hash4)
        } else {
            form.context
                .push_error(form::Error::validation("Hash icon 4 is required.").with_name("hash4"));
            None
        };
        let hash5 = if !value.hash5.is_empty() {
            Some(&value.hash5)
        } else {
            form.context
                .push_error(form::Error::validation("Hash icon 5 is required.").with_name("hash5"));
            None
        };
        if form.context.errors().next().is_some() {
            RedirectOrContent::Content(
                add_file_hash_form(
                    transaction,
                    Some(me),
                    uri,
                    csrf.as_ref(),
                    event,
                    race,
                    form.context,
                )
                .await?,
            )
        } else {
            sqlx::query!(
                "UPDATE races SET hash1 = $1, hash2 = $2, hash3 = $3, hash4 = $4, hash5 = $5 WHERE id = $6",
                hash1.unwrap(), hash2.unwrap(), hash3.unwrap(), hash4.unwrap(), hash5.unwrap(), id as _,
            ).execute(&mut *transaction).await?;
            transaction.commit().await?;
            RedirectOrContent::Redirect(Redirect::to(uri!(event::races(
                event.series,
                &*event.event
            ))))
        }
    } else {
        RedirectOrContent::Content(
            add_file_hash_form(
                transaction,
                Some(me),
                uri,
                csrf.as_ref(),
                event,
                race,
                form.context,
            )
            .await?,
        )
    })
}

async fn racetime_emoji_to_hash_icon(
    _transaction: &mut Transaction<'_, Postgres>,
    _game_id: i32,
    emoji: &str,
) -> Result<Option<String>, sqlx::Error> {
    // This function converts racetime emoji to hash icon names
    // For now, we'll just return the emoji as-is since we're using strings
    // In the future, this could be enhanced to map emojis to specific hash icon names
    Ok(Some(emoji.to_string()))
}

fn qualifier_import_fields(ctx: &Context<'_>, id: &str) -> RawHtml<String> {
    html! {
        label {
            input(type = "checkbox", name = format!("is_qualifier[{id}]"), checked? = ctx.field_value(&*format!("is_qualifier[{id}]")) == Some("on"));
            : "Counts as a qualifier";
        }
        label {
            : "Qualifier number";
            input(type = "number", min = "1", name = format!("qualifier_number[{id}]"), value = ctx.field_value(&*format!("qualifier_number[{id}]")).unwrap_or("1"));
        }
    }
}

#[cfg(test)]
mod race_import_tests {
    use super::*;

    fn graphql_error(message: &str) -> startgg::Error {
        startgg::Error::GraphQL(vec![graphql_client::Error {
            message: message.to_owned(),
            locations: None,
            path: None,
            extensions: None,
        }])
    }

    #[test]
    fn invalid_startgg_slug_only_skips_the_failed_preload() {
        let mut failed = HashSet::new();
        record_startgg_preload(
            &mut failed,
            ("invalid".to_owned(), false),
            Err(graphql_error("Invalid event slug")),
        )
        .unwrap();
        record_startgg_preload(&mut failed, ("valid".to_owned(), true), Ok(())).unwrap();
        assert_eq!(failed, HashSet::from([("invalid".to_owned(), false)]));
    }

    #[test]
    fn transient_startgg_preload_errors_still_trigger_backoff() {
        let mut failed = HashSet::new();
        let error = record_startgg_preload(
            &mut failed,
            ("event".to_owned(), false),
            Err(graphql_error("An unknown error has occurred")),
        )
        .unwrap_err();
        assert!(error.is_network_error());
        assert!(failed.is_empty());
    }

    fn discovered_race() -> Race {
        Race {
            id: Id::dummy(),
            series: Series::Standard,
            event: "import-test".to_owned(),
            source: Source::Manual,
            entrants: Entrants::Open,
            is_qualifier: false,
            qualifier_number: None,
            phase: Some("Bracket".to_owned()),
            round: Some("Final".to_owned()),
            game: Some(3),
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

    #[test]
    fn discovered_matches_wait_for_review_without_refreshing() {
        let status = RaceImportStatus::discovered(
            vec![discovered_race()],
            vec![("set 2".to_owned(), "<already imported>".to_owned())],
        );
        assert!(matches!(status, RaceImportStatus::Review { .. }));
        let html = race_import_status_content(&status).0;
        assert!(html.contains("Review race import"));
        assert!(html.contains(IGNORED_IMPORT_HELP));
        assert!(html.contains("&lt;already imported&gt;"));
        assert!(!html.contains("location.reload()"));
    }

    #[test]
    fn confirmation_claims_the_reviewed_batch_only_once_and_for_its_event() {
        let mut job = RaceImportJob {
            series: Series::Standard,
            event: "import-test".to_owned(),
            status: RaceImportStatus::discovered(
                vec![discovered_race()],
                vec![("set 2".to_owned(), "already imported".to_owned())],
            ),
        };
        assert!(matches!(
            job.confirm(Series::Standard, "another-event"),
            Err(Status::NotFound)
        ));
        assert!(matches!(
            job.confirm(Series::League, "import-test"),
            Err(Status::NotFound)
        ));
        assert!(matches!(job.status, RaceImportStatus::Review { .. }));
        let (races, skipped) = job
            .confirm(Series::Standard, "import-test")
            .unwrap()
            .unwrap();
        assert_eq!(races.len(), 1);
        assert_eq!(races[0].game, Some(3));
        assert_eq!(races[0].round.as_deref(), Some("Final"));
        assert_eq!(
            skipped,
            [("set 2".to_owned(), "already imported".to_owned())]
        );
        assert!(matches!(
            job.status,
            RaceImportStatus::Running {
                total: 1,
                completed: 0,
                ..
            }
        ));
        assert!(
            job.confirm(Series::Standard, "import-test")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn confirmation_cannot_start_a_preparing_failed_or_completed_job() {
        let (_progress, status) = tokio::sync::watch::channel("Loading matches".to_owned());
        for status in [
            RaceImportStatus::Preparing(status),
            RaceImportStatus::Failed("Provider unavailable".to_owned()),
            RaceImportStatus::discovered(Vec::new(), Vec::new()),
        ] {
            let mut job = RaceImportJob {
                series: Series::Standard,
                event: "import-test".to_owned(),
                status,
            };
            assert!(
                job.confirm(Series::Standard, "import-test")
                    .unwrap()
                    .is_none()
            );
            assert!(!matches!(job.status, RaceImportStatus::Running { .. }));
        }
    }

    #[test]
    fn ignore_checkboxes_apply_only_to_selected_provider_matches() {
        let form = Form::<ImportRacesForm>::parse("ignored[42]=on&ignored[87]=on").unwrap();
        let empty = Form::<ImportRacesForm>::parse("").unwrap();
        for id in ["42", "73", "87"] {
            for source in [
                Source::Challonge { id: id.into() },
                Source::StartGG {
                    event: "event".into(),
                    set: startgg::ID(id.into()),
                },
            ] {
                assert_eq!(form.import_as_ignored(&source), id != "73");
                assert!(!empty.import_as_ignored(&source));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
    async fn ignored_match_saves_all_games_and_skips_reimports_without_discord() {
        let pool = event::configuration::test_pool().await;
        let discord_ctx = RwFuture::new(std::future::pending::<DiscordCtx>());
        let event = format!("import-{}", &Uuid::new_v4().simple().to_string()[..12]);
        sqlx::query("INSERT INTO events (series, event, display_name, team_config) VALUES ($1, $2, 'Import test', 'solo')")
            .bind(Series::Standard.slug()).bind(&event).execute(&pool).await.unwrap();

        let mut race = Race {
            event: event.clone(),
            source: Source::StartGG {
                event: event.clone(),
                set: startgg::ID(event.clone()),
            },
            ignored: true,
            ..discovered_race()
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            import_race(&pool, &discord_ctx, race.clone())
                .await
                .unwrap();
            race.ignored = false;
            import_race(&pool, &discord_ctx, race).await.unwrap();
        })
        .await
        .expect("ignored imports and retries must finish with Discord offline");
        let games = sqlx::query_as::<_, (i16, bool, bool)>(
            "SELECT game, ignored, scheduling_thread IS NULL FROM races WHERE startgg_set = $1 ORDER BY game",
        ).bind(&event).fetch_all(&pool).await.unwrap();
        sqlx::query("DELETE FROM races WHERE startgg_set = $1")
            .bind(&event)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM events WHERE series = $1 AND event = $2")
            .bind(Series::Standard.slug())
            .bind(&event)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(games, [(1, true, true), (2, true, true), (3, true, true)]);
    }

    #[test]
    fn empty_discovery_finishes_without_confirmation() {
        let status = RaceImportStatus::discovered(
            Vec::new(),
            vec![("set 1".to_owned(), "already exists".to_owned())],
        );
        assert!(matches!(
            status,
            RaceImportStatus::Done {
                total: 0,
                completed: 0,
                ..
            }
        ));
        let html = race_import_status_content(&status).0;
        assert!(html.contains("No new matches to import"));
        assert!(html.contains("already exists"));
        assert!(!html.contains("location.reload()"));
    }

    #[test]
    fn discovery_progress_updates_before_total_is_known() {
        let (progress, status) = tokio::sync::watch::channel("Preparing import".to_owned());
        let status = RaceImportStatus::Preparing(status);
        let initial = race_import_status_content(&status).0;
        assert!(initial.contains("Preparing import"));
        assert!(initial.contains("<progress"));
        assert!(!initial.contains("value="));
        assert!(initial.contains("location.reload()"));
        progress.send_replace("Fetching page 2 of 5".to_owned());
        assert!(
            race_import_status_content(&status)
                .0
                .contains("Fetching page 2 of 5")
        );
    }

    #[test]
    fn discovery_failure_is_terminal_and_escapes_provider_errors() {
        let status = RaceImportStatus::Failed("Provider returned <script>bad</script>".to_owned());
        let html = race_import_status_content(&status).0;
        assert!(html.contains("Race Import Failed"));
        assert!(html.contains("&lt;script&gt;bad&lt;/script&gt;"));
        assert!(!html.contains("location.reload()"));
    }

    #[test]
    fn progress_counts_failed_attempts_without_counting_them_as_successful() {
        let html = race_import_status_content(&RaceImportStatus::Running {
            total: 3,
            completed: 1,
            failed: vec![("set 2".to_owned(), "Discord unavailable".to_owned())],
        })
        .0;
        assert!(html.contains("value=\"2\""));
        assert!(html.contains("max=\"3\""));
        assert!(html.contains("1 of 3 matches imported; 1 failed"));
    }

    #[tokio::test]
    async fn empty_import_finishes_without_waiting_for_import_lock_or_discord() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1/unused")
            .unwrap();
        let discord_ctx = RwFuture::new(std::future::pending::<DiscordCtx>());
        let import_lock = Arc::new(Mutex::new(()));
        let _guard = import_lock.0.lock().await;
        let jobs: RaceImportJobs = Arc::default();
        let job_id = Uuid::new_v4();
        jobs.write().await.insert(
            job_id,
            RaceImportJob {
                series: Series::Standard,
                event: "import-test".to_owned(),
                status: RaceImportStatus::Running {
                    total: 0,
                    completed: 0,
                    failed: Vec::new(),
                },
            },
        );
        let skips = vec![("set 1".to_owned(), "already exists".to_owned())];
        tokio::time::timeout(
            Duration::from_secs(1),
            run_race_import(
                &pool,
                &discord_ctx,
                &import_lock,
                &jobs,
                job_id,
                Vec::new(),
                skips,
            ),
        )
        .await
        .expect("an empty import should finish immediately");
        let jobs = jobs.read().await;
        let status = &jobs.get(&job_id).unwrap().status;
        assert!(matches!(
            status,
            RaceImportStatus::Done {
                total: 0,
                completed: 0,
                ..
            }
        ));
        let html = race_import_status_content(status).0;
        assert!(html.contains("1 matches skipped"));
        assert!(html.contains("already exists"));
        assert!(!html.contains("location.reload()"));
    }
}
