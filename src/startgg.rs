use {
    crate::prelude::*,
    graphql_client::GraphQLQuery,
    std::collections::{HashMap, HashSet},
    typemap_rev::TypeMap,
};

/// From https://developer.start.gg/docs/rate-limits/:
///
/// > You may not average more than 80 requests per 60 seconds.
const RATE_LIMIT: Duration = Duration::from_millis(60_000 / 80);

static CACHE: LazyLock<Mutex<(Instant, TypeMap)>> =
    LazyLock::new(|| Mutex::new((Instant::now() + RATE_LIMIT, TypeMap::default())));
static SWISS_STANDINGS_CACHE: LazyLock<Mutex<HashMap<String, Vec<SwissStanding>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Whether another refresh was requested while the current refresh for an event was running.
static SWISS_STANDINGS_REFRESHES: LazyLock<Mutex<HashMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct QueryCache<T: GraphQLQuery> {
    _phantom: PhantomData<T>,
}

impl<T: GraphQLQuery + 'static> TypeMapKey for QueryCache<T>
where
    T::Variables: Send + Sync,
    T::ResponseData: Send + Sync,
{
    type Value = HashMap<T::Variables, (Instant, T::ResponseData)>;
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("{} GraphQL errors: {}", .0.len(), .0.iter().map(|e| e.message.clone()).collect::<Vec<_>>().join("; "))]
    GraphQL(Vec<graphql_client::Error>),
    #[error("GraphQL response returned neither `data` nor `errors`")]
    NoDataNoErrors,
    #[error("no match on query, got {0:?}")]
    NoQueryMatch(event_sets_query::ResponseData),
    #[error("start.gg returned a match without an ID or slots")]
    MalformedSet,
}

/// HTH's opt-in conversion of one native RR/BO1 set to two local games.
/// start.gg itself has no double-round-robin format.
pub(crate) fn uses_double_rr(enabled: bool, set_games_type: Option<i64>, round_robin: bool, best_of: Option<i64>) -> bool {
    enabled && set_games_type == Some(1) && round_robin && best_of == Some(1)
}

impl IsNetworkError for Error {
    fn is_network_error(&self) -> bool {
        match self {
            Self::Reqwest(e) => e.is_network_error(),
            Self::Wheel(e) => e.is_network_error(),
            Self::GraphQL(errors) => {
                errors.iter().all(|graphql_client::Error { message, .. }| {
                    message == "An unknown error has occurred"
                })
            }
            Self::NoDataNoErrors | Self::NoQueryMatch(_) | Self::MalformedSet => false,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IdInner {
    Number(serde_json::Number),
    String(String),
}

impl From<IdInner> for ID {
    fn from(inner: IdInner) -> Self {
        Self(match inner {
            IdInner::Number(n) => n.to_string(),
            IdInner::String(s) => s,
        })
    }
}

/// Workaround for <https://github.com/smashgg/developer-portal/issues/171>
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize, sqlx::Type,
)]
#[serde(from = "IdInner", into = "String")]
#[sqlx(transparent)]
pub struct ID(pub(crate) String);

impl fmt::Display for ID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<ID> for String {
    fn from(ID(s): ID) -> Self {
        s
    }
}

type Int = i64;
type Boolean = bool;
type String = std::string::String;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-current-user-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct CurrentUserQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-event-sets-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct EventSetsQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-report-one-game-result-mutation.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct ReportOneGameResultMutation;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-set-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct SetQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-report-bracket-set-mutation.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct ReportBracketSetMutation;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-team-members-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct TeamMembersQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-user-slug-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct UserSlugQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-entrants-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct EntrantsQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-swiss-entrants-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct SwissEntrantsQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-swiss-sets-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct SwissSetsQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-reset-set-mutation.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct ResetSetMutation;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-set-score-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct SetScoreQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "assets/graphql/startgg-schema.json",
    query_path = "assets/graphql/startgg-event-rounds-query.graphql",
    skip_default_scalars, // workaround for https://github.com/smashgg/developer-portal/issues/171
    variables_derives = "Clone, PartialEq, Eq, Hash",
    response_derives = "Debug, Clone",
)]
pub(crate) struct EventRoundsQuery;

/// Returns distinct round names (fullRoundText) for a start.gg event.
pub(crate) async fn event_rounds(
    http_client: &reqwest::Client,
    config: &Config,
    event_slug: &str,
) -> Result<Vec<String>, Error> {
    let mut rounds = std::collections::HashSet::new();
    let mut page = 1i64;
    loop {
        let response = query_cached::<EventRoundsQuery>(
            http_client,
            &config.startgg,
            event_rounds_query::Variables {
                event_slug: event_slug.to_owned(),
                page,
            },
        )
        .await?;
        let total_pages = match response.event {
            Some(event_rounds_query::EventRoundsQueryEvent {
                sets:
                    Some(event_rounds_query::EventRoundsQueryEventSets {
                        page_info:
                            Some(event_rounds_query::EventRoundsQueryEventSetsPageInfo {
                                total_pages: Some(total_pages),
                            }),
                        nodes: Some(nodes),
                    }),
            }) => {
                for node in nodes.into_iter().flatten() {
                    if matches!(
                        node.phase_group.and_then(|pg| pg.bracket_type),
                        Some(event_rounds_query::BracketType::ROUND_ROBIN)
                    ) {
                        continue;
                    }
                    if let Some(text) = node.full_round_text {
                        rounds.insert(text.replace("Winners", "WB").replace("Losers", "LB"));
                    }
                }
                total_pages
            }
            _ => break,
        };
        if page >= total_pages {
            break;
        }
        page += 1;
    }
    let mut result: Vec<String> = rounds.into_iter().collect();
    result.sort();
    Ok(result)
}

