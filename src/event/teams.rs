use {
    crate::{
        event::{
            Data, DataError, QualifierScoreHiding, Role, SignupStatus, Tab, enter,
            pooled_qualifiers,
        },
        prelude::*,
        time::decode_pginterval,
    },
    noisy_float::prelude::*,
    racetime::model::{EntrantStatusValue, RaceStatusValue},
    sqlx::types::Json,
    std::hash::Hasher,
};

#[derive(Clone, Copy)]
pub(crate) enum QualifierKind {
    None,
    Rank,
    Single { show_times: bool },
    Score(QualifierScoreKind),
    SongsOfHope,
    PooledByMode { required_modes: usize },
}

#[derive(Clone, Copy)]
pub(crate) enum QualifierScoreKind {
    Standard,
    Sgl2023Online,
    Sgl2024Online,
    Sgl2025Online,
    TwwrMiniblins26,
    TwwrMain,
    TimeRelative(super::scoring::ParScoreConfig),
}

impl QualifierScoreKind {
    #[allow(dead_code)] // will be used in admin UI
    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Sgl2023Online => "sgl_2023_online",
            Self::Sgl2024Online => "sgl_2024_online",
            Self::Sgl2025Online => "sgl_2025_online",
            Self::TwwrMiniblins26 => "twwr_miniblins26",
            Self::TwwrMain => "twwr_main",
            Self::TimeRelative(_) => "time_relative",
        }
    }

    pub(crate) fn from_slug(s: &str) -> Option<Self> {
        match s {
            "standard" => Some(Self::Standard),
            "sgl_2023_online" => Some(Self::Sgl2023Online),
            "sgl_2024_online" => Some(Self::Sgl2024Online),
            "sgl_2025_online" => Some(Self::Sgl2025Online),
            "twwr_miniblins26" => Some(Self::TwwrMiniblins26),
            "twwr_main" => Some(Self::TwwrMain),
            "time_relative" => Some(Self::TimeRelative(super::scoring::ParScoreConfig::default())),
            _ => None,
        }
    }

    pub(crate) fn required_qualifiers(self) -> usize {
        match self {
            Self::Standard => 5,
            Self::Sgl2023Online | Self::Sgl2024Online | Self::Sgl2025Online => 3,
            Self::TwwrMiniblins26 | Self::TwwrMain => 2,
            Self::TimeRelative(config) => config.required_finishes,
        }
    }

    pub(crate) fn max_qualifiers_that_count(self) -> usize {
        match self {
            Self::TwwrMiniblins26 | Self::TwwrMain => 4,
            Self::TimeRelative(config) => config.counted_attempts,
            _ => usize::MAX,
        }
    }
}

pub(crate) enum MemberUser {
    MidosHouse(User),
    RaceTime {
        id: String,
        url: String,
        name: String,
    },
    /// A user who represents someone new joining future qualifiers, for worst-case placement calculation.
    Newcomer,
    Deleted,
}

impl PartialEq for MemberUser {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::MidosHouse(user1), Self::MidosHouse(user2)) => user1.id == user2.id,
            (Self::RaceTime { id: id1, .. }, Self::RaceTime { id: id2, .. }) => id1 == id2,
            (Self::Newcomer, Self::Newcomer) => true,
            (Self::Deleted, Self::Deleted) => true,
            (Self::MidosHouse(user), Self::RaceTime { id, .. })
            | (Self::RaceTime { id, .. }, Self::MidosHouse(user)) => user
                .racetime
                .as_ref()
                .is_some_and(|racetime| racetime.id == *id),
            (Self::MidosHouse(_), Self::Newcomer | Self::Deleted)
            | (Self::RaceTime { .. }, Self::Newcomer | Self::Deleted)
            | (Self::Newcomer | Self::Deleted, Self::MidosHouse(_))
            | (Self::Newcomer | Self::Deleted, Self::RaceTime { .. })
            | (Self::Newcomer, Self::Deleted)
            | (Self::Deleted, Self::Newcomer) => false,
        }
    }
}

impl Eq for MemberUser {}

impl Hash for MemberUser {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::MidosHouse(user) => {
                if let Some(racetime) = user.racetime.as_ref() {
                    0u8.hash(state);
                    racetime.id.hash(state);
                } else {
                    1u8.hash(state);
                    user.id.hash(state);
                }
            }
            Self::RaceTime { id, .. } => {
                0u8.hash(state);
                id.hash(state);
            }
            Self::Newcomer => {
                2u8.hash(state);
            }
            Self::Deleted => {
                3u8.hash(state);
            }
        }
    }
}

impl PartialOrd for MemberUser {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MemberUser {
    fn cmp(&self, other: &Self) -> Ordering {
        let racetime_id1 = match self {
            Self::MidosHouse(user) => user.racetime.as_ref().map(|racetime| &racetime.id),
            Self::RaceTime { id, .. } => Some(id),
            Self::Newcomer | Self::Deleted => None,
        };
        let racetime_id2 = match other {
            Self::MidosHouse(user) => user.racetime.as_ref().map(|racetime| &racetime.id),
            Self::RaceTime { id, .. } => Some(id),
            Self::Newcomer | Self::Deleted => None,
        };
        if let (Some(id1), Some(id2)) = (racetime_id1, racetime_id2) {
            id1.cmp(id2)
        } else {
            match (self, other) {
                (Self::MidosHouse(user1), Self::MidosHouse(user2)) => user1
                    .racetime
                    .is_some()
                    .cmp(&user2.racetime.is_some())
                    .then_with(|| user1.id.cmp(&user2.id)),
                (Self::MidosHouse(_), Self::RaceTime { .. }) => Less,
                (Self::MidosHouse(_), Self::Newcomer) => Less,
                (Self::MidosHouse(_), Self::Deleted) => Less,
                (Self::RaceTime { .. }, Self::MidosHouse(_)) => Greater,
                (Self::RaceTime { id: id1, .. }, Self::RaceTime { id: id2, .. }) => id1.cmp(id2),
                (Self::RaceTime { .. }, Self::Newcomer) => Less,
                (Self::RaceTime { .. }, Self::Deleted) => Less,
                (Self::Newcomer, Self::MidosHouse(_)) => Greater,
                (Self::Newcomer, Self::RaceTime { .. }) => Greater,
                (Self::Newcomer, Self::Newcomer) => Equal,
                (Self::Newcomer, Self::Deleted) => Less,
                (Self::Deleted, Self::MidosHouse(_)) => Greater,
                (Self::Deleted, Self::RaceTime { .. }) => Greater,
                (Self::Deleted, Self::Newcomer) => Greater,
                (Self::Deleted, Self::Deleted) => Equal,
            }
        }
    }
}

impl PartialEq<User> for MemberUser {
    fn eq(&self, other: &User) -> bool {
        match self {
            Self::MidosHouse(user) => user == other,
            Self::RaceTime { id, .. } => other
                .racetime
                .as_ref()
                .is_some_and(|racetime| racetime.id == *id),
            Self::Newcomer => false,
            Self::Deleted => false,
        }
    }
}

impl From<Option<racetime::model::UserData>> for MemberUser {
    fn from(user: Option<racetime::model::UserData>) -> Self {
        if let Some(user) = user {
            Self::RaceTime {
                id: user.id,
                url: user.url,
                name: user.name,
            }
        } else {
            Self::Deleted
        }
    }
}

pub(crate) struct SignupsMember {
    role: Role,
    pub(crate) user: MemberUser,
    pub(crate) is_confirmed: bool,
    pub(crate) qualifier_time: Option<Duration>,
    qualifier_vod: Option<String>,
}

/// Source of a qualifier score (live race or async).
#[derive(Clone)]
pub(crate) enum RoundSource {
    /// Live qualifier race, with the race number (1-indexed).
    Live(i64),
    /// Async qualifier display name; results are grouped by stable async ID.
    Async(String),
    PooledMode(String),
}

impl fmt::Display for RoundSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RoundSource::Live(n) => write!(f, "Live {n}"),
            RoundSource::Async(name) => f.write_str(name),
            RoundSource::PooledMode(name) => f.write_str(name),
        }
    }
}

/// A single round's score with its source information.
#[derive(Clone)]
pub(crate) struct RoundScore {
    pub(crate) score: R64,
    pub(crate) source: RoundSource,
}

#[derive(Clone)]
pub(crate) enum Qualification {
    Single {
        qualified: bool,
    },
    TriforceBlitz {
        qualified: bool,
        pieces: i16,
    },
    Multiple {
        num_entered: usize,
        num_finished: usize,
        /// Number of forfeited/DQ races (entered but not finished with a valid time)
        num_forfeited: usize,
        score: R64,
        /// Per-round scores in chronological order, for expandable breakdown display.
        round_scores: Vec<RoundScore>,
    },
}

pub(crate) struct SignupsTeam {
    pub(crate) team: Option<Team>,
    pub(crate) members: Vec<SignupsMember>,
    pub(crate) qualification: Qualification,
    pub(crate) custom_choices: HashMap<String, String>,
    pub(crate) is_opted_out: bool,
}

/// Whether a `Score`-kind entrant has not yet met the minimum qualifier requirement (dimmed/not qualified in the table).
fn is_score_qualifier_dimmed(qualifier_kind: QualifierKind, qualification: &Qualification) -> bool {
    match qualifier_kind {
        QualifierKind::None
        | QualifierKind::Rank
        | QualifierKind::Single { .. }
        | QualifierKind::SongsOfHope => false,
        QualifierKind::PooledByMode { required_modes } => {
            let Qualification::Multiple {
                num_finished,
                score,
                ..
            } = qualification
            else {
                unreachable!("qualification kind mismatch")
            };
            *num_finished < required_modes || *score < r64(0.0)
        }
        QualifierKind::Score(QualifierScoreKind::Standard) => {
            let Qualification::Multiple { num_finished, .. } = qualification else {
                unreachable!("qualification kind mismatch")
            };
            *num_finished < 5
        }
        QualifierKind::Score(
            QualifierScoreKind::Sgl2023Online | QualifierScoreKind::Sgl2024Online,
        ) => {
            let Qualification::Multiple { num_entered, .. } = qualification else {
                unreachable!("qualification kind mismatch")
            };
            *num_entered < 3
        }
        QualifierKind::Score(QualifierScoreKind::Sgl2025Online) => {
            let Qualification::Multiple { num_finished, .. } = qualification else {
                unreachable!("qualification kind mismatch")
            };
            *num_finished < 3
        }
        QualifierKind::Score(
            kind @ (QualifierScoreKind::TwwrMiniblins26
            | QualifierScoreKind::TwwrMain
            | QualifierScoreKind::TimeRelative(_)),
        ) => {
            let Qualification::Multiple { num_finished, .. } = qualification else {
                unreachable!("qualification kind mismatch")
            };
            *num_finished < kind.required_qualifiers()
        }
    }
}

/// Whether an entrant is already qualified, if the qualifier kind tracks a qualified status at all.
fn is_qualified(qualifier_kind: QualifierKind, qualification: &Qualification) -> Option<bool> {
    match (qualifier_kind, qualification) {
        (QualifierKind::None | QualifierKind::Rank, _) => None,
        (
            QualifierKind::Single { .. } | QualifierKind::SongsOfHope,
            Qualification::Single { qualified } | Qualification::TriforceBlitz { qualified, .. },
        ) => Some(*qualified),
        (QualifierKind::Score(_), qualification @ Qualification::Multiple { .. }) => {
            Some(!is_score_qualifier_dimmed(qualifier_kind, qualification))
        }
        (QualifierKind::PooledByMode { .. }, qualification @ Qualification::Multiple { .. }) => {
            Some(!is_score_qualifier_dimmed(qualifier_kind, qualification))
        }
        _ => None,
    }
}

pub(crate) struct Cache {
    http_client: reqwest::Client,
    race_data: HashMap<Url, RaceData>,
}

impl Cache {
    pub(crate) fn new(http_client: reqwest::Client) -> Self {
        Self {
            race_data: HashMap::default(),
            http_client,
        }
    }

    pub(crate) async fn race_data(&mut self, room: &Url) -> Result<&RaceData, cal::Error> {
        Ok(match self.race_data.entry(room.clone()) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) => entry.insert(
                self.http_client
                    .get(format!("{room}/data"))
                    .send()
                    .await?
                    .detailed_error_for_status()
                    .await?
                    .json_with_text_in_error::<RaceData>()
                    .await?,
            ),
        })
    }
}