/// Helper type for building game data when reporting multi-game sets
#[derive(Clone, Debug)]
pub(crate) struct GameResult {
    pub game_num: i64,
    pub winner_entrant_id: ID,
}

impl GameResult {
    pub fn to_game_data_input(&self) -> report_bracket_set_mutation::BracketSetGameDataInput {
        report_bracket_set_mutation::BracketSetGameDataInput {
            game_num: self.game_num,
            winner_id: Some(self.winner_entrant_id.clone()),
            entrant1_score: None,
            entrant2_score: None,
            stage_id: None,
            selections: None,
        }
    }
}

async fn query_inner<T: GraphQLQuery + 'static>(
    http_client: &reqwest::Client,
    auth_token: &str,
    variables: T::Variables,
    next_request: &mut Instant,
) -> Result<T::ResponseData, Error>
where
    T::Variables: Clone + Eq + Hash + Send + Sync,
    T::ResponseData: Clone + Send + Sync,
{
    sleep_until(*next_request).await;
    // Space request starts, allowing response time to count toward the interval. Reserve the
    // slot before sending so failed requests also respect the global rate limit.
    *next_request = Instant::now() + RATE_LIMIT;
    let graphql_client::Response {
        data,
        errors,
        extensions: _,
    } = http_client
        .post("https://api.start.gg/gql/alpha")
        .bearer_auth(auth_token)
        .json(&T::build_query(variables))
        .send()
        .await?
        .detailed_error_for_status()
        .await?
        .json_with_text_in_error::<graphql_client::Response<T::ResponseData>>()
        .await?;
    match (data, errors) {
        (Some(_), Some(errors)) if !errors.is_empty() => Err(Error::GraphQL(errors)),
        (Some(data), _) => Ok(data),
        (None, Some(errors)) => Err(Error::GraphQL(errors)),
        (None, None) => Err(Error::NoDataNoErrors),
    }
}

pub(crate) async fn query_uncached<T: GraphQLQuery + 'static>(
    http_client: &reqwest::Client,
    auth_token: &str,
    variables: T::Variables,
) -> Result<T::ResponseData, Error>
where
    T::Variables: Clone + Eq + Hash + Send + Sync,
    T::ResponseData: Clone + Send + Sync,
{
    #[cfg(test)]
    if let Ok(response) = MOCK_QUERIES.try_with(|mock| {
        let mut mock = mock.borrow_mut();
        let request = serde_json::to_value(T::build_query(variables.clone())).unwrap();
        let (operation, response) = mock.responses.pop_front().expect("Unexpected start.gg request in mock scope");
        assert_eq!(request["operationName"], operation);
        mock.requests.push(request);
        let response: graphql_client::Response<T::ResponseData> = serde_json::from_value(response).unwrap();
        match (response.data, response.errors) {
            (_, Some(errors)) if !errors.is_empty() => Err(Error::GraphQL(errors)),
            (Some(data), _) => Ok(data),
            _ => Err(Error::NoDataNoErrors),
        }
    }) {
        return response;
    }
    lock!(cache = CACHE; {
        let (ref mut next_request, _) = *cache;
        query_inner::<T>(http_client, auth_token, variables, next_request).await
    })
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MockQueries {
    pub(crate) responses: std::collections::VecDeque<(String, serde_json::Value)>,
    pub(crate) requests: Vec<serde_json::Value>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static MOCK_QUERIES: std::cell::RefCell<MockQueries>;
}

pub(crate) async fn query_cached<T: GraphQLQuery + 'static>(
    http_client: &reqwest::Client,
    auth_token: &str,
    variables: T::Variables,
) -> Result<T::ResponseData, Error>
where
    T::Variables: Clone + Eq + Hash + Send + Sync,
    T::ResponseData: Clone + Send + Sync,
{
    lock!(cache = CACHE; {
        let (ref mut next_request, ref mut cache) = *cache;
        Ok(match cache.entry::<QueryCache<T>>().or_default().entry(variables.clone()) {
            hash_map::Entry::Occupied(mut entry) => {
                let (retrieved, entry) = entry.get_mut();
                if retrieved.elapsed() >= Duration::from_secs(30 * 60) {
                    *entry = query_inner::<T>(http_client, auth_token, variables, next_request).await?;
                    *retrieved = Instant::now();
                }
                entry.clone()
            }
            hash_map::Entry::Vacant(entry) => {
                let data = query_inner::<T>(http_client, auth_token, variables, next_request).await?;
                entry.insert((Instant::now(), data.clone()));
                data
            }
        })
    })
}

/// Refresh only this event's bracket; keep unrelated queries and other events warm.
pub(crate) async fn invalidate_event_sets(event_slug: &str) {
    lock!(cache = CACHE; {
        let (_, ref mut entries) = *cache;
        entries.entry::<QueryCache<EventSetsQuery>>().or_default()
            .retain(|variables, _| variables.event_slug != event_slug);
    });
}

/// Loads every page of a start.gg event into the query cache.
///
/// The automatic race importer calls this before taking `race_import_lock`. A cold or expired
/// start.gg cache can require many rate-limited HTTP requests, none of which should prevent
/// existing racetime.gg room handlers from starting or scheduled rooms from opening.
pub(crate) async fn preload_event_sets(
    http_client: &reqwest::Client,
    config: &Config,
    event_slug: &str,
    include_phase_seeds: bool,
) -> Result<(), Error> {
    let mut page = 1;
    loop {
        let response = query_cached::<EventSetsQuery>(
            http_client,
            &config.startgg,
            event_sets_query::Variables {
                event_slug: event_slug.to_owned(),
                page,
                include_phase_seeds,
            },
        )
        .await?;
        let total_pages = match &response {
            event_sets_query::ResponseData {
                event:
                    Some(event_sets_query::EventSetsQueryEvent {
                        sets:
                            Some(event_sets_query::EventSetsQueryEventSets {
                                page_info:
                                    Some(event_sets_query::EventSetsQueryEventSetsPageInfo {
                                        total_pages: Some(total_pages),
                                    }),
                                ..
                            }),
                    }),
            } => *total_pages,
            _ => return Err(Error::NoQueryMatch(response)),
        };
        if page >= total_pages {
            return Ok(());
        }
        page += 1;
    }
}