pub(crate) async fn signups_sorted(
    transaction: &mut Transaction<'_, Postgres>,
    cache: &mut Cache,
    me: Option<&User>,
    data: &Data<'_>,
    is_organizer: bool,
    qualifier_kind: QualifierKind,
    worst_case_extrapolation: Option<&MemberUser>,
    all_qualifiers_ended: bool,
    include_opted_out: bool,
) -> Result<Vec<SignupsTeam>, cal::Error> {
    let now = Utc::now();
    let mut signups = match qualifier_kind {
        QualifierKind::Score(score_kind) => {
            let mut scores = HashMap::<_, Vec<(DateTime<Utc>, R64, RoundSource)>>::default();
            let qualifier_races = Race::for_event(transaction, &cache.http_client, data).await?;
            let async_results = sqlx::query!(r#"
                    SELECT
                        ap.player AS "player: Id<Users>",
                        ap.time,
                        ap.async_id, a.name,
                        at.start_time,
                        a.end_time AS async_end_time
                    FROM async_players ap
                    INNER JOIN team_members tm ON tm.member = ap.player
                    INNER JOIN teams t ON t.id = tm.team AND t.series = $1 AND t.event = $2 AND NOT t.resigned
                    INNER JOIN async_teams at ON at.team = t.id AND at.async_id = ap.async_id
                    INNER JOIN asyncs a ON a.series = $1 AND a.event = $2 AND a.id = ap.async_id
                    WHERE ap.series = $1 AND ap.event = $2
                    AND a.kind = 'qualifier'
                    AND at.submitted IS NOT NULL
                "#, data.series as _, &data.event).fetch_all(&mut **transaction).await?;
            // Eligibility uses live and async attempts together, including hidden results.
            let eligible_par_times = if let QualifierScoreKind::TimeRelative(config) = score_kind
                && !config.ineligible_players_count_towards_average
            {
                let mut results = Vec::new();
                for race in &qualifier_races {
                    if !race.is_qualifier {
                        continue;
                    }
                    let Ok(room) = race.rooms().exactly_one() else {
                        continue;
                    };
                    let room_data = cache.race_data(&room).await?;
                    if room_data.hide_entrants
                        || matches!(
                            room_data.status.value,
                            RaceStatusValue::Open | RaceStatusValue::Cancelled
                        )
                    {
                        continue;
                    }
                    for entrant in &room_data.entrants {
                        let user = MemberUser::from(
                            entrant.user.clone().map(racetime::model::UserData::try_from).transpose()?,
                        );
                        let finish = match entrant.status.value {
                            EntrantStatusValue::Requested => continue,
                            EntrantStatusValue::Invited
                            | EntrantStatusValue::NotReady
                            | EntrantStatusValue::Ready
                            | EntrantStatusValue::InProgress => {
                                let Some(extrapolate_for) = worst_case_extrapolation else {
                                    continue;
                                };
                                (user != *extrapolate_for).then(|| {
                                    room_data.started_at
                                        .and_then(|start| (now - start).to_std().ok())
                                        .unwrap_or_default()
                                })
                            }
                            EntrantStatusValue::Done => entrant.finish_time,
                            EntrantStatusValue::Declined
                            | EntrantStatusValue::Dnf
                            | EntrantStatusValue::Dq => None,
                        };
                        results.push(super::scoring::ParResult {
                            player: user,
                            started_at: room_data.started_at.unwrap_or(now),
                            round: (false, i64::from(race.id)),
                            finish,
                        });
                    }
                }
                for row in &async_results {
                    let user = User::from_id(&mut **transaction, row.player)
                        .await?
                        .expect("async player not found");
                    results.push(super::scoring::ParResult {
                        player: MemberUser::MidosHouse(user),
                        started_at: row.start_time.unwrap_or(now),
                        round: (true, row.async_id),
                        finish: row.time.as_ref()
                            .and_then(|time| decode_pginterval(time.clone()).ok()),
                    });
                }
                Some(config.eligible_par_times(&results))
            } else {
                None
            };
            for race in qualifier_races {
                if !race.is_qualifier {
                    continue;
                }
                let live_race_num = race.qualifier_number.unwrap_or(1);
                let Ok(room) = race.rooms().exactly_one() else {
                    if let Some(extrapolate_for) = worst_case_extrapolation {
                        scores.entry(MemberUser::Newcomer).or_default();
                        for (user, score) in &mut scores {
                            score.push((
                                now,
                                r64(if user == extrapolate_for {
                                    0.0
                                } else {
                                    match score_kind {
                                        QualifierScoreKind::Standard => 1100.0,
                                        QualifierScoreKind::Sgl2023Online
                                        | QualifierScoreKind::Sgl2024Online
                                        | QualifierScoreKind::Sgl2025Online => 110.0,
                                        QualifierScoreKind::TwwrMiniblins26 => 5000.0,
                                        QualifierScoreKind::TwwrMain => 2000.0,
                                        QualifierScoreKind::TimeRelative(config) => {
                                            config.maximum.unwrap_or(config.extrapolation_score)
                                        }
                                    }
                                }),
                                RoundSource::Live(live_race_num),
                            ));
                        }
                    }
                    continue;
                };
                let room_data = cache.race_data(&room).await?;
                let race_start = room_data.started_at.unwrap_or(now);
                if room_data.hide_entrants {
                    if let Some(extrapolate_for) = worst_case_extrapolation {
                        scores.entry(MemberUser::Newcomer).or_default();
                        for (user, score) in &mut scores {
                            score.push((
                                race_start,
                                r64(if user == extrapolate_for {
                                    0.0
                                } else {
                                    match score_kind {
                                        QualifierScoreKind::Standard => 1100.0,
                                        QualifierScoreKind::Sgl2023Online
                                        | QualifierScoreKind::Sgl2024Online
                                        | QualifierScoreKind::Sgl2025Online => 110.0,
                                        QualifierScoreKind::TwwrMiniblins26 => 5000.0,
                                        QualifierScoreKind::TwwrMain => 2000.0,
                                        QualifierScoreKind::TimeRelative(config) => {
                                            config.maximum.unwrap_or(config.extrapolation_score)
                                        }
                                    }
                                }),
                                RoundSource::Live(live_race_num),
                            ));
                        }
                    }
                } else {
                    match room_data.status.value {
                        RaceStatusValue::Open => {
                            if let Some(extrapolate_for) = worst_case_extrapolation {
                                scores.entry(MemberUser::Newcomer).or_default();
                                for (user, score) in &mut scores {
                                    score.push((
                                        race_start,
                                        r64(if user == extrapolate_for {
                                            0.0
                                        } else {
                                            match score_kind {
                                                QualifierScoreKind::Standard => 1100.0,
                                                QualifierScoreKind::Sgl2023Online
                                                | QualifierScoreKind::Sgl2024Online
                                                | QualifierScoreKind::Sgl2025Online => 110.0,
                                                QualifierScoreKind::TwwrMiniblins26 => 5000.0,
                                                QualifierScoreKind::TwwrMain => 2000.0,
                                                QualifierScoreKind::TimeRelative(config) => {
                                                    config.maximum.unwrap_or(config.extrapolation_score)
                                                }
                                            }
                                        }),
                                        RoundSource::Live(live_race_num),
                                    ));
                                }
                            }
                        }
                        RaceStatusValue::Cancelled => {}
                        RaceStatusValue::Invitational
                        | RaceStatusValue::Pending
                        | RaceStatusValue::InProgress
                        | RaceStatusValue::Finished => {
                            let mut entrants = room_data.entrants.clone();
                            match score_kind {
                                _ => {}
                            }
                            for entrant in &mut entrants {
                                let user = entrant
                                    .user
                                    .clone()
                                    .map(racetime::model::UserData::try_from)
                                    .transpose()?;
                                match entrant.status.value {
                                    EntrantStatusValue::Requested => {}
                                    EntrantStatusValue::Invited
                                    | EntrantStatusValue::NotReady
                                    | EntrantStatusValue::Ready
                                    | EntrantStatusValue::InProgress => {
                                        if let Some(extrapolate_for) = worst_case_extrapolation {
                                            let user = MemberUser::from(user);
                                            if user == *extrapolate_for {
                                                entrant.status.value = EntrantStatusValue::Dnf;
                                            } else {
                                                entrant.status.value = EntrantStatusValue::Done;
                                                entrant.finish_time = Some(
                                                    room_data
                                                        .started_at
                                                        .and_then(|started_at| {
                                                            (now - started_at).to_std().ok()
                                                        })
                                                        .unwrap_or_default(),
                                                );
                                            }
                                        }
                                    }
                                    EntrantStatusValue::Done => {}
                                    EntrantStatusValue::Declined
                                    | EntrantStatusValue::Dnf
                                    | EntrantStatusValue::Dq => entrant.finish_time = None,
                                }
                            }
                            entrants.sort_unstable_by_key(|entrant| {
                                (entrant.finish_time.is_none(), entrant.finish_time)
                            });
                            let num_entrants = entrants.len();
                            let finish_times = entrants
                                .iter()
                                .filter_map(|entrant| entrant.finish_time)
                                .collect_vec();
                            let finish_times = eligible_par_times.as_ref()
                                .map_or(finish_times, |times| {
                                    times.get(&(false, i64::from(race.id)))
                                        .cloned().unwrap_or_default()
                                });
                            let num_finishers = finish_times.len();
                            let par_cutoff = match score_kind {
                                QualifierScoreKind::Standard => 7u8,
                                QualifierScoreKind::Sgl2023Online
                                | QualifierScoreKind::Sgl2024Online
                                | QualifierScoreKind::Sgl2025Online => {
                                    if num_entrants < 20 {
                                        3
                                    } else {
                                        4
                                    }
                                }
                                QualifierScoreKind::TwwrMiniblins26
                                | QualifierScoreKind::TwwrMain => 3,
                                QualifierScoreKind::TimeRelative(config) => {
                                    config.par_finishers.into()
                                }
                            };
                            if worst_case_extrapolation.is_none()
                                && room_data.status.value != RaceStatusValue::Finished
                                && num_finishers < usize::from(par_cutoff)
                                && eligible_par_times.is_none()
                            {
                                continue; // scores are not yet accurate
                            }
                            for entrant in entrants {
                                match entrant.status.value {
                                    EntrantStatusValue::Requested
                                    | EntrantStatusValue::Invited
                                    | EntrantStatusValue::NotReady
                                    | EntrantStatusValue::Ready
                                    | EntrantStatusValue::InProgress => continue, // score not yet determined
                                    EntrantStatusValue::Done
                                    | EntrantStatusValue::Declined
                                    | EntrantStatusValue::Dnf
                                    | EntrantStatusValue::Dq => {}
                                }
                                let user = entrant
                                    .user
                                    .clone()
                                    .map(racetime::model::UserData::try_from)
                                    .transpose()?;
                                scores.entry(MemberUser::from(user)).or_default().push((
                                    race_start,
                                    r64(if let Some(finish_time) = entrant.finish_time {
                                        match score_kind {
                                            QualifierScoreKind::Standard => {
                                                // https://docs.google.com/document/d/1IHrOGxFQpt3HpQ-9kQ6AVAARc04x6c96N1aHnHfHaKM/edit
                                                let finish_time = TimeDelta::from_std(finish_time)
                                                    .expect("finish time out of range");
                                                let par_cutoff =
                                                    usize::from(par_cutoff).min(num_entrants);
                                                let par_times = finish_times[0..par_cutoff]
                                                    .iter()
                                                    .map(|&finish_time| {
                                                        TimeDelta::from_std(finish_time)
                                                            .expect("finish time out of range")
                                                    })
                                                    .collect_vec();
                                                let t_average = par_times.iter().sum::<TimeDelta>()
                                                    / i32::try_from(par_cutoff)
                                                        .expect("too many entrants");
                                                let t_j_h = TimeDelta::minutes(8).mul_f64(
                                                    1.0.min(
                                                        0.0.max(
                                                            (TimeDelta::hours(2)
                                                                + TimeDelta::minutes(30)
                                                                - t_average)
                                                                .div_duration_f64(
                                                                    TimeDelta::hours(2)
                                                                        + TimeDelta::minutes(30)
                                                                        - (TimeDelta::hours(1)
                                                                            + TimeDelta::minutes(
                                                                                40,
                                                                            )),
                                                                ),
                                                        ),
                                                    ),
                                                );
                                                let t_jet = TimeDelta::minutes(8).min(
                                                    t_j_h.mul_f64(0.0.max(
                                                        (finish_time - t_average).div_duration_f64(
                                                            TimeDelta::minutes(8),
                                                        ) * 0.35,
                                                    )),
                                                );
                                                let t_g_h = TimeDelta::from_secs_f64(
                                                    (par_times
                                                        .iter()
                                                        .map(|finish_time| {
                                                            finish_time
                                                                .abs_diff(t_average)
                                                                .as_secs_f64()
                                                                .powi(2)
                                                        })
                                                        .sum::<f64>()
                                                        / 1.max(par_cutoff - 1) as f64)
                                                        .sqrt(),
                                                );
                                                let sigma_finish =
                                                    t_g_h.div_duration_f64(t_average);
                                                let t_gamble = TimeDelta::minutes(5).min(
                                                    t_g_h.mul_f64(
                                                        0.0.max(
                                                            (finish_time - t_average)
                                                                .div_duration_f64(t_g_h)
                                                                * 0.0.max(
                                                                    sigma_finish / 0.035 - 1.0,
                                                                )
                                                                * 0.3,
                                                        ),
                                                    ),
                                                );
                                                ((1.0
                                                    - (finish_time
                                                        - t_average
                                                        - TimeDelta::minutes(10)
                                                            .min(t_jet + t_gamble))
                                                    .div_duration_f64(t_average))
                                                    * 1000.0)
                                                    .clamp(100.0, 1100.0)
                                            }
                                            QualifierScoreKind::Sgl2023Online
                                            | QualifierScoreKind::Sgl2024Online
                                            | QualifierScoreKind::Sgl2025Online => {
                                                let par_time = finish_times
                                                    [0..usize::from(par_cutoff)]
                                                    .iter()
                                                    .sum::<Duration>()
                                                    / u32::from(par_cutoff);
                                                (100.0
                                                    * (2.0
                                                        - (finish_time.as_secs_f64()
                                                            / par_time.as_secs_f64())))
                                                .clamp(10.0, 110.0)
                                            }
                                            QualifierScoreKind::TwwrMiniblins26 => {
                                                let par_time = finish_times
                                                    [0..usize::from(par_cutoff)]
                                                    .iter()
                                                    .sum::<Duration>()
                                                    / u32::from(par_cutoff);
                                                (2000.0
                                                    + ((1.0
                                                        - (finish_time.as_secs_f64()
                                                            - par_time.as_secs_f64())
                                                            / par_time.as_secs_f64())
                                                        * 1000.0)
                                                        .floor())
                                                .max(100.0)
                                            }
                                            QualifierScoreKind::TwwrMain => {
                                                let par_time = finish_times
                                                    [0..usize::from(par_cutoff)]
                                                    .iter()
                                                    .sum::<Duration>()
                                                    / u32::from(par_cutoff);
                                                ((1.0
                                                    - (finish_time.as_secs_f64()
                                                        - par_time.as_secs_f64())
                                                        / par_time.as_secs_f64())
                                                    * 1000.0)
                                                    .max(100.0)
                                            }
                                            QualifierScoreKind::TimeRelative(config) => {
                                                finish_times
                                                    .get(..usize::from(par_cutoff))
                                                    .and_then(|times| {
                                                        config.points(
                                                            finish_time,
                                                            times.iter().sum::<Duration>()
                                                                / u32::from(par_cutoff),
                                                        )
                                                    })
                                                    .unwrap_or(-1.0)
                                            }
                                        }
                                    } else {
                                        0.0
                                    }),
                                    RoundSource::Live(live_race_num),
                                ));
                            }
                        }
                    }
                }
            }
            // Integrate async qualifier scores
            {
                // Calculate par separately for each async, regardless of its name.
                let mut async_by_id =
                    HashMap::<i64, Vec<(Id<Users>, Duration, DateTime<Utc>)>>::new();
                for row in &async_results {
                    // For async_only visibility, skip results from async windows that haven't closed yet (organizers see all)
                    if !is_organizer
                        && data.qualifier_score_hiding == QualifierScoreHiding::AsyncOnly
                    {
                        if row.async_end_time.is_none_or(|end| end > now) {
                            continue;
                        }
                    }
                    if let Some(ref time_interval) = row.time {
                        if let Ok(time) = decode_pginterval(time_interval.clone()) {
                            let start_time = row.start_time.unwrap_or(now);
                            async_by_id
                                .entry(row.async_id)
                                .or_default()
                                .push((row.player, time, start_time));
                        }
                    }
                }

                for (async_id, mut results) in async_by_id {
                    let name = &async_results.iter().find(|row| row.async_id == async_id).expect("async result group exists").name;
                    results.sort_by_key(|(_, time, _)| *time);
                    let finish_times: Vec<Duration> = results.iter().map(|(_, t, _)| *t).collect();
                    let finish_times = eligible_par_times.as_ref().map_or(finish_times, |times| {
                        times.get(&(true, async_id)).cloned().unwrap_or_default()
                    });
                    let num_entrants = results.len();
                    let par_cutoff = match score_kind {
                        QualifierScoreKind::Standard => 7usize.min(num_entrants),
                        QualifierScoreKind::Sgl2023Online
                        | QualifierScoreKind::Sgl2024Online
                        | QualifierScoreKind::Sgl2025Online => {
                            if num_entrants < 20 {
                                3
                            } else {
                                4
                            }
                        }
                        QualifierScoreKind::TwwrMiniblins26 | QualifierScoreKind::TwwrMain => 3,
                        QualifierScoreKind::TimeRelative(config) => config.par_finishers.into(),
                    };
                    if finish_times.len() < par_cutoff {
                        if matches!(
                            score_kind,
                            QualifierScoreKind::TwwrMiniblins26
                                | QualifierScoreKind::TwwrMain
                                | QualifierScoreKind::TimeRelative(_)
                        ) {
                            // Not enough finishers for par — record entries with a
                            // sentinel score of -1 so participation counts are accurate.
                            // Scores will be recalculated when enough finishers exist.
                            for (player_id, _finish_time, start_time) in &results {
                                let user = User::from_id(&mut **transaction, *player_id)
                                    .await?
                                    .expect("async player not found");
                                scores
                                    .entry(MemberUser::MidosHouse(user))
                                    .or_default()
                                    .push((*start_time, r64(-1.0), RoundSource::Async(name.clone())));
                            }
                        }
                        continue;
                    }

                    for (player_id, finish_time, start_time) in &results {
                        let score = match score_kind {
                            QualifierScoreKind::Standard => {
                                let finish_time = TimeDelta::from_std(*finish_time)
                                    .expect("finish time out of range");
                                let par_times = finish_times[0..par_cutoff]
                                    .iter()
                                    .map(|&ft| {
                                        TimeDelta::from_std(ft).expect("finish time out of range")
                                    })
                                    .collect_vec();
                                let t_average = par_times.iter().sum::<TimeDelta>()
                                    / i32::try_from(par_cutoff).expect("too many entrants");
                                let t_j_h = TimeDelta::minutes(8).mul_f64(
                                    1.0.min(
                                        0.0.max(
                                            (TimeDelta::hours(2) + TimeDelta::minutes(30)
                                                - t_average)
                                                .div_duration_f64(
                                                    TimeDelta::hours(2) + TimeDelta::minutes(30)
                                                        - (TimeDelta::hours(1)
                                                            + TimeDelta::minutes(40)),
                                                ),
                                        ),
                                    ),
                                );
                                let t_jet = TimeDelta::minutes(8).min(
                                    t_j_h.mul_f64(
                                        0.0.max(
                                            (finish_time - t_average)
                                                .div_duration_f64(TimeDelta::minutes(8))
                                                * 0.35,
                                        ),
                                    ),
                                );
                                let t_g_h = TimeDelta::from_secs_f64(
                                    (par_times
                                        .iter()
                                        .map(|ft| ft.abs_diff(t_average).as_secs_f64().powi(2))
                                        .sum::<f64>()
                                        / 1.max(par_cutoff - 1) as f64)
                                        .sqrt(),
                                );
                                let sigma_finish = t_g_h.div_duration_f64(t_average);
                                let t_gamble = TimeDelta::minutes(5).min(t_g_h.mul_f64(0.0.max(
                                    (finish_time - t_average).div_duration_f64(t_g_h)
                                        * 0.0.max(sigma_finish / 0.035 - 1.0)
                                        * 0.3,
                                )));
                                ((1.0
                                    - (finish_time
                                        - t_average
                                        - TimeDelta::minutes(10).min(t_jet + t_gamble))
                                    .div_duration_f64(t_average))
                                    * 1000.0)
                                    .clamp(100.0, 1100.0)
                            }
                            QualifierScoreKind::Sgl2023Online
                            | QualifierScoreKind::Sgl2024Online
                            | QualifierScoreKind::Sgl2025Online => {
                                let par_time = finish_times[0..par_cutoff].iter().sum::<Duration>()
                                    / par_cutoff as u32;
                                (100.0
                                    * (2.0 - (finish_time.as_secs_f64() / par_time.as_secs_f64())))
                                .clamp(10.0, 110.0)
                            }
                            QualifierScoreKind::TwwrMiniblins26 => {
                                let par_time = finish_times[0..par_cutoff].iter().sum::<Duration>()
                                    / par_cutoff as u32;
                                (2000.0
                                    + ((1.0
                                        - (finish_time.as_secs_f64() - par_time.as_secs_f64())
                                            / par_time.as_secs_f64())
                                        * 1000.0)
                                        .floor())
                                .max(100.0)
                            }
                            QualifierScoreKind::TwwrMain => {
                                let par_time = finish_times[0..par_cutoff].iter().sum::<Duration>()
                                    / par_cutoff as u32;
                                ((1.0
                                    - (finish_time.as_secs_f64() - par_time.as_secs_f64())
                                        / par_time.as_secs_f64())
                                    * 1000.0)
                                    .max(100.0)
                            }
                            QualifierScoreKind::TimeRelative(config) => config
                                .points(
                                    *finish_time,
                                    finish_times[..par_cutoff].iter().sum::<Duration>()
                                        / par_cutoff as u32,
                                )
                                .unwrap_or(-1.0),
                        };
                        let user = User::from_id(&mut **transaction, *player_id)
                            .await?
                            .expect("async player not found");
                        scores
                            .entry(MemberUser::MidosHouse(user))
                            .or_default()
                            .push((*start_time, r64(score), RoundSource::Async(name.clone())));
                    }
                }
                // Count forfeits/DNFs as entered (score 0) even though they have no time
                for row in &async_results {
                    if row.time.is_some() {
                        continue;
                    } // finishers already handled above
                    // For async_only visibility, skip forfeits from async windows that haven't closed yet (organizers see all)
                    if !is_organizer
                        && data.qualifier_score_hiding == QualifierScoreHiding::AsyncOnly
                    {
                        if row.async_end_time.is_none_or(|end| end > now) {
                            continue;
                        }
                    }
                    let start_time = row.start_time.unwrap_or(now);
                    let user = User::from_id(&mut **transaction, row.player)
                        .await?
                        .expect("async player not found");
                    scores
                        .entry(MemberUser::MidosHouse(user))
                        .or_default()
                        .push((start_time, r64(0.0), RoundSource::Async(row.name.clone())));
                }
            }
            let teams = Team::for_event(&mut *transaction, data.series, &data.event).await?;
            let mut team_choices: HashMap<_, _> = sqlx::query_as::<_, (Id<Teams>, Json<HashMap<String, String>>)>(
                "SELECT id, custom_choices FROM teams WHERE series = $1 AND event = $2 AND NOT resigned",
            )
            .bind(data.series)
            .bind(&*data.event)
            .fetch_all(&mut **transaction)
            .await?
            .into_iter()
            .collect();
            let mut user_teams = HashMap::new();
            for team in &teams {
                let user = team
                    .members(&mut *transaction)
                    .await?
                    .into_iter()
                    .exactly_one()
                    .expect("SGL-style qualifiers in team-based event");
                let racetime_id = user
                    .racetime
                    .as_ref()
                    .expect("SGL-style qualifiers with entrant without racetime.gg account")
                    .id
                    .clone();
                user_teams.insert(user.id, team.clone());
                if let Some(live_scores) = scores.remove(&MemberUser::RaceTime {
                    id: racetime_id,
                    url: String::default(),
                    name: String::default(),
                }) {
                    scores
                        .entry(MemberUser::MidosHouse(user))
                        .or_default()
                        .extend(live_scores);
                } else {
                    // Player might only have async results — ensure they have an entry
                    scores.entry(MemberUser::MidosHouse(user)).or_default();
                }
            }
            // Query opt_outs for both racetime_id and user_id
            let opt_out_racetime_ids: Vec<String> = sqlx::query_scalar!(
                "SELECT racetime_id FROM opt_outs WHERE series = $1 AND event = $2",
                data.series as _,
                &data.event
            )
            .fetch_all(&mut **transaction)
            .await?;
            let opt_out_user_ids: Vec<i64> = sqlx::query_scalar!(r#"SELECT user_id AS "user_id!" FROM opt_outs WHERE series = $1 AND event = $2 AND user_id IS NOT NULL"#, data.series as _, &data.event).fetch_all(&mut **transaction).await?;

            // Helper to check if a user is opted out
            let is_user_opted_out = |user: &MemberUser| -> bool {
                match user {
                    MemberUser::RaceTime { id, .. } => opt_out_racetime_ids.contains(id),
                    MemberUser::MidosHouse(u) => opt_out_user_ids.contains(&i64::from(u.id)),
                    MemberUser::Newcomer | MemberUser::Deleted => false,
                }
            };

            if worst_case_extrapolation.is_none() && data.is_started(&mut *transaction).await? {
                scores.retain(|user, _| matches!(user, MemberUser::MidosHouse(_)));
            } else if !include_opted_out {
                // Only filter out opted-out users when not including them for display
                scores.retain(|user, _| !is_user_opted_out(user));
            }
            let mut signups = Vec::with_capacity(scores.len());
            for (user, mut timestamped_scores) in scores {
                // Sort by timestamp so truncation respects chronological order
                timestamped_scores.sort_by_key(|(ts, _, _)| *ts);
                // For async_only hiding, filter out all asyncs for non-organizers from entered/finished/forfeited counts
                if !is_organizer && data.qualifier_score_hiding == QualifierScoreHiding::AsyncOnly {
                    timestamped_scores
                        .retain(|(_, _, source)| !matches!(source, RoundSource::Async(_)));
                }
                let user_opted_out = is_user_opted_out(&user);
                let team = match &user {
                    MemberUser::MidosHouse(user) => user_teams.remove(&user.id),
                    MemberUser::RaceTime { .. } | MemberUser::Newcomer | MemberUser::Deleted => None,
                };
                let custom_choices = team.as_ref()
                    .and_then(|team| team_choices.remove(&team.id))
                    .map(|choices| choices.0)
                    .unwrap_or_default();
                signups.push(SignupsTeam {
                    team,
                    members: vec![SignupsMember {
                        role: Role::None,
                        is_confirmed: match &user {
                            MemberUser::MidosHouse(user) => 'is_confirmed: {
                                for team in &teams {
                                    if team.member_ids(&mut *transaction).await?.contains(&user.id)
                                    {
                                        break 'is_confirmed true;
                                    }
                                }
                                false
                            }
                            MemberUser::RaceTime { id, .. } => 'is_confirmed: {
                                for team in &teams {
                                    if team.members(&mut *transaction).await?.iter().any(|member| {
                                        member
                                            .racetime
                                            .as_ref()
                                            .is_some_and(|racetime| racetime.id == *id)
                                    }) {
                                        break 'is_confirmed true;
                                    }
                                }
                                false
                            }
                            MemberUser::Newcomer | MemberUser::Deleted => false, // unused
                        },
                        qualifier_time: None,
                        qualifier_vod: None,
                        user,
                    }],
                    qualification: {
                        // Extract score values and sources after timestamp-based ordering
                        let round_scores_with_source: Vec<RoundScore> = timestamped_scores
                            .iter()
                            .map(|(_, s, src)| RoundScore {
                                score: *s,
                                source: src.clone(),
                            })
                            .collect();
                        let mut scores: Vec<R64> =
                            timestamped_scores.into_iter().map(|(_, s, _)| s).collect();
                        match score_kind {
                            QualifierScoreKind::Standard => {
                                scores.truncate(8); // only count the first 8 qualifiers chronologically
                                let round_scores: Vec<RoundScore> =
                                    round_scores_with_source.into_iter().take(8).collect();
                                let num_entered = scores.len();
                                scores.retain(|&score| score != 0.0); // only count finished races
                                let num_finished = scores.len();
                                scores.sort_unstable();
                                if num_entered >= 2 {
                                    scores.pop(); // remove best score
                                }
                                scores.reverse();
                                scores.truncate(4); // remove up to 3 worst scores
                                Qualification::Multiple {
                                    score: scores.iter().copied().sum::<R64>(), // overall score is sum of remaining scores
                                    num_forfeited: num_entered - num_finished,
                                    num_entered,
                                    num_finished,
                                    round_scores,
                                }
                            }
                            QualifierScoreKind::Sgl2023Online => {
                                scores.truncate(5); // only count the first 5 qualifiers chronologically
                                let round_scores: Vec<RoundScore> =
                                    round_scores_with_source.into_iter().take(5).collect();
                                let num_entered = scores.len();
                                scores.sort_unstable();
                                if num_entered >= 4 {
                                    scores.pop(); // remove best score
                                }
                                if num_entered >= 5 {
                                    scores.swap_remove(0); // remove worst score
                                }
                                let num_finished =
                                    scores.iter().filter(|score| **score != 0.0).count();
                                Qualification::Multiple {
                                    num_finished,
                                    num_forfeited: num_entered - num_finished,
                                    score: scores.iter().copied().sum::<R64>()
                                        / r64(scores.len().max(3) as f64), // overall score is average of remaining scores
                                    num_entered,
                                    round_scores,
                                }
                            }
                            QualifierScoreKind::Sgl2024Online
                            | QualifierScoreKind::Sgl2025Online => {
                                scores.truncate(6); // only count the first 6 qualifiers chronologically
                                let round_scores: Vec<RoundScore> =
                                    round_scores_with_source.into_iter().take(6).collect();
                                let num_entered = scores.len();
                                scores.sort_unstable();
                                if num_entered >= 4 {
                                    scores.swap_remove(0); // remove worst score
                                }
                                let num_finished =
                                    scores.iter().filter(|score| **score != 0.0).count();
                                Qualification::Multiple {
                                    num_finished,
                                    num_forfeited: num_entered - num_finished,
                                    score: scores.iter().copied().sum::<R64>()
                                        / r64(scores.len().max(3) as f64), // overall score is average of remaining scores
                                    num_entered,
                                    round_scores,
                                }
                            }
                            QualifierScoreKind::TwwrMiniblins26
                            | QualifierScoreKind::TwwrMain
                            | QualifierScoreKind::TimeRelative(_) => {
                                let max_count = score_kind.max_qualifiers_that_count();
                                let num_entered = scores.len().min(max_count);
                                let num_finished = scores.iter().take(max_count)
                                    .filter(|&&score| score != 0.0).count(); // -1 sentinel counts as finished
                                let configured_score =
                                    if let QualifierScoreKind::TimeRelative(config) = score_kind {
                                        Some(r64(config.aggregate(
                                            &scores.iter().map(|score| score.raw()).collect_vec(),
                                        )))
                                    } else {
                                        None
                                    };
                                scores.truncate(max_count); // only first N qualifiers contribute to score
                                let round_scores: Vec<RoundScore> = round_scores_with_source;
                                scores.retain(|&score| score > 0.0); // only keep properly scored entries
                                scores.sort_unstable();
                                scores.reverse(); // highest first
                                scores.truncate(score_kind.required_qualifiers()); // best N
                                Qualification::Multiple {
                                    score: configured_score
                                        .unwrap_or_else(|| scores.iter().copied().sum::<R64>()),
                                    num_forfeited: num_entered - num_finished,
                                    num_entered,
                                    num_finished,
                                    round_scores,
                                }
                            }
                        }
                    },
                    custom_choices,
                    is_opted_out: user_opted_out,
                });
            }
            signups
        }
        QualifierKind::PooledByMode { .. } => {
            let config = pooled_qualifiers::Config::load(transaction, data.series, &data.event)
                .await?
                .ok_or_else(|| {
                    sqlx::Error::Protocol("pooled qualifier configuration is missing".into())
                })?;
            let modes =
                pooled_qualifiers::Mode::for_event(transaction, data.series, &data.event).await?;
            let standings = pooled_qualifiers::standings(transaction, &config).await?;
            let opted_out =
                pooled_qualifiers::opted_out_racetime_ids(transaction, data.series, &data.event)
                    .await?;
            let teams = sqlx::query!(r#"SELECT id AS "id: Id<Teams>", name, racetime_slug, challonge_id, startgg_id AS "startgg_id: startgg::ID", plural_name, custom_choices AS "custom_choices: Json<HashMap<String, String>>", restream_consent, mw_impl AS "mw_impl: mw::Impl", qualifier_rank FROM teams WHERE
                series = $1
                AND event = $2
                AND NOT resigned
                AND (
                    EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $3)
                    OR NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                )
            "#, data.series as _, &data.event, me.as_ref().map(|me| PgSnowflake(me.id)) as _).fetch_all(&mut **transaction).await?;
            let qualification = |standing: Option<&pooled_qualifiers::Standing>| {
                let hide_counts = !is_organizer
                    && config
                        .results_release_at
                        .is_none_or(|release| release > Utc::now())
                    && matches!(
                        data.qualifier_score_hiding,
                        QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete
                    );
                let round_scores = modes
                    .iter()
                    .filter(|mode| mode.enabled)
                    .map(|mode| {
                        let (_, score, is_async) = standing
                            .and_then(|standing| {
                                standing
                                    .mode_scores
                                    .iter()
                                    .find(|(position, _, _)| *position == mode.position)
                            })
                            .copied()
                            .unwrap_or((mode.position, pooled_qualifiers::ModeScore::Pending, true));
                        RoundScore {
                            source: RoundSource::PooledMode(mode.display_name.clone()),
                            score: r64(
                                if pooled_qualifiers::hide_score(
                                    data.qualifier_score_hiding,
                                    config
                                        .results_release_at
                                        .is_some_and(|release| release <= Utc::now()),
                                    is_organizer,
                                    is_async,
                                ) {
                                    -1.0
                                } else {
                                    match score {
                                        pooled_qualifiers::ModeScore::Pending => -1.0,
                                        pooled_qualifiers::ModeScore::Score(score) => score,
                                    }
                                },
                            ),
                        }
                    })
                    .collect();
                Qualification::Multiple {
                    num_entered: if hide_counts {
                        0
                    } else {
                        standing.map_or(0, |standing| standing.entered)
                    },
                    num_finished: if hide_counts {
                        0
                    } else {
                        standing.map_or(0, |standing| standing.finished)
                    },
                    num_forfeited: if hide_counts {
                        0
                    } else {
                        standing.map_or(0, |standing| standing.forfeited)
                    },
                    score: r64(standing
                        .filter(|standing| {
                            !pooled_qualifiers::hide_score(
                                data.qualifier_score_hiding,
                                config
                                    .results_release_at
                                    .is_some_and(|release| release <= Utc::now()),
                                is_organizer,
                                standing
                                    .mode_scores
                                    .iter()
                                    .any(|(_, _, is_async)| *is_async),
                            )
                        })
                        .and_then(|standing| standing.average)
                        .unwrap_or(-1.0)),
                    round_scores,
                }
            };
            let mut signups = Vec::with_capacity(teams.len());
            for row in teams {
                let team = Team {
                    id: row.id,
                    series: data.series,
                    event: data.event.to_string(),
                    name: row.name,
                    racetime_slug: row.racetime_slug,
                    startgg_id: row.startgg_id,
                    challonge_id: row.challonge_id,
                    plural_name: row.plural_name,
                    restream_consent: row.restream_consent,
                    mw_impl: row.mw_impl,
                    qualifier_rank: row.qualifier_rank,
                };
                let mut members = Vec::new();
                for &(role, _) in data.team_config.roles() {
                    let member = sqlx::query!(r#"SELECT member AS "id: Id<Users>", status AS "status: SignupStatus" FROM team_members WHERE team = $1 AND role = $2"#, team.id as _, role as _)
                        .fetch_one(&mut **transaction).await?;
                    members.push(SignupsMember {
                        role,
                        user: MemberUser::MidosHouse(
                            User::from_id(&mut **transaction, member.id)
                                .await?
                                .ok_or(DataError::NonexistentUser)?,
                        ),
                        is_confirmed: member.status.is_confirmed(),
                        qualifier_time: None,
                        qualifier_vod: None,
                    });
                }
                let standing = standings
                    .iter()
                    .find(|standing| standing.team_id == Some(i64::from(team.id)));
                if config.signup_closed() && standing.is_none() {
                    let eligible: bool = sqlx::query_scalar(
                        "SELECT qualifier_signup_eligible($1,$2,qualifier_team_racetime($3))",
                    )
                    .bind(data.series)
                    .bind(&data.event)
                    .bind(i64::from(team.id))
                    .fetch_one(&mut **transaction)
                    .await?;
                    if !eligible {
                        continue;
                    }
                }
                let is_opted_out = members.iter().any(|member| match &member.user {
                    MemberUser::MidosHouse(user) => user
                        .racetime
                        .as_ref()
                        .is_some_and(|racetime| opted_out.contains(&racetime.id)),
                    _ => false,
                });
                if is_opted_out && !include_opted_out {
                    continue;
                }
                signups.push(SignupsTeam {
                    team: Some(team),
                    members,
                    qualification: qualification(standing),
                    custom_choices: row.custom_choices.0,
                    is_opted_out,
                });
            }
            for unregistered in standings
                .iter()
                .filter(|standing| standing.team_id.is_none())
            {
                let is_opted_out = opted_out.contains(&unregistered.racetime_id);
                if is_opted_out && !include_opted_out {
                    continue;
                }
                let standing = Some(unregistered);
                signups.push(SignupsTeam {
                    team: None,
                    members: vec![SignupsMember {
                        role: Role::None,
                        user: MemberUser::RaceTime {
                            id: unregistered.racetime_id.clone(),
                            name: unregistered.racetime_name.clone(),
                            url: format!("/user/{}", unregistered.racetime_id),
                        },
                        is_confirmed: false,
                        qualifier_time: None,
                        qualifier_vod: None,
                    }],
                    qualification: qualification(standing),
                    custom_choices: HashMap::new(),
                    is_opted_out,
                });
            }
            signups
        }
        QualifierKind::SongsOfHope => {
            #[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
            enum QualificationLevel {
                Qualified,
                ChoppinBlock,
                #[default]
                None,
            }

            if worst_case_extrapolation.is_some() {
                unimplemented!("worst-case extrapolation for QualifierKind::SongsOfHope")
            } //TODO
            let mut entrant_data = HashMap::<_, (u8, _)>::default();
            for race in Race::for_event(transaction, &cache.http_client, data).await? {
                if !race.is_qualifier {
                    continue;
                }
                let Ok(room) = race.rooms().exactly_one() else {
                    continue;
                };
                let room_data = cache.race_data(&room).await?;
                if room_data.status.value != RaceStatusValue::Finished {
                    continue;
                }
                if room_data.hide_entrants {
                    continue;
                }
                let mut entrants = room_data.entrants.clone();
                entrants.retain(|entrant| {
                    entrant
                        .user
                        .clone()
                        .map(racetime::model::UserData::try_from)
                        .transpose()
                        .is_ok_and(|user| {
                            entrant_data.entry(MemberUser::from(user)).or_default().0 < 2
                        })
                });
                let num_entrants = entrants.len();
                entrants.sort_unstable_by_key(|entrant| {
                    (entrant.finish_time.is_none(), entrant.finish_time)
                });
                for (placement, entrant) in entrants.into_iter().enumerate() {
                    let user = entrant
                        .user
                        .map(racetime::model::UserData::try_from)
                        .transpose()?;
                    let (num_qualifiers, qualification_level) =
                        entrant_data.entry(MemberUser::from(user)).or_default();
                    if *num_qualifiers < 2 {
                        *num_qualifiers += 1;
                        *qualification_level = if placement < 3 {
                            QualificationLevel::Qualified
                        } else if placement < num_entrants / 2 {
                            QualificationLevel::ChoppinBlock
                        } else {
                            QualificationLevel::None
                        }
                        .min(*qualification_level);
                    }
                }
            }
            let num_qualified = entrant_data
                .values()
                .filter(|(_, qualification_level)| {
                    *qualification_level == QualificationLevel::Qualified
                })
                .count();
            let choppin_block_finished = if_chain! {
                if let Ok(race) = Race::for_event(transaction, &cache.http_client, data).await?.into_iter()
                    .filter(|race| race.phase.as_ref().is_some_and(|phase| phase == "Choppin Block"))
                    .exactly_one();
                if let Ok(room) = race.rooms().exactly_one();
                let room_data = cache.race_data(&room).await?;
                if room_data.status.value == RaceStatusValue::Finished;
                then {
                    let mut entrants = room_data.entrants.clone();
                    entrants.retain(|entrant| entrant.user.clone().map(racetime::model::UserData::try_from).transpose().is_ok_and(|user| entrant_data.entry(MemberUser::from(user)).or_default().1 == QualificationLevel::ChoppinBlock));
                    entrants.sort_unstable_by_key(|entrant| (entrant.finish_time.is_none(), entrant.finish_time));
                    for entrant in entrants.drain(..entrants.len().min(32 - num_qualified)) {
                        let user = entrant.user.map(racetime::model::UserData::try_from).transpose()?;
                        entrant_data.entry(MemberUser::from(user)).or_default().1 = QualificationLevel::Qualified;
                    }
                    true
                } else {
                    false
                }
            };
            entrant_data
                .into_iter()
                .filter(|(_, (_, qualification_level))| {
                    *qualification_level == QualificationLevel::Qualified
                        || !choppin_block_finished
                            && *qualification_level == QualificationLevel::ChoppinBlock
                })
                .map(|(user, (_, qualification_level))| SignupsTeam {
                    team: None, //TODO
                    members: vec![SignupsMember {
                        role: Role::None,
                        is_confirmed: false, //TODO
                        qualifier_time: None,
                        qualifier_vod: None,
                        user,
                    }],
                    qualification: Qualification::Single {
                        qualified: qualification_level == QualificationLevel::Qualified,
                    },
                    custom_choices: HashMap::default(),
                    is_opted_out: false,
                })
                .collect()
        }
        QualifierKind::None | QualifierKind::Rank | QualifierKind::Single { .. } => {
            struct TeamRow {
                team: Team,
                custom_choices: Json<HashMap<String, String>>,
                pieces: Option<i16>,
                qualified: bool,
            }

            let teams = if let QualifierKind::Single { .. } = qualifier_kind {
                sqlx::query!(r#"SELECT id AS "id: Id<Teams>", name, racetime_slug, challonge_id, startgg_id AS "startgg_id: startgg::ID", plural_name, submitted IS NOT NULL AS "qualified!", pieces, custom_choices AS "custom_choices: Json<HashMap<String, String>>", restream_consent, mw_impl AS "mw_impl: mw::Impl", qualifier_rank FROM teams LEFT OUTER JOIN async_teams ON (id = team AND async_id = (SELECT id FROM asyncs WHERE series = $1 AND event = $2 AND kind = 'qualifier' ORDER BY id LIMIT 1)) WHERE
                    series = $1
                    AND event = $2
                    AND NOT resigned
                    AND (
                        $3
                        OR EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $4)
                        OR NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                    )

                "#, data.series as _, &data.event, is_organizer && !data.is_started(&mut *transaction).await?, me.as_ref().map(|me| PgSnowflake(me.id)) as _).fetch(&mut **transaction)
                    .map_ok(|row| TeamRow {
                        team: Team {
                            id: row.id,
                            series: data.series,
                            event: data.event.to_string(),
                            name: row.name,
                            racetime_slug: row.racetime_slug,
                            startgg_id: row.startgg_id,
                            challonge_id: row.challonge_id,
                            plural_name: row.plural_name,
                            restream_consent: row.restream_consent,
                            mw_impl: row.mw_impl,
                            qualifier_rank: row.qualifier_rank,
                        },
                        custom_choices: row.custom_choices,
                        pieces: row.pieces,
                        qualified: row.qualified,
                    })
                    .try_collect().await?
            } else {
                // teams are manually ranked so include ones that haven't submitted qualifier asyncs
                // also use for no qualifiers for now to avoid excluding teams that have submitted seeding asyncs (TODO display seeding async results like qual asyncs but with DNS below DNF instead of omitted)
                sqlx::query!(r#"SELECT id AS "id: Id<Teams>", name, racetime_slug, challonge_id, startgg_id AS "startgg_id: startgg::ID", plural_name, custom_choices AS "custom_choices: Json<HashMap<String, String>>", restream_consent, mw_impl AS "mw_impl: mw::Impl", qualifier_rank FROM teams WHERE
                    series = $1
                    AND event = $2
                    AND NOT resigned
                    AND (
                        EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $3)
                        OR NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                    )
                "#, data.series as _, &data.event, me.as_ref().map(|me| PgSnowflake(me.id)) as _).fetch(&mut **transaction)
                    .map_ok(|row| TeamRow {
                        team: Team {
                            id: row.id,
                            series: data.series,
                            event: data.event.to_string(),
                            name: row.name,
                            racetime_slug: row.racetime_slug,
                            startgg_id: row.startgg_id,
                            challonge_id: row.challonge_id,
                            plural_name: row.plural_name,
                            restream_consent: row.restream_consent,
                            mw_impl: row.mw_impl,
                            qualifier_rank: row.qualifier_rank,
                        },
                        custom_choices: row.custom_choices,
                        pieces: None,
                        qualified: false,
                    })
                    .try_collect::<Vec<_>>().await?
            };
            let roles = data.team_config.roles();
            let mut signups = Vec::with_capacity(teams.len());
            for team in teams {
                let mut members = Vec::with_capacity(roles.len());
                for &(role, _) in roles {
                    let row = sqlx::query!(r#"
                        SELECT member AS "id: Id<Users>", status AS "status: SignupStatus", time, vod
                        FROM team_members LEFT OUTER JOIN async_players ON (member = player AND series = $1 AND event = $2 AND async_id = (SELECT id FROM asyncs WHERE series = $1 AND event = $2 AND kind = 'qualifier' ORDER BY id LIMIT 1))
                        WHERE team = $3 AND role = $4
                    "#, data.series as _, &data.event, team.team.id as _, role as _).fetch_one(&mut **transaction).await?;
                    let is_confirmed = row.status.is_confirmed();
                    let user = User::from_id(&mut **transaction, row.id)
                        .await?
                        .ok_or(DataError::NonexistentUser)?;
                    members.push(SignupsMember {
                        user: MemberUser::MidosHouse(user),
                        qualifier_time: row
                            .time
                            .map(decode_pginterval)
                            .transpose()
                            .map_err(DataError::PgInterval)?,
                        qualifier_vod: row.vod,
                        role,
                        is_confirmed,
                    });
                }
                signups.push(SignupsTeam {
                    team: Some(team.team),
                    qualification: if let Some(pieces) = team.pieces {
                        Qualification::TriforceBlitz {
                            qualified: team.qualified,
                            pieces,
                        }
                    } else {
                        Qualification::Single {
                            qualified: team.qualified,
                        }
                    },
                    custom_choices: team.custom_choices.0,
                    members,
                    is_opted_out: false,
                });
            }
            signups
        }
    };
    signups.sort_unstable_by(
        |SignupsTeam {
             team: team1,
             members: members1,
             qualification: qualification1,
             ..
         },
         SignupsTeam {
             team: team2,
             members: members2,
             qualification: qualification2,
             ..
         }| {
            match qualifier_kind {
                QualifierKind::None
                | QualifierKind::Single { show_times: false }
                | QualifierKind::SongsOfHope => {
                    let qualified1 = match qualification1 {
                        Qualification::Single { qualified }
                        | Qualification::TriforceBlitz { qualified, .. } => qualified,
                        Qualification::Multiple { .. } => unreachable!(
                            "Qualification::Multiple in QualifierKind::{{None, Single}}"
                        ),
                    };
                    let qualified2 = match qualification2 {
                        Qualification::Single { qualified }
                        | Qualification::TriforceBlitz { qualified, .. } => qualified,
                        Qualification::Multiple { .. } => unreachable!(
                            "Qualification::Multiple in QualifierKind::{{None, Single}}"
                        ),
                    };
                    qualified2
                        .cmp(&qualified1) // reversed to list qualified teams first
                        .then_with(|| team1.cmp(&team2))
                }
                QualifierKind::Rank => {
                    team1
                        .as_ref()
                        .is_none_or(|team1| team1.qualifier_rank.is_none())
                        .cmp(
                            &team2
                                .as_ref()
                                .is_none_or(|team2| team2.qualifier_rank.is_none()),
                        ) // list qualified teams first
                        .then_with(|| {
                            team1
                                .as_ref()
                                .and_then(|team1| team1.qualifier_rank)
                                .cmp(&team2.as_ref().and_then(|team2| team2.qualifier_rank))
                        })
                        .then_with(|| team1.cmp(&team2))
                }
                QualifierKind::Single { show_times: true } => {
                    // While an async window is still open, times are hidden from non-organizers
                    // (rendered as "—"), so the sort must not leak them via row order either.
                    let hide_time = !is_organizer
                        && data.qualifier_score_hiding == QualifierScoreHiding::AsyncOnly
                        && !all_qualifiers_ended;

                    #[derive(PartialEq, Eq, PartialOrd, Ord)]
                    enum QualificationOrder {
                        Finished(Option<i16>, Duration),
                        DidNotFinish,
                        NotYetQualified,
                    }

                    impl QualificationOrder {
                        fn new(
                            qualification: Qualification,
                            members: &[SignupsMember],
                            hide_time: bool,
                        ) -> Self {
                            match qualification {
                                Qualification::Single { qualified: false }
                                | Qualification::TriforceBlitz {
                                    qualified: false, ..
                                } => Self::NotYetQualified,
                                // Displayed time/pieces-tiebreaker are masked while hidden, so DNF vs finished
                                // (indistinguishable as "—" to the viewer) must not affect ordering either.
                                Qualification::Single { qualified: true } if hide_time => {
                                    Self::Finished(None, Duration::default())
                                }
                                Qualification::TriforceBlitz {
                                    qualified: true,
                                    pieces,
                                } if hide_time => {
                                    Self::Finished(Some(-pieces), Duration::default())
                                }
                                Qualification::Single { qualified: true } => {
                                    if let Some(time) = members
                                        .iter()
                                        .try_fold(Duration::default(), |acc, member| {
                                            Some(acc + member.qualifier_time?)
                                        })
                                    {
                                        Self::Finished(None, time)
                                    } else {
                                        Self::DidNotFinish
                                    }
                                }
                                Qualification::TriforceBlitz {
                                    qualified: true,
                                    pieces,
                                } => {
                                    if let Some(time) = members
                                        .iter()
                                        .try_fold(Duration::default(), |acc, member| {
                                            Some(acc + member.qualifier_time?)
                                        })
                                    {
                                        Self::Finished(
                                            Some(-pieces), // list teams with more pieces first
                                            time,
                                        )
                                    } else {
                                        Self::DidNotFinish
                                    }
                                }
                                Qualification::Multiple { .. } => {
                                    unreachable!("Qualification::Multiple in QualifierKind::Single")
                                }
                            }
                        }
                    }

                    QualificationOrder::new(qualification1.clone(), members1, hide_time)
                        .cmp(&QualificationOrder::new(
                            qualification2.clone(),
                            members2,
                            hide_time,
                        ))
                        .then_with(|| team1.cmp(&team2))
                }
                QualifierKind::PooledByMode { required_modes } => {
                    if !is_organizer
                        && data.qualifier_score_hiding != QualifierScoreHiding::None
                        && !all_qualifiers_ended
                    {
                        members1
                            .iter()
                            .map(|member| &member.user)
                            .cmp(members2.iter().map(|member| &member.user))
                    } else {
                        let (finished1, score1) = match *qualification1 {
                            Qualification::Multiple {
                                num_finished,
                                score,
                                ..
                            } => (num_finished, score),
                            _ => unreachable!("pooled qualification must have multiple results"),
                        };
                        let (finished2, score2) = match *qualification2 {
                            Qualification::Multiple {
                                num_finished,
                                score,
                                ..
                            } => (num_finished, score),
                            _ => unreachable!("pooled qualification must have multiple results"),
                        };
                        finished2
                            .min(required_modes)
                            .cmp(&finished1.min(required_modes))
                            .then_with(|| score2.cmp(&score1))
                            .then_with(|| {
                                members1
                                    .iter()
                                    .map(|member| &member.user)
                                    .cmp(members2.iter().map(|member| &member.user))
                            })
                    }
                }
                QualifierKind::Score(score_kind) => {
                    if !is_organizer
                        && matches!(
                            data.qualifier_score_hiding,
                            QualifierScoreHiding::FullPoints
                                | QualifierScoreHiding::FullPointsCounts
                                | QualifierScoreHiding::FullComplete
                        )
                        && !all_qualifiers_ended
                    {
                        // When scores are fully hidden, sort alphabetically to avoid leaking rankings (except for organizers)
                        members1
                            .iter()
                            .map(|member| &member.user)
                            .cmp(members2.iter().map(|member| &member.user))
                    } else {
                        let (num1, score1, entered1) = match *qualification1 {
                            Qualification::Multiple {
                                num_entered,
                                num_finished,
                                score,
                                ..
                            } => match score_kind {
                                //TODO determine based on enter flow
                                QualifierScoreKind::Standard
                                | QualifierScoreKind::Sgl2025Online => {
                                    (num_finished, score, num_entered)
                                }
                                QualifierScoreKind::TwwrMiniblins26
                                | QualifierScoreKind::TwwrMain
                                | QualifierScoreKind::TimeRelative(_) => {
                                    let max_count = score_kind.max_qualifiers_that_count();
                                    (
                                        num_finished.min(max_count),
                                        score,
                                        num_entered.min(max_count),
                                    )
                                }
                                QualifierScoreKind::Sgl2023Online
                                | QualifierScoreKind::Sgl2024Online => {
                                    (num_entered, score, num_entered)
                                }
                            },
                            _ => unreachable!(
                                "QualifierKind::Multiple must use Qualification::Multiple"
                            ),
                        };
                        let (num2, score2, entered2) = match *qualification2 {
                            Qualification::Multiple {
                                num_entered,
                                num_finished,
                                score,
                                ..
                            } => match score_kind {
                                //TODO determine based on enter flow
                                QualifierScoreKind::Standard
                                | QualifierScoreKind::Sgl2025Online => {
                                    (num_finished, score, num_entered)
                                }
                                QualifierScoreKind::TwwrMiniblins26
                                | QualifierScoreKind::TwwrMain
                                | QualifierScoreKind::TimeRelative(_) => {
                                    let max_count = score_kind.max_qualifiers_that_count();
                                    (
                                        num_finished.min(max_count),
                                        score,
                                        num_entered.min(max_count),
                                    )
                                }
                                QualifierScoreKind::Sgl2023Online
                                | QualifierScoreKind::Sgl2024Online => {
                                    (num_entered, score, num_entered)
                                }
                            },
                            _ => unreachable!(
                                "QualifierKind::Multiple must use Qualification::Multiple"
                            ),
                        };
                        let required_qualifiers = score_kind.required_qualifiers();
                        num2.min(required_qualifiers)
                            .cmp(&num1.min(required_qualifiers)) // list racers closer to reaching the required number of qualifiers first
                            .then_with(|| score2.cmp(&score1)) // list racers with higher scores first
                            .then_with(|| entered2.cmp(&entered1)) // list racers with more qualifiers entered first
                            .then_with(|| {
                                members1
                                    .iter()
                                    .map(|member| &member.user)
                                    .cmp(members2.iter().map(|member| &member.user))
                            })
                    }
                }
            }
        },
    );
    Ok(signups)
}

#[derive(Debug, thiserror::Error, rocket_util::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Cal(#[from] cal::Error),
    #[error(transparent)]
    Data(#[from] DataError),
    #[error(transparent)]
    Event(#[from] event::Error),
    #[error(transparent)]
    Page(#[from] PageError),
    #[error(transparent)]
    PgInterval(#[from] PgIntervalDecodeError),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("no such event")]
    NoSuchEvent,
}

impl<E: Into<Error>> From<E> for StatusOrError<Error> {
    fn from(e: E) -> Self {
        Self::Err(e.into())
    }
}

pub(crate) async fn list(
    pool: &PgPool,
    http_client: &reqwest::Client,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    ctx: Context<'_>,
    series: Series,
    event: &str,
) -> Result<RawHtml<String>, StatusOrError<Error>> {
    enum ShowStatus {
        Detailed,
        Confirmed,
        None,
    }

    let mut transaction = pool.begin().await?;
    let mut cache = Cache::new(http_client.clone());
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let header = data
        .header(&mut transaction, me.as_ref(), Tab::Teams, false)
        .await?;
    let mut show_status = ShowStatus::None;
    let is_organizer = if let Some(ref me) = me {
        me.is_global_admin() || data.organizers(&mut transaction).await?.contains(me)
    } else {
        false
    };
    let mut resigned_entrants = Vec::new();
    if is_organizer {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM teams WHERE series = $1 AND event = $2 AND resigned ORDER BY id",
        )
        .bind(data.series)
        .bind(&data.event)
        .fetch_all(&mut *transaction)
        .await?;
        for team in Team::from_ids(&mut transaction, &ids).await? {
            let name = team
                .name(&mut transaction)
                .await?
                .unwrap_or_default()
                .into_owned();
            resigned_entrants.push((name, team.to_html(&mut transaction, false).await?));
        }
        resigned_entrants.sort_by(|(left, _), (right, _)| left.cmp(right));
    }
    let qualifier_kind = data.qualifier_kind(&mut transaction, me.as_ref()).await?;
    let pooled_config = if matches!(qualifier_kind, QualifierKind::PooledByMode { .. }) {
        pooled_qualifiers::Config::load(&mut transaction, data.series, &data.event).await?
    } else {
        None
    };
    let all_qualifiers_ended = if let QualifierKind::Score(_) = qualifier_kind {
        let all_races_ended = Race::for_event(&mut transaction, http_client, &data)
            .await?
            .into_iter()
            .all(|race| !race.is_qualifier || race.is_ended());
        let all_asyncs_ended = sqlx::query_scalar!(
            r#"
            SELECT NOT EXISTS(
                SELECT 1 FROM asyncs
                WHERE series = $1 AND event = $2
                AND kind = 'qualifier'
                AND (end_time IS NULL OR end_time > NOW())
            ) AS "all_ended!"
        "#,
            data.series as _,
            &data.event
        )
        .fetch_one(&mut *transaction)
        .await?;
        all_races_ended && all_asyncs_ended
    } else if let QualifierKind::PooledByMode { .. } = qualifier_kind {
        pooled_config.as_ref().is_some_and(|config| {
            config.signup_closed()
                && config
                    .results_release_at
                    .is_some_and(|release| release <= Utc::now())
        })
    } else if let QualifierKind::Single { .. } = qualifier_kind {
        sqlx::query_scalar!(
            r#"
            SELECT NOT EXISTS(
                SELECT 1 FROM asyncs
                WHERE series = $1 AND event = $2
                AND kind = 'qualifier'
                AND (end_time IS NULL OR end_time > NOW())
            ) AS "all_ended!"
        "#,
            data.series as _,
            &data.event
        )
        .fetch_one(&mut *transaction)
        .await?
    } else {
        true
    };
    if let QualifierKind::Score(_) = qualifier_kind {
        if !data.is_started(&mut transaction).await? {
            if Race::for_event(&mut transaction, http_client, &data)
                .await?
                .into_iter()
                .all(|race| !race.is_qualifier || race.is_ended())
            {
                //TODO also show if anyone is already eligible to sign up
                show_status = ShowStatus::Confirmed;
            } else if is_organizer
                || me
                    .as_ref()
                    .is_some_and(|me| me.id == User::GLOBAL_ADMIN_USER_IDS[0].into())
            {
                //TODO debug detailed status display showing weird-looking data (e.g. sgl/2025onl after qualifier 11), then show to everyone
                show_status = ShowStatus::Detailed;
            }
        }
    }
    // Hide status column for solo events (it tracks team invitation status, which doesn't apply)
    if matches!(data.team_config, TeamConfig::Solo) {
        show_status = ShowStatus::None;
    }
    let show_restream_consent = is_organizer
        || if let Some(ref me) = me {
            data.restreamers(&mut transaction).await?.contains(me)
        } else {
            false
        };
    let roles = data.team_config.roles();
    let mut signups = signups_sorted(
        &mut transaction,
        &mut Cache::new(http_client.clone()),
        me.as_ref(),
        &data,
        is_organizer,
        qualifier_kind,
        None,
        all_qualifiers_ended,
        true,
    )
    .await?;

    // Hide opted-out racetime-only entrants from public view; organizers and global admins still see them
    let is_global_admin = me
        .as_ref()
        .is_some_and(|me| me.id == User::GLOBAL_ADMIN_USER_IDS[0].into());
    if !is_organizer && !is_global_admin {
        signups.retain(|signup| {
            !signup.is_opted_out
                || signup
                    .members
                    .iter()
                    .any(|m| !matches!(m.user, MemberUser::RaceTime { .. }))
        });
    }

    // Check if there are ongoing asyncs (for disclaimer)
    let has_ongoing_asyncs = if !is_organizer
        && data.qualifier_score_hiding == QualifierScoreHiding::AsyncOnly
        && !all_qualifiers_ended
    {
        let now = Utc::now();
        sqlx::query_scalar!(
            "SELECT EXISTS(SELECT 1 FROM asyncs WHERE series = $1 AND event = $2 AND (end_time IS NULL OR end_time > $3))",
            data.series as _, &data.event, now
        ).fetch_one(&mut *transaction).await?.unwrap_or(false)
    } else {
        false
    };

    let async_results_exist = if let QualifierKind::Score(_) = qualifier_kind {
        sqlx::query_scalar!(
            r#"SELECT EXISTS(SELECT 1 FROM async_players ap JOIN asyncs a ON a.id=ap.async_id WHERE ap.series = $1 AND ap.event = $2 AND a.kind = 'qualifier' AND ap.time IS NOT NULL) AS "exists!""#,
            data.series as _,
            &data.event
        )
        .fetch_one(&mut *transaction)
        .await?
    } else {
        false
    };
    let show_async_results_link = async_results_exist
        && (is_organizer
            || is_global_admin
            || data.qualifier_score_hiding == QualifierScoreHiding::None);
    let async_results_hidden_from_public = show_async_results_link
        && (is_organizer || is_global_admin)
        && data.qualifier_score_hiding != QualifierScoreHiding::None;

    let mut footnotes = Vec::default();
    let teams_label = if let TeamConfig::Solo = data.team_config {
        "Entrants"
    } else {
        "Teams"
    };
    let has_opt_outs = signups.iter().any(|signup| signup.is_opted_out);
    let has_racetime_only = !matches!(qualifier_kind, QualifierKind::PooledByMode { .. })
        && signups.iter().any(|signup| {
            signup
                .members
                .iter()
                .any(|m| matches!(m.user, MemberUser::RaceTime { .. }))
        });
    let entrant_word = if let TeamConfig::Solo = data.team_config {
        "player"
    } else {
        "team"
    };
    let total_entrants = signups.len();
    let opted_out_count = signups.iter().filter(|signup| signup.is_opted_out).count();
    let qualifier_results_visible = is_organizer
        || all_qualifiers_ended
        || data.qualifier_score_hiding == QualifierScoreHiding::None;
    let qualified_count = qualifier_results_visible
        .then(|| {
            signups
                .iter()
                .filter(|signup| is_qualified(qualifier_kind, &signup.qualification) == Some(true))
                .count()
        })
        .filter(|_| !matches!(qualifier_kind, QualifierKind::None | QualifierKind::Rank));
    let mut rank = 0usize;
    let signups: Vec<(Option<usize>, SignupsTeam)> = signups
        .into_iter()
        .map(|s| {
            let pos = if s.is_opted_out {
                None
            } else {
                rank += 1;
                Some(rank)
            };
            (pos, s)
        })
        .collect();
    let mut column_headers = Vec::default();
    if let QualifierKind::Rank | QualifierKind::Score(_) | QualifierKind::PooledByMode { .. } =
        qualifier_kind
    {
        column_headers.push(html! {
            th : "Qualifier Rank";
        });
    }
    if !matches!(data.team_config, TeamConfig::Solo) {
        column_headers.push(html! {
            th : "Team Name";
        });
    }
    for &(role, display_name) in roles {
        column_headers.push(html! {
            th(class? = role.css_class().filter(|_| data.team_config.has_distinct_roles())) : display_name;
        });
    }
    match qualifier_kind {
        QualifierKind::None | QualifierKind::Rank => {}
        QualifierKind::Single { show_times: false } | QualifierKind::SongsOfHope => column_headers
            .push(html! {
                th : "Qualified";
            }),
        QualifierKind::Single { show_times: true } => {
            if is_organizer
                || !matches!(
                    data.qualifier_score_hiding,
                    QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete
                )
            {
                column_headers.push(html! {
                    th : "Qualified";
                });
            }
            if series == Series::TriforceBlitz {
                column_headers.push(html! {
                    th : "Pieces Found";
                });
            }
        }
        QualifierKind::PooledByMode { .. } => {
            column_headers.push(html! { th : "Modes Entered"; });
            column_headers.push(html! { th : "Modes Finalized (FF/DQ)"; });
            column_headers.push(html! { th : "Qualifier Average"; });
        }
        QualifierKind::Score(
            QualifierScoreKind::Standard
            | QualifierScoreKind::Sgl2025Online
            | QualifierScoreKind::TwwrMiniblins26
            | QualifierScoreKind::TwwrMain
            | QualifierScoreKind::TimeRelative(_),
        ) => {
            //TODO determine based on enter flow
            column_headers.push(html! {
                th : "Qualifiers Entered";
            });
            column_headers.push(html! {
                th : "Qualifiers Finished (FF/DQ)";
            });
            column_headers.push(html! {
                th : "Qualifier Points";
            });
        }
        QualifierKind::Score(
            QualifierScoreKind::Sgl2023Online | QualifierScoreKind::Sgl2024Online,
        ) => {
            column_headers.push(html! {
                th : "Qualifiers Entered";
            });
            column_headers.push(html! {
                th : "Qualifier Points";
            });
        }
    }
    match show_status {
        ShowStatus::Detailed => column_headers.push(html! {
            th : "Status";
        }),
        ShowStatus::Confirmed => column_headers.push(html! {
            th : "Confirmed";
        }),
        ShowStatus::None => {}
    }
    if let Some(ref enter_flow) = data.enter_flow {
        for requirement in enter_flow.iter_requirements() {
            match requirement {
                enter::Requirement::BooleanChoice { label, .. }
                | enter::Requirement::RadioChoice { label, .. } => {
                    column_headers.push(html! {
                        th : label;
                    });
                }
                _ => {}
            }
        }
    }
    match data.draft_kind() {
        None
        | Some(
            draft::Kind::S7
            | draft::Kind::MultiworldS3
            | draft::Kind::MultiworldS4
            | draft::Kind::MultiworldS5,
        ) => {}
        Some(draft::Kind::RslS7) => column_headers.push(html! {
            th : "RSL-Lite OK";
        }),
        Some(
            draft::Kind::TournoiFrancoS3
            | draft::Kind::TournoiFrancoS4
            | draft::Kind::TournoiFrancoS5,
        ) => {
            column_headers.push(html! {
                th : "Advanced Settings OK";
            });
            column_headers.push(html! {
                th : "MQ OK";
            });
        }
        Some(
            draft::Kind::PickOnly { .. }
            | draft::Kind::BanPick { .. }
            | draft::Kind::BanOnly { .. },
        ) => {}
    }
    if show_restream_consent {
        column_headers.push(html! {
            th : "Restream Consent";
        });
        if let TeamConfig::Multiworld = data.team_config {
            column_headers.push(html! {
                th : "Multiworld Plugin";
            });
        }
    }
    // Add Actions column for organizers
    let show_organizer_actions = is_organizer;
    if show_organizer_actions {
        column_headers.push(html! {
            th : "Actions";
        });
    }
    let content = html! {
        : header;
        @if let Some(config) = &pooled_config { : pooled_qualifiers::standings_notice(config); }
        div(class = "entrants-stats") {
            p {
                : total_entrants;
                : " ";
                : entrant_word;
                @if total_entrants != 1 {
                    : "s";
                }
                : " entered";
                @if let Some(qualified_count) = qualified_count {
                    : " | ";
                    : qualified_count;
                    : " qualified";
                }
                @if opted_out_count > 0 {
                    : " | ";
                    : opted_out_count;
                    : " opted out";
                }
            }
        }
        @if is_organizer {
            details(class = "resigned-entrants") {
                summary : format!("Resigned {}s ({})", entrant_word, resigned_entrants.len());
                @if resigned_entrants.is_empty() {
                    p : "No resigned signups.";
                } else {
                    ul {
                        @for (_, entrant) in &resigned_entrants {
                            li : entrant;
                        }
                    }
                }
            }
        }
        // Organizer info box showing what's hidden for regular users
        @if is_organizer && !all_qualifiers_ended {
            @match data.qualifier_score_hiding {
                QualifierScoreHiding::None => {}
                QualifierScoreHiding::AsyncOnly => {
                    div(class = "bg-surface") {
                        p {
                            strong : "Organizer View: ";
                            : "Regular users cannot see async results until the async window closes.";
                        }
                    }
                }
                QualifierScoreHiding::FullPoints => {
                    div(class = "bg-surface") {
                        p {
                            strong : "Organizer View: ";
                            : "Regular users will not see points based on the current event settings.";
                        }
                    }
                }
                QualifierScoreHiding::FullPointsCounts => {
                    div(class = "bg-surface") {
                        p {
                            strong : "Organizer View: ";
                            : "Regular users will not see entered counts or points based on the current event settings.";
                        }
                    }
                }
                QualifierScoreHiding::FullComplete => {
                    div(class = "bg-surface") {
                        p {
                            strong : "Organizer View: ";
                            : "Regular users cannot see this table at all based on the current event settings.";
                        }
                    }
                }
            }
        }
        @if !is_organizer && has_ongoing_asyncs {
            div(class = "bg-surface") {
                p {
                    strong : "Note: ";
                    : "Async qualifiers are still ongoing. Points from ongoing asyncs are not yet included in the results.";
                }
            }
        }
        @if !is_organizer && data.qualifier_score_hiding == QualifierScoreHiding::FullComplete && !all_qualifiers_ended {
            p {
                i : "Standings will not be published until after the qualifier stage has ended.";
            }
        } else {
        @if show_async_results_link || has_opt_outs || has_racetime_only {
            div(class = "bg-surface") {
                @if show_async_results_link || has_opt_outs || has_racetime_only {
                    p {
                        @if show_async_results_link {
                            a(class = "button", style = "padding: 0.25rem 1rem; margin-right: 0.5rem;", href = uri!(super::async_results::get(data.series, &*data.event)).to_string()) {
                                : "Async Results";
                            }
                            @if async_results_hidden_from_public {
                                small(style = "margin-right: 0.5rem;") : "(hidden from public)";
                            }
                        }
                        @if has_opt_outs {
                            : "* = opted out";
                        }
                        @if has_opt_outs && has_racetime_only {
                            : " | ";
                        }
                        @if has_racetime_only {
                            : "** = racetime.gg only";
                        }
                    }
                }
            }
        }
        table {
            thead {
                tr {
                    @for header in &column_headers {
                        : header;
                    }
                }
            }
            tbody {
                @if signups.is_empty() {
                    tr {
                        td(colspan = column_headers.len()) {
                            i : "(no signups yet)";
                        }
                    }
                } else {
                    @for (display_pos, SignupsTeam { team, members, qualification, custom_choices, is_opted_out }) in signups {
                        @let is_dimmed = is_score_qualifier_dimmed(qualifier_kind, &qualification);
                        tr(class? = is_dimmed.then_some("dimmed")) {
                            @match qualifier_kind {
                                QualifierKind::Rank => td {
                                    @if is_opted_out {
                                        : "—*";
                                    } else {
                                        : team.as_ref().and_then(|team| team.qualifier_rank);
                                    }
                                }
                                QualifierKind::Score(_) | QualifierKind::PooledByMode { .. } => td {
                                    @let hide_rank = !is_organizer && data.qualifier_score_hiding != QualifierScoreHiding::None && !all_qualifiers_ended;
                                    @if is_opted_out {
                                        : "—*";
                                    } else if hide_rank {
                                        : "—";
                                    } else {
                                        : display_pos.unwrap_or(0);
                                    }
                                }
                                _ => {}
                            }
                            @if !matches!(data.team_config, TeamConfig::Solo) {
                                td {
                                    @if let Some(ref team) = team {
                                        : team.to_html(&mut transaction, false).await?;
                                    }
                                }
                            }
                            @for SignupsMember { role, user, is_confirmed, qualifier_time, qualifier_vod } in &members {
                                td(class? = role.css_class().filter(|_| data.team_config.has_distinct_roles())) {
                                    @match user {
                                        MemberUser::MidosHouse(user) => {
                                            : user;
                                            @if let Some(ref team) = team {
                                                @if *is_confirmed {
                                                    @if data.allow_resignation && me.as_ref().is_some_and(|me| me == user) && members.iter().any(|member| !member.is_confirmed) {
                                                        : " ";
                                                        @let (errors, button) = button_form_ext(uri!(crate::event::resign_post(series, event, team.id)), csrf.as_ref(), ctx.errors().collect(), event::ResignFormSource::Teams, "Retract");
                                                        : errors;
                                                        span(class = "button-row") : button;
                                                    }
                                                } else {
                                                    : " ";
                                                    @if me.as_ref().is_some_and(|me| me == user) {
                                                        @let (errors, accept_button) = button_form_ext(uri!(crate::event::confirm_signup(series, event, team.id)), csrf.as_ref(), ctx.errors().collect(), event::AcceptFormSource::Teams, "Accept");
                                                        : errors;
                                                        @let (errors, decline_button) = button_form_ext(uri!(crate::event::resign_post(series, event, team.id)), csrf.as_ref(), Vec::default(), event::ResignFormSource::Teams, "Decline");
                                                        : errors;
                                                        span(class = "button-row") {
                                                            : accept_button;
                                                            @if data.allow_resignation { : decline_button; }
                                                            //TODO options to block sender or event
                                                        }
                                                    } else {
                                                        : "(unconfirmed)";
                                                    }
                                                }
                                            }
                                        }
                                        MemberUser::RaceTime { url, name, .. } => em {
                                            a(href = format!("https://{}{url}", racetime_host())) : name;
                                            @if matches!(qualifier_kind, QualifierKind::PooledByMode { .. }) {
                                                : " — Awaiting signup";
                                            } else { : "**"; }
                                        }
                                        MemberUser::Newcomer => @unreachable // only returned if signups_sorted is called with worst_case_extrapolation = true, which it isn't above
                                        MemberUser::Deleted => em : "deleted user";
                                    }
                                }
                            }
                            @match (qualifier_kind, qualification) {
                                (QualifierKind::None, _) | (QualifierKind::Rank, _) => {}
                                (QualifierKind::Single { show_times: false } | QualifierKind::SongsOfHope, Qualification::Single { qualified } | Qualification::TriforceBlitz { qualified, .. }) => td {
                                    @if qualified {
                                        : "✓";
                                    }
                                }
                                (QualifierKind::Single { show_times: true }, Qualification::Single { qualified }) => {
                                    @if is_organizer || !matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) {
                                        @let hide_time = !is_organizer && match data.qualifier_score_hiding {
                                            QualifierScoreHiding::None => false,
                                            QualifierScoreHiding::AsyncOnly => !all_qualifiers_ended,
                                            QualifierScoreHiding::FullPoints | QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete => true,
                                        };
                                        td {
                                            @if !qualified {
                                            } else if hide_time {
                                                : "—";
                                            } else if matches!(data.team_config, TeamConfig::Solo) {
                                                @if let Some(SignupsMember { qualifier_time, qualifier_vod, .. }) = members.first() {
                                                    @let time = if let Some(time) = qualifier_time { English.format_duration(*time, false) } else { format!("DNF") };
                                                    @if let Some(vod) = qualifier_vod {
                                                        @if let Some(Ok(vod_url)) = (!vod.contains(' ')).then(|| Url::parse(vod)) {
                                                            a(href = vod_url.to_string()) : time;
                                                        } else {
                                                            : time;
                                                            sup {
                                                                @let footnote_id = { footnotes.push(vod.clone()); footnotes.len() };
                                                                a(href = format!("#footnote{footnote_id}")) {
                                                                    : "[";
                                                                    : footnote_id;
                                                                    : "]";
                                                                }
                                                            };
                                                        }
                                                    } else {
                                                        : time;
                                                    }
                                                }
                                            } else if let Some(time) = members.iter().try_fold(Duration::default(), |acc, member| Some(acc + member.qualifier_time?)) {
                                                : English.format_duration(time / u32::try_from(members.len()).expect("too many team members"), false);
                                            } else {
                                                : "DNF";
                                            }
                                        }
                                    }
                                }
                                (QualifierKind::Single { show_times: true }, Qualification::TriforceBlitz { qualified, pieces, .. }) => {
                                    @if is_organizer || !matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) {
                                        @let hide_time = !is_organizer && match data.qualifier_score_hiding {
                                            QualifierScoreHiding::None => false,
                                            QualifierScoreHiding::AsyncOnly => !all_qualifiers_ended,
                                            QualifierScoreHiding::FullPoints | QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete => true,
                                        };
                                        td {
                                            @if !qualified {
                                            } else if hide_time {
                                                : "—";
                                            } else if let Some(time) = members.iter().try_fold(Duration::default(), |acc, member| Some(acc + member.qualifier_time?)) {
                                                : English.format_duration(time / u32::try_from(members.len()).expect("too many team members"), false);
                                            } else {
                                                : "DNF";
                                            }
                                        }
                                    }
                                    td : pieces;
                                }
                                (QualifierKind::PooledByMode { required_modes }, Qualification::Multiple { num_entered, num_finished, num_forfeited, score, round_scores }) => {
                                    @let hide_counts = !is_organizer && matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) && !all_qualifiers_ended;
                                    @let hide_points = !is_organizer && matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPoints | QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) && !all_qualifiers_ended;
                                    td(style = "text-align: right;") {
                                        @if hide_counts { : "—"; }
                                        else { : num_entered.min(required_modes); }
                                    }
                                    td(style = "text-align: right;") {
                                        @if hide_counts { : "—"; }
                                        else {
                                            : num_finished.min(required_modes);
                                            @if num_forfeited > 0 {
                                                : format!(" ({})", num_forfeited);
                                            }
                                        }
                                    }
                                    : pooled_score_cell(score, &round_scores, required_modes, hide_points);
                                }
                                (QualifierKind::Score(QualifierScoreKind::Standard | QualifierScoreKind::Sgl2025Online), Qualification::Multiple { num_entered, num_finished, num_forfeited, score, .. }) => { //TODO determine based on enter flow
                                    td(style = "text-align: right;") : num_entered;
                                    td(style = "text-align: right;") {
                                        : num_finished;
                                        @if num_forfeited > 0 {
                                            : format!(" ({})", num_forfeited);
                                        }
                                    }
                                    td(style = "text-align: right;") : format!("{score:.3}");
                                }
                                (QualifierKind::Score(score_kind @ (QualifierScoreKind::TwwrMiniblins26 | QualifierScoreKind::TwwrMain | QualifierScoreKind::TimeRelative(_))), Qualification::Multiple { num_entered, num_finished, num_forfeited, score, round_scores }) => {
                                    @let hide_counts = !is_organizer && matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) && !all_qualifiers_ended;
                                    @let hide_points = !is_organizer && matches!(data.qualifier_score_hiding, QualifierScoreHiding::FullPoints | QualifierScoreHiding::FullPointsCounts | QualifierScoreHiding::FullComplete) && !all_qualifiers_ended;
                                    @let max_count = score_kind.max_qualifiers_that_count();
                                    td(style = "text-align: right;") {
                                        @if hide_counts { : "—"; }
                                        else { : num_entered.min(max_count); }
                                    }
                                    td(style = "text-align: right;") {
                                        @if hide_counts { : "—"; }
                                        else {
                                            : num_finished.min(max_count);
                                            @if num_forfeited > 0 {
                                                : format!(" ({})", num_forfeited);
                                            }
                                        }
                                    }
                                    td(style = "text-align: right;") {
                                        @if hide_points {
                                            : "—";
                                        } else if round_scores.is_empty() {
                                            : format!("{score:.3}");
                                        } else {
                                            @let has_pending = round_scores.iter().take(score_kind.max_qualifiers_that_count()).any(|rs| rs.score < r64(0.0));
                                            details(class = "round-breakdown") {
                                                summary {
                                                    : format!("{score:.3}");
                                                    @if has_pending {
                                                        : "*";
                                                    }
                                                }
                                                div(class = "round-scores") {
                                                    @for (i, round_score) in round_scores.iter().take(score_kind.max_qualifiers_that_count()).enumerate() {
                                                        div(style = "font-size: 0.85em;") {
                                                            : format!("Race {} ({}): ", i + 1, round_score.source);
                                                            @if round_score.score < r64(0.0) {
                                                                : "(pending)";
                                                            } else if round_score.score == r64(0.0) {
                                                                : "DNF";
                                                            } else {
                                                                : format!("{:.3}", round_score.score);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                (QualifierKind::Score(QualifierScoreKind::Sgl2023Online | QualifierScoreKind::Sgl2024Online), Qualification::Multiple { num_entered, num_finished: _, score, .. }) => {
                                    td(style = "text-align: right;") : num_entered;
                                    td(style = "text-align: right;") : format!("{score:.3}");
                                }
                                (_, _) => @unreachable
                            }
                            @match show_status {
                                ShowStatus::Detailed => td {
                                    @if let Some(unconfirmed) = members.iter().filter(|member| !member.is_confirmed).try_into_nonempty_iter() {
                                        @if let Ok(entrant) = members.iter().exactly_one() {
                                            @if let Some(flow) = &data.enter_flow {
                                                @for requirement in flow.iter_requirements() {
                                                    @match requirement {
                                                        enter::Requirement::RaceTime => {}
                                                        enter::Requirement::RaceTimeInvite { .. } => {}
                                                        enter::Requirement::Twitch => {}
                                                        enter::Requirement::Discord => {}
                                                        enter::Requirement::DiscordGuild { .. } => {}
                                                        enter::Requirement::Challonge => {}
                                                        enter::Requirement::StartGG { .. } => {}
                                                        enter::Requirement::StartGGEventSignup { .. } => {}
                                                        enter::Requirement::TextField { .. } => {}
                                                        enter::Requirement::TextField2 { .. } => {}
                                                        enter::Requirement::YesNo { .. } => {}
                                                        enter::Requirement::BooleanChoice { .. } => {}
                                                        enter::Requirement::RadioChoice { .. } => {}
                                                        enter::Requirement::Rules { .. } => {}
                                                        enter::Requirement::Poll { .. } => {}
                                                        enter::Requirement::RestreamConsent { .. } => {}
                                                        enter::Requirement::Qualifier { .. } => {} //TODO
                                                        enter::Requirement::TripleQualifier { .. } => {} //TODO
                                                        enter::Requirement::QualifierPlacement { num_players, min_races, need_finish, event, exclude_players } => : if_chain! {
                                                            let data = if let Some(event) = event {
                                                                &Data::new(&mut transaction, data.series, event).await?.ok_or(Error::NoSuchEvent)?
                                                            } else {
                                                                &data
                                                            };
                                                            let qualifier_kind = data.qualifier_kind(&mut transaction, None).await?;
                                                            let teams = signups_sorted(&mut transaction, &mut cache, None, data, is_organizer, qualifier_kind, Some(&entrant.user), all_qualifiers_ended, false).await?;
                                                            if let Some((placement, team)) = teams.iter().enumerate().find(|(_, team)| team.members.iter().any(|member| member.user == entrant.user));
                                                            if let Qualification::Multiple { num_entered, num_finished, .. } = team.qualification;
                                                            let num_qualifiers = if *need_finish { num_finished } else { num_entered };
                                                            then {
                                                                if num_qualifiers < *min_races {
                                                                    html! {
                                                                        : "Not eligible (needs ";
                                                                        : min_races - num_qualifiers;
                                                                        @if *need_finish {
                                                                            : " more finish";
                                                                            @if min_races - num_qualifiers != 1 {
                                                                                : "es";
                                                                            }
                                                                        } else {
                                                                            : " more race";
                                                                            @if min_races - num_qualifiers != 1 {
                                                                                : "s";
                                                                            }
                                                                        }
                                                                        : ")";
                                                                    }
                                                                } else if teams.iter()
                                                                    .enumerate()
                                                                    .find(|(_, team)| team.members.iter().any(|member| member.user == MemberUser::Newcomer))
                                                                    .is_some_and(|(newcomer_placement, _)| placement >= newcomer_placement)
                                                                {
                                                                    html! {
                                                                        : "Not eligible (can still be beaten by newcomers)";
                                                                    }
                                                                } else if placement >= *num_players {
                                                                    html! {
                                                                        : "Not eligible (worst-case placement: ";
                                                                        : placement + 1;
                                                                        : ")";
                                                                    }
                                                                } else if teams.iter()
                                                                    .take(*exclude_players)
                                                                    .any(|team| team.members.iter().any(|member| !member.is_confirmed))
                                                                {
                                                                    html! {
                                                                        : "Not eligible (may still overqualify due to opt-outs)";
                                                                    }
                                                                } else {
                                                                    html! {
                                                                        : "Eligible (worst-case placement: ";
                                                                        : placement + 1;
                                                                        : ")";
                                                                    }
                                                                }
                                                            } else {
                                                                html! {
                                                                    : "Error validating qualifier placement";
                                                                }
                                                            }
                                                        };
                                                        enter::Requirement::RslLeaderboard => {}
                                                        enter::Requirement::External { .. } => {}
                                                    }
                                                }
                                            } else {
                                                : "Signups not open";
                                            }
                                        } else {
                                            : "Missing confirmation from ";
                                            : English.join_html(unconfirmed.map(|member| html! {
                                                @match &member.user {
                                                    MemberUser::MidosHouse(user) => : user;
                                                    MemberUser::RaceTime { url, name, .. } => a(href = format!("https://{}{url}", racetime_host())) : name;
                                                    MemberUser::Newcomer => @unreachable // only returned if signups_sorted is called with worst_case_extrapolation = true, which it isn't above
                                                    MemberUser::Deleted => em : "deleted user";
                                                }
                                            }));
                                        }
                                    } else {
                                        : "Confirmed";
                                    }
                                }
                                ShowStatus::Confirmed => td {
                                    @if members.iter().all(|member| member.is_confirmed) {
                                        : "✓";
                                    }
                                }
                                ShowStatus::None => {}
                            }
                            @if let Some(ref enter_flow) = data.enter_flow {
                                @for requirement in enter_flow.iter_requirements() {
                                    @match requirement {
                                        enter::Requirement::BooleanChoice { key, allow_no_preference, .. } => td {
                                            @match custom_choices.get(key).map(String::as_str) {
                                                Some("yes") => : "✓";
                                                Some("no") => : "✗";
                                                Some(enter::NO_PREFERENCE) if *allow_no_preference => span(role = "img", aria_label = "No preference", title = "opponent decides") : "✓/✗";
                                                _ => {}
                                            }
                                        }
                                        enter::Requirement::RadioChoice { key, allow_no_preference, .. } => td {
                                            @match custom_choices.get(key).map(String::as_str) {
                                                Some("always") => : "✓";
                                                Some("random") => : "?";
                                                Some("never") => : "✗";
                                                Some(enter::NO_PREFERENCE) if *allow_no_preference => span(role = "img", aria_label = "No preference", title = "opponent decides") : "✓/✗";
                                                _ => {}
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            @match data.draft_kind() {
                                None | Some(draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5) => {}
                                Some(draft::Kind::RslS7) => td {
                                    @if (custom_choices.get("lite").is_some_and(|v| v == "yes")) {
                                        : "✓";
                                    }
                                }
                                Some(draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5) => {
                                    td {
                                        @if (custom_choices.get("hard_settings").is_some_and(|v| v == "yes")) {
                                            : "✓";
                                        }
                                    }
                                    td {
                                        @if (custom_choices.get("mq").is_some_and(|v| v == "yes")) {
                                            : "✓";
                                        }
                                    }
                                }
                                Some(draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. }) => {}
                            }
                            @if show_restream_consent {
                                td {
                                    @if team.as_ref().is_some_and(|team| team.restream_consent) {
                                        : "✓";
                                    }
                                }
                                @if let TeamConfig::Multiworld = data.team_config {
                                    td {
                                        @if let Some(ref team) = team {
                                            @match team.mw_impl {
                                                None => : "?";
                                                Some(mw::Impl::BizHawkCoOp) => : "bizhawk-co-op";
                                                Some(mw::Impl::MidosHouse) => : "MH MW";
                                            }
                                        }
                                    }
                                }
                            }
                            @if show_organizer_actions {
                                td {
                                    @if let Some(ref team) = team {
                                        a(class = "button", href = uri!(crate::event::manage_team(series, event, team.id)).to_string()) : "Manage";
                                    } else if let Some(member) = members.first() {
                                        @if let MemberUser::RaceTime { id, .. } = &member.user {
                                            a(class = "button", href = uri!(crate::event::manage_racetime_entrant(series, event, id)).to_string()) : "Manage";
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        @for (i, footnote) in footnotes.into_iter().enumerate() {
            p(id = format!("footnote{}", i + 1)) {
                : "[";
                : i + 1;
                : "]";
                @for word in footnote.split(' ') {
                    : " ";
                    @if let Ok(word_url) = Url::parse(word) {
                        a(href = word_url.to_string()) : word;
                    } else {
                        : word;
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
            chests: data.chests().await?,
            ..PageStyle::default()
        },
        &format!("{teams_label} — {}", data.display_name),
        content,
    )
    .await?)
}

#[rocket::get("/event/<series>/<event>/teams")]
pub(crate) async fn get(
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
) -> Result<RawHtml<String>, StatusOrError<Error>> {
    list(
        pool,
        http_client,
        me,
        uri,
        csrf,
        Context::default(),
        series,
        event,
    )
    .await
}


fn pooled_score_cell(
    score: R64,
    round_scores: &[RoundScore],
    required_modes: usize,
    hide_points: bool,
) -> RawHtml<String> {
    html! {
                                    td(style = "text-align: right;") {
                                        @if hide_points {
                                            : "—";
                                        } else {
                                            details(class = "round-breakdown") {
                                                summary {
                                                    @if score < r64(0.0) { : "—"; }
                                                    else { : format!("{score:.3}"); }
                                                }
                                                div(class = "round-scores") {
                                                    @for round_score in round_scores.iter().take(required_modes) {
                                                        div(style = "font-size: 0.85em;") {
                                                            : format!("{}: ", round_score.source);
                                                            @if round_score.score < r64(0.0) {
                                                                : "(pending)";
                                                            } else {
                                                                : format!("{:.3}", round_score.score);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires HTH_TEST_DATABASE_URL pointing to a migrated *_test database"]
async fn scored_entrants_show_updated_signup_choices() {
    let pool = event::configuration::test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    let id: i64 = rng().random();
    let slug = format!("delay-{:012x}", rng().random::<u64>() >> 16);
    sqlx::query("INSERT INTO events (series, event, display_name, team_config, start) VALUES ('xkeys', $1, 'Choices test', 'solo', NOW() - INTERVAL '1 day')")
        .bind(&slug).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO users (id, racetime_id, racetime_display_name) VALUES ($1, $2, 'Runner')")
        .bind(id).bind(&slug).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO teams (id, series, event) VALUES ($1, 'xkeys', $2)")
        .bind(id).bind(&slug).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO team_members (team, member, status, role) VALUES ($1, $1, 'created', 'none')")
        .bind(id).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE events SET enter_flow = $2 WHERE series = 'xkeys' AND event = $1")
        .bind(&slug).bind(json!({"requirements":[{"type":"booleanChoice","key":"no_delay","label":"No delay OK?"}]}))
        .execute(&mut *tx).await.unwrap();

    let data = Data::new(&mut tx, Series::Crosskeys, slug).await.unwrap().unwrap();
    let mut cache = Cache::new(reqwest::Client::new());
    for answer in [None, Some("yes"), Some("no")] {
        if let Some(value) = answer {
            sqlx::query("UPDATE teams SET custom_choices = $2 WHERE id = $1")
                .bind(id).bind(json!({"no_delay": value})).execute(&mut *tx).await.unwrap();
        }
        let rows = signups_sorted(&mut tx, &mut cache, None, &data, false,
            QualifierKind::Score(QualifierScoreKind::Standard), None, true, true).await.unwrap();
        let row = rows.into_iter().exactly_one().ok().unwrap();
        assert_eq!(row.team.unwrap().id, id.into());
        assert_eq!(row.custom_choices.get("no_delay").map(String::as_str), answer);
    }
    tx.rollback().await.unwrap();
}

#[cfg(test)]
mod pooled_presentation_tests {
    use super::*;

    #[test]
    fn named_breakdowns_show_averages_and_partial_results_without_leaking_hidden_scores() {
        let mut scores = vec![
            RoundScore {
                source: RoundSource::PooledMode("Mode <A>".into()),
                score: r64(98.0),
            },
            RoundScore {
                source: RoundSource::PooledMode("Enemizer".into()),
                score: r64(91.0),
            },
            RoundScore {
                source: RoundSource::PooledMode("Crosskeys".into()),
                score: r64(96.0),
            },
        ];
        let html = pooled_score_cell(r64(95.0), &scores, 3, false).0;
        assert!(html.contains("95.000"));
        assert!(html.contains("Mode &lt;A&gt;"));
        assert!(html.contains("Enemizer: "));
        assert!(html.contains("96.000"));
        assert!(!html.contains("Mode 1"));
        let hidden = pooled_score_cell(r64(95.0), &scores, 3, true).0;
        assert!(!hidden.contains("95.000"));
        assert!(!hidden.contains("98.000"));
        assert!(!hidden.contains("<details"));
        scores[2].score = r64(-1.0);
        let partial = pooled_score_cell(r64(-1.0), &scores, 3, false).0;
        assert!(partial.contains("98.000"));
        assert!(partial.contains("Crosskeys: (pending)"));
        assert!(!partial.contains("95.000"));
        if let Ok(path) = std::env::var("HTH_POOL_BROWSER_FIXTURE") {
            let css = include_str!("../../assets/static/common.css");
            std::fs::write(format!("{path}.totals"), format!("<!doctype html><html><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><style>{css}</style></head><body><main><h1>Qualifier averages</h1><table><tbody><tr id=\"complete\">{html}</tr><tr id=\"pending\">{partial}</tr><tr id=\"hidden\">{hidden}</tr></tbody></table></main></body></html>")).unwrap();
        }
    }
}