pub(crate) enum ImportSkipReason {
    Exists,
    Preview,
    Resigned,
    Slots,
    SetGamesType,
    MissingBracketType,
    InvalidPhaseSeeds,
}

impl fmt::Display for ImportSkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists => write!(f, "already exists"),
            Self::Preview => write!(f, "is a preview"),
            Self::Resigned => write!(f, "includes a resigned entrant"),
            Self::Slots => write!(f, "no match on slots"),
            Self::MissingBracketType => write!(f, "start.gg bracket type is missing"),
            Self::InvalidPhaseSeeds => write!(f, "requires two distinct, positive entrant seeds in this start.gg phase"),
            Self::SetGamesType => write!(f, "unknown games type"),
        }
    }
}

enum ImportDraftSeeding {
    EventDefault(Option<[i64; 2]>),
    Bracket { first_slot_is_higher: bool },
}

impl ImportDraftSeeding {
    fn from_slots(
        use_bracket_seeds: bool,
        group: Option<&event_sets_query::EventSetsQueryEventSetsNodesPhaseGroup>,
        entrants: [&event_sets_query::EventSetsQueryEventSetsNodesSlotsEntrant; 2],
    ) -> Result<Self, ImportSkipReason> {
        use event_sets_query::BracketType;
        if use_bracket_seeds {
            let group = group.ok_or(ImportSkipReason::MissingBracketType)?;
            let bracket_type = group
                .bracket_type
                .as_ref()
                .ok_or(ImportSkipReason::MissingBracketType)?;
            if matches!(
                bracket_type,
                BracketType::SINGLE_ELIMINATION
                    | BracketType::DOUBLE_ELIMINATION
                    | BracketType::ELIMINATION_ROUNDS
            ) {
                let phase_id = group
                    .phase
                    .as_ref()
                    .and_then(|phase| phase.id.as_ref())
                    .ok_or(ImportSkipReason::InvalidPhaseSeeds)?;
                let ranks = entrants.map(|entrant| {
                    entrant
                        .seeds
                        .as_ref()?
                        .iter()
                        .flatten()
                        .filter(|seed| {
                            seed.phase.as_ref().and_then(|phase| phase.id.as_ref())
                                == Some(phase_id)
                        })
                        .exactly_one()
                        .ok()?
                        .seed_num
                        .filter(|rank| *rank > 0)
                });
                return match ranks {
                    [Some(first), Some(second)] if first != second => Ok(Self::Bracket {
                        first_slot_is_higher: first < second,
                    }),
                    _ => Err(ImportSkipReason::InvalidPhaseSeeds),
                };
            }
        }
        Ok(Self::EventDefault(
            entrants[0]
                .initial_seed_num
                .zip(entrants[1].initial_seed_num)
                .map(|(a, b)| [a, b]),
        ))
    }

    async fn draft(
        self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        kind: &draft::Kind,
        event: &event::Data<'_>,
        phase: Option<&str>,
        teams: [&Team; 2],
    ) -> Result<Draft, cal::Error> {
        match self {
            Self::EventDefault(fallback) => {
                Draft::for_game1_with_seed_fallback(
                    transaction,
                    http_client,
                    kind,
                    event,
                    phase,
                    teams,
                    fallback,
                )
                .await
            }
            Self::Bracket {
                first_slot_is_higher,
            } => {
                let [high, low] = if first_slot_is_higher {
                    teams
                } else {
                    [teams[1], teams[0]]
                };
                Ok(Draft {
                    bracket_seeded: true,
                    ..Draft::for_next_game(transaction, kind, event, high.id, low.id).await?
                })
            }
        }
    }
}

pub(crate) fn expand_placeholders(
    mut s: String,
    orig_phase: &Option<String>,
    orig_round: &Option<String>,
    pool: Option<&str>,
) -> Result<String, cal::Error> {
    if s.contains("{% pool %}") {
        s = s.replace("{% pool %}", pool.ok_or(cal::Error::PoolPlaceholder)?);
    }
    if s.contains("{% phase %}") {
        s = s.replace("{% phase %}", orig_phase.as_deref().unwrap_or(""));
    }
    if s.contains("{% round %}") {
        s = s.replace("{% round %}", orig_round.as_deref().unwrap_or(""));
    }
    Ok(s)
}

/// Returns:
///
/// * A list of races to import. Only one race for each match is imported, with the `game` field specifying the total number of games in the match.
///   The caller is expected to duplicate this race to get the different games of the match, and create a single scheduling thread for the match.
///   A `game` value of `None` should be treated like `Some(1)`.
/// * A list of start.gg set IDs that were not imported, along with the reasons they were skipped.
pub(crate) async fn races_to_import(
    transaction: &mut Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    config: &Config,
    event: &event::Data<'_>,
    event_slug: &str,
    progress: Option<&tokio::sync::watch::Sender<String>>,
) -> Result<(Vec<Race>, Vec<(ID, ImportSkipReason)>), cal::Error> {
    async fn process_set(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        event: &event::Data<'_>,
        races: &mut Vec<Race>,
        startgg_event: &str,
        set: ID,
        mut phase: Option<String>,
        mut round: Option<String>,
        pool: Option<String>,
        team1: Team,
        team2: Team,
        seeding: ImportDraftSeeding,
        draft_kind: Option<&draft::Kind>,
        set_games_type: Option<i64>,
        total_games: Option<i64>,
        best_of: Option<i64>,
        bracket_type: Option<event_sets_query::BracketType>,
    ) -> Result<Option<ImportSkipReason>, cal::Error> {
        let pool = if let Some(ref identifier) = pool {
            Some(
                sqlx::query_scalar!(
                    "SELECT mapped_name FROM startgg_pool_name_mappings \
                 WHERE series = $1 AND event = $2 AND original_identifier = $3",
                    event.series as _,
                    &event.event,
                    identifier
                )
                .fetch_optional(&mut **transaction)
                .await?
                .unwrap_or_else(|| identifier.clone()),
            )
        } else {
            None
        };
        let pre_mapping_round = round.clone();
        if let Some(row) = sqlx::query!(
            "
            SELECT mapped_phase, mapped_round
            FROM startgg_phase_round_mappings
            WHERE series = $3 AND event = $4
              AND (original_phase IS NULL OR original_phase = $1)
              AND (original_round IS NULL OR original_round = $2)
            ORDER BY (original_phase IS NOT NULL AND original_round IS NOT NULL) DESC,
                     (original_phase IS NOT NULL OR original_round IS NOT NULL) DESC
            LIMIT 1
        ",
            &phase as _,
            &round as _,
            event.series as _,
            &event.event
        )
        .fetch_optional(&mut **transaction)
        .await?
        {
            let orig_phase = phase.clone();
            let orig_round = round.clone();
            if let Some(mapped) = row.mapped_phase {
                phase = Some(expand_placeholders(
                    mapped,
                    &orig_phase,
                    &orig_round,
                    pool.as_deref(),
                )?);
            }
            if let Some(mapped) = row.mapped_round {
                round = Some(expand_placeholders(
                    mapped,
                    &orig_phase,
                    &orig_round,
                    pool.as_deref(),
                )?);
            }
        }
        let normalize = |s: String| s.replace("Winners", "WB").replace("Losers", "LB");
        phase = phase.map(&normalize);
        round = round.map(normalize);
        let canonical_round = pre_mapping_round.map(normalize);
        races.push(Race {
            // The provider supplies phase labels, so classify once at import.
            // Subsequent saves and display-name edits retain this stored choice.
            is_qualifier: phase.as_deref() == Some("Qualifier"),
            qualifier_number: (phase.as_deref() == Some("Qualifier")).then(|| round.as_deref().and_then(|round| round.split_whitespace().last()).and_then(|number| number.parse::<i64>().ok()).filter(|number| *number >= 0).unwrap_or(1)),
            id: Id::new(&mut *transaction).await?,
            series: event.series,
            event: event.event.to_string(),
            source: cal::Source::StartGG {
                event: startgg_event.to_owned(),
                set,
            },
            entrants: Entrants::Two([
                Entrant::MidosHouseTeam(team1.clone()),
                Entrant::MidosHouseTeam(team2.clone()),
            ]),
            game: match set_games_type {
                Some(1) => {
                    if uses_double_rr(event.startgg_double_rr, set_games_type,
                        bracket_type == Some(event_sets_query::BracketType::ROUND_ROBIN), best_of)
                    {
                        Some(2)
                    } else {
                        best_of.map(|best_of| best_of.try_into().expect("too many games"))
                    }
                }
                Some(2) => total_games.map(|total_games| total_games.try_into().expect("too many games")),
                _ => return Ok(Some(ImportSkipReason::SetGamesType)),
            },
            scheduling_thread: None,
            schedule: RaceSchedule::Unscheduled,
            schedule_updated_at: None,
            fpa_invoked: false,
            breaks_used: false,
            draft: if let Some(draft_kind) = draft_kind {
                Some(seeding.draft(transaction, http_client, draft_kind, event, phase.as_deref(), [&team1, &team2]).await?)
            } else {
                None
            },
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
            restream_consent_required: false,
            scheduling_deadline: if let Some(ref cr) = canonical_round {
                sqlx::query_scalar!(
                    "SELECT scheduling_deadline FROM event_round_configs WHERE series = $1 AND event = $2 AND round = $3",
                    event.series as _, &event.event, cr
                ).fetch_optional(&mut **transaction).await?.flatten()
            } else {
                None
            },
            phase,
            round,
            custom_title: None,
            custom_create_room: true,
            custom_baseline: None,
            custom_match_id: None,
            companion_race_id: None,
        });
        Ok(None)
    }

    async fn process_page(
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        config: &Config,
        event: &event::Data<'_>,
        event_slug: &str,
        existing_sets: &HashSet<ID>,
        resigned_entrants: &HashSet<ID>,
        teams: &mut HashMap<ID, Team>,
        progress: Option<&tokio::sync::watch::Sender<String>>,
        page: i64,
        races: &mut Vec<Race>,
        skips: &mut Vec<(ID, ImportSkipReason)>,
    ) -> Result<i64, cal::Error> {
        let response = query_cached::<EventSetsQuery>(
            http_client,
            &config.startgg,
            event_sets_query::Variables {
                event_slug: event_slug.to_owned(),
                page,
                include_phase_seeds: event.startgg_bracket_draft_seeding,
            },
        )
        .await?;
        let event_sets_query::ResponseData {
            event:
                Some(event_sets_query::EventSetsQueryEvent {
                    sets:
                        Some(event_sets_query::EventSetsQueryEventSets {
                            page_info:
                                Some(event_sets_query::EventSetsQueryEventSetsPageInfo {
                                    total_pages: Some(total_pages),
                                }),
                            nodes: Some(sets),
                        }),
                }),
        } = response
        else {
            return Err(Error::NoQueryMatch(response).into());
        };
        if let Some(progress) = progress {
            progress.send_replace(format!(
                "Matching teams and preparing races from start.gg page {page} of {total_pages}…"
            ));
        }
        let draft_kind = event.draft_kind();
        for set in sets.into_iter().filter_map(identity) {
            let event_sets_query::EventSetsQueryEventSetsNodes {
                id: Some(id),
                phase_group,
                full_round_text,
                slots: Some(slots),
                set_games_type,
                total_games,
                round,
            } = set
            else {
                return Err(Error::MalformedSet.into());
            };
            if id.0.starts_with("preview") {
                skips.push((id, ImportSkipReason::Preview));
            } else if existing_sets.contains(&id) {
                skips.push((id, ImportSkipReason::Exists));
            } else if let [
                Some(event_sets_query::EventSetsQueryEventSetsNodesSlots { entrant: Some(first) }),
                Some(event_sets_query::EventSetsQueryEventSetsNodesSlots { entrant: Some(second) }),
            ] = slots.as_slice() {
                let (Some(team1), Some(team2)) = (&first.id, &second.id) else {
                    skips.push((id, ImportSkipReason::Slots));
                    continue;
                };
                if resigned_entrants.contains(team1) || resigned_entrants.contains(team2) {
                    skips.push((id, ImportSkipReason::Resigned));
                    continue;
                }
                let seeding = match ImportDraftSeeding::from_slots(
                    event.startgg_bracket_draft_seeding && draft_kind.is_some(),
                    phase_group.as_ref(),
                    [first, second],
                ) {
                    Ok(seeding) => seeding,
                    Err(reason) => {
                        skips.push((id, reason));
                        continue;
                    }
                };
                // Entrants recur across rounds. Resolve each linked team once per import.
                async fn team_for_entrant(
                    transaction: &mut Transaction<'_, Postgres>,
                    teams: &mut HashMap<ID, Team>,
                    entrant: &ID,
                ) -> Result<Team, cal::Error> {
                    if let Some(team) = teams.get(entrant) {
                        return Ok(team.clone());
                    }
                    let team = Team::from_startgg(transaction, entrant)
                        .await?
                        .ok_or_else(|| cal::Error::UnknownTeamStartGG(entrant.clone()))?;
                    teams.insert(entrant.clone(), team.clone());
                    Ok(team)
                }
                let team1 = team_for_entrant(transaction, teams, team1).await?;
                let team2 = team_for_entrant(transaction, teams, team2).await?;
                let best_of = phase_group
                    .as_ref()
                    .and_then(
                        |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroup {
                             rounds,
                             ..
                         }| rounds.as_ref(),
                    )
                    .and_then(|rounds| {
                        rounds.iter().filter_map(Option::as_ref).find(
                            |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroupRounds {
                                 number,
                                 ..
                             }| *number == round,
                        )
                    })
                    .and_then(
                        |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroupRounds {
                             best_of,
                             ..
                         }| *best_of,
                    );
                let phase = phase_group
                    .as_ref()
                    .and_then(
                        |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroup {
                             phase, ..
                         }| phase.as_ref(),
                    )
                    .and_then(
                        |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroupPhase { name, .. }| {
                            name.clone()
                        },
                    );
                let bracket_type = phase_group.as_ref().and_then(
                    |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroup {
                         bracket_type,
                         ..
                     }| bracket_type.clone(),
                );
                let pool = phase_group.and_then(
                    |event_sets_query::EventSetsQueryEventSetsNodesPhaseGroup {
                         display_identifier,
                         ..
                     }| display_identifier,
                );
                if let Some(reason) = process_set(
                    &mut *transaction,
                    http_client,
                    event,
                    races,
                    event_slug,
                    id.clone(),
                    phase,
                    full_round_text,
                    pool,
                    team1,
                    team2,
                    seeding,
                    draft_kind.as_ref(),
                    set_games_type,
                    total_games,
                    best_of,
                    bracket_type,
                )
                .await?
                {
                    skips.push((id, reason));
                }
            } else {
                skips.push((id, ImportSkipReason::Slots));
            }
        }
        Ok(total_pages)
    }

    // This importer visits every set in the bracket on every pass. Fetch the existing IDs once
    // instead of issuing one EXISTS query per set while processing the cached start.gg pages.
    let existing_sets = sqlx::query_scalar!(
        r#"SELECT startgg_set AS "startgg_set!: ID" FROM races WHERE startgg_set IS NOT NULL"#,
    )
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect::<HashSet<_>>();
    // Read local resignations on each import, independently of the cached bracket.
    // Existing races are preserved; only new sets involving these entrants are skipped.
    let resigned_entrants = sqlx::query_scalar::<_, ID>(
        "SELECT startgg_id FROM teams \
         WHERE series = $1 AND event = $2 AND resigned AND startgg_id IS NOT NULL",
    )
    .bind(event.series)
    .bind(&event.event)
    .fetch_all(&mut **transaction)
    .await?
    .into_iter()
    .collect::<HashSet<_>>();
    let mut teams = HashMap::new();
    let mut races = Vec::default();
    let mut skips = Vec::default();
    if let Some(progress) = progress {
        progress.send_replace(
            "Fetching start.gg page 1 (including any API rate-limit wait)…".to_owned(),
        );
    }
    let total_pages = process_page(
        &mut *transaction,
        http_client,
        config,
        event,
        event_slug,
        &existing_sets,
        &resigned_entrants,
        &mut teams,
        progress,
        1,
        &mut races,
        &mut skips,
    )
    .await?;
    for page in 2..=total_pages {
        if let Some(progress) = progress {
            progress.send_replace(format!("Fetching start.gg page {page} of {total_pages} (including any API rate-limit wait)…"));
        }
        process_page(
            &mut *transaction,
            http_client,
            config,
            event,
            event_slug,
            &existing_sets,
            &resigned_entrants,
            &mut teams,
            progress,
            page,
            &mut races,
            &mut skips,
        )
        .await?;
    }
    Ok((races, skips))
}

/// Fetches all entrants for a given event slug
pub(crate) async fn fetch_event_entrants(
    http_client: &reqwest::Client,
    config: &Config,
    event_slug: &str,
) -> Result<Vec<(ID, String, Vec<Option<ID>>)>, Error> {
    let startgg_token = &config.startgg;
    let mut all_entrants = Vec::new();
    let mut page = 1;

    loop {
        let response = query_uncached::<EntrantsQuery>(
            http_client,
            startgg_token,
            entrants_query::Variables {
                slug: Some(event_slug.to_owned()),
                page: Some(page),
            },
        )
        .await?;

        let entrants_query::ResponseData {
            event:
                Some(entrants_query::EntrantsQueryEvent {
                    entrants:
                        Some(entrants_query::EntrantsQueryEventEntrants {
                            page_info:
                                Some(entrants_query::EntrantsQueryEventEntrantsPageInfo {
                                    page: Some(current_page),
                                    total_pages: Some(total_pages),
                                }),
                            nodes: Some(entrants),
                        }),
                    id: _,
                }),
        } = response
        else {
            return Err(Error::GraphQL(vec![graphql_client::Error {
                message: "Entrants query failed or returned no data".to_string(),
                locations: None,
                path: None,
                extensions: None,
            }]));
        };

        for entrant in entrants.into_iter().filter_map(identity) {
            let entrants_query::EntrantsQueryEventEntrantsNodes {
                id: Some(entrant_id),
                name: Some(entrant_name),
                participants: Some(participants),
            } = entrant
            else {
                continue;
            };

            let user_ids: Vec<Option<ID>> = participants
                .into_iter()
                .filter_map(identity)
                .map(|participant| {
                    let entrants_query::EntrantsQueryEventEntrantsNodesParticipants {
                        user:
                            Some(entrants_query::EntrantsQueryEventEntrantsNodesParticipantsUser {
                                id: Some(user_id),
                            }),
                    } = participant
                    else {
                        return None;
                    };
                    Some(user_id)
                })
                .collect();

            all_entrants.push((entrant_id, entrant_name, user_ids));
        }

        if current_page >= total_pages {
            break;
        }
        page += 1;
    }

    Ok(all_entrants)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SwissStanding {
    pub placement: usize,
    pub name: String,
    pub wins: usize,
    pub losses: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SwissRecord {
    wins: usize,
    losses: usize,
}

fn apply_swiss_set(
    records: &mut HashMap<String, SwissRecord>,
    entrant_ids: impl IntoIterator<Item = String>,
    winner_id: Option<String>,
    is_bye: bool,
) {
    let entrant_ids = entrant_ids.into_iter().collect::<HashSet<_>>();
    match entrant_ids.into_iter().collect::<Vec<_>>().as_slice() {
        [entrant_id] if is_bye || winner_id.as_deref() == Some(entrant_id.as_str()) => {
            if let Some(record) = records.get_mut(entrant_id) {
                record.wins += 1;
            }
        }
        [entrant1_id, entrant2_id] => {
            let Some(winner_id) = winner_id else { return };
            let (winner_id, loser_id) = if winner_id == entrant1_id.as_str() {
                (entrant1_id, entrant2_id)
            } else if winner_id == entrant2_id.as_str() {
                (entrant2_id, entrant1_id)
            } else {
                return;
            };
            if let Some(record) = records.get_mut(winner_id) {
                record.wins += 1;
            }
            if let Some(record) = records.get_mut(loser_id) {
                record.losses += 1;
            }
        }
        _ => {}
    }
}

async fn fetch_swiss_standings(
    http_client: &reqwest::Client,
    event_slug: &str,
    startgg_token: &str,
) -> Result<Vec<SwissStanding>, Error> {
    use swiss_entrants_query::ResponseData;
    use swiss_entrants_query::SwissEntrantsQueryEvent as Event;
    use swiss_entrants_query::SwissEntrantsQueryEventEntrants as Entrants;
    use swiss_entrants_query::SwissEntrantsQueryEventEntrantsNodes as EntrantNode;
    use swiss_entrants_query::SwissEntrantsQueryEventEntrantsPageInfo as PageInfo;
    use swiss_sets_query::ResponseData as SwissResponseData;
    use swiss_sets_query::SwissSetsQueryEvent as SwissEvent;
    use swiss_sets_query::SwissSetsQueryEventSets as SwissSets;
    use swiss_sets_query::SwissSetsQueryEventSetsNodes as SwissSetNode;

    // Helper function to fetch remaining pages sequentially
    async fn fetch_remaining_pages<T>(
        http_client: &reqwest::Client,
        startgg_token: &str,
        total_pages: i64,
        page_vars_fn: impl Fn(i64) -> T::Variables + Send + Sync,
        mut process_response: impl FnMut(&T::ResponseData) + Send + Sync,
    ) -> Result<(), Error>
    where
        T: GraphQLQuery + 'static,
        T::Variables: Clone + Eq + Hash + Send + Sync,
        T::ResponseData: Clone + Send + Sync,
    {
        if total_pages > 1 {
            for page in 2..=total_pages {
                let response =
                    query_cached::<T>(http_client, startgg_token, page_vars_fn(page)).await?;
                process_response(&response);
            }
        }
        Ok(())
    }

    // Fetch entrant IDs and names. Match records are calculated separately from the event's
    // complete set list so pending matches and explicit byes are handled consistently.
    let mut entrant_names = HashMap::new();
    let mut records = HashMap::new();
    let entrants_response = query_cached::<SwissEntrantsQuery>(
        http_client,
        startgg_token,
        swiss_entrants_query::Variables {
            slug: Some(event_slug.to_owned()),
            page: Some(1),
        },
    )
    .await?;

    let total_entrant_pages = if let ResponseData {
        event:
            Some(Event {
                entrants:
                    Some(Entrants {
                        page_info:
                            Some(PageInfo {
                                total_pages: Some(tp),
                            }),
                        nodes: Some(entrants),
                    }),
                ..
            }),
        ..
    } = entrants_response
    {
        for entrant in entrants.into_iter().filter_map(|e| e) {
            let EntrantNode {
                id: Some(entrant_id),
                name: Some(entrant_name),
                ..
            } = entrant
            else {
                continue;
            };
            let entrant_id = entrant_id.to_string();
            entrant_names.insert(entrant_id.clone(), entrant_name);
            records.insert(entrant_id, SwissRecord::default());
        }
        tp
    } else {
        return Ok(Vec::new());
    };

    // Fetch remaining entrants pages
    fetch_remaining_pages::<SwissEntrantsQuery>(
        http_client,
        startgg_token,
        total_entrant_pages,
        |page| swiss_entrants_query::Variables {
            slug: Some(event_slug.to_owned()),
            page: Some(page),
        },
        |response| {
            let ResponseData {
                event:
                    Some(Event {
                        entrants:
                            Some(Entrants {
                                nodes: Some(entrants),
                                ..
                            }),
                        ..
                    }),
                ..
            } = response
            else {
                return;
            };

            for entrant in entrants.iter().filter_map(|e| e.as_ref()) {
                let EntrantNode {
                    id: Some(entrant_id),
                    name: Some(entrant_name),
                    ..
                } = entrant
                else {
                    continue;
                };
                let entrant_id = entrant_id.to_string();
                entrant_names.insert(entrant_id.clone(), entrant_name.clone());
                records.insert(entrant_id, SwissRecord::default());
            }
        },
    )
    .await?;

    fn process_sets<'a>(
        sets: impl Iterator<Item = &'a SwissSetNode>,
        records: &mut HashMap<String, SwissRecord>,
    ) {
        for set in sets {
            let SwissSetNode {
                id: Some(id),
                winner_id,
                phase_group: Some(phase_group),
                slots: Some(slots),
            } = set
            else {
                continue;
            };
            if id.0.starts_with("preview")
                || phase_group.bracket_type != Some(swiss_sets_query::BracketType::SWISS)
            {
                continue;
            }
            let entrant_ids = slots.iter().filter_map(|slot| {
                slot.as_ref()?
                    .entrant
                    .as_ref()?
                    .id
                    .as_ref()
                    .map(ToString::to_string)
            });
            let is_bye = slots
                .iter()
                .filter_map(Option::as_ref)
                .any(|slot| slot.seed.as_ref().and_then(|seed| seed.is_bye) == Some(true));
            apply_swiss_set(
                records,
                entrant_ids,
                winner_id.map(|id| id.to_string()),
                is_bye,
            );
        }
    }

    let swiss_sets_response = query_cached::<SwissSetsQuery>(
        http_client,
        startgg_token,
        swiss_sets_query::Variables {
            event_slug: event_slug.to_owned(),
            page: 1,
        },
    )
    .await?;
    let total_set_pages = if let SwissResponseData {
        event:
            Some(SwissEvent {
                sets:
                    Some(SwissSets {
                        page_info:
                            Some(swiss_sets_query::SwissSetsQueryEventSetsPageInfo {
                                total_pages: Some(tp),
                            }),
                        nodes: Some(sets),
                    }),
            }),
    } = &swiss_sets_response
    {
        process_sets(sets.iter().filter_map(Option::as_ref), &mut records);
        *tp
    } else {
        return Ok(Vec::new());
    };
    fetch_remaining_pages::<SwissSetsQuery>(
        http_client,
        startgg_token,
        total_set_pages,
        |page| swiss_sets_query::Variables {
            event_slug: event_slug.to_owned(),
            page,
        },
        |response| {
            let SwissResponseData {
                event:
                    Some(SwissEvent {
                        sets:
                            Some(SwissSets {
                                nodes: Some(sets), ..
                            }),
                    }),
            } = response
            else {
                return;
            };
            process_sets(sets.iter().filter_map(Option::as_ref), &mut records);
        },
    )
    .await?;

    let mut all_entrants = entrant_names
        .into_iter()
        .filter_map(|(id, name)| {
            records
                .remove(&id)
                .map(|SwissRecord { wins, losses }| (name, wins, losses))
        })
        .collect::<Vec<_>>();

    // Sort: wins desc, losses asc, name asc
    all_entrants.sort_by(|a, b| {
        b.1.cmp(&a.1) // wins desc
            .then(a.2.cmp(&b.2)) // losses asc
            .then(a.0.cmp(&b.0)) // name asc
    });

    // Assign placements with ties
    let mut standings = Vec::new();
    let mut last_wins = None;
    let mut last_losses = None;
    let mut placement = 1;
    for (i, (name, wins, losses)) in all_entrants.iter().enumerate() {
        if i == 0 {
            last_wins = Some(*wins);
            last_losses = Some(*losses);
        } else if *wins != last_wins.unwrap() || *losses != last_losses.unwrap() {
            placement = i + 1;
            last_wins = Some(*wins);
            last_losses = Some(*losses);
        }
        standings.push(SwissStanding {
            placement,
            name: name.clone(),
            wins: *wins,
            losses: *losses,
        });
    }
    Ok(standings)
}

async fn invalidate_swiss_standings_queries(event_slug: &str) {
    lock!(cache = CACHE; {
        let (_, ref mut entries) = *cache;
        entries.entry::<QueryCache<SwissEntrantsQuery>>().or_default()
            .retain(|variables, _| variables.slug.as_deref() != Some(event_slug));
        entries.entry::<QueryCache<SwissSetsQuery>>().or_default()
            .retain(|variables, _| variables.event_slug != event_slug);
    });
}

/// Refreshes one event's standings without making a page request wait. Concurrent refresh
/// requests are coalesced, with one additional pass if a result arrives during a refresh.
pub(crate) async fn refresh_swiss_standings(
    http_client: reqwest::Client,
    event_slug: String,
    startgg_token: String,
) {
    let should_spawn = lock!(refreshes = SWISS_STANDINGS_REFRESHES; {
        match refreshes.entry(event_slug.clone()) {
            hash_map::Entry::Occupied(mut entry) => {
                *entry.get_mut() = true;
                false
            }
            hash_map::Entry::Vacant(entry) => {
                entry.insert(false);
                true
            }
        }
    });
    if !should_spawn {
        return;
    }

    tokio::spawn(async move {
        loop {
            invalidate_swiss_standings_queries(&event_slug).await;
            match fetch_swiss_standings(&http_client, &event_slug, &startgg_token).await {
                Ok(standings) => lock!(cache = SWISS_STANDINGS_CACHE; {
                    cache.insert(event_slug.clone(), standings);
                }),
                Err(e) => log::warn!("failed to refresh Swiss standings for {event_slug}: {e}"),
            }
            let refresh_again = lock!(refreshes = SWISS_STANDINGS_REFRESHES; {
                if refreshes.get(&event_slug).copied() == Some(true) {
                    refreshes.insert(event_slug.clone(), false);
                    true
                } else {
                    refreshes.remove(&event_slug);
                    false
                }
            });
            if !refresh_again {
                break;
            }
        }
    });
}

/// Computes Swiss standings for a Startgg Swiss event. The completed standings remain cached
/// until a successfully reported race result starts a background refresh.
pub(crate) async fn swiss_standings(
    http_client: &reqwest::Client,
    _config: &Config,
    event_slug: &str,
    startgg_token: &str,
) -> Result<Vec<SwissStanding>, Error> {
    if let Some(standings) = lock!(cache = SWISS_STANDINGS_CACHE; cache.get(event_slug).cloned()) {
        return Ok(standings);
    }

    let standings = fetch_swiss_standings(http_client, event_slug, startgg_token).await?;
    lock!(cache = SWISS_STANDINGS_CACHE; {
        cache.insert(event_slug.to_owned(), standings.clone());
    });
    Ok(standings)
}

#[cfg(test)]
mod bracket_seeding_tests;

#[cfg(test)]
mod tests {
    use super::{HashMap, SwissRecord, apply_swiss_set};

    #[tokio::test]
    async fn refreshing_event_preserves_other_cached_brackets_and_rate_limit() {
        use super::*;
        let target = event_sets_query::Variables {
            event_slug: "test/import-target".to_owned(),
            include_phase_seeds: false,
            page: 1,
        };
        let target_page2 = event_sets_query::Variables {
            page: 2,
            ..target.clone()
        };
        let other = event_sets_query::Variables {
            event_slug: "test/import-other".to_owned(),
            include_phase_seeds: false,
            page: 1,
        };
        let reserved = Instant::now() + RATE_LIMIT;
        lock!(cache = CACHE; {
            let (ref mut next_request, ref mut entries) = *cache;
            *next_request = reserved;
            let pages = entries.entry::<QueryCache<EventSetsQuery>>().or_default();
            for variables in [&target, &target_page2, &other] {
                pages.insert(variables.clone(), (Instant::now(), event_sets_query::ResponseData { event: None }));
            }
        });
        invalidate_event_sets(&target.event_slug).await;
        lock!(cache = CACHE; {
            let (ref next_request, ref mut entries) = *cache;
            assert_eq!(*next_request, reserved);
            let pages = entries.entry::<QueryCache<EventSetsQuery>>().or_default();
            assert!(!pages.contains_key(&target));
            assert!(!pages.contains_key(&target_page2));
            assert!(pages.remove(&other).is_some());
        });
    }

    fn records() -> HashMap<String, SwissRecord> {
        ["entrant1", "entrant2"]
            .into_iter()
            .map(|id| (id.to_owned(), SwissRecord::default()))
            .collect()
    }

    #[test]
    fn pending_swiss_set_does_not_change_records() {
        let mut records = records();
        apply_swiss_set(
            &mut records,
            ["entrant1".to_owned(), "entrant2".to_owned()],
            None,
            false,
        );
        assert_eq!(records["entrant1"], SwissRecord::default());
        assert_eq!(records["entrant2"], SwissRecord::default());
    }

    #[test]
    fn completed_swiss_set_adds_win_and_loss() {
        let mut records = records();
        apply_swiss_set(
            &mut records,
            ["entrant1".to_owned(), "entrant2".to_owned()],
            Some("entrant2".to_owned()),
            false,
        );
        assert_eq!(records["entrant1"], SwissRecord { wins: 0, losses: 1 });
        assert_eq!(records["entrant2"], SwissRecord { wins: 1, losses: 0 });
    }

    #[test]
    fn explicit_bye_adds_one_win() {
        let mut records = records();
        apply_swiss_set(&mut records, ["entrant1".to_owned()], None, true);
        assert_eq!(records["entrant1"], SwissRecord { wins: 1, losses: 0 });
        assert_eq!(records["entrant2"], SwissRecord::default());
    }

    #[test]
    fn unmatched_single_entrant_is_not_assumed_to_be_a_bye() {
        let mut records = records();
        apply_swiss_set(&mut records, ["entrant1".to_owned()], None, false);
        assert_eq!(records["entrant1"], SwissRecord::default());
    }
}
