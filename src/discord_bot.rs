use {
    crate::{
        async_race::{self, Error as AsyncRaceError},
        config::ConfigRaceTime,
        prelude::*,
        racetime_bot::{CleanShutdown, GlobalState},
        speedgaming_export, volunteer_requests,
    },
    serenity::all::{
        CacheHttp, CommandDataOptionValue, Content, CreateActionRow, CreateAllowedMentions,
        CreateButton, CreateCommand, CreateCommandOption, CreateForumPost, CreateInputText,
        CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
        CreateMessage, CreateModal, CreateThread, EditInteractionResponse, EditMessage, EditRole,
        EditThread, InputTextStyle,
    },
    serenity_utils::{builder::ErrorNotifier, handler::HandlerMethods as _},
    sqlx::{Database, Decode, Encode, postgres::types::PgInterval, types::Json},
    std::{
        cmp::Ordering::{Equal, Greater, Less},
        marker::Sync,
    },
};

mod scheduling_time;
pub(crate) mod mmr_hash;

use scheduling_time::{parse_natural_language_timestamp, parse_timestamp, timezone_utc_offset};

pub(crate) const ADMIN_USER: UserId = UserId::new(82783364175630336); // TreZ
const BUTTONS_PER_PAGE: usize = 25;

/// A wrapper around serenity's Discord snowflake types that can be stored in a PostgreSQL database as a BIGINT.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PgSnowflake<T>(pub(crate) T);

impl<'r, T: From<NonZero<u64>>, DB: Database> Decode<'r, DB> for PgSnowflake<T>
where
    i64: Decode<'r, DB>,
{
    fn decode(
        value: <DB as Database>::ValueRef<'r>,
    ) -> Result<Self, Box<dyn std::error::Error + 'static + Send + Sync>> {
        let id = i64::decode(value)?;
        let id = NonZero::try_from(id as u64)?;
        Ok(Self(id.into()))
    }
}

impl<'q, T: Copy + Into<i64>, DB: Database> Encode<'q, DB> for PgSnowflake<T>
where
    i64: Encode<'q, DB>,
{
    fn encode_by_ref(
        &self,
        buf: &mut <DB as Database>::ArgumentBuffer<'q>,
    ) -> Result<sqlx::encode::IsNull, Box<dyn std::error::Error + Send + Sync>> {
        self.0.into().encode(buf)
    }

    fn encode(
        self,
        buf: &mut <DB as Database>::ArgumentBuffer<'q>,
    ) -> Result<sqlx::encode::IsNull, Box<dyn std::error::Error + Send + Sync>> {
        self.0.into().encode(buf)
    }

    fn produces(&self) -> Option<<DB as Database>::TypeInfo> {
        self.0.into().produces()
    }

    fn size_hint(&self) -> usize {
        Encode::size_hint(&self.0.into())
    }
}

impl<T, DB: Database> sqlx::Type<DB> for PgSnowflake<T>
where
    i64: sqlx::Type<DB>,
{
    fn type_info() -> <DB as Database>::TypeInfo {
        i64::type_info()
    }

    fn compatible(ty: &<DB as Database>::TypeInfo) -> bool {
        i64::compatible(ty)
    }
}

#[async_trait]
pub(crate) trait MessageBuilderExt {
    async fn mention_entrant(
        &mut self,
        transaction: &mut Transaction<'_, Postgres>,
        guild: Option<GuildId>,
        entrant: &Entrant,
    ) -> sqlx::Result<&mut Self>;
    async fn mention_team(
        &mut self,
        transaction: &mut Transaction<'_, Postgres>,
        guild: Option<GuildId>,
        team: &Team,
    ) -> sqlx::Result<&mut Self>;
    fn mention_user(&mut self, user: &User) -> &mut Self;
    fn push_emoji(&mut self, emoji: &ReactionType) -> &mut Self;
    fn push_named_link_no_preview(
        &mut self,
        name: impl Into<Content>,
        url: impl Into<Content>,
    ) -> &mut Self;
    fn push_named_link_safe_no_preview(
        &mut self,
        name: impl Into<Content>,
        url: impl Into<Content>,
    ) -> &mut Self;
}

#[async_trait]
impl MessageBuilderExt for MessageBuilder {
    async fn mention_entrant(
        &mut self,
        transaction: &mut Transaction<'_, Postgres>,
        guild: Option<GuildId>,
        entrant: &Entrant,
    ) -> sqlx::Result<&mut Self> {
        match entrant {
            Entrant::MidosHouseTeam(team) => {
                self.mention_team(transaction, guild, team).await?;
            }
            Entrant::Discord { id, .. } => {
                self.mention(id);
            }
            Entrant::Named { name, .. } => {
                self.push_safe(name);
            }
        }
        Ok(self)
    }

    async fn mention_team(
        &mut self,
        transaction: &mut Transaction<'_, Postgres>,
        guild: Option<GuildId>,
        team: &Team,
    ) -> sqlx::Result<&mut Self> {
        if let Ok(member) = team
            .members(&mut *transaction)
            .await?
            .into_iter()
            .exactly_one()
        {
            self.mention_user(&member);
        } else {
            let team_role = if let (Some(guild), Some(racetime_slug)) = (guild, &team.racetime_slug)
            {
                sqlx::query_scalar!(r#"SELECT id AS "id: PgSnowflake<RoleId>" FROM discord_roles WHERE guild = $1 AND racetime_team = $2"#, PgSnowflake(guild) as _, racetime_slug).fetch_optional(&mut **transaction).await?
            } else {
                None
            };
            if let Some(PgSnowflake(team_role)) = team_role {
                self.role(team_role);
            } else if let Some(team_name) = team.name(transaction).await? {
                if let Some(ref racetime_slug) = team.racetime_slug {
                    self.push_named_link_safe_no_preview(
                        team_name,
                        format!("https://{}/team/{racetime_slug}", racetime_host()),
                    );
                } else {
                    self.push_italic_safe(team_name);
                }
            } else {
                if let Some(ref racetime_slug) = team.racetime_slug {
                    self.push_named_link_safe_no_preview(
                        "an unnamed team",
                        format!("https://{}/team/{racetime_slug}", racetime_host()),
                    );
                } else {
                    self.push("an unnamed team");
                }
            }
        }
        Ok(self)
    }

    fn mention_user(&mut self, user: &User) -> &mut Self {
        if let Some(ref discord) = user.discord {
            self.mention(&discord.id)
        } else {
            self.push_safe(user.display_name())
        }
    }

    fn push_emoji(&mut self, emoji: &ReactionType) -> &mut Self {
        self.push(emoji.to_string())
    }

    fn push_named_link_no_preview(
        &mut self,
        name: impl Into<Content>,
        url: impl Into<Content>,
    ) -> &mut Self {
        self.push_named_link(name, format!("<{}>", url.into()))
    }

    fn push_named_link_safe_no_preview(
        &mut self,
        name: impl Into<Content>,
        url: impl Into<Content>,
    ) -> &mut Self {
        self.push_named_link_safe(name, format!("<{}>", url.into()))
    }
}

pub(crate) enum DbPool {}

impl TypeMapKey for DbPool {
    type Value = PgPool;
}

enum HttpClient {}

impl TypeMapKey for HttpClient {
    type Value = reqwest::Client;
}

enum RacetimeHost {}

impl TypeMapKey for RacetimeHost {
    type Value = racetime::HostInfo;
}

enum StartggToken {}

impl TypeMapKey for StartggToken {
    type Value = String;
}

enum ChallongeApiKey {}

impl TypeMapKey for ChallongeApiKey {
    type Value = String;
}

enum NewRoomLock {}

impl TypeMapKey for NewRoomLock {
    type Value = Arc<Mutex<()>>;
}

/// Holds the `link`/vod value from a `/result-async` invocation while the organizer
/// confirms an override via button click, since the vod URL can't be safely encoded
/// into the button's `custom_id` (which is parsed by splitting on `_`).
enum PendingAsyncVod {}

impl TypeMapKey for PendingAsyncVod {
    type Value = Arc<tokio::sync::Mutex<HashMap<u64, Option<String>>>>;
}

#[derive(Clone, Copy)]
pub(crate) struct CommandIds {
    pub(crate) ban: Option<CommandId>,
    delete_after: CommandId,
    draft: Option<CommandId>,
    pub(crate) first: Option<CommandId>,
    pub(crate) no: Option<CommandId>,
    pub(crate) pick: Option<CommandId>,
    post_status: CommandId,
    pronoun_roles: CommandId,
    racing_role: CommandId,
    reset_async: CommandId,
    reset_race: CommandId,
    restart_room: CommandId,
    pub(crate) schedule: CommandId,
    pub(crate) schedule_async: CommandId,
    pub(crate) result_async: CommandId,
    pub(crate) forfeit_async: CommandId,
    pub(crate) schedule_remove: CommandId,
    pub(crate) second: Option<CommandId>,
    pub(crate) skip: Option<CommandId>,
    status: CommandId,
    watch_roles: CommandId,
    pub(crate) yes: Option<CommandId>,
}

impl TypeMapKey for CommandIds {
    type Value = HashMap<GuildId, Option<CommandIds>>;
}

pub(crate) const MULTIWORLD_GUILD: GuildId = GuildId::new(826935332867276820);

#[cfg_attr(not(unix), allow(unused))] // only constructed in UNIX socket handler
#[derive(Clone, Copy, PartialEq, Eq, Sequence)]
pub(crate) enum Element {
    Light,
    Forest,
    Fire,
    Water,
    Shadow,
    Spirit,
}

impl Element {
    pub(crate) fn voice_channel(&self) -> ChannelId {
        match self {
            Self::Light => ChannelId::new(1096152882962768032),
            Self::Forest => ChannelId::new(1096153269933441064),
            Self::Fire => ChannelId::new(1096153203508260884),
            Self::Water => ChannelId::new(1096153240049025024),
            Self::Shadow => ChannelId::new(1242773533600387143),
            Self::Spirit => ChannelId::new(1242774260682985573),
        }
    }
}

impl TypeMapKey for Element {
    type Value = HashMap<UserId, Element>;
}

#[async_trait]
trait GenericInteraction {
    fn interaction_id(&self) -> InteractionId;
    fn description(&self) -> String;
    fn channel_id(&self) -> ChannelId;
    fn guild_id(&self) -> Option<GuildId>;
    fn user_id(&self) -> UserId;
    async fn create_followup(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponseFollowup,
    ) -> serenity::Result<Message>;
    async fn delete_response(&self, cache_http: impl CacheHttp) -> serenity::Result<()>;
    async fn create_response(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponse,
    ) -> serenity::Result<()>;
    async fn edit_response(
        &self,
        cache_http: impl CacheHttp,
        builder: EditInteractionResponse,
    ) -> serenity::Result<Message>;
}

#[async_trait]
impl GenericInteraction for CommandInteraction {
    fn interaction_id(&self) -> InteractionId {
        self.id
    }
    fn description(&self) -> String {
        format!("slash command /{}", self.data.name)
    }
    fn channel_id(&self) -> ChannelId {
        self.channel_id
    }
    fn guild_id(&self) -> Option<GuildId> {
        self.guild_id
    }
    fn user_id(&self) -> UserId {
        self.user.id
    }

    async fn create_followup(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponseFollowup,
    ) -> serenity::Result<Message> {
        self.create_followup(cache_http, builder).await
    }
    async fn delete_response(&self, cache_http: impl CacheHttp) -> serenity::Result<()> {
        self.delete_response(cache_http.http()).await
    }
    async fn create_response(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponse,
    ) -> serenity::Result<()> {
        self.create_response(cache_http, builder).await
    }
    async fn edit_response(
        &self,
        cache_http: impl CacheHttp,
        builder: EditInteractionResponse,
    ) -> serenity::Result<Message> {
        self.edit_response(cache_http, builder).await
    }
}

#[async_trait]
impl GenericInteraction for ComponentInteraction {
    fn interaction_id(&self) -> InteractionId {
        self.id
    }
    fn description(&self) -> String {
        format!("component {}", self.data.custom_id)
    }
    fn channel_id(&self) -> ChannelId {
        self.channel_id
    }
    fn guild_id(&self) -> Option<GuildId> {
        self.guild_id
    }
    fn user_id(&self) -> UserId {
        self.user.id
    }

    async fn create_followup(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponseFollowup,
    ) -> serenity::Result<Message> {
        self.create_followup(cache_http, builder).await
    }
    async fn delete_response(&self, cache_http: impl CacheHttp) -> serenity::Result<()> {
        self.delete_response(cache_http.http()).await
    }
    async fn create_response(
        &self,
        cache_http: impl CacheHttp,
        builder: CreateInteractionResponse,
    ) -> serenity::Result<()> {
        self.create_response(cache_http, builder).await
    }
    async fn edit_response(
        &self,
        cache_http: impl CacheHttp,
        builder: EditInteractionResponse,
    ) -> serenity::Result<Message> {
        self.edit_response(cache_http, builder).await
    }
}

// Acknowledge before any database/API work. Snowflake age includes delivery delays;
// elapsed time measures how long Discord takes to accept the acknowledgement.
async fn defer_interaction(
    ctx: impl CacheHttp + Copy,
    interaction: &impl GenericInteraction,
    update_message: bool,
) -> serenity::Result<()> {
    let id = interaction.interaction_id();
    let age_ms = interaction_age_ms(id, Utc::now().timestamp_millis());
    let started = Instant::now();
    let response = if update_message {
        CreateInteractionResponse::Acknowledge
    } else {
        CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new().ephemeral(true))
    };
    let result = interaction.create_response(ctx, response).await;
    let elapsed_ms = started.elapsed().as_millis();
    if result.is_err() || i128::from(age_ms) + elapsed_ms as i128 >= 2_000 {
        log::warn!(
            "Interaction acknowledgement: id={id}, {}, guild={:?}, age_at_ack_ms={age_ms}, ack_duration_ms={elapsed_ms}, succeeded={}",
            interaction.description(),
            interaction.guild_id(),
            result.is_ok(),
        );
    } else {
        log::debug!(
            "Interaction acknowledged: id={id}, {}, age_at_ack_ms={age_ms}, ack_duration_ms={elapsed_ms}",
            interaction.description(),
        );
    }
    result
}

fn interaction_age_ms(id: InteractionId, now_ms: i64) -> i64 {
    // Discord's snowflake epoch is 2015-01-01; retain millisecond precision.
    now_ms - ((id.get() >> 22) as i64 + 1_420_070_400_000)
}

// Complete the private defer before posting a public followup: Discord otherwise
// treats the first followup as the deferred reply and keeps it ephemeral.
async fn finish_deferred_public_response(
    ctx: impl CacheHttp + Copy,
    interaction: &impl GenericInteraction,
    public_content: String,
    private_content: Option<String>,
) -> serenity::Result<()> {
    interaction
        .edit_response(
            ctx,
            EditInteractionResponse::new()
                .content(private_content.as_deref().unwrap_or(&public_content)),
        )
        .await?;
    interaction
        .create_followup(
            ctx,
            CreateInteractionResponseFollowup::new()
                .ephemeral(false)
                .content(public_content),
        )
        .await?;
    if private_content.is_none() {
        interaction.delete_response(ctx).await?;
    }
    Ok(())
}

async fn schedule_event_start_error(
    transaction: &mut Transaction<'_, Postgres>,
    race: &Race,
    event: &event::Data<'_>,
    start: DateTime<Utc>,
) -> Result<Option<String>, event::DataError> {
    // Qualifiers and seeding races can take place before the main event.
    if race.is_custom() || race.is_qualifier || race.phase.as_deref() == Some("Seeding") {
        return Ok(None);
    }
    let Some(event_start) = event.start(transaction).await? else {
        return Ok(None);
    };
    if start >= event_start {
        return Ok(None);
    }
    Ok(Some(if let French = event.language {
        format!("Désolé, les races ne peuvent pas commencer avant le début officiel de l'événement (<t:{}:F>).", event_start.timestamp())
    } else {
        format!("Sorry, races cannot start before the official event start (<t:{}:F>).", event_start.timestamp())
    }))
}

fn unscheduled_games_after<'a>(
    current_game: i16,
    games: impl IntoIterator<Item = (Option<i16>, &'a RaceSchedule)>,
) -> Vec<i16> {
    games
        .into_iter()
        .filter_map(|(game, schedule)| match schedule {
            RaceSchedule::Unscheduled => game.filter(|&number| number > current_game),
            RaceSchedule::Live { .. } | RaceSchedule::Async { .. } => None,
        })
        .sorted_unstable()
        .dedup()
        .collect()
}

fn schedule_game_prompt(
    game: Option<i16>,
    schedule: &RaceSchedule,
    unscheduled_games: &[i16],
    start: DateTime<Utc>,
    note: Option<&str>,
) -> Option<(String, CreateActionRow)> {
    let game = game?;
    let mut prompt = MessageBuilder::default();
    if let Some(note) = note {
        prompt.push(note);
    }
    match schedule {
        RaceSchedule::Unscheduled => return None,
        RaceSchedule::Live {
            start: existing, ..
        } => {
            if unscheduled_games.is_empty() {
                return None;
            }
            prompt.push(format!("Game {game} is already scheduled for "));
            prompt.push_timestamp(
                *existing,
                serenity_utils::message::TimestampStyle::ShortDateTime,
            );
        }
        RaceSchedule::Async { .. } => {
            // Switching to live replaces all async starts, even if no other game is available.
            prompt.push(format!("Game {game} is scheduled as an async"));
        }
    }
    if unscheduled_games.is_empty() {
        prompt.push(". Reschedule it as a live race for ");
    } else {
        prompt.push(". Which game should be scheduled for ");
    }
    prompt.push_timestamp(
        start,
        serenity_utils::message::TimestampStyle::ShortDateTime,
    );
    prompt.push("?");

    let button =
        |number| CreateButton::new(format!("schedule_game_{number}_{}", start.timestamp()));
    let mut buttons = vec![
        button(game)
            .label(format!("Reschedule Game {game}"))
            .style(ButtonStyle::Secondary),
    ];
    // Discord allows five buttons per row, including the reschedule button.
    for &number in unscheduled_games.iter().take(4) {
        buttons.push(
            button(number)
                .label(format!("Schedule Game {number}"))
                .style(ButtonStyle::Primary),
        );
    }
    Some((prompt.build(), CreateActionRow::Buttons(buttons)))
}

async fn apply_live_schedule(
    ctx: &DiscordCtx,
    interaction: &impl GenericInteraction,
    mut transaction: Transaction<'_, Postgres>,
    mut race: Race,
    event: event::Data<'static>,
    was_scheduled: bool,
    start: DateTime<Utc>,
    nl_note: Option<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Recheck here so game-selection buttons use the current event start too.
    if let Some(error) = schedule_event_start_error(&mut transaction, &race, &event, start).await? {
        interaction.edit_response(ctx, EditInteractionResponse::new()
            .content(error)
            .components(vec![])
        ).await?;
        transaction.rollback().await?;
        return Ok(());
    }
    if let Some(error) = race.live_schedule_order_error(&mut transaction, start).await? {
        interaction.edit_response(ctx, EditInteractionResponse::new()
            .content(error)
            .components(vec![])
        ).await?;
        transaction.rollback().await?;
        return Ok(());
    }
    race.schedule.set_live_start(start);
    race.schedule_updated_at = Some(Utc::now());
    race.save(&mut transaction).await?;
    // Create or update Discord scheduled event
    let (http_client, correction_hint) = {
        let data = ctx.data.read().await;
        let command_ids_opt = interaction.guild_id().and_then(|guild_id| {
            data.get::<CommandIds>()
                .and_then(|ids| ids.get(&guild_id).copied())
                .flatten()
        });
        let hint = if let Some(ids) = command_ids_opt {
            if let French = event.language {
                format!(
                    "\nPour corriger une erreur, utilisez </schedule:{}> pour replanifier ou </schedule-remove:{}> pour annuler.",
                    ids.schedule, ids.schedule_remove
                )
            } else {
                format!(
                    "\nIf this was a mistake, use </schedule:{}> to reschedule or </schedule-remove:{}> to unschedule.",
                    ids.schedule, ids.schedule_remove
                )
            }
        } else {
            String::new()
        };
        (
            data.get::<HttpClient>()
                .expect("HTTP client missing from Discord context")
                .clone(),
            hint,
        )
    };
    match crate::discord_scheduled_events::create_discord_scheduled_event(
        ctx,
        &mut transaction,
        &mut race,
        &event,
        &http_client,
    )
    .await
    {
        Ok(()) => {
            race.save(&mut transaction).await?; // Save updated discord_scheduled_event_id
        }
        Err(e) => {
            eprintln!(
                "Failed to create Discord scheduled event for race {}: {}",
                race.id, e
            );
        }
    }
    let mut cal_event = cal::Event {
        kind: cal::EventKind::Normal,
        race,
    };
    let room_open_lead_time = cal_event.room_open_lead_time(&mut transaction, &event).await?;
    if start - Utc::now() <= room_open_lead_time {
        // Commit transaction BEFORE creating room so race handler can find it in database
        transaction.commit().await?;

        let (
            http_client,
            new_room_lock,
            racetime_host,
            racetime_config,
            clean_shutdown,
            extra_room_senders,
        ) = {
            let data = ctx.data.read().await;
            (
                data.get::<HttpClient>()
                    .expect("HTTP client missing from Discord context")
                    .clone(),
                data.get::<NewRoomLock>()
                    .expect("new room lock missing from Discord context")
                    .clone(),
                data.get::<RacetimeHost>()
                    .expect("racetime.gg host missing from Discord context")
                    .clone(),
                data.get::<ConfigRaceTime>()
                    .expect("racetime.gg config missing from Discord context")
                    .clone(),
                data.get::<CleanShutdown>()
                    .expect("clean shutdown state missing from Discord context")
                    .clone(),
                data.get::<GlobalState>()
                    .expect("global state missing from Discord context")
                    .extra_room_senders
                    .clone(),
            )
        };

        // Start a new transaction for room creation
        let mut transaction = ctx
            .data
            .read()
            .await
            .get::<DbPool>()
            .expect("database connection pool missing from Discord context")
            .begin()
            .await?;
        lock!(new_room_lock = new_room_lock; {
            if let Some((_, msg, _notification_channel)) = racetime_bot::create_room(&mut transaction, ctx, &racetime_host, &racetime_config.client_id, &racetime_config.client_secret, &http_client, clean_shutdown, &extra_room_senders, &cal_event, &event).await? {
                if let Some(channel) = event.discord_race_room_channel {
                    if let Err(e) = channel.say(ctx, &msg).await {
                        eprintln!("Failed to post race message to Discord race room channel: {}", e);
                    }
                }
                interaction.edit_response(ctx, EditInteractionResponse::new()
                    .content(msg)
                ).await?;
            } else {
                let mut response_content = MessageBuilder::default();
                if let Some(ref note) = nl_note {
                    response_content.push(note);
                }
                response_content.push(if let Some(game) = cal_event.race.game { format!("Game {game}") } else { format!("This race") });
                response_content.push(if was_scheduled { " has been rescheduled for " } else { " is now scheduled for " });
                response_content.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                let response_content = response_content
                    .push(". The race room will be opened momentarily.")
                    .push(&correction_hint)
                    .build();
                interaction.edit_response(ctx, EditInteractionResponse::new()
                    .content(response_content)
                ).await?;
            }
            transaction.commit().await?;
        });

        // Fire notification if was rescheduled OR if unscheduled race with surviving signups is now being scheduled
        let fire_notifications_short = was_scheduled || {
            let pool = {
                let data = ctx.data.read().await;
                data.get::<DbPool>()
                    .expect("database connection pool missing from Discord context")
                    .clone()
            };
            let mut tx = pool.begin().await?;
            event::roles::Signup::for_race(&mut tx, cal_event.race.id)
                .await
                .map(|s| {
                    s.iter().any(|s| {
                        matches!(
                            s.status,
                            event::roles::VolunteerSignupStatus::Pending
                                | event::roles::VolunteerSignupStatus::Confirmed
                        )
                    })
                })
                .unwrap_or(false)
        };
        if fire_notifications_short {
            let pool = {
                let data = ctx.data.read().await;
                data.get::<DbPool>()
                    .expect("database connection pool missing from Discord context")
                    .clone()
            };
            let _ =
                volunteer_requests::update_volunteer_post_for_race(&pool, ctx, cal_event.race.id)
                    .await;

            // Send reschedule notification DMs to volunteers
            let mut transaction = pool.begin().await?;
            let signups =
                event::roles::Signup::for_race(&mut transaction, cal_event.race.id).await?;
            let affected_signups: Vec<_> = signups
                .iter()
                .filter(|s| {
                    matches!(
                        s.status,
                        event::roles::VolunteerSignupStatus::Pending
                            | event::roles::VolunteerSignupStatus::Confirmed
                    )
                })
                .collect();

            // Build race description
            let race_description = cal_event
                .race
                .notification_description(&mut transaction)
                .await?;

            // Send DM to each affected volunteer
            for signup in affected_signups {
                if let Ok(Some(user)) = User::from_id(&mut *transaction, signup.user_id).await {
                    if let Some(discord) = user.discord {
                        let discord_user_id = UserId::new(discord.id.get());

                        let mut msg = MessageBuilder::default();
                        msg.push("**Race Rescheduled**\n\n");
                        msg.push("The race ");
                        msg.push_mono(&race_description);
                        msg.push(" in ");
                        msg.push(&event.display_name);
                        msg.push(" has been rescheduled.\n\n");
                        msg.push("**New time (in your timezone):** ");
                        msg.push_timestamp(
                            start,
                            serenity_utils::message::TimestampStyle::LongDateTime,
                        );
                        msg.push(" (");
                        msg.push_timestamp(
                            start,
                            serenity_utils::message::TimestampStyle::Relative,
                        );
                        msg.push(")\n\n");
                        msg.push("If you're no longer available, you can withdraw your signup using the button below or on the website: <");
                        msg.push(&format!(
                            "{}/event/{}/{}/races/{}/signups",
                            base_uri(),
                            cal_event.race.series.slug(),
                            cal_event.race.event,
                            u64::from(cal_event.race.id)
                        ));
                        msg.push(">");

                        // Create withdraw button
                        let button = CreateButton::new(format!(
                            "volunteer_withdraw_{}",
                            u64::from(signup.id)
                        ))
                        .label("Withdraw Signup")
                        .style(ButtonStyle::Danger);
                        let row = CreateActionRow::Buttons(vec![button]);

                        // Send DM
                        if let Ok(dm_channel) = discord_user_id.create_dm_channel(ctx).await {
                            if let Err(e) = dm_channel
                                .send_message(
                                    ctx,
                                    CreateMessage::new()
                                        .content(msg.build())
                                        .components(vec![row]),
                                )
                                .await
                            {
                                eprintln!(
                                    "Failed to send reschedule notification DM to user {}: {}",
                                    signup.user_id, e
                                );
                            }
                        }
                    }
                }
            }

            transaction.commit().await?;
        }
    } else {
        // Create Discord scheduled event for races scheduled before their room-opening window
        let http_client = {
            let data = ctx.data.read().await;
            data.get::<HttpClient>()
                .expect("HTTP client missing from Discord context")
                .clone()
        };
        match crate::discord_scheduled_events::create_discord_scheduled_event(
            ctx,
            &mut transaction,
            &mut cal_event.race,
            &event,
            &http_client,
        )
        .await
        {
            Ok(()) => {
                cal_event.race.save(&mut transaction).await?;
            }
            Err(e) => {
                eprintln!(
                    "Failed to create Discord scheduled event for race {}: {}",
                    cal_event.race.id, e
                );
            }
        }
        let overlapping_maintenance_windows = if let RaceHandleMode::RaceTime = cal_event
            .should_create_room(&mut transaction, &event)
            .await?
        {
            sqlx::query_as!(Range::<DateTime<Utc>>, r#"SELECT start, end_time AS "end" FROM racetime_maintenance WHERE start < $1 AND end_time > $2"#, start + event.series.default_race_duration(), start - room_open_lead_time).fetch_all(&mut *transaction).await?
        } else {
            Vec::default()
        };
        transaction.commit().await?;

        // Fire notification if was rescheduled OR if unscheduled race with surviving signups is now being scheduled
        let fire_notifications_long = was_scheduled || {
            let pool = {
                let data = ctx.data.read().await;
                data.get::<DbPool>()
                    .expect("database connection pool missing from Discord context")
                    .clone()
            };
            let mut tx = pool.begin().await?;
            event::roles::Signup::for_race(&mut tx, cal_event.race.id)
                .await
                .map(|s| {
                    s.iter().any(|s| {
                        matches!(
                            s.status,
                            event::roles::VolunteerSignupStatus::Pending
                                | event::roles::VolunteerSignupStatus::Confirmed
                        )
                    })
                })
                .unwrap_or(false)
        };
        if fire_notifications_long {
            let pool = {
                let data = ctx.data.read().await;
                data.get::<DbPool>()
                    .expect("database connection pool missing from Discord context")
                    .clone()
            };
            let _ =
                volunteer_requests::update_volunteer_post_for_race(&pool, ctx, cal_event.race.id)
                    .await;

            // Send reschedule notification DMs to volunteers
            let mut transaction = pool.begin().await?;
            let signups =
                event::roles::Signup::for_race(&mut transaction, cal_event.race.id).await?;
            let affected_signups: Vec<_> = signups
                .iter()
                .filter(|s| {
                    matches!(
                        s.status,
                        event::roles::VolunteerSignupStatus::Pending
                            | event::roles::VolunteerSignupStatus::Confirmed
                    )
                })
                .collect();

            // Build race description
            let race_description = cal_event
                .race
                .notification_description(&mut transaction)
                .await?;

            // Send DM to each affected volunteer
            for signup in affected_signups {
                if let Ok(Some(user)) = User::from_id(&mut *transaction, signup.user_id).await {
                    if let Some(discord) = user.discord {
                        let discord_user_id = UserId::new(discord.id.get());

                        let mut msg = MessageBuilder::default();
                        msg.push("**Race Rescheduled**\n\n");
                        msg.push("The race ");
                        msg.push_mono(&race_description);
                        msg.push(" in ");
                        msg.push(&event.display_name);
                        msg.push(" has been rescheduled.\n\n");
                        msg.push("**New time (in your timezone):** ");
                        msg.push_timestamp(
                            start,
                            serenity_utils::message::TimestampStyle::LongDateTime,
                        );
                        msg.push(" (");
                        msg.push_timestamp(
                            start,
                            serenity_utils::message::TimestampStyle::Relative,
                        );
                        msg.push(")\n\n");
                        msg.push("If you're no longer available, you can withdraw your signup using the button below or on the website: <");
                        msg.push(&format!(
                            "{}/event/{}/{}/races/{}/signups",
                            base_uri(),
                            cal_event.race.series.slug(),
                            cal_event.race.event,
                            u64::from(cal_event.race.id)
                        ));
                        msg.push(">");

                        // Create withdraw button
                        let button = CreateButton::new(format!(
                            "volunteer_withdraw_{}",
                            u64::from(signup.id)
                        ))
                        .label("Withdraw Signup")
                        .style(ButtonStyle::Danger);
                        let row = CreateActionRow::Buttons(vec![button]);

                        // Send DM
                        if let Ok(dm_channel) = discord_user_id.create_dm_channel(ctx).await {
                            if let Err(e) = dm_channel
                                .send_message(
                                    ctx,
                                    CreateMessage::new()
                                        .content(msg.build())
                                        .components(vec![row]),
                                )
                                .await
                            {
                                eprintln!(
                                    "Failed to send reschedule notification DM to user {}: {}",
                                    signup.user_id, e
                                );
                            }
                        }
                    }
                }
            }

            transaction.commit().await?;
        }

        let response_content = if_chain! {
            if let French = event.language;
            if cal_event.race.game.is_none();
            if overlapping_maintenance_windows.is_empty();
            then {
                MessageBuilder::default()
                    .push("Votre race a été planifiée pour le ")
                    .push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime)
                    .push('.')
                    .build()
            } else {
                let mut response_content = MessageBuilder::default();
                response_content.push(if let Some(game) = cal_event.race.game { format!("Game {game}") } else { format!("This race") });
                response_content.push(if was_scheduled { " has been rescheduled for " } else { " is now scheduled for " });
                response_content.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                response_content.push('.');
                for window in overlapping_maintenance_windows {
                    response_content.push_line("");
                    response_content.push_bold("Warning:");
                    response_content.push(" this race may overlap with racetime.gg maintenance planned for ");
                    response_content.push_timestamp(window.start, serenity_utils::message::TimestampStyle::ShortDateTime);
                    response_content.push(" until ");
                    response_content.push_timestamp(window.end, serenity_utils::message::TimestampStyle::ShortDateTime);
                    response_content.push('.');
                }
                response_content.build()
            }
        };
        let response_content = if let Some(ref note) = nl_note {
            format!("{}{}", note, response_content)
        } else {
            response_content
        };
        let response_content = format!("{}{}", response_content, correction_hint);
        interaction
            .edit_response(
                ctx,
                EditInteractionResponse::new().content(response_content),
            )
            .await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchedulingRaceFilter {
    Upcoming,
    UnplayedAsyncPart,
}

fn async_part_for_team(race: &Race, team: &Team) -> Option<u8> {
    race.teams()
        .position(|race_team| race_team == team)
        .and_then(|index| u8::try_from(index + 1).ok())
}

async fn async_part_has_been_played(
    transaction: &mut Transaction<'_, Postgres>,
    race: &Race,
    async_part: u8,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
            SELECT 1 FROM async_times
            WHERE race_id = $1
            AND async_part = $2
            AND (start_time IS NOT NULL OR player_finished_at IS NOT NULL)
        ) AS "played!""#,
        race.id as _,
        async_part as i32,
    )
    .fetch_one(&mut **transaction)
    .await
}

fn canceled_async_thread_name(name: &str) -> String {
    const SUFFIX: &str = " (canceled)";
    const DISCORD_NAME_LIMIT: usize = 100;
    if name.ends_with(SUFFIX) {
        return name.to_owned();
    }
    let mut canceled_name = name
        .chars()
        .take(DISCORD_NAME_LIMIT - SUFFIX.chars().count())
        .collect::<String>();
    canceled_name.push_str(SUFFIX);
    canceled_name
}

async fn reset_async_command(
    ctx: &DiscordCtx,
    interaction: &CommandInteraction,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut participant = None;
    let mut game = None;
    for option in &interaction.data.options {
        match (&*option.name, &option.value) {
            ("participant", CommandDataOptionValue::User(user_id)) => participant = Some(*user_id),
            ("game", CommandDataOptionValue::Integer(value)) => {
                game = Some(i16::try_from(*value).expect("game number out of range"))
            }
            (name, _) => panic!("unexpected option for /reset-async: {name}"),
        }
    }
    let participant = participant.expect("required participant missing from /reset-async");

    let (mut transaction, http_client) = {
        let data = ctx.data.read().await;
        (
            data.get::<DbPool>()
                .expect("database connection pool missing from Discord context")
                .begin()
                .await?,
            data.get::<HttpClient>()
                .expect("HTTP client missing from Discord context")
                .clone(),
        )
    };
    let races = Race::for_scheduling_channel(
        &mut transaction,
        &http_client,
        interaction.channel_id(),
        game,
        true,
    )
    .await?;
    let race = match races.into_iter().at_most_one() {
        Ok(Some(race)) => race,
        Ok(None) => {
            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                .ephemeral(true)
                .content(if game.is_some() {
                    "Sorry, there is no race with that game number in this scheduling thread."
                } else {
                    "Sorry, this is not a race scheduling thread."
                })
            )).await?;
            transaction.rollback().await?;
            return Ok(());
        }
        Err(_) => {
            interaction
                .create_response(
                    ctx,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .content(
                                "This thread has multiple games. Please specify the game number.",
                            ),
                    ),
                )
                .await?;
            transaction.rollback().await?;
            return Ok(());
        }
    };
    let event = race.event(&mut transaction).await?;
    let is_organizer = event
        .organizers(&mut transaction)
        .await?
        .into_iter()
        .any(|organizer| {
            organizer
                .discord
                .is_some_and(|discord| discord.id == interaction.user.id)
        });
    if !is_organizer {
        interaction
            .create_response(
                ctx,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content("Sorry, only event organizers can use this command."),
                ),
            )
            .await?;
        transaction.rollback().await?;
        return Ok(());
    }
    if !matches!(race.schedule, RaceSchedule::Async { .. }) {
        interaction
            .create_response(
                ctx,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content(
                            "The selected game does not currently have an async part to reset.",
                        ),
                ),
            )
            .await?;
        transaction.rollback().await?;
        return Ok(());
    }

    let mut target_part = None;
    for (index, team) in race.teams().enumerate() {
        if team
            .members(&mut transaction)
            .await?
            .into_iter()
            .any(|member| {
                member
                    .discord
                    .is_some_and(|discord| discord.id == participant)
            })
        {
            target_part = u8::try_from(index + 1).ok();
            break;
        }
    }
    let Some(async_part) = target_part else {
        interaction
            .create_response(
                ctx,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content("That user is not a participant in the selected game."),
                ),
            )
            .await?;
        transaction.rollback().await?;
        return Ok(());
    };

    let (thread_id, scheduled, seed_released, ready): (Option<i64>, bool, bool, bool) = match async_part {
        1 => sqlx::query_as("SELECT async_thread1, async_start1 IS NOT NULL, async_seed1, async_ready1 FROM races WHERE id = $1 FOR UPDATE"),
        2 => sqlx::query_as("SELECT async_thread2, async_start2 IS NOT NULL, async_seed2, async_ready2 FROM races WHERE id = $1 FOR UPDATE"),
        3 => sqlx::query_as("SELECT async_thread3, async_start3 IS NOT NULL, async_seed3, async_ready3 FROM races WHERE id = $1 FOR UPDATE"),
        _ => unreachable!("race has more than three async parts"),
    }
        .bind(i64::from(race.id))
        .fetch_one(&mut *transaction)
        .await?;
    let played = async_part_has_been_played(&mut transaction, &race, async_part).await?;
    if seed_released || ready || played {
        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
            .ephemeral(true)
            .content("That async part cannot be reset because preparation or play has already begun.")
        )).await?;
        transaction.rollback().await?;
        return Ok(());
    }
    if !scheduled && thread_id.is_none() {
        interaction
            .create_response(
                ctx,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content("That participant's async part is already unscheduled."),
                ),
            )
            .await?;
        transaction.rollback().await?;
        return Ok(());
    }

    let update = match async_part {
        1 => {
            "UPDATE races SET async_start1 = NULL, async_end1 = NULL, async_room1 = NULL, async_thread1 = NULL, async_seed1 = FALSE, async_ready1 = FALSE, async_notified_1 = FALSE, schedule_updated_at = NOW() WHERE id = $1"
        }
        2 => {
            "UPDATE races SET async_start2 = NULL, async_end2 = NULL, async_room2 = NULL, async_thread2 = NULL, async_seed2 = FALSE, async_ready2 = FALSE, async_notified_2 = FALSE, schedule_updated_at = NOW() WHERE id = $1"
        }
        3 => {
            "UPDATE races SET async_start3 = NULL, async_end3 = NULL, async_room3 = NULL, async_thread3 = NULL, async_seed3 = FALSE, async_ready3 = FALSE, async_notified_3 = FALSE, schedule_updated_at = NOW() WHERE id = $1"
        }
        _ => unreachable!("race has more than three async parts"),
    };
    sqlx::query(update)
        .bind(i64::from(race.id))
        .execute(&mut *transaction)
        .await?;
    sqlx::query("DELETE FROM async_times WHERE race_id = $1 AND async_part = $2")
        .bind(i64::from(race.id))
        .bind(i32::from(async_part))
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;

    interaction
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .ephemeral(false)
                    .content(format!(
                        "<@{}>'s async part{} has been reset and can now be scheduled again.",
                        participant.get(),
                        race.game
                            .map_or(String::new(), |game| format!(" for Game {game}"))
                    )),
            ),
        )
        .await?;
    if let Some(thread_id) = thread_id {
        let thread = ChannelId::new(thread_id as u64);
        if let Ok(Channel::Guild(channel)) = thread.to_channel(ctx).await {
            let _ = thread
                .edit_thread(
                    ctx,
                    EditThread::new().name(canceled_async_thread_name(&channel.name)),
                )
                .await;
        }
        let _ = thread.say(ctx,
            "This async part was reset by an organizer. The buttons in this thread are no longer valid; use the match scheduling thread to choose a new time."
        ).await;
    }
    Ok(())
}

//TODO refactor (MH admins should have permissions, room already being open should not remove permissions but only remove the team from return)
async fn check_scheduling_thread_permissions<'a>(
    ctx: &'a DiscordCtx,
    interaction: &impl GenericInteraction,
    game: Option<i16>,
    allow_rooms_for_other_teams: bool,
    alternative_instructions: Option<&str>,
    already_deferred: bool,
    skip_room_check: bool,
    race_filter: SchedulingRaceFilter,
) -> Result<
    Option<(Transaction<'a, Postgres>, Race, Option<Team>, Vec<i16>)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let (mut transaction, http_client) = {
        let data = ctx.data.read().await;
        (
            data.get::<DbPool>()
                .expect("database connection pool missing from Discord context")
                .begin()
                .await?,
            data.get::<HttpClient>()
                .expect("HTTP client missing from Discord context")
                .clone(),
        )
    };
    let mut applicable_races = Race::for_scheduling_channel(
        &mut transaction,
        &http_client,
        interaction.channel_id(),
        game,
        false,
    )
    .await?;
    let mut filtered_out_played_async = false;
    if race_filter == SchedulingRaceFilter::UnplayedAsyncPart && game.is_none() {
        let mut unplayed_races = Vec::with_capacity(applicable_races.len());
        for race in applicable_races {
            let mut async_part = None;
            for (index, team) in race.teams().enumerate() {
                if team
                    .members(&mut transaction)
                    .await?
                    .into_iter()
                    .any(|member| {
                        member
                            .discord
                            .is_some_and(|discord| discord.id == interaction.user_id())
                    })
                {
                    async_part = u8::try_from(index + 1).ok();
                    break;
                }
            }
            if let Some(async_part) = async_part {
                if async_part_has_been_played(&mut transaction, &race, async_part).await? {
                    filtered_out_played_async = true;
                    continue;
                }
            }
            unplayed_races.push(race);
        }
        applicable_races = unplayed_races;
    }
    let mut unscheduled_games = Vec::new();
    if let Some(Some(min_game)) = applicable_races.iter().map(|race| race.game).min() {
        // None < Some(_) so this code only runs if all applicable races are best-of-N
        // Keep the other choices for /schedule before narrowing the list to the next game.
        unscheduled_games = unscheduled_games_after(
            min_game,
            applicable_races.iter().map(|race| (race.game, &race.schedule)),
        );
        applicable_races.retain(|race| race.game == Some(min_game));
    }
    Ok(match applicable_races.into_iter().at_most_one() {
        Ok(None) => {
            let command_ids = ctx
                .data
                .read()
                .await
                .get::<CommandIds>()
                .and_then(|command_ids| command_ids.get(&interaction.guild_id()?))
                .expect("interaction called from outside registered guild")
                .expect("interaction called from guild with conflicting draft kinds");
            let mut content = MessageBuilder::default();
            if filtered_out_played_async {
                content.push(
                    "Sorry, you don't have any remaining unplayed async games in this thread.",
                );
                if already_deferred {
                    interaction
                        .edit_response(ctx, EditInteractionResponse::new().content(content.build()))
                        .await?;
                } else {
                    interaction
                        .create_response(
                            ctx,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .ephemeral(true)
                                    .content(content.build()),
                            ),
                        )
                        .await?;
                }
                transaction.rollback().await?;
                return Ok(None);
            }
            match (
                Race::for_scheduling_channel(
                    &mut transaction,
                    &http_client,
                    interaction.channel_id(),
                    game,
                    true,
                )
                .await?
                .is_empty(),
                game.is_some(),
            ) {
                (false, false) => {
                    content.push("Sorry, this thread is not associated with any upcoming races. ");
                    if let Some(alternative_instructions) = alternative_instructions {
                        content.push(alternative_instructions);
                        content.push(", or tournament organizers can use ");
                    } else {
                        content.push("Tournament organizers can use ");
                    }
                    content.mention_command(command_ids.reset_race, "reset-race");
                    content.push(" if necessary.");
                }
                (false, true) => {
                    content.push("Sorry, there don't seem to be any upcoming races with that game number associated with this thread. ");
                    if let Some(alternative_instructions) = alternative_instructions {
                        content.push(alternative_instructions);
                        content.push(", or tournament organizers can use ");
                    } else {
                        content.push("Tournament organizers can use ");
                    }
                    content.mention_command(command_ids.reset_race, "reset-race");
                    content.push(" if necessary.");
                }
                (true, false) => {
                    content.push("Sorry, this thread is not associated with any upcoming races. Please contact a tournament organizer to fix this.");
                }
                (true, true) => {
                    content.push("Sorry, there don't seem to be any upcoming races with that game number associated with this thread. If this seems wrong, please contact a tournament organizer to fix this.");
                }
            }
            if already_deferred {
                interaction
                    .edit_response(ctx, EditInteractionResponse::new().content(content.build()))
                    .await?;
            } else {
                interaction
                    .create_response(
                        ctx,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content(content.build()),
                        ),
                    )
                    .await?;
            }
            transaction.rollback().await?;
            None
        }
        Ok(Some(race)) => {
            let mut team = None;
            for iter_team in race.teams() {
                if iter_team
                    .members(&mut transaction)
                    .await?
                    .into_iter()
                    .any(|member| {
                        member
                            .discord
                            .is_some_and(|discord| discord.id == interaction.user_id())
                    })
                {
                    team = Some(iter_team.clone());
                    break;
                }
            }
            if let Some(ref team) = team {
                let blocked = if allow_rooms_for_other_teams {
                    race.has_room_for(team)
                } else {
                    race.has_any_room()
                };
                if blocked && !skip_room_check {
                    if already_deferred {
                        interaction.edit_response(ctx, EditInteractionResponse::new()
                            .content("Sorry, this command can't be used since a race room is already open. Please contact a tournament organizer if necessary.")
                        ).await?;
                    } else {
                        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .content("Sorry, this command can't be used since a race room is already open. Please contact a tournament organizer if necessary.")
                        )).await?;
                    }
                    transaction.rollback().await?;
                    return Ok(None);
                }
            }
            Some((transaction, race, team, unscheduled_games))
        }
        Err(_) => {
            if already_deferred {
                interaction.edit_response(ctx, EditInteractionResponse::new()
                    .content("Sorry, this thread is associated with multiple upcoming races. Please contact a tournament organizer to fix this.")
                ).await?;
            } else {
                interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                    .ephemeral(true)
                    .content("Sorry, this thread is associated with multiple upcoming races. Please contact a tournament organizer to fix this.")
                )).await?;
            }
            transaction.rollback().await?;
            None
        }
    })
}

async fn draft_response(
    ctx: &DiscordCtx,
    interaction: &impl GenericInteraction,
    content: impl Into<String>,
    already_deferred: bool,
) -> serenity::Result<()> {
    if already_deferred {
        interaction
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(content)
                    .components(vec![]),
            )
            .await?;
    } else {
        interaction
            .create_response(
                ctx,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content(content),
                ),
            )
            .await?;
    }
    Ok(())
}

async fn check_draft_permissions<'a>(
    ctx: &'a DiscordCtx,
    interaction: &impl GenericInteraction,
    already_deferred: bool,
) -> Result<
    Option<(
        event::Data<'static>,
        Race,
        draft::Kind,
        draft::MessageContext<'a>,
    )>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(
        ctx,
        interaction,
        None,
        false,
        Some("You can continue the draft in the race room"),
        already_deferred,
        true,
        SchedulingRaceFilter::Upcoming,
    )
    .await?
    else {
        return Ok(None);
    };
    let guild_id = interaction
        .guild_id()
        .expect("Received interaction from outside of a guild");
    let event = race.event(&mut transaction).await?;
    Ok(if let Some(team) = team {
        if let Some(draft_kind) = event.draft_kind() {
            if let Some(ref draft) = race.draft {
                if draft
                    .is_active_team(&draft_kind, race.game, team.id)
                    .await?
                {
                    let msg_ctx = draft::MessageContext::Discord {
                        command_ids: ctx
                            .data
                            .read()
                            .await
                            .get::<CommandIds>()
                            .and_then(|command_ids| command_ids.get(&guild_id))
                            .expect("draft action called from outside registered guild")
                            .expect("interaction called from guild with conflicting draft kinds"),
                        teams: race.teams().cloned().collect(),
                        transaction,
                        guild_id,
                        team,
                    };
                    Some((event, race, draft_kind, msg_ctx))
                } else {
                    let response_content = if let French = event.language {
                        format!("Désolé, mais ce n'est pas votre tour.")
                    } else {
                        format!(
                            "Sorry, it's not {} turn in the settings draft.",
                            if let TeamConfig::Solo = event.team_config {
                                "your"
                            } else {
                                "your team's"
                            }
                        )
                    };
                    draft_response(ctx, interaction, response_content, already_deferred).await?;
                    transaction.rollback().await?;
                    None
                }
            } else {
                draft_response(ctx, interaction, "Sorry, this race's settings draft has not been initialized. Please contact a tournament organizer to fix this.", already_deferred).await?;
                transaction.rollback().await?;
                None
            }
        } else {
            draft_response(
                ctx,
                interaction,
                "Sorry, there is no settings draft for this event.",
                already_deferred,
            )
            .await?;
            transaction.rollback().await?;
            None
        }
    } else {
        let response_content = if let French = event.language {
            "Désolé, seuls les participants de la race peuvent utiliser cette commande."
        } else {
            "Sorry, only participants in this race can use this command."
        };
        draft_response(ctx, interaction, response_content, already_deferred).await?;
        transaction.rollback().await?;
        None
    })
}

async fn send_draft_settings_page(
    ctx: &DiscordCtx,
    interaction: &impl GenericInteraction,
    action: &str,
    page: usize,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    defer_interaction(ctx, interaction, false).await?;
    let Some((event, mut race, draft_kind, mut msg_ctx)) =
        check_draft_permissions(ctx, interaction, true).await?
    else {
        return Ok(());
    };
    match race
        .draft
        .as_ref()
        .unwrap()
        .next_step(&draft_kind, race.game, &mut msg_ctx)
        .await?
        .kind
    {
        draft::StepKind::GoFirst
        | draft::StepKind::BooleanChoice { .. }
        | draft::StepKind::Done(_)
        | draft::StepKind::DoneRsl { .. } => match race
            .draft
            .as_mut()
            .unwrap()
            .apply(
                &draft_kind,
                race.game,
                &mut msg_ctx,
                draft::Action::Pick {
                    setting: format!("@placeholder"),
                    value: format!("@placeholder"),
                },
            )
            .await?
        {
            Ok(_) => unreachable!(),
            Err(error_msg) => {
                draft_response(ctx, interaction, error_msg, true).await?;
                msg_ctx.into_transaction().rollback().await?;
                return Ok(());
            }
        },
        draft::StepKind::Ban {
            available_settings,
            rsl,
            ..
        } => {
            let response_content = if_chain! {
                if let French = event.language;
                if let Some(action) = match action {
                    "ban" => Some("ban"),
                    "draft" => Some("pick"),
                    _ => None,
                };
                then {
                    format!("Sélectionnez le setting à {action} :")
                } else {
                    format!("Select the setting to {}:", if rsl { "block" } else { action })
                }
            };
            let mut response_msg = EditInteractionResponse::new().content(response_content);
            if available_settings.num_settings() <= BUTTONS_PER_PAGE {
                for draft::BanSetting { name, display, .. } in available_settings.all() {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_setting_{name}")).label(display),
                    );
                }
            } else {
                if let Some((page_name, _)) = page
                    .checked_sub(1)
                    .and_then(|prev_page| available_settings.page(prev_page))
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_page_{}", page - 1))
                            .label(page_name)
                            .style(ButtonStyle::Secondary),
                    );
                }
                for draft::BanSetting { name, display, .. } in
                    available_settings.page(page).unwrap().1
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_setting_{name}"))
                            .label(display.to_string()),
                    );
                }
                if let Some((page_name, _)) = page
                    .checked_add(1)
                    .and_then(|next_page| available_settings.page(next_page))
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_page_{}", page + 1))
                            .label(page_name)
                            .style(ButtonStyle::Secondary),
                    );
                }
            }
            interaction.edit_response(ctx, response_msg).await?;
        }
        draft::StepKind::Pick {
            available_choices,
            rsl,
            ..
        } => {
            let response_content = if_chain! {
                if let French = event.language;
                if let Some(action) = match action {
                    "ban" => Some("ban"),
                    "draft" => Some("pick"),
                    _ => None,
                };
                then {
                    format!("Sélectionnez le setting à {action} :")
                } else {
                    format!("Select the setting to {}:", if rsl { "ban" } else { action })
                }
            };
            let mut response_msg = EditInteractionResponse::new().content(response_content);
            if available_choices.num_settings() <= BUTTONS_PER_PAGE {
                for draft::DraftSetting { name, display, .. } in available_choices.all() {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_setting_{name}")).label(display),
                    );
                }
            } else {
                if let Some((page_name, _)) = page
                    .checked_sub(1)
                    .and_then(|prev_page| available_choices.page(prev_page))
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_page_{}", page - 1))
                            .label(page_name)
                            .style(ButtonStyle::Secondary),
                    );
                }
                for draft::DraftSetting { name, display, .. } in
                    available_choices.page(page).unwrap().1
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_setting_{name}")).label(*display),
                    );
                }
                if let Some((page_name, _)) = page
                    .checked_add(1)
                    .and_then(|next_page| available_choices.page(next_page))
                {
                    response_msg = response_msg.button(
                        CreateButton::new(format!("{action}_page_{}", page + 1))
                            .label(page_name)
                            .style(ButtonStyle::Secondary),
                    );
                }
            }
            interaction.edit_response(ctx, response_msg).await?;
        }
        draft::StepKind::PickPreset {
            available_presets,
            game,
            can_defer,
            ..
        } => {
            let response_content = format!("Select the preset for Game {}:", game);
            let mut response_msg = EditInteractionResponse::new().content(response_content);
            for preset_opt in &available_presets {
                response_msg = response_msg.button(
                    CreateButton::new(format!("preset_pick_{}", preset_opt.preset))
                        .label(&preset_opt.display_name),
                );
            }
            if can_defer {
                response_msg = response_msg.button(
                    CreateButton::new("draft_defer")
                        .label("DEFER")
                        .style(ButtonStyle::Secondary),
                );
            }
            interaction.edit_response(ctx, response_msg).await?;
        }
    }
    msg_ctx.into_transaction().commit().await?;
    Ok(())
}

async fn post_button_draft_step(
    ctx: &DiscordCtx,
    channel_id: ChannelId,
    step: draft::Step,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match step.kind {
        draft::StepKind::Ban {
            available_settings, ..
        } => {
            let buttons = available_settings
                .all()
                .map(|s| {
                    CreateButton::new(format!("draft_ban_preview_{}", s.name))
                        .label(format!("Ban: {}", s.display))
                        .style(ButtonStyle::Danger)
                })
                .collect::<Vec<_>>();
            let rows = buttons
                .chunks(5)
                .map(|chunk| CreateActionRow::Buttons(chunk.to_vec()))
                .collect::<Vec<_>>();
            channel_id
                .send_message(
                    ctx,
                    CreateMessage::new().content(step.message).components(rows),
                )
                .await?;
        }
        draft::StepKind::PickPreset {
            available_presets,
            game,
            can_defer,
            ..
        } => {
            let mut buttons = available_presets
                .iter()
                .map(|p| {
                    CreateButton::new(format!("draft_pick_preview_{game}_{}", p.preset))
                        .label(format!("Pick: {}", p.display_name))
                        .style(ButtonStyle::Primary)
                })
                .collect::<Vec<_>>();
            if can_defer {
                buttons.push(
                    CreateButton::new("draft_defer")
                        .label("DEFER")
                        .style(ButtonStyle::Secondary),
                );
            }
            let rows = buttons
                .chunks(5)
                .map(|chunk| CreateActionRow::Buttons(chunk.to_vec()))
                .collect::<Vec<_>>();
            channel_id
                .send_message(
                    ctx,
                    CreateMessage::new().content(step.message).components(rows),
                )
                .await?;
        }
        draft::StepKind::Done(_) => {
            for chunk in racetime_bot::baselines::message_chunks(&step.message) { channel_id.say(ctx, chunk).await?; }
            // seed roll is triggered automatically by the racetime room handler via race_data() polling
        }
        _ => {}
    }
    Ok(())
}

/// Reload every game sharing the committed draft, including games already scheduled.
async fn refresh_completed_draft_displays(
    pool: &PgPool,
    ctx: &DiscordCtx,
    http_client: &reqwest::Client,
    race: &Race,
) -> sqlx::Result<()> {
    let races = sqlx::query_as::<_, (i64, Option<i64>)>(
        "SELECT DISTINCT COALESCE(primary_race.id, r.id),
                         COALESCE(primary_race.volunteer_request_message_id, r.volunteer_request_message_id)
         FROM races r LEFT JOIN races primary_race ON primary_race.companion_race_id = r.id
         WHERE r.series = $1 AND r.event = $2 AND r.draft_state = $3
           AND NOT r.ignored AND r.start > NOW()",
    )
    .bind(race.series)
    .bind(&race.event)
    .bind(Json(&race.draft))
    .fetch_all(pool)
    .await?;
    let mut updated_posts = HashSet::new();
    for (id, message_id) in races {
        if let Err(error) = crate::discord_scheduled_events::refresh_mode_description(
            pool,
            ctx,
            http_client,
            id.into(),
        )
        .await
        {
            log::warn!("Could not refresh Discord event after draft for race {id}: {error}");
        }
        if let Some(message_id) = message_id {
            if updated_posts.insert(message_id) {
                if let Err(error) =
                    volunteer_requests::update_volunteer_post_for_race(pool, ctx, id.into()).await
                {
                    log::warn!(
                        "Could not refresh volunteer post after draft for race {id}: {error}"
                    );
                }
            }
        }
    }
    Ok(())
}

async fn draft_action(
    ctx: &DiscordCtx,
    interaction: &impl GenericInteraction,
    action: draft::Action,
    step_msg_id: Option<MessageId>,
    already_deferred: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let is_defer = matches!(action, draft::Action::Defer);
    if !already_deferred {
        // Confirm dialogs are private and can be updated in place. The DEFER
        // choice lives on the public step, so give it a separate private reply.
        defer_interaction(ctx, interaction, step_msg_id.is_some() && !is_defer).await?;
    }
    let Some((event, mut race, draft_kind, mut msg_ctx)) =
        check_draft_permissions(ctx, interaction, true).await?
    else {
        return Ok(());
    };
    match race
        .draft
        .as_mut()
        .unwrap()
        .apply(&draft_kind, race.game, &mut msg_ctx, action)
        .await?
    {
        Ok(apply_response) => {
            let mut step = race
                .draft
                .as_ref()
                .unwrap()
                .next_step(&draft_kind, race.game, &mut msg_ctx)
                .await?;
            let mut transaction = msg_ctx.into_transaction();
            racetime_bot::baselines::format_draft_step(&event, &race, &mut step, &mut transaction)
                .await?;
            sqlx::query!(
                "UPDATE races SET draft_state = $1 WHERE id = $2",
                Json(race.draft.as_ref().unwrap()) as _,
                race.id as _
            )
            .execute(&mut *transaction)
            .await?;
            let completed =
                matches!(step.kind, draft::StepKind::Done(_)) && draft_kind.uses_button_draft();
            if completed {
                race.copy_draft_to_remaining_games(&mut transaction, race.draft.as_ref().unwrap())
                    .await?;
            }
            transaction.commit().await?;
            if completed {
                let data = ctx.data.read().await;
                let pool = data
                    .get::<DbPool>()
                    .expect("database connection pool missing from Discord context")
                    .clone();
                let http_client = data
                    .get::<HttpClient>()
                    .expect("HTTP client missing from Discord context")
                    .clone();
                let ctx = ctx.clone();
                let race = race.clone();
                // Keep Discord updates independent of the draft confirmation and next-step prompt.
                tokio::spawn(async move {
                    if let Err(error) =
                        refresh_completed_draft_displays(&pool, &ctx, &http_client, &race).await
                    {
                        log::warn!("Could not load Discord posts for completed draft: {error}");
                    }
                });
            }
            if draft_kind.uses_button_draft() {
                // Publish the committed turn before editing the interaction response:
                // a failed private confirmation must not hide the next team's prompt.
                post_button_draft_step(ctx, interaction.channel_id(), step).await?;
                // Remove buttons from the step message so old choices can't be clicked again.
                if let Some(msg_id) = step_msg_id {
                    interaction
                        .channel_id()
                        .edit_message(ctx, msg_id, EditMessage::new().components(vec![]))
                        .await
                        .ok();
                }
                if is_defer {
                    draft_response(ctx, interaction, apply_response, true).await?;
                } else {
                    // Clear the ephemeral confirm dialog after its deferred update.
                    interaction
                        .edit_response(
                            ctx,
                            EditInteractionResponse::new()
                                .content("✓")
                                .components(vec![]),
                        )
                        .await?;
                }
            } else {
                finish_deferred_public_response(ctx, interaction, apply_response, None).await?;
                interaction.channel_id().say(ctx, step.message).await?;
            }
        }
        Err(error_msg) => {
            draft_response(ctx, interaction, error_msg, true).await?;
            msg_ctx.into_transaction().rollback().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_picker_only_offers_distinct_unscheduled_games_after_the_current_game() {
        let mut partial_async = RaceSchedule::Unscheduled;
        partial_async.set_async_start1(Utc::now());
        let mut live = RaceSchedule::Unscheduled;
        live.set_live_start(Utc::now());
        let unscheduled = RaceSchedule::Unscheduled;

        let choices = unscheduled_games_after(
            1,
            [
                (Some(1), &partial_async),
                (Some(5), &unscheduled),
                (Some(2), &unscheduled),
                (Some(3), &partial_async),
                (Some(4), &live),
                (Some(2), &unscheduled),
                (Some(1), &unscheduled),
            ],
        );
        let start = Utc::now();
        let (_, row) =
            schedule_game_prompt(Some(1), &partial_async, &choices, start, None).unwrap();
        let row = serde_json::to_value(row).unwrap();
        let ids = row["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|button| button["custom_id"].as_str().unwrap())
            .collect_vec();
        assert_eq!(
            ids,
            [1, 2, 5].map(|game| format!("schedule_game_{game}_{}", start.timestamp()))
        );
    }

    #[test]
    fn schedule_picker_confirms_async_conversion_without_other_games() {
        let start = Utc::now();
        let mut schedule = RaceSchedule::Unscheduled;
        assert!(schedule_game_prompt(Some(1), &schedule, &[], start, None).is_none());
        schedule.set_live_start(start);
        assert!(schedule_game_prompt(Some(1), &schedule, &[], start, None).is_none());
        schedule.set_async_start2(start);
        let (_, row) = schedule_game_prompt(Some(1), &schedule, &[], start, None).unwrap();
        assert_eq!(
            serde_json::to_value(row).unwrap()["components"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn canceled_async_thread_name_adds_suffix() {
        assert_eq!(
            canceled_async_thread_name("Async: Zelda"),
            "Async: Zelda (canceled)"
        );
    }

    #[test]
    fn canceled_async_thread_name_does_not_duplicate_suffix() {
        assert_eq!(
            canceled_async_thread_name("Async: Zelda (canceled)"),
            "Async: Zelda (canceled)"
        );
    }

    #[test]
    fn canceled_async_thread_name_respects_discord_limit() {
        let name = "a".repeat(100);
        let canceled = canceled_async_thread_name(&name);
        assert_eq!(canceled.chars().count(), 100);
        assert!(canceled.ends_with(" (canceled)"));
    }
}

pub(crate) fn configure_builder(
    discord_builder: serenity_utils::Builder,
    global_state: Arc<GlobalState>,
    db_pool: PgPool,
    http_client: reqwest::Client,
    config: Config,
    new_room_lock: Arc<Mutex<()>>,
    clean_shutdown: Arc<Mutex<CleanShutdown>>,
    shutdown: rocket::Shutdown,
) -> serenity_utils::Builder {
    discord_builder
        .error_notifier(ErrorNotifier::User(ADMIN_USER)) //TODO also print to stderr and/or report to night
        .data::<GlobalState>(global_state)
        .data::<DbPool>(db_pool)
        .data::<HttpClient>(http_client)
        .data::<RacetimeHost>(racetime::HostInfo {
            hostname: Cow::Borrowed(racetime_host()),
            ..racetime::HostInfo::default()
        })
        .data::<ConfigRaceTime>(config.racetime_bot.clone())
        .data::<StartggToken>(config.startgg)
        .data::<ChallongeApiKey>(config.challonge_api_key.clone())
        .data::<NewRoomLock>(new_room_lock)
        .data::<PendingAsyncVod>(Arc::new(tokio::sync::Mutex::new(HashMap::new())))
        .data::<CleanShutdown>(clean_shutdown)
        .on_ready(|ctx, _| Box::pin(async move {
            let pool = ctx.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").clone();
            if let Err(error) = mmr_hash::sync(ctx, &pool).await {
                log::warn!("Could not initialize MMR hash emojis; using readable names: {error}");
            }
            Ok(())
        }))
        .on_guild_create(false, |ctx, guild, _| Box::pin(async move {
            let mut transaction = ctx.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").begin().await?;
            let guild_event_rows = sqlx::query!(r#"SELECT series AS "series: Series", event FROM events WHERE discord_guild = $1 AND (end_time IS NULL OR end_time > NOW())"#, PgSnowflake(guild.id) as _).fetch_all(&mut *transaction).await?;
            let mut guild_events = Vec::with_capacity(guild_event_rows.len());
            for row in guild_event_rows {
                guild_events.push(event::Data::new(&mut transaction, row.series, row.event).await?.expect("just received from database"));
            }
            let mut commands = Vec::default();
            let mut draft_kind = None::<draft::Kind>;
            let has_button_draft = guild_events.iter().any(|e| e.draft_kind().is_some_and(|k| k.uses_button_draft()));
            for event in &guild_events {
                if let Some(new_kind) = event.draft_kind() {
                    if new_kind.uses_button_draft() { continue; } // button drafts need no slash commands
                    if draft_kind.as_ref().is_some_and(|prev| *prev != new_kind) {
                        #[derive(Debug, thiserror::Error)]
                        #[error("multiple conflicting draft kinds in the same Discord guild")]
                        struct DraftKindsError;

                        ctx.data.write().await.entry::<CommandIds>().or_default().insert(guild.id, None);
                        return Err(Box::new(DraftKindsError) as Box<dyn std::error::Error + Send + Sync>)
                    }
                    draft_kind = Some(new_kind);
                }
            }
            let ban = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("ban")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Locks a setting for this race to its default value."),
                    draft::Kind::RslS7 => CreateCommand::new("block")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Blocks the weights of a setting from being changed."),
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("ban")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Verrouille un setting à sa valeur par défaut.")
                        .description_localized("en-GB", "Locks a setting for this race to its default value.")
                        .description_localized("en-US", "Locks a setting for this race to its default value."),
                    draft::Kind::PickOnly { .. } => return None, // no bans in pick-only draft
                    draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => CreateCommand::new("ban")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Bans a preset from being played in this match."),
                });
                Some(idx)
            });
            let delete_after = {
                let idx = commands.len();
                commands.push(CreateCommand::new("delete-after")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Deletes games of the match that are not required.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The last game number within the match that should be kept.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(true)
                    )
                );
                idx
            };
            let draft = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("draft")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Chooses a setting for this race (same as /pick)."),
                    draft::Kind::RslS7 => return None, // command is called /ban, no alias necessary
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("draft")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Choisit un setting pour la race (identique à /pick).")
                        .description_localized("en-GB", "Chooses a setting for this race (same as /pick).")
                        .description_localized("en-US", "Chooses a setting for this race (same as /pick)."),
                    draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } => CreateCommand::new("draft")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Picks a preset for a game (same as /pick)."),
                    draft::Kind::BanOnly { .. } => return None, // no picks in ban-only draft
                });
                Some(idx)
            });
            let first = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => return None, // turn order is fixed for these drafts
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("first")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Go first in the settings draft."),
                    draft::Kind::RslS7 => CreateCommand::new("first")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Go first in the weights draft.")
                        .add_option(CreateCommandOption::new(
                            CommandOptionType::Boolean,
                            "lite",
                            "Use RSL-Lite weights",
                        )
                            .required(false)
                        ),
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("first")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Partir premier dans la phase de pick&ban.")
                        .description_localized("en-GB", "Go first in the settings draft.")
                        .description_localized("en-US", "Go first in the settings draft.")
                        .add_option(CreateCommandOption::new(
                            CommandOptionType::Integer,
                            "mq",
                            "Nombre de donjons MQ",
                        )
                            .description_localized("en-GB", "Number of MQ dungeons")
                            .description_localized("en-US", "Number of MQ dungeons")
                            .min_int_value(0)
                            .max_int_value(12)
                            .required(false)
                        ),
                });
                Some(idx)
            });
            let no = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 | draft::Kind::RslS7 | draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => return None,
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("no")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Répond à la négative dans une question fermée.")
                        .description_localized("en-GB", "Answers no to a yes/no question in the settings draft.")
                        .description_localized("en-US", "Answers no to a yes/no question in the settings draft."),
                });
                Some(idx)
            });
            let pick = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::BanOnly { .. } => return None, // no picks in ban-only draft
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("pick")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Chooses a setting for this race."),
                    draft::Kind::RslS7 => CreateCommand::new("ban")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Sets a weight of a setting to 0."),
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("pick")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Choisit un setting pour la race.")
                        .description_localized("en-GB", "Chooses a setting for this race.")
                        .description_localized("en-US", "Chooses a setting for this race."),
                    draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } => CreateCommand::new("pick")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Picks a preset for a game in the match."),
                });
                Some(idx)
            });
            let post_status = {
                let idx = commands.len();
                commands.push(CreateCommand::new("post-status")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Posts this race's status to the thread, pinging the team whose turn it is in the settings draft.")
                );
                idx
            };
            let pronoun_roles = {
                let idx = commands.len();
                commands.push(CreateCommand::new("pronoun-roles")
                    .kind(CommandType::ChatInput)
                    .default_member_permissions(Permissions::ADMINISTRATOR)
                    .add_context(InteractionContext::Guild)
                    .description("Creates gender pronoun roles and posts a message here that allows members to self-assign them.")
                );
                idx
            };
            let racing_role = {
                let idx = commands.len();
                commands.push(CreateCommand::new("racing-role")
                    .kind(CommandType::ChatInput)
                    .default_member_permissions(Permissions::ADMINISTRATOR)
                    .add_context(InteractionContext::Guild)
                    .description("Creates a racing role and posts a message here that allows members to self-assign it.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Channel,
                        "race-planning-channel",
                        "Will be linked to from the description message.",
                    )
                        .required(true)
                        .channel_types(vec![ChannelType::Text, ChannelType::News])
                    )
                );
                idx
            };
            let reset_race = {
                let idx = commands.len();
                let mut command = CreateCommand::new("reset-race")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Deletes selected data from a race.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The game number within the match.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(false)
                    );
                if draft_kind.is_some() || has_button_draft {
                    command = command.add_option(CreateCommandOption::new(
                        CommandOptionType::Boolean,
                        "draft",
                        "Reset the settings draft.",
                    )
                        .required(false)
                    );
                }
                command = command.add_option(CreateCommandOption::new(
                    CommandOptionType::Boolean,
                    "schedule",
                    "Reset the schedule, race room, and seed.",
                )
                    .required(false)
                );
                commands.push(command);
                idx
            };
            let reset_async = {
                let idx = commands.len();
                commands.push(CreateCommand::new("reset-async")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Resets one participant's unplayed async part. Only for organizers.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::User,
                        "participant",
                        "The participant whose async part should be reset.",
                    )
                        .required(true)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The game number within the match. Required when the thread has multiple games.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(false)
                    )
                );
                idx
            };
            let restart_room = {
                let idx = commands.len();
                commands.push(
                    CreateCommand::new("restart-room")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Recreates a race room that was cancelled due to inactivity."),
                );
                idx
            };
            let schedule = {
                let idx = commands.len();
                commands.push(CreateCommand::new("schedule")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Submits a starting time for this race.")
                    .description_localized("fr", "Planifie une date/heure pour une race.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "start",
                        "The starting time as a Discord timestamp",
                    )
                        .description_localized("fr", "La date de début comme timestamp de Discord")
                        .required(true)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The game number within the match. Defaults to the next upcoming game.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(false)
                    )
                );
                idx
            };
            let schedule_async = {
                let idx = commands.len();
                commands.push(CreateCommand::new("schedule-async")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Submits a starting time for your half of this race.")
                    .description_localized("fr", "Planifie votre partie de l'async.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "start",
                        "The starting time as a Discord timestamp",
                    )
                        .description_localized("fr", "La date de début comme timestamp de Discord")
                        .required(true)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The game number within the match. Defaults to the next upcoming game.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(false)
                    )
                );
                idx
            };
            let result_async = {
                let idx = commands.len();
                commands.push(CreateCommand::new("result-async")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Records finish time for async race part. Only time needed in async thread.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "time",
                        "Finish time in format hh:mm:ss",
                    )
                        .required(true)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "race_id",
                        "The ID of the race (optional when used in async thread)",
                    )
                        .required(false)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "async_part",
                        "The async part number (1, 2, or 3) (optional when used in async thread)",
                    )
                        .min_int_value(1)
                        .max_int_value(3)
                        .required(false)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "link",
                        "Link to the recording/VoD for this async part (optional)",
                    )
                        .required(false)
                    )
                );
                idx
            };
            let forfeit_async = {
                let idx = commands.len();
                commands.push(CreateCommand::new("forfeit-async")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Marks a player as forfeiting in an async race part. Only for organizers.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "race_id",
                        "The ID of the race (optional when used in async thread)",
                    )
                        .required(false)
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "async_part",
                        "The async part number (1, 2, or 3) (optional when used in async thread)",
                    )
                        .min_int_value(1)
                        .max_int_value(3)
                        .required(false)
                    )
                );
                idx
            };
            let schedule_remove = {
                let idx = commands.len();
                commands.push(CreateCommand::new("schedule-remove")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Removes the starting time(s) for this race from the schedule.")
                    .description_localized("fr", "Supprime le(s) date(s) de début sur le document des races planifiées.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "game",
                        "The game number within the match. Defaults to the next upcoming game.",
                    )
                        .min_int_value(1)
                        .max_int_value(255)
                        .required(false)
                    )
                );
                idx
            };
            let second = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => return None, // turn order is fixed for these drafts
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("second")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Go second in the settings draft."),
                    draft::Kind::RslS7 => CreateCommand::new("second")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Go second in the weights draft.")
                        .add_option(CreateCommandOption::new(
                            CommandOptionType::Boolean,
                            "lite",
                            "Use RSL-Lite weights",
                        )
                            .required(false)
                        ),
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("second")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Partir second dans la phase de pick&ban.")
                        .description_localized("en-GB", "Go second in the settings draft.")
                        .description_localized("en-US", "Go second in the settings draft.")
                        .add_option(CreateCommandOption::new(
                            CommandOptionType::Integer,
                            "mq",
                            "Nombre de donjons MQ",
                        )
                            .description_localized("en-GB", "Number of MQ dungeons")
                            .description_localized("en-US", "Number of MQ dungeons")
                            .min_int_value(0)
                            .max_int_value(12)
                            .required(false)
                        ),
                });
                Some(idx)
            });
            let skip = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => return None, // no skipping in these drafts
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 => CreateCommand::new("skip")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Skips your current turn of the settings draft."),
                    draft::Kind::RslS7 => CreateCommand::new("skip")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Skips your current turn of the weights draft."),
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("skip")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Skip le dernier pick du draft.")
                        .description_localized("en-GB", "Skips the final pick of the settings draft.")
                        .description_localized("en-US", "Skips the final pick of the settings draft."),
                });
                Some(idx)
            });
            let status = {
                let idx = commands.len();
                commands.push(CreateCommand::new("status")
                    .kind(CommandType::ChatInput)
                    .add_context(InteractionContext::Guild)
                    .description("Shows you this race's current scheduling and settings draft status.")
                    .description_localized("fr", "Montre l'avancement de la planification de votre race, avec les détails.")
                );
                idx
            };
            let watch_roles = {
                let idx = commands.len();
                commands.push(CreateCommand::new("watch-roles")
                    .kind(CommandType::ChatInput)
                    .default_member_permissions(Permissions::ADMINISTRATOR)
                    .add_context(InteractionContext::Guild)
                    .description("Creates watch notification roles and posts a message here that allows members to self-assign them.")
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Channel,
                        "watch-party-channel",
                        "Will be linked to from the description message.",
                    )
                        .required(true)
                        .channel_types(vec![ChannelType::Voice, ChannelType::Stage])
                    )
                    .add_option(CreateCommandOption::new(
                        CommandOptionType::Channel,
                        "race-rooms-channel",
                        "Will be linked to from the description message.",
                    )
                        .required(true)
                        .channel_types(vec![ChannelType::Text, ChannelType::News])
                    )
                );
                idx
            };
            let yes = draft_kind.as_ref().and_then(|draft_kind| {
                let idx = commands.len();
                commands.push(match draft_kind {
                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 | draft::Kind::RslS7 | draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => return None,
                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => CreateCommand::new("yes")
                        .kind(CommandType::ChatInput)
                        .add_context(InteractionContext::Guild)
                        .description("Répond à l'affirmative dans une question fermée.")
                        .description_localized("en-GB", "Answers yes to a yes/no question in the settings draft.")
                        .description_localized("en-US", "Answers yes to a yes/no question in the settings draft."),
                });
                Some(idx)
            });
            let commands = guild.set_commands(ctx, commands).await?;
            ctx.data.write().await.entry::<CommandIds>().or_default().insert(guild.id, Some(CommandIds {
                ban: ban.map(|idx| commands[idx].id),
                delete_after: commands[delete_after].id,
                draft: draft.map(|idx| commands[idx].id),
                first: first.map(|idx| commands[idx].id),
                no: no.map(|idx| commands[idx].id),
                pick: pick.map(|idx| commands[idx].id),
                post_status: commands[post_status].id,
                pronoun_roles: commands[pronoun_roles].id,
                racing_role: commands[racing_role].id,
                reset_async: commands[reset_async].id,
                reset_race: commands[reset_race].id,
                restart_room: commands[restart_room].id,
                schedule: commands[schedule].id,
                schedule_async: commands[schedule_async].id,
                result_async: commands[result_async].id,
                forfeit_async: commands[forfeit_async].id,
                schedule_remove: commands[schedule_remove].id,
                second: second.map(|idx| commands[idx].id),
                skip: skip.map(|idx| commands[idx].id),
                status: commands[status].id,
                watch_roles: commands[watch_roles].id,
                yes: yes.map(|idx| commands[idx].id),
            }));
            transaction.commit().await?;
            Ok(())
        }))
        .on_interaction_create(|ctx, interaction| Box::pin(async move {
            let handler_started = Instant::now();
            let interaction_id = interaction.id();
            let age_at_handler_ms = interaction_age_ms(interaction_id, Utc::now().timestamp_millis());
            let interaction_desc = match interaction {
                Interaction::Command(cmd) => format!("slash command `/{}`{}", cmd.data.name, cmd.guild_id.map_or(String::new(), |g| format!(" in guild {g}"))),
                Interaction::Component(comp) => format!("component `{}`{}", comp.data.custom_id, comp.guild_id.map_or(String::new(), |g| format!(" in guild {g}"))),
                Interaction::Modal(modal) => format!("modal `{}`{}", modal.data.custom_id, modal.guild_id.map_or(String::new(), |g| format!(" in guild {g}"))),
                other => format!("{:?} interaction", other.kind()),
            };
            let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
            match interaction {
                Interaction::Command(interaction) => {
                    let guild_id = interaction.guild_id.expect("Discord slash command called outside of a guild");
                    let command_ids = {
                        let data = ctx.data.read().await;
                        data.get::<CommandIds>()
                            .and_then(|command_ids| command_ids.get(&guild_id))
                            .copied()
                            .flatten()
                    };
                    if let Some(command_ids) = command_ids {
                        if Some(interaction.data.id) == command_ids.ban {
                            send_draft_settings_page(ctx, interaction, "ban", 0).await?;
                        } else if interaction.data.id == command_ids.delete_after {
                            let Some(parent_channel) = interaction.channel.as_ref().and_then(|thread| thread.parent_id) else {
                                interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                    .ephemeral(true)
                                    .content("Sorry, this command can only be used inside threads and forum posts.")
                                )).await?;
                                return Ok(())
                            };
                            let mut transaction = ctx.data.read().await.get::<DbPool>().as_ref().expect("database connection pool missing from Discord context").begin().await?;
                            if let Some(event_row) = sqlx::query!(r#"SELECT series AS "series: Series", event FROM events WHERE discord_scheduling_channel = $1 AND end_time IS NULL"#, PgSnowflake(parent_channel) as _).fetch_optional(&mut *transaction).await? {
                                let event = event::Data::new(&mut transaction, event_row.series, event_row.event).await?.expect("just received from database");
                                match event.match_source() {
                                    MatchSource::Manual | MatchSource::Challonge { .. } => {}
                                    MatchSource::StartGG(_) => {} //TODO automate
                                    MatchSource::League => {
                                        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                            .ephemeral(true)
                                            .content("Sorry, this command is not available for events sourcing their match schedule from league.ootrandomizer.com")
                                        )).await?;
                                        return Ok(())
                                    }
                                };
                                if !event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id)) {
                                    interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                        .ephemeral(true)
                                        .content("Sorry, only event organizers can use this command.")
                                    )).await?;
                                    return Ok(())
                                }
                                let after_game = match interaction.data.options[0].value {
                                    CommandDataOptionValue::Integer(game) => i16::try_from(game).expect("game number out of range"),
                                    _ => panic!("unexpected slash command option type"),
                                };
                                let races_deleted = sqlx::query_scalar!(r#"DELETE FROM races WHERE scheduling_thread = $1 AND NOT ignored AND GAME > $2"#, PgSnowflake(interaction.channel_id) as _, after_game).execute(&mut *transaction).await?
                                    .rows_affected();
                                transaction.commit().await?;
                                interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                    .ephemeral(true)
                                    .content(if races_deleted == 0 {
                                        format!("Sorry, looks like that didn't delete any races.")
                                    } else {
                                        format!("{races_deleted} race{} deleted from the schedule.", if races_deleted == 1 { "" } else { "s" })
                                    })
                                )).await?;
                            } else {
                                interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                    .ephemeral(true)
                                    .content("Sorry, this channel is not configured as the scheduling channel for any ongoing Hyrule Town Hall events.")
                                )).await?;
                            }
                        } else if Some(interaction.data.id) == command_ids.draft || Some(interaction.data.id) == command_ids.pick {
                            send_draft_settings_page(ctx, interaction, "draft", 0).await?;
                        } else if Some(interaction.data.id) == command_ids.first {
                            defer_interaction(ctx, interaction, false).await?;
                            if let Some((_, mut race, draft_kind, msg_ctx)) = check_draft_permissions(ctx, interaction, true).await? {
                                match draft_kind {
                                    draft::Kind::RslS7 => {
                                        let settings = &mut race.draft.as_mut().unwrap().settings;
                                        let lite = interaction.data.options.get(0).map(|option| match option.value {
                                            CommandDataOptionValue::Boolean(lite) => lite,
                                            _ => panic!("unexpected slash command option type"),
                                        });
                                        if settings.get("lite_ok").map(|lite_ok| &**lite_ok).unwrap_or("no") == "ok" {
                                            let mut transaction = msg_ctx.into_transaction();
                                            if let Some(lite) = lite {
                                                settings.insert(Cow::Borrowed("preset"), Cow::Borrowed(if lite { "lite" } else { "league" }));
                                                sqlx::query!("UPDATE races SET draft_state = $1 WHERE id = $2", Json(race.draft.as_ref().unwrap()) as _, race.id as _).execute(&mut *transaction).await?;
                                                transaction.commit().await?;
                                            } else {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(MessageBuilder::default().push("Sorry, please specify the ").push_mono("lite").push(" parameter.").build())
                                                ).await?;
                                                transaction.rollback().await?;
                                                return Ok(())
                                            }
                                        } else {
                                            if lite.is_some_and(identity) {
                                                //TODO different error messages depending on which player(s) didn't opt into RSL-Lite
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Sorry, either you or your opponent didn't opt into RSL-Lite.")
                                                ).await?;
                                                return Ok(())
                                            }
                                        }
                                    }
                                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => {
                                        let settings = &mut race.draft.as_mut().unwrap().settings;
                                        let mq = interaction.data.options.get(0).map(|option| match option.value {
                                            CommandDataOptionValue::Integer(mq) => u8::try_from(mq).expect("MQ count out of range"),
                                            _ => panic!("unexpected slash command option type"),
                                        });
                                        if settings.get("mq_ok").map(|mq_ok| &**mq_ok).unwrap_or("no") == "ok" {
                                            let mut transaction = msg_ctx.into_transaction();
                                            if let Some(mq) = mq {
                                                settings.insert(Cow::Borrowed("mq_dungeons_count"), Cow::Owned(mq.to_string()));
                                                sqlx::query!("UPDATE races SET draft_state = $1 WHERE id = $2", Json(race.draft.as_ref().unwrap()) as _, race.id as _).execute(&mut *transaction).await?;
                                                transaction.commit().await?;
                                            } else {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Désolé, veuillez entrer le nombre de donjons MQ d'abord.")
                                                ).await?;
                                                transaction.rollback().await?;
                                                return Ok(())
                                            }
                                        } else {
                                            if mq.is_some_and(|mq| mq != 0) {
                                                //TODO different error messages depending on which player(s) didn't opt into MQ
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Désolé, mais l'un d'entre vous n'a pas choisi les donjons MQ.")
                                                ).await?;
                                                return Ok(())
                                            }
                                        }
                                    }
                                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 | draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => {}
                                }
                                draft_action(ctx, interaction, draft::Action::GoFirst(true), None, true).await?;
                            }
                        } else if Some(interaction.data.id) == command_ids.no {
                            draft_action(ctx, interaction, draft::Action::BooleanChoice(false), None, false).await?;
                        } else if interaction.data.id == command_ids.post_status {
                            if let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, None, true, None, false, false, SchedulingRaceFilter::Upcoming).await? {
                                let event = race.event(&mut transaction).await?;
                                if event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id)) {
                                    if let Some(draft_kind) = event.draft_kind() {
                                        if let Some(ref draft) = race.draft {
                                            let mut msg_ctx = draft::MessageContext::Discord {
                                                teams: race.teams().cloned().collect(),
                                                team: team.unwrap_or_else(Team::dummy),
                                                transaction, guild_id, command_ids,
                                            };
                                            let message_content = MessageBuilder::default()
                                                //TODO include scheduling status, both for regular races and for asyncs
                                                .push(draft.next_step(&draft_kind, race.game, &mut msg_ctx).await?.message)
                                                .build();
                                            interaction.channel.as_ref().expect("received draft action outside channel")
                                                .id
                                                .say(ctx, message_content).await?;
                                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                                .ephemeral(true)
                                                .content("done")
                                            )).await?;
                                            msg_ctx.into_transaction().commit().await?;
                                        } else {
                                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                                .ephemeral(true)
                                                .content("Sorry, this race's settings draft has not been initialized. Please contact a tournament organizer to fix this.")
                                            )).await?;
                                            transaction.rollback().await?;
                                        }
                                    } else {
                                        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                            .ephemeral(true)
                                            .content("Sorry, this command is currently only available for events with settings drafts.") //TODO
                                        )).await?;
                                        transaction.rollback().await?;
                                    }
                                } else {
                                    interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                        .ephemeral(true)
                                        .content(if let French = event.language {
                                            "Désolé, seuls les organisateurs du tournoi peuvent utiliser cette commande."
                                        } else {
                                            "Sorry, only organizers can use this command."
                                        })
                                    )).await?;
                                    transaction.rollback().await?;
                                }
                            }
                        } else if interaction.data.id == command_ids.pronoun_roles {
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(false)
                                .name("he/him")
                                .permissions(Permissions::empty())
                            ).await?;
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(false)
                                .name("she/her")
                                .permissions(Permissions::empty())
                            ).await?;
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(false)
                                .name("they/them")
                                .permissions(Permissions::empty())
                            ).await?;
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(false)
                                .name("other pronouns")
                                .permissions(Permissions::empty())
                            ).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(false)
                                .content("Click a button below to get a gender pronoun role. Click again to remove it. Multiple selections allowed.")
                                .button(CreateButton::new("pronouns_he").label("he/him"))
                                .button(CreateButton::new("pronouns_she").label("she/her"))
                                .button(CreateButton::new("pronouns_they").label("they/them"))
                                .button(CreateButton::new("pronouns_other").label("other"))
                            )).await?;
                        } else if interaction.data.id == command_ids.racing_role {
                            let race_planning_channel = match interaction.data.options[0].value {
                                CommandDataOptionValue::Channel(channel) => channel,
                                _ => panic!("unexpected slash command option type"),
                            };
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(true)
                                .name("racing")
                                .permissions(Permissions::empty())
                            ).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(false)
                                .content(MessageBuilder::default()
                                    .push("Click the button below to get notified when a race is being planned. Click again to remove it. Ping this role in ")
                                    .mention(&race_planning_channel)
                                    .push(" when planning a race.")
                                    .build()
                                )
                                .button(CreateButton::new("racingrole").label("racing"))
                            )).await?;
                        } else if interaction.data.id == command_ids.reset_async {
                            reset_async_command(ctx, interaction).await?;
                        } else if interaction.data.id == command_ids.reset_race {
                            defer_interaction(ctx, interaction, false).await?;
                            let Some(_parent_channel) = interaction.channel.as_ref().and_then(|thread| thread.parent_id) else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Sorry, this command can only be used inside threads and forum posts.")
                                ).await?;
                                return Ok(())
                            };
                            let mut transaction = ctx.data.read().await.get::<DbPool>().as_ref().expect("database connection pool missing from Discord context").begin().await?;

                            // Parse options first
                            let mut game = None;
                            let mut reset_draft = false;
                            let mut reset_schedule = false;
                            for option in &interaction.data.options {
                                match &*option.name {
                                    "draft" => match option.value {
                                        CommandDataOptionValue::Boolean(value) => reset_draft = value,
                                        _ => panic!("unexpected slash command option type"),
                                    },
                                    "game" => match option.value {
                                        CommandDataOptionValue::Integer(value) => game = Some(i16::try_from(value).expect("game number out of range")),
                                        _ => panic!("unexpected slash command option type"),
                                    },
                                    "schedule" => match option.value {
                                        CommandDataOptionValue::Boolean(value) => reset_schedule = value,
                                        _ => panic!("unexpected slash command option type"),
                                    },
                                    name => panic!("unexpected option for /reset-race: {name}"),
                                }
                            }
                            let Some(aspects_reset) = NEVec::try_from_vec(reset_draft.then_some("draft").into_iter().chain(reset_schedule.then_some("schedule")).collect_vec()) else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Please specify at least one thing to delete using the slash command's options.")
                                ).await?;
                                return Ok(())
                            };

                            let http_client = {
                                let data = ctx.data.read().await;
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone()
                            };
                            let mut races = Race::for_scheduling_channel(&mut transaction, &http_client, interaction.channel_id(), game, true).await?;

                            if let Some(first_race) = races.first() {
                                let event = first_race.event(&mut transaction).await?;
                                if !event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id)) {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content("Sorry, only event organizers can use this command.")
                                    ).await?;
                                    return Ok(())
                                }

                                // For button-draft events (BanPick/BanOnly/PickOnly), the draft covers all games,
                                // so allow resetting it across all games without specifying a game number.
                                let is_button_draft_reset = game.is_none() && reset_draft && event.draft_kind().is_some_and(|k| k.uses_button_draft());

                                if races.len() > 1 && is_button_draft_reset {
                                    // Reset draft for all races in the BO3
                                    let new_draft = if_chain! {
                                        if let Some(draft_kind) = event.draft_kind();
                                        if let Some(draft) = races[0].draft.clone();
                                        if let Entrants::Two([Entrant::MidosHouseTeam(team1), Entrant::MidosHouseTeam(team2)]) = &races[0].entrants;
                                        then {
                                            Some(draft.reset(&mut transaction, &http_client, &draft_kind, &event, [team1, team2]).await?)
                                        } else {
                                            None
                                        }
                                    };

                                    if new_draft.is_some() {
                                        // Apply the reset draft to all races
                                        let scheduling_thread = races[0].scheduling_thread;
                                        for race in &mut races {
                                            race.draft = new_draft.clone();
                                            race.save(&mut transaction).await?;
                                        }

                                        transaction.commit().await?;
                                        finish_deferred_public_response(ctx, interaction, "Draft has been reset.".into(), None).await?;
                                        if let Some(thread_id) = scheduling_thread {
                                            thread_id.send_message(ctx, CreateMessage::new()
                                                .content("Any participant may click **Start Draft** to start the draft.")
                                                .button(CreateButton::new("draft_start").label("Start Draft").style(ButtonStyle::Primary))
                                            ).await?;
                                        }
                                    } else {
                                        interaction.edit_response(ctx, EditInteractionResponse::new()
                                            .content("Sorry, unable to reset draft for this race.")
                                        ).await?;
                                        transaction.rollback().await?;
                                    }
                                } else {
                                    match races.into_iter().at_most_one() {
                                        Ok(None) => {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if game.is_some() {
                                                    "Sorry, there don't seem to be any races with that game number associated with this thread."
                                                } else {
                                                    "Sorry, this thread is not associated with any races."
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        }
                                        Ok(Some(race)) => {
                                        let was_ended = race.is_ended();
                                        let race = Race {
                                            is_qualifier: race.is_qualifier,
                                            qualifier_number: race.qualifier_number,
                                            schedule: if reset_schedule { RaceSchedule::Unscheduled } else { race.schedule },
                                            schedule_updated_at: if reset_schedule { Some(Utc::now()) } else { race.schedule_updated_at },
                                            fpa_invoked: if reset_schedule { false } else { race.fpa_invoked },
                                            breaks_used: if reset_schedule { false } else { race.breaks_used },
                                            draft: if reset_draft {
                                                if_chain! {
                                                    if let Some(draft_kind) = event.draft_kind();
                                                    if let Some(draft) = race.draft;
                                                    if let Entrants::Two([Entrant::MidosHouseTeam(team1), Entrant::MidosHouseTeam(team2)]) = &race.entrants;
                                                    then {
                                                        Some(draft.reset(&mut transaction, &http_client, &draft_kind, &event, [team1, team2]).await?)
                                                    } else {
                                                        None
                                                    }
                                                }
                                            } else {
                                                race.draft
                                            },
                                            seed: if reset_schedule { seed::Data::default() } else { race.seed },
                                            notified: race.notified && !reset_schedule,
                                            async_notified_1: race.async_notified_1 && !reset_schedule,
                                            async_notified_2: race.async_notified_2 && !reset_schedule,
                                            async_notified_3: race.async_notified_3 && !reset_schedule,
                                            // explicitly listing remaining fields here instead of using `..race` so if the fields change they're kept/reset correctly
                                            id: race.id,
                                            series: race.series,
                                            event: race.event,
                                            source: race.source,
                                            entrants: race.entrants,
                                            phase: race.phase,
                                            round: race.round,
                                            game: race.game,
                                            scheduling_thread: race.scheduling_thread,
                                            video_urls: race.video_urls,
                                            restreamers: race.restreamers,
                                            last_edited_by: race.last_edited_by,
                                            last_edited_at: race.last_edited_at,
                                            ignored: race.ignored,
                                            schedule_locked: race.schedule_locked,
                                            discord_scheduled_event_id: race.discord_scheduled_event_id,
                                            volunteer_request_sent: race.volunteer_request_sent,
                                            volunteer_request_message_id: race.volunteer_request_message_id,
                                            racetime_goal_slug: race.racetime_goal_slug,
                                            scheduling_deadline: race.scheduling_deadline,
                                            restream_consent_required: race.restream_consent_required,
                                            custom_title: race.custom_title,
                                            custom_create_room: race.custom_create_room,
                                            custom_baseline: race.custom_baseline,
                                            custom_match_id: race.custom_match_id,
                                            companion_race_id: race.companion_race_id,
                                        };
                                        race.save(&mut transaction).await?;

                                        // Reset async fields in database when resetting schedule
                                        if reset_schedule {
                                            sqlx::query!(
                                                "UPDATE races SET async_thread1 = NULL, async_thread2 = NULL, async_thread3 = NULL, async_seed1 = FALSE, async_seed2 = FALSE, async_seed3 = FALSE, async_ready1 = FALSE, async_ready2 = FALSE, async_ready3 = FALSE, seed_data = NULL WHERE id = $1",
                                                race.id as _
                                            ).execute(&mut *transaction).await?;

                                            // Delete async_times records when resetting schedule
                                            sqlx::query!("DELETE FROM async_times WHERE race_id = $1", race.id as _)
                                                .execute(&mut *transaction).await?;

                                            // Delete Discord scheduled event
                                            let mut race_mut = race.clone();
                                            if let Err(e) = crate::discord_scheduled_events::delete_discord_scheduled_event(ctx, &mut transaction, &mut race_mut, &event).await {
                                                eprintln!("Failed to delete Discord scheduled event for race {}: {}", race.id, e);
                                            }
                                        }

                                        // Send "race unscheduled" DMs to pending+confirmed volunteers if schedule was reset
                                        if reset_schedule {
                                            let affected_signups: Vec<_> = event::roles::Signup::for_race(&mut transaction, race.id).await
                                                .unwrap_or_default()
                                                .into_iter()
                                                .filter(|s| matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed))
                                                .collect();
                                            if !affected_signups.is_empty() {
                                                if let Ok(description) = race.notification_description(&mut transaction).await {
                                                    for signup in &affected_signups {
                                                        if let Ok(Some(user)) = User::from_id(&mut *transaction, signup.user_id).await {
                                                            if let Some(discord) = user.discord {
                                                                let discord_user_id = UserId::new(discord.id.get());
                                                                let mut msg = MessageBuilder::default();
                                                                msg.push("**Race Unscheduled**\n\nThe race ");
                                                                msg.push_mono(&description);
                                                                msg.push(" in ");
                                                                msg.push(&event.display_name);
                                                                msg.push(" had to be rescheduled. You will be informed once a new start time is set.");
                                                                if let Ok(dm) = discord_user_id.create_dm_channel(ctx).await {
                                                                    let _ = dm.say(ctx, msg.build()).await;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }

                                        let scheduling_thread = race.scheduling_thread;
                                        transaction.commit().await?;
                                        let verb = if aspects_reset.len() == NonZero::<usize>::MIN { " has" } else { " have" };
                                        let mut response_builder = MessageBuilder::default();
                                        response_builder.push(English.join_str(aspects_reset));
                                        response_builder.push(verb);
                                        response_builder.push(" been reset.");
                                        if was_ended {
                                            let bracket_platform_name = match event.match_source() {
                                                MatchSource::Challonge { .. } => Some("Challonge"),
                                                MatchSource::StartGG(_) => Some("start.gg"),
                                                MatchSource::Manual | MatchSource::League => None,
                                            };
                                            if let Some(platform) = bracket_platform_name {
                                                response_builder.push(format!("\n\n**Note:** This race had a recorded result. Please reset it manually on {platform} as well."));
                                            }
                                        }
                                        let response_content = response_builder.build();
                                        finish_deferred_public_response(ctx, interaction, response_content, None).await?;
                                        if reset_draft && race.draft.is_some() && event.draft_kind().is_some_and(|k| k.uses_button_draft()) {
                                            if let Some(thread_id) = scheduling_thread {
                                                thread_id.send_message(ctx, CreateMessage::new()
                                                    .content("Any participant may click **Start Draft** to start the draft.")
                                                    .button(CreateButton::new("draft_start").label("Start Draft").style(ButtonStyle::Primary))
                                                ).await?;
                                            }
                                        }
                                    }
                                        Err(_) => {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content("Sorry, this thread is associated with multiple races. Please specify the game number.")
                                            ).await?;
                                            transaction.rollback().await?;
                                        }
                                    }
                                }
                            } else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Sorry, this thread is not associated with any races.")
                                ).await?;
                                transaction.rollback().await?;
                            }
                        } else if interaction.data.id == command_ids.restart_room {
                            // Only usable inside a scheduling thread
                            let Some(_parent) = interaction.channel.as_ref().and_then(|ch| ch.parent_id) else {
                                interaction.create_response(ctx, CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .ephemeral(true)
                                        .content("This command can only be used inside scheduling threads."),
                                )).await?;
                                return Ok(())
                            };

                            // Defer so we have time for DB + racetime.gg calls
                            interaction.create_response(ctx, CreateInteractionResponse::Defer(
                                CreateInteractionResponseMessage::new().ephemeral(false),
                            )).await?;

                            let (http_client, db_pool) = {
                                let data = ctx.data.read().await;
                                (
                                    data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                                    data.get::<DbPool>().expect("database connection pool missing from Discord context").clone(),
                                )
                            };

                            // --- Lookup transaction ---
                            let mut transaction = db_pool.begin().await?;

                            // include_started=true: start may already be in the past after inactivity cancellation
                            let races = Race::for_scheduling_channel(
                                &mut transaction, &http_client, interaction.channel_id(), None, true,
                            ).await?;

                            // Find a live-scheduled race whose room was cleared (inactivity cancellation).
                            // Require start <= now to exclude upcoming races that simply haven't had a room
                            // created yet (which would also have room: None but should not be restarted early).
                            let race = races.into_iter().find(|r| match r.schedule {
                                RaceSchedule::Live { room: None, start, .. } => start <= Utc::now(),
                                _ => false,
                            });

                            let Some(race) = race else {
                                transaction.commit().await?;
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("No cancelled race found in this thread eligible for restart. \
                                              The room may already exist or the race is not a live-scheduled race.")
                                ).await?;
                                return Ok(())
                            };

                            let event = race.event(&mut transaction).await?;

                            // Auth: organizer OR a runner (MidosHouseTeam member or Discord entrant)
                            let is_organizer = event.organizers(&mut transaction).await?
                                .into_iter()
                                .any(|o| o.discord.is_some_and(|d| d.id == interaction.user.id));

                            let mut is_runner = false;
                            if !is_organizer {
                                if let Entrants::Many(teams) = &race.entrants {
                                    'multi: for team in teams {
                                        for member in team.members(&mut transaction).await? {
                                            if member.discord.is_some_and(|discord| discord.id == interaction.user.id) {
                                                is_runner = true;
                                                break 'multi
                                            }
                                        }
                                    }
                                }
                                let entrant_slice: &[Entrant] = match &race.entrants {
                                    Entrants::Two(arr) => arr.as_slice(),
                                    Entrants::Three(arr) => arr.as_slice(),
                                    _ => &[],
                                };
                                'outer: for entrant in entrant_slice {
                                    match entrant {
                                        Entrant::Discord { id, .. } if *id == interaction.user.id => {
                                            is_runner = true;
                                            break;
                                        }
                                        Entrant::MidosHouseTeam(team) => {
                                            for member in team.members(&mut transaction).await? {
                                                if member.discord.is_some_and(|d| d.id == interaction.user.id) {
                                                    is_runner = true;
                                                    break 'outer;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }

                            if !is_organizer && !is_runner {
                                transaction.commit().await?;
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Only runners or organizers of this race can use `/restart-room`.")
                                ).await?;
                                return Ok(())
                            }

                            // Commit lookup transaction before room creation (handler must be able to find the race)
                            transaction.commit().await?;

                            let cal_event = cal::Event { race, kind: cal::EventKind::Normal };

                            let (new_room_lock, racetime_host, racetime_config, clean_shutdown, extra_room_senders) = {
                                let data = ctx.data.read().await;
                                (
                                    data.get::<NewRoomLock>().expect("new room lock missing from Discord context").clone(),
                                    data.get::<RacetimeHost>().expect("racetime.gg host missing from Discord context").clone(),
                                    data.get::<ConfigRaceTime>().expect("racetime.gg config missing from Discord context").clone(),
                                    data.get::<CleanShutdown>().expect("clean shutdown state missing from Discord context").clone(),
                                    data.get::<GlobalState>().expect("global state missing from Discord context").extra_room_senders.clone(),
                                )
                            };

                            // --- Room-creation transaction (inside new_room_lock, same as /schedule pattern) ---
                            let mut transaction = db_pool.begin().await?;
                            lock!(new_room_lock = new_room_lock; {
                                // TOCTOU guard: re-read the room column inside the lock so a second
                                // concurrent invocation that also saw room=None before acquiring the
                                // lock does not call create_room a second time.
                                let current_room = sqlx::query_scalar!(
                                    r#"SELECT room FROM races WHERE id = $1"#,
                                    cal_event.race.id as _
                                )
                                .fetch_one(&mut *transaction)
                                .await?;
                                if current_room.is_some() {
                                    transaction.commit().await?;
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content("A room was already created (another request beat you to it).")
                                    ).await?;
                                } else {
                                    match racetime_bot::create_room(
                                        &mut transaction,
                                        ctx,
                                        &racetime_host,
                                        &racetime_config.client_id,
                                        &racetime_config.client_secret,
                                        &http_client,
                                        clean_shutdown,
                                        &extra_room_senders,
                                        &cal_event,
                                        &event,
                                    ).await? {
                                        Some((_, msg, _)) => {
                                            transaction.commit().await?;
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(format!("New room created: {msg}"))
                                            ).await?;
                                        }
                                        None => {
                                            transaction.commit().await?;
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content("Could not create a new room (race may not be eligible). Please contact an organizer.")
                                            ).await?;
                                        }
                                    }
                                }
                            });
                        } else if interaction.data.id == command_ids.schedule {
                            let game = interaction.data.options.get(1).map(|option| match option.value {
                                CommandDataOptionValue::Integer(game) => i16::try_from(game).expect("game number out of range"),
                                _ => panic!("unexpected slash command option type"),
                            });

                            // Defer the response immediately to prevent timeout
                            interaction.create_response(ctx, CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()
                                .ephemeral(false)
                            )).await?;

                            if let Some((mut transaction, race, team, unscheduled_game_nums)) = check_scheduling_thread_permissions(ctx, interaction, game, false, None, true, false, SchedulingRaceFilter::Upcoming).await? {
                                let event = race.event(&mut transaction).await?;
                                let is_organizer = event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                                let was_scheduled = !matches!(race.schedule, RaceSchedule::Unscheduled);
                                if speedgaming_export::LEGACY_IMPORT_ENABLED && let Some(speedgaming_slug) = &event.speedgaming_slug {
                                    let response_content = if was_scheduled {
                                        format!("Please contact a tournament organizer to reschedule this race.")
                                    } else {
                                        MessageBuilder::default()
                                            .push("Please use <https://speedgaming.org/")
                                            .push(speedgaming_slug)
                                            .push("/submit> to schedule races for this event.")
                                            .build()
                                    };
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(response_content)
                                    ).await?;
                                    transaction.rollback().await?;
                                } else if team.is_some() || is_organizer {
                                        let start = match interaction.data.options[0].value {
                                            CommandDataOptionValue::String(ref start) => start,
                                            _ => panic!("unexpected slash command option type"),
                                        };
                                        let default_timezone = User::from_discord(&mut *transaction, interaction.user.id).await?
                                            .and_then(|user| user.timezone);
                                        let parsed = parse_timestamp(start)
                                            .map(|start| (start, None))
                                            .or_else(|| parse_natural_language_timestamp(start, default_timezone).map(|parsed| (parsed.start, Some(parsed))));
                                        if let Some((start, nl_info)) = parsed {
                                            let nl_note = nl_info.map(|parsed| {
                                                let mut note = MessageBuilder::default();
                                                note.push("-# Interpreted as ");
                                                if let Some(tz) = parsed.timezone {
                                                    note.push(tz.from_utc_datetime(&start.naive_utc()).format("%Y/%m/%d %I:%M %p %Z").to_string());
                                                    note.push(" (");
                                                    note.push(timezone_utc_offset(tz, start));
                                                    note.push(')');
                                                    if parsed.used_default_timezone {
                                                        note.push(" using your profile timezone ");
                                                        note.push_mono(tz.to_string());
                                                    }
                                                } else {
                                                    note.push(start.format("%Y/%m/%d %I:%M %p UTC").to_string());
                                                    note.push(". Set a profile timezone and reschedule or include one like `EST`, `CET`, or `Europe/Berlin` to adjust");
                                                }
                                                note.push(".\n");
                                                note.build()
                                        });
                                        if (start - Utc::now()).to_std().map_or(false, |schedule_notice| schedule_notice > Duration::from_secs(365 * 24 * 60 * 60)) {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if let French = event.language {
                                                    format!("Désolé, les races ne peuvent pas être planifiées plus d'un an à l'avance.")
                                                } else {
                                                    format!("Sorry, races cannot be scheduled more than 1 year in advance.")
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else if (start - Utc::now()).to_std().map_or(true, |schedule_notice| schedule_notice < event.min_schedule_notice) {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if event.min_schedule_notice <= Duration::default() {
                                                    if let French = event.language {
                                                        format!("Désolé mais cette date est dans le passé.")
                                                    } else {
                                                        format!("Sorry, that timestamp is in the past.")
                                                    }
                                                } else {
                                                    if let French = event.language {
                                                        format!("Désolé, les races doivent être planifiées au moins {} en avance.", French.format_duration(event.min_schedule_notice, true))
                                                    } else {
                                                        format!("Sorry, races must be scheduled at least {} in advance.", English.format_duration(event.min_schedule_notice, true))
                                                    }
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else if let Some(error) = schedule_event_start_error(&mut transaction, &race, &event, start).await? {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(error)
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else if game.is_none() && let Some((prompt, row)) = schedule_game_prompt(
                                            race.game, &race.schedule, &unscheduled_game_nums, start, nl_note.as_deref(),
                                        ) {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(prompt)
                                                .components(vec![row])
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else {
                                            apply_live_schedule(ctx, interaction, transaction, race, event, was_scheduled, start, nl_note).await?;
                                        }
                                    } else {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if let French = event.language {
                                                    "Désolé, cela n'est pas un timestamp au format de Discord. Vous pouvez utiliser <https://hammertime.cyou/> pour en générer un, ou entrer directement la date — par exemple `March 2nd 8PM UTC`, `tomorrow 15:00 EST` ou `friday 20h Europe/Paris`."
                                                } else {
                                                    "Sorry, I couldn't parse that time. Try natural english language like `friday 8pm UTC`, `tomorrow 15:00 EST`, or `friday 20:00 CET`, or use <https://hammertime.cyou/> to generate a Discord timestamp."
                                                })
                                        ).await?;
                                        transaction.rollback().await?;
                                    }
                                } else {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(if let French = event.language {
                                            "Désolé, seuls les participants de cette race et les organisateurs peuvent utiliser cette commande."
                                        } else {
                                            "Sorry, only participants in this race and organizers can use this command."
                                        })
                                    ).await?;
                                    transaction.rollback().await?;
                                }
                            }
                        } else if interaction.data.id == command_ids.result_async {
                            result_async_command(ctx, &interaction).await?;
                        } else if interaction.data.id == command_ids.forfeit_async {
                            forfeit_async_command(ctx, &interaction).await?;
                        } else if interaction.data.id == command_ids.schedule_async {
                            // Acknowledge before database and permission checks; errors and private
                            // room links must remain visible only to the caller.
                            interaction.create_response(ctx, CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                            )).await?;
                            let game = interaction.data.options.get(1).map(|option| match option.value {
                                CommandDataOptionValue::Integer(game) => i16::try_from(game).expect("game number out of range"),
                                _ => panic!("unexpected slash command option type"),
                            });
                            if let Some((mut transaction, mut race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, game, true, None, true, false, SchedulingRaceFilter::UnplayedAsyncPart).await? {
                                let event = race.event(&mut transaction).await?;
                                let is_organizer = event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                                let was_scheduled = !matches!(race.schedule, RaceSchedule::Unscheduled);
                                if !race.supports_async() {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content("Custom matches can only be scheduled as live races.")
                                    ).await?;
                                    transaction.rollback().await?;
                                } else if event.automated_asyncs && event.discord_async_channel.is_none() {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(if let French = event.language {
                                            format!("Désolé, la planification automatique des asyncs est mal configurée pour cet événement (canal Discord manquant). Merci de contacter un organisateur du tournoi.")
                                        } else {
                                            format!("Sorry, automated async scheduling is misconfigured for this event (missing Discord channel). Please contact a tournament organizer.")
                                        })
                                    ).await?;
                                    transaction.rollback().await?;
                                } else if speedgaming_export::LEGACY_IMPORT_ENABLED && let Some(speedgaming_slug) = &event.speedgaming_slug {
                                    let response_content = if was_scheduled {
                                        format!("Please contact a tournament organizer to reschedule this race.")
                                    } else {
                                        MessageBuilder::default()
                                            .push("Please use <https://speedgaming.org/")
                                            .push(speedgaming_slug)
                                            .push("/submit> to schedule races for this event.")
                                            .build()
                                    };
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(response_content)
                                    ).await?;
                                    transaction.rollback().await?;
                                } else if team.is_some() && event.asyncs_allowed() || is_organizer {
                                        if let Some(ref team) = team {
                                            let async_part = async_part_for_team(&race, team).expect("participant team missing from race entrants");
                                            if async_part_has_been_played(&mut transaction, &race, async_part).await? {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(if let Some(game) = race.game {
                                                        format!("Sorry, your part of Game {game} has already started and can no longer be rescheduled.")
                                                    } else {
                                                        "Sorry, your part of this async has already started and can no longer be rescheduled.".to_owned()
                                                    })
                                                ).await?;
                                                transaction.rollback().await?;
                                                return Ok(())
                                            }
                                        }
                                        let start = match interaction.data.options[0].value {
                                            CommandDataOptionValue::String(ref start) => start,
                                            _ => panic!("unexpected slash command option type"),
                                        };
                                        let default_timezone = User::from_discord(&mut *transaction, interaction.user.id).await?
                                            .and_then(|user| user.timezone);
                                        let parsed = parse_timestamp(start)
                                            .map(|start| (start, None))
                                            .or_else(|| parse_natural_language_timestamp(start, default_timezone).map(|parsed| (parsed.start, Some(parsed))));
                                        if let Some((start, nl_info)) = parsed {
                                            let nl_note = nl_info.map(|parsed| {
                                                let mut note = MessageBuilder::default();
                                                note.push("-# Interpreted as ");
                                                if let Some(tz) = parsed.timezone {
                                                    note.push(tz.from_utc_datetime(&start.naive_utc()).format("%Y/%m/%d %I:%M %p %Z").to_string());
                                                    note.push(" (");
                                                    note.push(timezone_utc_offset(tz, start));
                                                    note.push(')');
                                                    if parsed.used_default_timezone {
                                                        note.push(" using your profile timezone ");
                                                        note.push_mono(tz.to_string());
                                                    }
                                                } else {
                                                    note.push(start.format("%Y/%m/%d %I:%M %p UTC").to_string());
                                                    note.push(". Set a profile timezone or include one like `EST`, `CET`, or `Europe/Berlin` to adjust");
                                                }
                                                note.push(".\n");
                                                note.build()
                                        });
                                        if (start - Utc::now()).to_std().map_or(false, |schedule_notice| schedule_notice > Duration::from_secs(365 * 24 * 60 * 60)) {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if let French = event.language {
                                                    format!("Désolé, les races ne peuvent pas être planifiées plus d'un an à l'avance.")
                                                } else {
                                                    format!("Sorry, races cannot be scheduled more than 1 year in advance.")
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else if (start - Utc::now()).to_std().map_or(true, |schedule_notice| schedule_notice < event.min_schedule_notice) {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if event.min_schedule_notice <= Duration::default() {
                                                    if let French = event.language {
                                                        format!("Désolé mais cette date est dans le passé.")
                                                    } else {
                                                        format!("Sorry, that timestamp is in the past.")
                                                    }
                                                } else {
                                                    if let French = event.language {
                                                        format!("Désolé, les races doivent être planifiées au moins {} en avance.", French.format_duration(event.min_schedule_notice, true))
                                                    } else {
                                                        format!("Sorry, races must be scheduled at least {} in advance.", English.format_duration(event.min_schedule_notice, true))
                                                    }
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else if let Some(error) = schedule_event_start_error(&mut transaction, &race, &event, start).await? {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(error)
                                            ).await?;
                                            transaction.rollback().await?;
                                        } else {
                                            let (kind, was_scheduled) = match race.entrants {
                                                Entrants::Two([Entrant::MidosHouseTeam(ref team1), Entrant::MidosHouseTeam(ref team2)]) => {
                                                    if team.as_ref().is_some_and(|team| team1 == team) {
                                                        let was_scheduled = race.schedule.set_async_start1(start).is_some();
                                                        race.schedule_updated_at = Some(Utc::now());
                                                        race.save(&mut transaction).await?;
                                                        (cal::EventKind::Async1, was_scheduled)
                                                    } else if team.as_ref().is_some_and(|team| team2 == team) {
                                                        let was_scheduled = race.schedule.set_async_start2(start).is_some();
                                                        race.schedule_updated_at = Some(Utc::now());
                                                        race.save(&mut transaction).await?;
                                                        (cal::EventKind::Async2, was_scheduled)
                                                    } else {
                                                        interaction.edit_response(ctx, EditInteractionResponse::new()
                                                            .content("Sorry, only participants in this race can use this command for now. Please contact TreZ to edit the schedule.") //TODO allow TOs to schedule as async (with team parameter)
                                                        ).await?;
                                                        transaction.rollback().await?;
                                                        return Ok(())
                                                    }
                                                }
                                                Entrants::Three([Entrant::MidosHouseTeam(ref team1), Entrant::MidosHouseTeam(ref team2), Entrant::MidosHouseTeam(ref team3)]) => {
                                                    if team.as_ref().is_some_and(|team| team1 == team) {
                                                        let was_scheduled = race.schedule.set_async_start1(start).is_some();
                                                        race.schedule_updated_at = Some(Utc::now());
                                                        race.save(&mut transaction).await?;
                                                        (cal::EventKind::Async1, was_scheduled)
                                                    } else if team.as_ref().is_some_and(|team| team2 == team) {
                                                        let was_scheduled = race.schedule.set_async_start2(start).is_some();
                                                        race.schedule_updated_at = Some(Utc::now());
                                                        race.save(&mut transaction).await?;
                                                        (cal::EventKind::Async2, was_scheduled)
                                                    } else if team.as_ref().is_some_and(|team| team3 == team) {
                                                        let was_scheduled = race.schedule.set_async_start3(start).is_some();
                                                        race.schedule_updated_at = Some(Utc::now());
                                                        race.save(&mut transaction).await?;
                                                        (cal::EventKind::Async3, was_scheduled)
                                                    } else {
                                                        interaction.edit_response(ctx, EditInteractionResponse::new()
                                                            .content("Sorry, only participants in this race can use this command for now. Please contact TreZ to edit the schedule.") //TODO allow TOs to schedule as async (with team parameter)
                                                        ).await?;
                                                        transaction.rollback().await?;
                                                        return Ok(())
                                                    }
                                                }
                                                _ => panic!("tried to schedule race with not 2 or 3 MH teams as async"),
                                            };
                                            let cal_event = cal::Event { race, kind };
                                            let room_open_lead_time = cal_event.room_open_lead_time(&mut transaction, &event).await?;
                                            if start - Utc::now() <= room_open_lead_time {
                                                let (http_client, new_room_lock, racetime_host, racetime_config, clean_shutdown, extra_room_senders) = {
                                                    let data = ctx.data.read().await;
                                                    (
                                                        data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                                                        data.get::<NewRoomLock>().expect("new room lock missing from Discord context").clone(),
                                                        data.get::<RacetimeHost>().expect("racetime.gg host missing from Discord context").clone(),
                                                        data.get::<ConfigRaceTime>().expect("racetime.gg config missing from Discord context").clone(),
                                                        data.get::<CleanShutdown>().expect("clean shutdown state missing from Discord context").clone(),
                                                        data.get::<GlobalState>().expect("global state missing from Discord context").extra_room_senders.clone(),
                                                    )
                                                };
                                                lock!(new_room_lock = new_room_lock; {
                                                    let mut private_room_message = None;
                                                    let should_post_regular_response = if let Some((is_room_url, mut msg, _notification_channel)) = racetime_bot::create_room(&mut transaction, ctx, &racetime_host, &racetime_config.client_id, &racetime_config.client_secret, &http_client, clean_shutdown, &extra_room_senders, &cal_event, &event).await? {
                                                        if is_room_url && cal_event.is_private_async_part() {
                                                            msg = match cal_event.race.entrants {
                                                                Entrants::Two(_) => format!("unlisted room for first async half: {msg}"),
                                                                Entrants::Three(_) => format!("unlisted room for first/second async part: {msg}"),
                                                                _ => format!("unlisted room for async part: {msg}"),
                                                            };
                                                            if let Some(channel) = event.discord_organizer_channel {
                                                                channel.say(ctx, &msg).await?;
                                                            } else {
                                                                // DM Ad
                                                                ADMIN_USER.create_dm_channel(ctx).await?.say(ctx, &msg).await?;
                                                            }
                                                        } else {
                                                            if let Some(channel) = event.discord_race_room_channel {
                                                                if let Err(e) = channel.send_message(ctx, CreateMessage::default().content(&msg).allowed_mentions(CreateAllowedMentions::default())).await {
                                                                    eprintln!("Failed to post race message to Discord race room channel: {}", e);
                                                                }
                                                            }
                                                        }
                                                        if cal_event.is_private_async_part() {
                                                            private_room_message = Some(msg);
                                                            true
                                                        } else {
                                                            finish_deferred_public_response(ctx, interaction, msg, None).await?;
                                                            false
                                                        }
                                                    } else {
                                                        true
                                                    };
                                                    if should_post_regular_response {
                                                        let mut response_content = MessageBuilder::default();
                                                        if let Some(ref note) = nl_note {
                                                            response_content.push(note);
                                                        }
                                                        response_content.push(if let Entrants::Two(_) = cal_event.race.entrants { "Your half of " } else { "Your part of " });
                                                        response_content.push(if let Some(game) = cal_event.race.game { format!("game {game}") } else { format!("this race") });
                                                        response_content.push(if was_scheduled { " has been rescheduled for " } else { " is now scheduled for " });
                                                        response_content.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                                                        let response_content = response_content
                                                            .push(". The async thread will be opened momentarily.")
                                                            .build();
                                                        finish_deferred_public_response(ctx, interaction, response_content, private_room_message).await?;
                                                    }
                                                    transaction.commit().await?;
                                                });

                                                // Update volunteer post if this was a reschedule
                                                if was_scheduled {
                                                    let pool = {
                                                        let data = ctx.data.read().await;
                                                        data.get::<DbPool>().expect("database connection pool missing from Discord context").clone()
                                                    };
                                                    let _ = volunteer_requests::update_volunteer_post_for_race(
                                                        &pool,
                                                        ctx,
                                                        cal_event.race.id,
                                                    ).await;

                                                    // Send reschedule notification DMs to volunteers
                                                    let mut transaction = pool.begin().await?;
                                                    let signups = event::roles::Signup::for_race(&mut transaction, cal_event.race.id).await?;
                                                    let affected_signups: Vec<_> = signups.iter()
                                                        .filter(|s| matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed))
                                                        .collect();

                                                    // Build race description
                                                    let race_description = if cal_event.race.is_qualifier {
                                                        match (&cal_event.race.round, &cal_event.race.phase) {
                                                            (Some(round), _) => round.clone(),
                                                            (None, Some(phase)) => phase.clone(),
                                                            (None, None) => "Qualifier".to_string(),
                                                        }
                                                    } else {
                                                        match &cal_event.race.entrants {
                                                            Entrants::Two([team1, team2]) => format!("{} vs {}",
                                                                match team1 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team2 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                }
                                                            ),
                                                            Entrants::Three([team1, team2, team3]) => format!("{} vs {} vs {}",
                                                                match team1 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team2 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team3 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                }
                                                            ),
                                                            _ => cal_event.race.round.clone().or_else(|| cal_event.race.phase.clone()).unwrap_or_else(|| "Race".to_string()),
                                                        }
                                                    };

                                                    // Send DM to each affected volunteer
                                                    for signup in affected_signups {
                                                        if let Ok(Some(user)) = User::from_id(&mut *transaction, signup.user_id).await {
                                                            if let Some(discord) = user.discord {
                                                                let discord_user_id = UserId::new(discord.id.get());

                                                                let mut msg = MessageBuilder::default();
                                                                msg.push("**Race Rescheduled**\n\n");
                                                                msg.push("The race ");
                                                                msg.push_mono(&race_description);
                                                                msg.push(" in ");
                                                                msg.push(&event.display_name);
                                                                msg.push(" has been rescheduled.\n\n");
                                                                msg.push("**New time:** ");
                                                                msg.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                                                                msg.push("\n\n");
                                                                msg.push("If you're no longer available, you can withdraw your signup using the button below or on the website: <");
                                                                msg.push(&format!("{}/event/{}/{}/races/{}/signups",
                                                                    base_uri(), cal_event.race.series.slug(), cal_event.race.event, u64::from(cal_event.race.id)));
                                                                msg.push(">");

                                                                // Create withdraw button
                                                                let button = CreateButton::new(format!("volunteer_withdraw_{}", u64::from(signup.id)))
                                                                    .label("Withdraw Signup")
                                                                    .style(ButtonStyle::Danger);
                                                                let row = CreateActionRow::Buttons(vec![button]);

                                                                // Send DM
                                                                if let Ok(dm_channel) = discord_user_id.create_dm_channel(ctx).await {
                                                                    if let Err(e) = dm_channel.send_message(ctx,
                                                                        CreateMessage::new()
                                                                            .content(msg.build())
                                                                            .components(vec![row])
                                                                    ).await {
                                                                        eprintln!("Failed to send reschedule notification DM to user {}: {}", signup.user_id, e);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }

                                                    transaction.commit().await?;
                                                }
                                            } else {
                                                cal_event.race.save(&mut transaction).await?;
                                                let overlapping_maintenance_windows = if let RaceHandleMode::RaceTime = cal_event.should_create_room(&mut transaction, &event).await? {
                                                    sqlx::query_as!(Range::<DateTime<Utc>>, r#"SELECT start, end_time AS "end" FROM racetime_maintenance WHERE start < $1 AND end_time > $2"#, start + event.series.default_race_duration(), start - room_open_lead_time).fetch_all(&mut *transaction).await?
                                                } else {
                                                    Vec::default()
                                                };
                                                transaction.commit().await?;

                                                // Update volunteer post if this was a reschedule
                                                if was_scheduled {
                                                    let pool = {
                                                        let data = ctx.data.read().await;
                                                        data.get::<DbPool>().expect("database connection pool missing from Discord context").clone()
                                                    };
                                                    let _ = volunteer_requests::update_volunteer_post_for_race(
                                                        &pool,
                                                        ctx,
                                                        cal_event.race.id,
                                                    ).await;

                                                    // Send reschedule notification DMs to volunteers
                                                    let mut transaction = pool.begin().await?;
                                                    let signups = event::roles::Signup::for_race(&mut transaction, cal_event.race.id).await?;
                                                    let affected_signups: Vec<_> = signups.iter()
                                                        .filter(|s| matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed))
                                                        .collect();

                                                    // Build race description
                                                    let race_description = if cal_event.race.is_qualifier {
                                                        match (&cal_event.race.round, &cal_event.race.phase) {
                                                            (Some(round), _) => round.clone(),
                                                            (None, Some(phase)) => phase.clone(),
                                                            (None, None) => "Qualifier".to_string(),
                                                        }
                                                    } else {
                                                        match &cal_event.race.entrants {
                                                            Entrants::Two([team1, team2]) => format!("{} vs {}",
                                                                match team1 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team2 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                }
                                                            ),
                                                            Entrants::Three([team1, team2, team3]) => format!("{} vs {} vs {}",
                                                                match team1 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team2 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                },
                                                                match team3 {
                                                                    Entrant::MidosHouseTeam(team) => team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into()).into_owned(),
                                                                    Entrant::Named { name, .. } => name.clone(),
                                                                    Entrant::Discord { .. } => "Discord User".to_string(),
                                                                }
                                                            ),
                                                            _ => cal_event.race.round.clone().or_else(|| cal_event.race.phase.clone()).unwrap_or_else(|| "Race".to_string()),
                                                        }
                                                    };

                                                    // Send DM to each affected volunteer
                                                    for signup in affected_signups {
                                                        if let Ok(Some(user)) = User::from_id(&mut *transaction, signup.user_id).await {
                                                            if let Some(discord) = user.discord {
                                                                let discord_user_id = UserId::new(discord.id.get());

                                                                let mut msg = MessageBuilder::default();
                                                                msg.push("**Race Rescheduled**\n\n");
                                                                msg.push("The race ");
                                                                msg.push_mono(&race_description);
                                                                msg.push(" in ");
                                                                msg.push(&event.display_name);
                                                                msg.push(" has been rescheduled.\n\n");
                                                                msg.push("**New time:** ");
                                                                msg.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                                                                msg.push("\n\n");
                                                                msg.push("If you're no longer available, you can withdraw your signup using the button below or on the website: <");
                                                                msg.push(&format!("{}/event/{}/{}/races/{}/signups",
                                                                    base_uri(), cal_event.race.series.slug(), cal_event.race.event, u64::from(cal_event.race.id)));
                                                                msg.push(">");

                                                                // Create withdraw button
                                                                let button = CreateButton::new(format!("volunteer_withdraw_{}", u64::from(signup.id)))
                                                                    .label("Withdraw Signup")
                                                                    .style(ButtonStyle::Danger);
                                                                let row = CreateActionRow::Buttons(vec![button]);

                                                                // Send DM
                                                                if let Ok(dm_channel) = discord_user_id.create_dm_channel(ctx).await {
                                                                    if let Err(e) = dm_channel.send_message(ctx,
                                                                        CreateMessage::new()
                                                                            .content(msg.build())
                                                                            .components(vec![row])
                                                                    ).await {
                                                                        eprintln!("Failed to send reschedule notification DM to user {}: {}", signup.user_id, e);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }

                                                    transaction.commit().await?;
                                                }

                                                let response_content = if_chain! {
                                                    if let French = event.language;
                                                    if cal_event.race.game.is_none();
                                                    if overlapping_maintenance_windows.is_empty();
                                                    then {
                                                        MessageBuilder::default()
                                                            .push("La partie de votre async a été planifiée pour le ")
                                                            .push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime)
                                                            .push('.')
                                                            .build()
                                                    } else {
                                                        let mut response_content = MessageBuilder::default();
                                                        response_content.push(if let Entrants::Two(_) = cal_event.race.entrants { "Your half of " } else { "Your part of " });
                                                        response_content.push(if let Some(game) = cal_event.race.game { format!("game {game}") } else { format!("this race") });
                                                        response_content.push(if was_scheduled { " has been rescheduled for " } else { " is now scheduled for " });
                                                        response_content.push_timestamp(start, serenity_utils::message::TimestampStyle::LongDateTime);
                                                        response_content.push('.');
                                                        for window in overlapping_maintenance_windows {
                                                            response_content.push_line("");
                                                            response_content.push_bold("Warning:");
                                                            if let Entrants::Two(_) = cal_event.race.entrants {
                                                                response_content.push(" this async half may overlap with racetime.gg maintenance planned for ");
                                                            } else {
                                                                response_content.push(" this async part may overlap with racetime.gg maintenance planned for ");
                                                            }
                                                            response_content.push_timestamp(window.start, serenity_utils::message::TimestampStyle::ShortDateTime);
                                                            response_content.push(" until ");
                                                            response_content.push_timestamp(window.end, serenity_utils::message::TimestampStyle::ShortDateTime);
                                                            response_content.push('.');
                                                        }
                                                        response_content.build()
                                                    }
                                                };
                                                let response_content = if let Some(ref note) = nl_note {
                                                    format!("{}{}", note, response_content)
                                                } else {
                                                    response_content
                                                };
                                                finish_deferred_public_response(ctx, interaction, response_content, None).await?;
                                            }
                                        }
                                    } else {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(if let French = event.language {
                                                        "Désolé, cela n'est pas un timestamp au format de Discord. Vous pouvez utiliser <https://hammertime.cyou/> pour en générer un, ou entrer directement la date — par exemple `vendredi 20h UTC`, `demain 15h EST` ou `vendredi 20h Europe/Paris`."
                                                    } else {
                                                        "Sorry, I couldn't parse that time. Try natural language like `friday 8pm UTC`, `tomorrow 15:00 EST`, or `friday 20:00 Europe/Berlin`, or use <https://hammertime.cyou/> to generate a Discord timestamp."
                                                    })
                                        ).await?;
                                        transaction.rollback().await?;
                                    }
                                } else {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(if event.asyncs_allowed() && race.supports_async() {
                                            if let French = event.language {
                                                "Désolé, seuls les participants de cette race et les organisateurs peuvent utiliser cette commande."
                                            } else {
                                                "Sorry, only participants in this race and organizers can use this command."
                                            }
                                        } else {
                                            "Sorry, asyncing races is not allowed for this event."
                                        })
                                    ).await?;
                                    transaction.rollback().await?;
                                }
                            }
                        } else if interaction.data.id == command_ids.schedule_remove {
                            let game = interaction.data.options.get(0).map(|option| match option.value {
                                CommandDataOptionValue::Integer(game) => i16::try_from(game).expect("game number out of range"),
                                _ => panic!("unexpected slash command option type"),
                            });
                            interaction.create_response(ctx, CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()
                                .ephemeral(false)
                            )).await?;
                            if let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, game, true, None, true, false, SchedulingRaceFilter::UnplayedAsyncPart).await? {
                                let event = race.event(&mut transaction).await?;
                                let is_organizer = event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                                if speedgaming_export::LEGACY_IMPORT_ENABLED && event.speedgaming_slug.is_some() {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content("Please contact a tournament organizer to reschedule this race.")
                                    ).await?;
                                    transaction.rollback().await?;
                                } else if team.is_some() || is_organizer {
                                    match race.schedule {
                                        RaceSchedule::Unscheduled => {
                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if let French = event.language {
                                                    "Désolé, cette race n'a pas de date de début prévue."
                                                } else {
                                                    "Sorry, this race already doesn't have a starting time."
                                                })
                                            ).await?;
                                            transaction.rollback().await?;
                                        }
                                        RaceSchedule::Live { .. } => {
                                            let delay_choice = event::stream_delay::StreamDelayChoice::scheduled_for_event(&event);
                                            if delay_choice.is_some() {
                                                event::stream_delay::lock_event(&mut transaction, event.series, &event.event).await?;
                                            }
                                            sqlx::query!("UPDATE races SET start = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                            if let Some(choice) = delay_choice {
                                                event::stream_delay::synchronize(&mut transaction, &event, choice).await?;
                                            }
                                            // Delete Discord scheduled event
                                            let mut race_mut = race.clone();
                                            if let Err(e) = crate::discord_scheduled_events::delete_discord_scheduled_event(ctx, &mut transaction, &mut race_mut, &event).await {
                                                eprintln!("Failed to delete Discord scheduled event for race {}: {}", race.id, e);
                                            }
                                            if race_mut.discord_scheduled_event_id.is_none() && race.discord_scheduled_event_id.is_some() {
                                                // Event was deleted, update only discord_scheduled_event_id to avoid overwriting the start = NULL we just set
                                                sqlx::query!("UPDATE races SET discord_scheduled_event_id = NULL WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                            }
                                            transaction.commit().await?;

                                            // Send "race unscheduled" DMs to confirmed volunteers
                                            {
                                                let pool = ctx.data.read().await.get::<DbPool>()
                                                    .expect("database connection pool missing from Discord context").clone();
                                                let mut tx = pool.begin().await?;
                                                let affected_signups: Vec<_> = event::roles::Signup::for_race(&mut tx, race.id).await
                                                    .unwrap_or_default()
                                                    .into_iter()
                                                    .filter(|s| matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed))
                                                    .collect();
                                                if !affected_signups.is_empty() {
                                                    if let Ok(description) = race.notification_description(&mut tx).await {
                                                        for signup in &affected_signups {
                                                            if let Ok(Some(user)) = User::from_id(&mut *tx, signup.user_id).await {
                                                                if let Some(discord) = user.discord {
                                                                    let discord_user_id = UserId::new(discord.id.get());
                                                                    let mut msg = MessageBuilder::default();
                                                                    msg.push("**Race Unscheduled**\n\nThe race ");
                                                                    msg.push_mono(&description);
                                                                    msg.push(" in ");
                                                                    msg.push(&event.display_name);
                                                                    msg.push(" had to be rescheduled. You will be informed once a new start time is set.");
                                                                    if let Ok(dm) = discord_user_id.create_dm_channel(ctx).await {
                                                                        let _ = dm.say(ctx, msg.build()).await;
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                // tx dropped without commit (read-only queries only)
                                            }

                                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                                .content(if let Some(game) = race.game {
                                                    format!("Game {game}'s starting time has been removed from the schedule.")
                                                } else {
                                                    if let French = event.language {
                                                        format!("L'horaire pour cette race ou cette async a été correctement retirée.")
                                                    } else {
                                                        format!("This race's starting time has been removed from the schedule.")
                                                    }
                                                })
                                            ).await?;
                                        }
                                        RaceSchedule::Async { .. } => {
                                            if let Some(ref team) = team {
                                                let async_part = async_part_for_team(&race, team).expect("participant team missing from race entrants");
                                                if async_part_has_been_played(&mut transaction, &race, async_part).await? {
                                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                                        .content(if let Some(game) = race.game {
                                                            format!("Sorry, your part of Game {game} has already started and can no longer be removed from the schedule.")
                                                        } else {
                                                            "Sorry, your part of this async has already started and can no longer be removed from the schedule.".to_owned()
                                                        })
                                                    ).await?;
                                                    transaction.rollback().await?;
                                                    return Ok(())
                                                }
                                            }
                                            match race.entrants {
                                            Entrants::Two([Entrant::MidosHouseTeam(ref team1), Entrant::MidosHouseTeam(ref team2)]) => {
                                                if team.as_ref().is_some_and(|team| team1 == team) {
                                                    sqlx::query!("UPDATE races SET async_start1 = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                                } else if team.as_ref().is_some_and(|team| team2 == team) {
                                                    sqlx::query!("UPDATE races SET async_start2 = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                                } else {
                                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                                        .content("Sorry, only participants in this race can use this command for now. Please contact TreZ to edit the schedule.") //TODO allow TOs to edit asynced schedules (with team parameter)
                                                    ).await?;
                                                    transaction.rollback().await?;
                                                    return Ok(())
                                                }
                                                transaction.commit().await?;
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(if let Some(game) = race.game {
                                                        format!("The starting time for your half of game {game} has been removed from the schedule.")
                                                    } else {
                                                        format!("The starting time for your half of this race has been removed from the schedule.")
                                                    })
                                                ).await?;
                                            }
                                            Entrants::Three([Entrant::MidosHouseTeam(ref team1), Entrant::MidosHouseTeam(ref team2), Entrant::MidosHouseTeam(ref team3)]) => {
                                                if team.as_ref().is_some_and(|team| team1 == team) {
                                                    sqlx::query!("UPDATE races SET async_start1 = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                                } else if team.as_ref().is_some_and(|team| team2 == team) {
                                                    sqlx::query!("UPDATE races SET async_start2 = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                                } else if team.as_ref().is_some_and(|team| team3 == team) {
                                                    sqlx::query!("UPDATE races SET async_start3 = NULL, schedule_updated_at = NOW() WHERE id = $1", race.id as _).execute(&mut *transaction).await?;
                                                } else {
                                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                                        .content("Sorry, only participants in this race can use this command for now. Please contact TreZ to edit the schedule.") //TODO allow TOs to edit asynced schedules (with team parameter)
                                                    ).await?;
                                                    transaction.rollback().await?;
                                                    return Ok(())
                                                }
                                                transaction.commit().await?;
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(if let Some(game) = race.game {
                                                        format!("The starting time for your part of game {game} has been removed from the schedule.")
                                                    } else {
                                                        format!("The starting time for your part of this race has been removed from the schedule.")
                                                    })
                                                ).await?;
                                            }
                                                _ => panic!("found race with not 2 or 3 MH teams scheduled as async"),
                                            }
                                        }
                                    }
                                } else {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(if let French = event.language {
                                            "Désolé, seuls les participants de cette race et les organisateurs peuvent utiliser cette commande."
                                        } else {
                                            "Sorry, only participants in this race and organizers can use this command."
                                        })
                                    ).await?;
                                    transaction.rollback().await?;
                                }
                            }
                        } else if Some(interaction.data.id) == command_ids.second {
                            defer_interaction(ctx, interaction, false).await?;
                            if let Some((_, mut race, draft_kind, msg_ctx)) = check_draft_permissions(ctx, interaction, true).await? {
                                match draft_kind {
                                    draft::Kind::RslS7 => {
                                        let settings = &mut race.draft.as_mut().unwrap().settings;
                                        let lite = interaction.data.options.get(0).map(|option| match option.value {
                                            CommandDataOptionValue::Boolean(lite) => lite,
                                            _ => panic!("unexpected slash command option type"),
                                        });
                                        if settings.get("lite_ok").map(|lite_ok| &**lite_ok).unwrap_or("no") == "ok" {
                                            let mut transaction = msg_ctx.into_transaction();
                                            if let Some(lite) = lite {
                                                settings.insert(Cow::Borrowed("preset"), Cow::Borrowed(if lite { "lite" } else { "league" }));
                                                sqlx::query!("UPDATE races SET draft_state = $1 WHERE id = $2", Json(race.draft.as_ref().unwrap()) as _, race.id as _).execute(&mut *transaction).await?;
                                                transaction.commit().await?;
                                            } else {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content(MessageBuilder::default().push("Sorry, please specify the ").push_mono("lite").push(" parameter.").build())
                                                ).await?;
                                                transaction.rollback().await?;
                                                return Ok(())
                                            }
                                        } else {
                                            if lite.is_some_and(identity) {
                                                //TODO different error messages depending on which player(s) didn't opt into RSL-Lite
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Sorry, either you or your opponent didn't opt into RSL-Lite.")
                                                ).await?;
                                                return Ok(())
                                            }
                                        }
                                    }
                                    draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4 | draft::Kind::TournoiFrancoS5 => {
                                        let settings = &mut race.draft.as_mut().unwrap().settings;
                                        let mq = interaction.data.options.get(0).map(|option| match option.value {
                                            CommandDataOptionValue::Integer(mq) => u8::try_from(mq).expect("MQ count out of range"),
                                            _ => panic!("unexpected slash command option type"),
                                        });
                                        if settings.get("mq_ok").map(|mq_ok| &**mq_ok).unwrap_or("no") == "ok" {
                                            let mut transaction = msg_ctx.into_transaction();
                                            if let Some(mq) = mq {
                                                settings.insert(Cow::Borrowed("mq_dungeons_count"), Cow::Owned(mq.to_string()));
                                                sqlx::query!("UPDATE races SET draft_state = $1 WHERE id = $2", Json(race.draft.as_ref().unwrap()) as _, race.id as _).execute(&mut *transaction).await?;
                                                transaction.commit().await?;
                                            } else {
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Désolé, veuillez entrer le nombre de donjons MQ d'abord.")
                                                ).await?;
                                                transaction.rollback().await?;
                                                return Ok(())
                                            }
                                        } else {
                                            if mq.is_some_and(|mq| mq != 0) {
                                                //TODO different error messages depending on which player(s) didn't opt into MQ
                                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                                    .content("Désolé, mais l'un d'entre vous n'a pas choisi les donjons MQ.")
                                                ).await?;
                                                return Ok(())
                                            }
                                        }
                                    }
                                    draft::Kind::S7 | draft::Kind::MultiworldS3 | draft::Kind::MultiworldS4 | draft::Kind::MultiworldS5 | draft::Kind::PickOnly { .. } | draft::Kind::BanPick { .. } | draft::Kind::BanOnly { .. } => {}
                                }
                                draft_action(ctx, interaction, draft::Action::GoFirst(false), None, true).await?;
                            }
                        } else if Some(interaction.data.id) == command_ids.skip {
                            draft_action(ctx, interaction, draft::Action::Skip, None, false).await?;
                        } else if interaction.data.id == command_ids.status {
                            if let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, None, true, None, false, true, SchedulingRaceFilter::Upcoming).await? {
                                let event = race.event(&mut transaction).await?;
                                if let Some(draft_kind) = event.draft_kind() {
                                    if let Some(ref draft) = race.draft {
                                        let participant = team.is_some();
                                        let mut msg_ctx = draft::MessageContext::Discord {
                                            teams: race.teams().cloned().collect(),
                                            team: team.unwrap_or_else(Team::dummy),
                                            transaction, guild_id, command_ids,
                                        };
                                        let mut step = draft.next_step(&draft_kind, race.game, &mut msg_ctx).await?;
                                        let mut transaction = msg_ctx.into_transaction();
                                        racetime_bot::baselines::format_draft_step(&event, &race, &mut step, &mut transaction).await?;
                                        let response_content = MessageBuilder::default().push(step.message).build();
                                        let mut response = CreateInteractionResponseMessage::new()
                                            .ephemeral(true)
                                            .content(response_content);
                                        if participant && draft_kind.uses_button_draft() && !matches!(step.kind, draft::StepKind::Done(_)) {
                                            response = response.button(CreateButton::new("draft_resume").label("Show draft buttons"));
                                        }
                                        interaction.create_response(ctx, CreateInteractionResponse::Message(response)).await?;
                                        transaction.commit().await?;
                                    } else {
                                        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                            .ephemeral(true)
                                            .content("Sorry, this race's settings draft has not been initialized. Please contact a tournament organizer to fix this.")
                                        )).await?;
                                        transaction.rollback().await?;
                                    }
                                } else {
                                    interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                        .ephemeral(true)
                                        .content("Sorry, this command is currently only available for events with settings drafts.") //TODO
                                    )).await?;
                                    transaction.rollback().await?;
                                }
                            }
                        } else if interaction.data.id == command_ids.watch_roles {
                            let watch_party_channel = match interaction.data.options[0].value {
                                CommandDataOptionValue::Channel(channel) => channel,
                                _ => panic!("unexpected slash command option type"),
                            };
                            let race_rooms_channel = match interaction.data.options[1].value {
                                CommandDataOptionValue::Channel(channel) => channel,
                                _ => panic!("unexpected slash command option type"),
                            };
                            guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(false)
                                .name("restream watcher")
                                .permissions(Permissions::empty())
                            ).await?;
                            let watch_party_role = guild_id.create_role(ctx, EditRole::new()
                                .hoist(false)
                                .mentionable(true)
                                .name("watch party watcher")
                                .permissions(Permissions::empty())
                            ).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(false)
                                .content(MessageBuilder::default()
                                    .push("Click a button below to get notified when a restream or Discord watch party is about to start. Click again to remove it. Multiple selections allowed. If you start watching a race in ")
                                    .mention(&watch_party_channel)
                                    .push(", please ping ")
                                    .mention(&watch_party_role)
                                    .push(". To get notified for ")
                                    .push_italic("all")
                                    .push(" matches, set notifications for ")
                                    .mention(&race_rooms_channel)
                                    .push(" to all messages.")
                                    .build()
                                )
                                .button(CreateButton::new("watchrole_restream").label("restream watcher"))
                                .button(CreateButton::new("watchrole_party").label("watch party watcher"))
                            )).await?;
                        } else if Some(interaction.data.id) == command_ids.yes {
                            draft_action(ctx, interaction, draft::Action::BooleanChoice(true), None, false).await?;
                        } else {
                            panic!("unexpected slash command")
                        }
                    }
                }
                Interaction::Component(interaction) => match &*interaction.data.custom_id {
                    // All async buttons (async_ready, async_start_countdown, async_finish,
                    // async_forfeit, etc.) handled by catch-all via dispatch_button
                    "pronouns_he" => {
                        let member = interaction.member.clone().expect("/pronoun-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "he/him").expect("missing 'he/him' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "pronouns_she" => {
                        let member = interaction.member.clone().expect("/pronoun-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "she/her").expect("missing 'she/her' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "pronouns_they" => {
                        let member = interaction.member.clone().expect("/pronoun-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "they/them").expect("missing 'they/them' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "pronouns_other" => {
                        let member = interaction.member.clone().expect("/pronoun-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "other pronouns").expect("missing 'other pronouns' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "racingrole" => {
                        let member = interaction.member.clone().expect("/racing-role called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "racing").expect("missing 'racing' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "watchrole_restream" => {
                        let member = interaction.member.clone().expect("/watch-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "restream watcher").expect("missing 'restream watcher' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    "watchrole_party" => {
                        let member = interaction.member.clone().expect("/watch-roles called outside of a guild");
                        let role = member.guild_id.roles(ctx).await?.into_values().find(|role| role.name == "watch party watcher").expect("missing 'watch party watcher' role");
                        if member.roles(ctx).expect("failed to look up member roles").contains(&role) {
                            member.remove_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role removed.")
                            )).await?;
                        } else {
                            member.add_role(ctx, role).await?;
                            interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .content("Role added.")
                            )).await?;
                        }
                    }
                    custom_id => if let Some(page) = custom_id.strip_prefix("ban_page_") {
                        send_draft_settings_page(ctx, interaction, "ban", page.parse().unwrap()).await?;
                    } else if let Some(setting) = custom_id.strip_prefix("ban_setting_") {
                        draft_action(ctx, interaction, draft::Action::Ban { setting: setting.to_owned() }, None, false).await?;
                    } else if let Some(page) = custom_id.strip_prefix("draft_page_") {
                        send_draft_settings_page(ctx, interaction, "draft", page.parse().unwrap()).await?;
                    } else if let Some(setting) = custom_id.strip_prefix("draft_setting_") {
                        defer_interaction(ctx, interaction, false).await?;
                        let Some((event, mut race, draft_kind, mut msg_ctx)) = check_draft_permissions(ctx, interaction, true).await? else { return Ok(()) };
                        match race.draft.as_ref().unwrap().next_step(&draft_kind, race.game, &mut msg_ctx).await?.kind {
                            draft::StepKind::Ban { available_settings, .. } if available_settings.get(setting).is_some() => {
                                let setting = available_settings.get(setting).unwrap(); // `if let` guards are experimental
                                msg_ctx.into_transaction().commit().await?;
                                let response_content = if let French = event.language {
                                    format!("Sélectionnez la configuration du setting {} :", setting.display)
                                } else {
                                    format!("Select the value for the {} setting:", setting.display)
                                };
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content(response_content)
                                    .button(CreateButton::new(format!("draft_option_{}__{}", setting.name, setting.default)).label(setting.default_display))
                                    .button(CreateButton::new("draft_page_0").label(if let French = event.language { "Retour" } else { "Back" }).style(ButtonStyle::Secondary)) //TODO remember page?
                                ).await?;
                            }
                            draft::StepKind::Pick { available_choices, .. } if available_choices.get(setting).is_some() => {
                                let setting = available_choices.get(setting).unwrap(); // `if let` guards are experimental
                                // For simple mode picks (like AlttprDe9) where there's only one option matching the setting name, skip the "select value" dialog and apply directly
                                if setting.options.len() == 1 && setting.options[0].name == setting.name {
                                    drop(msg_ctx);
                                    draft_action(ctx, interaction, draft::Action::Pick { setting: setting.name.to_owned(), value: setting.name.to_owned() }, None, true).await?;
                                } else {
                                    msg_ctx.into_transaction().commit().await?;
                                    let response_content = if let French = event.language {
                                        format!("Sélectionnez la configuration du setting {} :", setting.display)
                                    } else {
                                        format!("Select the value for the {} setting:", setting.display)
                                    };
                                    let mut response_msg = EditInteractionResponse::new()
                                        .content(response_content);
                                    for option in setting.options {
                                        response_msg = response_msg.button(CreateButton::new(format!("draft_option_{}__{}", setting.name, option.name)).label(option.display));
                                    }
                                    response_msg = response_msg.button(CreateButton::new("draft_page_0").label(if let French = event.language { "Retour" } else { "Back" }).style(ButtonStyle::Secondary)); //TODO remember page?
                                    interaction.edit_response(ctx, response_msg).await?;
                                }
                            }
                            | draft::StepKind::GoFirst
                            | draft::StepKind::Ban { .. }
                            | draft::StepKind::Pick { .. }
                            | draft::StepKind::BooleanChoice { .. }
                            | draft::StepKind::PickPreset { .. }
                            | draft::StepKind::Done(_)
                            | draft::StepKind::DoneRsl { .. }
                                => match race.draft.as_mut().unwrap().apply(&draft_kind, race.game, &mut msg_ctx, draft::Action::Pick { setting: format!("@placeholder"), value: format!("@placeholder") }).await? {
                                    Ok(_) => unreachable!(),
                                    Err(error_msg) => {
                                        interaction.edit_response(ctx, EditInteractionResponse::new()
                                            .content(error_msg)
                                        ).await?;
                                        msg_ctx.into_transaction().rollback().await?;
                                    }
                                },
                        }
                    } else if let Some((setting, value)) = custom_id.strip_prefix("draft_option_").and_then(|setting_value| setting_value.split_once("__")) {
                        draft_action(ctx, interaction, draft::Action::Pick { setting: setting.to_owned(), value: value.to_owned() }, None, false).await?;
                    } else if custom_id == "draft_start" || custom_id == "draft_resume" {
                        let is_resume = custom_id == "draft_resume";
                        defer_interaction(ctx, interaction, false).await?;
                        let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, None, false, None, true, is_resume, SchedulingRaceFilter::Upcoming).await? else { return Ok(()) };
                        if team.is_none() {
                            draft_response(ctx, interaction, "Sorry, only participants in this race can start or resume the draft.", true).await?;
                            transaction.rollback().await?;
                        } else {
                            let event = race.event(&mut transaction).await?;
                            let guild_id = interaction.guild_id().expect("draft_start outside guild");
                            let draft_kind = event.draft_kind().expect("draft_start for event without draft");
                            let mut msg_ctx = draft::MessageContext::Discord {
                                command_ids: ctx.data.read().await.get::<CommandIds>().and_then(|ids| ids.get(&guild_id)).expect("guild not registered").expect("guild has conflicting draft kinds"),
                                teams: race.teams().cloned().collect(),
                                team: Team::dummy(),
                                transaction, guild_id,
                            };
                            let mut step = race.draft.as_ref().expect("draft_start for race without draft state").next_step(&draft_kind, race.game, &mut msg_ctx).await?;
                            let mut transaction = msg_ctx.into_transaction();
                            racetime_bot::baselines::format_draft_step(&event, &race, &mut step, &mut transaction).await?;
                            transaction.commit().await?;
                            post_button_draft_step(ctx, interaction.channel_id(), step).await?;
                            if !is_resume {
                                interaction.channel_id().edit_message(ctx, interaction.message.id,
                                    EditMessage::new().components(vec![]),
                                ).await?;
                            }
                            draft_response(ctx, interaction, "Posted the current draft step in this thread.", true).await?;
                        }
                    } else if custom_id == "draft_defer" {
                        draft_action(ctx, interaction, draft::Action::Defer, Some(interaction.message.id), false).await?;
                    } else if let Some(preset) = custom_id.strip_prefix("draft_ban_preview_") {
                        defer_interaction(ctx, interaction, false).await?;
                        let Some((_, _, draft_kind, msg_ctx)) = check_draft_permissions(ctx, interaction, true).await? else { return Ok(()) };
                        msg_ctx.into_transaction().rollback().await?;
                        let display = draft_kind.preset_display_name(preset).unwrap_or(preset);
                        let step_msg_id = interaction.message.id;
                        interaction.edit_response(ctx, EditInteractionResponse::new()
                            .content(format!("Confirm banning **{}**?", display))
                            .button(CreateButton::new(format!("btn_ban_{step_msg_id}_{preset}")).label("Confirm").style(ButtonStyle::Danger))
                            .button(CreateButton::new("draft_cancel").label("Cancel").style(ButtonStyle::Secondary))
                        ).await?;
                    } else if let Some(params) = custom_id.strip_prefix("draft_pick_preview_") {
                        defer_interaction(ctx, interaction, false).await?;
                        if let Some((game, preset)) = params.split_once('_') {
                            let Some((_, _, draft_kind, msg_ctx)) = check_draft_permissions(ctx, interaction, true).await? else { return Ok(()) };
                            msg_ctx.into_transaction().rollback().await?;
                            let display = draft_kind.preset_display_name(preset).unwrap_or(preset);
                            let step_msg_id = interaction.message.id;
                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                .content(format!("Confirm picking **{}** for Game {}?", display, game))
                                .button(CreateButton::new(format!("btn_pick_{step_msg_id}_{preset}")).label("Confirm").style(ButtonStyle::Primary))
                                .button(CreateButton::new("draft_cancel").label("Cancel").style(ButtonStyle::Secondary))
                            ).await?;
                        }
                    } else if custom_id == "draft_cancel" {
                        interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new().content("Cancelled.").components(vec![])
                        )).await?;
                    } else if let Some(rest) = custom_id.strip_prefix("btn_ban_") {
                        if let Some((msg_id_str, preset)) = rest.split_once('_') {
                            if let Ok(msg_id) = msg_id_str.parse::<u64>().map(MessageId::new) {
                                draft_action(ctx, interaction, draft::Action::Ban { setting: preset.to_owned() }, Some(msg_id), false).await?;
                            }
                        }
                    } else if let Some(rest) = custom_id.strip_prefix("btn_pick_") {
                        if let Some((msg_id_str, preset)) = rest.split_once('_') {
                            if let Ok(msg_id) = msg_id_str.parse::<u64>().map(MessageId::new) {
                                draft_action(ctx, interaction, draft::Action::Pick { setting: preset.to_owned(), value: preset.to_owned() }, Some(msg_id), false).await?;
                            }
                        }
                    } else if let Some(preset) = custom_id.strip_prefix("preset_pick_") {
                        draft_action(ctx, interaction, draft::Action::Pick { setting: preset.to_owned(), value: preset.to_owned() }, None, false).await?;
                    } else if let Some(speedgaming_id) = custom_id.strip_prefix("sgdisambig_") {
                        let (mut transaction, http_client) = {
                            let data = ctx.data.read().await;
                            (
                                data.get::<DbPool>().expect("database connection pool missing from Discord context").begin().await?,
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                            )
                        };
                        let speedgaming_id = speedgaming_id.parse()?;
                        let ComponentInteractionDataKind::StringSelect { ref values } = interaction.data.kind else { panic!("sgdisambig interaction with unexpected payload") };
                        let race_id = values.iter().exactly_one().expect("sgdisambig interaction with unexpected payload").parse()?;
                        let mut race = Race::from_id(&mut transaction, &http_client, race_id).await?;
                        let Some(speedgaming_slug) = race.event(&mut transaction).await?.speedgaming_slug else { panic!("sgdisambig interaction for race from non-SpeedGaming event") };
                        let schedule = sgl::schedule(&http_client, &speedgaming_slug).await?;
                        let restream = schedule.into_iter().find(|restream| restream.matches().any(|restream_match| restream_match.id == speedgaming_id)).expect("no such SpeedGaming match ID");
                        restream.update_race(&mut race, speedgaming_id)?;
                        race.save(&mut transaction).await?;
                        transaction.commit().await?;
                    } else if (custom_id.starts_with("async_") && !custom_id.starts_with("async_override_")) || custom_id.starts_with("async:") {
                        // All player-facing async buttons dispatched here (bracket + qualifier + new format)
                        let pool = ctx.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").clone();
                        if let Err(e) = async_race::dispatch_button(ctx, &interaction, &pool, &custom_id).await {
                            let error_msg = match e {
                                AsyncRaceError::UnauthorizedUser => "You are not authorized to click this button.",
                                AsyncRaceError::NoSeedAvailable => "The seed is not available yet. Please contact an organizer, then try READY again once the seed is prepared.",
                                AsyncRaceError::AlreadyReady => "You are already ready. Use the START COUNTDOWN button in this thread.",
                                AsyncRaceError::AlreadyStarted => "The countdown has already been started.",
                                AsyncRaceError::NotStarted => "You must start the countdown before finishing.",
                                AsyncRaceError::AlreadyFinished => "You have already finished this race.",
                                AsyncRaceError::ResetAsyncPart => "This async part was reset. Please schedule a new time in the match thread.",
                                _ => { eprintln!("Async button error: {:?}", e); "An error occurred." },
                            };
                            if interaction.edit_response(ctx, EditInteractionResponse::new().content(error_msg)).await.is_err() {
                                let _ = interaction.create_response(ctx, CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new().ephemeral(true).content(error_msg)
                                )).await;
                            }
                        }
                    } else if custom_id == "async_override_cancel" || custom_id.starts_with("async_override_cancel_") {
                        if let Some(nonce) = custom_id.strip_prefix("async_override_cancel_").and_then(|nonce| nonce.parse().ok()) {
                            pending_async_vods(ctx).await.lock().await.remove(&nonce);
                        }
                        interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("Override cancelled.")
                                .components(vec![])
                        )).await?;
                    } else if let Some(params) = custom_id.strip_prefix("async_override_result_") {
                        if let [race, part, seconds, nonce] = params.split('_').collect::<Vec<_>>().as_slice()
                            && let (Ok(race), Ok(part), Ok(seconds), Ok(nonce)) = (race.parse(), part.parse(), seconds.parse(), nonce.parse())
                        {
                            confirm_bracket_async_override(ctx, &interaction, race, part, Some(seconds), nonce).await?;
                        }
                    } else if let Some(params) = custom_id.strip_prefix("async_override_forfeit_") {
                        if let [race, part, nonce] = params.split('_').collect::<Vec<_>>().as_slice()
                            && let (Ok(race), Ok(part), Ok(nonce)) = (race.parse(), part.parse(), nonce.parse())
                        {
                            confirm_bracket_async_override(ctx, &interaction, race, part, None, nonce).await?;
                        }
                    } else if let Some(params) = custom_id.strip_prefix("async_override_qualifier_result_") {
                        // Confirm override of existing qualifier result: params = {team_id}_{kind_int}_{total_seconds}_{nonce}
                        if let Some((result_params, nonce_str)) = params.rsplit_once('_') {
                            if let Some((team_kind_str, seconds_str)) = result_params.rsplit_once('_') {
                                if let Some((team_id_str, kind_str)) = team_kind_str.rsplit_once('_') {
                                    if let (Ok(team_id), Ok(total_seconds), Ok(nonce)) = (
                                        team_id_str.parse::<u64>(),
                                        seconds_str.parse::<i64>(),
                                        nonce_str.parse::<u64>(),
                                    ) {
                                    let control_pool = ctx.data.read().await.get::<DbPool>().expect("database pool").clone();
                                    if let Some(async_id) = event::asyncs::resolve_control(&control_pool, team_id as i64, kind_str).await? {
                                        async_race::authorize_qualifier_result(&control_pool, interaction.user.id, interaction.channel_id, team_id as i64, async_id).await?;
                                        interaction.create_response(ctx, CreateInteractionResponse::Defer(
                                            CreateInteractionResponseMessage::new()
                                        )).await?;

                                        let pool = ctx.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").clone();
                                        let mut transaction = pool.begin().await?;

                                        let Some(_user) = verify_organizer_for_button(ctx, &interaction, &mut transaction).await? else {
                                            return Ok(());
                                        };
                                        let pg_interval = PgInterval { months: 0, days: 0, microseconds: total_seconds * 1_000_000 };
                                        let link = pending_async_vods(ctx).await.lock().await.remove(&nonce).flatten();
                                        sqlx::query!(
                                            "UPDATE async_teams SET submitted = NOW(), finish_time = $1 WHERE team = $2 AND async_id = $3",
                                            pg_interval,
                                            team_id as i64,
                                            async_id as _,
                                        ).execute(&mut *transaction).await?;

                                        let team = Team::from_id(&mut transaction, Id::from(team_id)).await?.ok_or(sqlx::Error::RowNotFound)?;
                                        let members = team.members(&mut transaction).await?;
                                        for member in &members {
                                            sqlx::query!(
                                                "INSERT INTO async_players (series, event, player, async_id, time, vod) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (series, event, player, async_id) DO UPDATE SET time = EXCLUDED.time, vod = COALESCE(EXCLUDED.vod, async_players.vod)",
                                                team.series as _,
                                                team.event,
                                                member.id as _,
                                                async_id as _,
                                                pg_interval,
                                                link,
                                            ).execute(&mut *transaction).await?;
                                        }

                                        let team_name = team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into());
                                        let h = total_seconds / 3600;
                                        let m = (total_seconds % 3600) / 60;
                                        let s = total_seconds % 60;
                                        transaction.commit().await?;

                                        interaction.edit_response(ctx, EditInteractionResponse::new()
                                            .content(format!("Override confirmed. Time recorded for {}: {:02}:{:02}:{:02}", team_name, h, m, s))
                                            .components(vec![])
                                        ).await?;
                                        async_race::clear_message_with_button(ctx, interaction.channel_id, custom_id).await;
                                        }
                                    }
                                }
                            }
                        }
                    } else if let Some(params) = custom_id.strip_prefix("async_override_qualifier_forfeit_") {
                        // Confirm override of existing qualifier result with a forfeit: params = {team_id}_{kind_int}_{nonce}
                        if let Some((team_kind_str, nonce_str)) = params.rsplit_once('_') {
                            if let Some((team_id_str, kind_str)) = team_kind_str.rsplit_once('_') {
                                if let (Ok(team_id), Ok(nonce)) = (team_id_str.parse::<u64>(), nonce_str.parse::<u64>()) {
                                    let control_pool = ctx.data.read().await.get::<DbPool>().expect("database pool").clone();
                                    if let Some(async_id) = event::asyncs::resolve_control(&control_pool, team_id as i64, kind_str).await? {
                                        async_race::authorize_qualifier_result(&control_pool, interaction.user.id, interaction.channel_id, team_id as i64, async_id).await?;
                                    interaction.create_response(ctx, CreateInteractionResponse::Defer(
                                        CreateInteractionResponseMessage::new()
                                    )).await?;

                                    let pool = ctx.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").clone();
                                    let mut transaction = pool.begin().await?;

                                    let Some(_user) = verify_organizer_for_button(ctx, &interaction, &mut transaction).await? else {
                                        return Ok(());
                                    };

                                    pending_async_vods(ctx).await.lock().await.remove(&nonce);

                                    sqlx::query!(
                                        "UPDATE async_teams SET submitted = NOW(), finish_time = NULL WHERE team = $1 AND async_id = $2",
                                        team_id as i64,
                                        async_id as _,
                                    ).execute(&mut *transaction).await?;

                                    let team = Team::from_id(&mut transaction, Id::from(team_id)).await?.ok_or(sqlx::Error::RowNotFound)?;
                                    let members = team.members(&mut transaction).await?;
                                    for member in &members {
                                        sqlx::query!(
                                            "INSERT INTO async_players (series, event, player, async_id, time, vod) VALUES ($1, $2, $3, $4, NULL, NULL) ON CONFLICT (series, event, player, async_id) DO UPDATE SET time = EXCLUDED.time, vod = COALESCE(EXCLUDED.vod, async_players.vod)",
                                            team.series as _,
                                            team.event,
                                            member.id as _,
                                            async_id as _,
                                        ).execute(&mut *transaction).await?;
                                    }

                                    let team_name = team.name(&mut transaction).await?.unwrap_or_else(|| "Unknown Team".to_string().into());
                                    transaction.commit().await?;

                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Override confirmed. Forfeit recorded for {}.", team_name))
                                        .components(vec![])
                                    ).await?;
                                    async_race::clear_message_with_button(ctx, interaction.channel_id, custom_id).await;
                                    }
                                }
                            }
                        }
                    } else if let Some(race_id_str) = custom_id.strip_prefix("volunteer_signup_") {
                        // Handle volunteer signup button - shows available roles for the user
                        // Defer immediately: the DB queries and possible racetime.gg call below
                        // can exceed Discord's 3-second ack window, causing "Unknown interaction".
                        interaction.create_response(ctx, CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new().ephemeral(true)
                        )).await?;

                        let (pool, http_client) = {
                            let data = ctx.data.read().await;
                            (
                                data.get::<DbPool>().expect("database connection pool missing from Discord context").clone(),
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                            )
                        };
                        let mut transaction = pool.begin().await?;

                        let race_id: Id<Races> = match race_id_str.parse::<u64>() {
                            Ok(id) => Id::from(id),
                            Err(_) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Invalid race ID.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Get the user from Discord ID
                        let user = match User::from_discord(&mut *transaction, interaction.user.id).await? {
                            Some(u) => u,
                            None => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content(format!("You need to link your Discord account on the website first.\nVisit: <{}>", base_uri()))
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Get the race
                        let race = match Race::from_id(&mut transaction, &http_client, race_id).await {
                            Ok(r) => r,
                            Err(_) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Could not find this race.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Check if event uses custom role bindings or game-level bindings
                        let uses_custom_bindings = sqlx::query_scalar!(
                            r#"SELECT force_custom_role_binding FROM events WHERE series = $1 AND event = $2"#,
                            race.series as _,
                            &race.event
                        )
                        .fetch_optional(&mut *transaction)
                        .await?
                        .unwrap_or(Some(true))
                        .unwrap_or(true);

                        // Get user's approved role requests
                        let game = if uses_custom_bindings {
                            None
                        } else {
                            crate::game::Game::from_series(&mut transaction, race.series).await?
                        };
                        let approved_requests = if uses_custom_bindings {
                            event::roles::RoleRequest::for_user_and_event(
                                &mut transaction,
                                user.id,
                                race.series,
                                &race.event,
                            ).await?
                        } else if let Some(ref game) = game {
                            event::roles::RoleRequest::for_user_and_game(
                                &mut transaction,
                                user.id,
                                game.id,
                            ).await?
                        } else {
                            Vec::new()
                        };

                        // Get role bindings and current signups for this race (needed for both
                        // the approved-roles path and the auto-approve path below)
                        let bindings = event::roles::EffectiveRoleBinding::for_event(&mut transaction, race.series, &race.event).await?;
                        let signups = event::roles::Signup::for_race(&mut transaction, race_id).await?;

                        // Auto-approve bindings the user can sign up for directly (no prior role
                        // request needed): not disabled, slot available, not already signed up,
                        // and user has no pending/approved request for them yet.
                        let auto_approve_bindings: Vec<&event::roles::EffectiveRoleBinding> = bindings.iter()
                            .filter(|b| b.auto_approve && !b.is_disabled)
                            .filter(|b| !approved_requests.iter().any(|r| r.role_binding_id == b.id))
                            .filter(|b| !signups.iter().any(|s|
                                s.user_id == user.id &&
                                s.role_binding_id == b.id &&
                                matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed)
                            ))
                            .filter(|b| {
                                let confirmed = signups.iter()
                                    .filter(|s| s.role_binding_id == b.id && matches!(s.status, event::roles::VolunteerSignupStatus::Confirmed))
                                    .count() as i32;
                                confirmed < b.max_count
                            })
                            .collect();

                        if approved_requests.is_empty() && auto_approve_bindings.is_empty() {
                            let apply_url = if uses_custom_bindings {
                                format!("{}/event/{}/{}/volunteer-roles", base_uri(), race.series.slug(), race.event)
                            } else if let Some(ref game) = game {
                                format!("{}/games/{}", base_uri(), game.name)
                            } else {
                                format!("{}/games", base_uri())
                            };

                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                .content(format!(
                                    "You don't have any confirmed volunteer roles for this event.\nApply at: <{}>",
                                    apply_url
                                ))
                            ).await?;
                            return Ok(());
                        }

                        // Build buttons: approved roles first, then auto-approve eligible roles
                        let mut buttons = Vec::new();
                        for request in &approved_requests {
                            let binding = bindings.iter().find(|b| b.id == request.role_binding_id);
                            if let Some(binding) = binding {
                                if binding.is_disabled {
                                    continue;
                                }

                                let already_signed = signups.iter().any(|s|
                                    s.user_id == user.id &&
                                    s.role_binding_id == binding.id &&
                                    matches!(s.status, event::roles::VolunteerSignupStatus::Pending | event::roles::VolunteerSignupStatus::Confirmed)
                                );
                                if already_signed {
                                    continue;
                                }

                                let confirmed_count = signups.iter()
                                    .filter(|s| s.role_binding_id == binding.id && matches!(s.status, event::roles::VolunteerSignupStatus::Confirmed))
                                    .count() as i32;
                                if confirmed_count >= binding.max_count {
                                    continue;
                                }

                                let label = format!("{} [{}]", binding.role_type_name, binding.language.short_code());
                                buttons.push(
                                    CreateButton::new(format!("volunteer_role_{}_{}", u64::from(race_id), u64::from(binding.id)))
                                        .label(label)
                                        .style(ButtonStyle::Success)
                                );

                                if buttons.len() >= 5 {
                                    break;
                                }
                            }
                        }

                        // Add auto-approve buttons (Primary style to distinguish them)
                        for binding in &auto_approve_bindings {
                            if buttons.len() >= 5 {
                                break;
                            }
                            let label = format!("{} [{}] ✦", binding.role_type_name, binding.language.short_code());
                            buttons.push(
                                CreateButton::new(format!("volunteer_role_{}_{}", u64::from(race_id), u64::from(binding.id)))
                                    .label(label)
                                    .style(ButtonStyle::Primary)
                            );
                        }

                        if buttons.is_empty() {
                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                .content("All roles you're qualified for are either full or you're already signed up.")
                            ).await?;
                            return Ok(());
                        }

                        // Show role selection
                        let prompt = if auto_approve_bindings.is_empty() {
                            "Select the role you want to sign up for:".to_string()
                        } else {
                            "Select the role you want to sign up for. Roles marked ✦ will automatically enroll you:".to_string()
                        };

                        interaction.edit_response(ctx, EditInteractionResponse::new()
                            .content(prompt)
                            .components(vec![CreateActionRow::Buttons(buttons)])
                        ).await?;

                        transaction.commit().await?;
                    } else if let Some(params) = custom_id.strip_prefix("volunteer_role_") {
                        // Handle volunteer role selection - creates the signup
                        // Defer immediately: the DB queries and possible racetime.gg call below
                        // can exceed Discord's 3-second ack window, causing "Unknown interaction".
                        interaction.create_response(ctx, CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new().ephemeral(true)
                        )).await?;

                        let (pool, http_client) = {
                            let data = ctx.data.read().await;
                            (
                                data.get::<DbPool>().expect("database connection pool missing from Discord context").clone(),
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                            )
                        };
                        let mut transaction = pool.begin().await?;

                        // Parse race_id and binding_id from custom_id
                        let (race_id_str, binding_id_str) = match params.split_once('_') {
                            Some((r, b)) => (r, b),
                            None => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Invalid button format.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        let race_id: Id<Races> = match race_id_str.parse::<u64>() {
                            Ok(id) => Id::from(id),
                            Err(_) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Invalid race ID.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        let binding_id: Id<RoleBindings> = match binding_id_str.parse::<u64>() {
                            Ok(id) => Id::from(id),
                            Err(_) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Invalid role binding ID.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Get the user from Discord ID
                        let user = match User::from_discord(&mut *transaction, interaction.user.id).await? {
                            Some(u) => u,
                            None => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("You need to link your Discord account on the website first.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Get the race (validates it exists)
                        let _race = match Race::from_id(&mut transaction, &http_client, race_id).await {
                            Ok(r) => r,
                            Err(_) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Could not find this race.")
                                ).await?;
                                return Ok(());
                            }
                        };

                        // Verify user still has an approved request for this role binding
                        let has_approval = event::roles::RoleRequest::approved_for_user(
                            &mut transaction,
                            binding_id,
                            user.id,
                        ).await?;

                        if !has_approval {
                            // Check if the binding is auto-approve — if so, create/upgrade the
                            // role request right here so the signup can proceed atomically.
                            let auto_approved = event::roles::RoleRequest::ensure_approved_for_auto_approve(
                                &mut transaction,
                                binding_id,
                                user.id,
                            ).await?;

                            if auto_approved.is_none() {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("You don't have permission for this role.")
                                ).await?;
                                return Ok(());
                            }
                        }

                        // Check if already signed up
                        let already_signed = event::roles::Signup::active_for_user(
                            &mut transaction,
                            race_id,
                            binding_id,
                            user.id,
                        ).await?;

                        if already_signed {
                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                .content("You're already signed up for this role on this race.")
                            ).await?;
                            return Ok(());
                        }

                        // Create the signup
                        event::roles::Signup::create(
                            &mut transaction,
                            race_id,
                            binding_id,
                            user.id,
                            None,
                        ).await?;

                        transaction.commit().await?;

                        speedgaming_export::schedule_sync(
                            pool.clone(),
                            http_client.clone(),
                        );

                        // Update the volunteer info post to reflect the new signup
                        let _ = volunteer_requests::update_volunteer_post_for_race(
                            &pool,
                            ctx,
                            race_id,
                        ).await;

                        // Confirm success - update the original message to remove buttons
                        interaction.edit_response(ctx, EditInteractionResponse::new()
                            .content("Thank you for signing up. You will be informed once your signup has been processed by the team.")
                            .components(vec![])
                        ).await?;
                    } else if let Some(signup_id_str) = custom_id.strip_prefix("volunteer_withdraw_") {
                        if let Some(signup_id_str) = signup_id_str.strip_prefix("confirm_") {
                            // Confirmed withdrawal — perform the actual withdrawal
                            let (pool, http_client) = {
                                let data = ctx.data.read().await;
                                (
                                    data.get::<DbPool>().expect("database connection pool missing from Discord context").clone(),
                                    data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                                )
                            };
                            let mut transaction = pool.begin().await?;

                            let signup_id: Id<Signups> = match signup_id_str.parse::<u64>() {
                                Ok(id) => Id::from(id),
                                Err(_) => {
                                    interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                        CreateInteractionResponseMessage::new()
                                            .content("Invalid signup ID.")
                                            .components(vec![])
                                    )).await?;
                                    return Ok(());
                                }
                            };

                            let signup = match event::roles::Signup::from_id(&mut transaction, signup_id).await? {
                                Some(s) => s,
                                None => {
                                    interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                        CreateInteractionResponseMessage::new()
                                            .content("This signup no longer exists.")
                                            .components(vec![])
                                    )).await?;
                                    return Ok(());
                                }
                            };

                            let user = match User::from_discord(&mut *transaction, interaction.user.id).await? {
                                Some(u) => u,
                                None => {
                                    interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                        CreateInteractionResponseMessage::new()
                                            .content("You need to link your Discord account first.")
                                            .components(vec![])
                                    )).await?;
                                    return Ok(());
                                }
                            };

                            if signup.user_id != user.id {
                                interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                    CreateInteractionResponseMessage::new()
                                        .content("This signup doesn't belong to you.")
                                        .components(vec![])
                                )).await?;
                                return Ok(());
                            }

                            if matches!(signup.status, event::roles::VolunteerSignupStatus::Aborted) {
                                interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                    CreateInteractionResponseMessage::new()
                                        .content("You have already withdrawn from this race.")
                                        .components(vec![])
                                )).await?;
                                return Ok(());
                            }

                            let race = Race::from_id(&mut transaction, &http_client, signup.race_id).await?;
                            let race_started = match race.schedule {
                                RaceSchedule::Live { start, .. } => start <= Utc::now(),
                                RaceSchedule::Async { start1, start2, start3, .. } => {
                                    [start1, start2, start3].iter().filter_map(|s| *s).any(|s| s <= Utc::now())
                                }
                                _ => false,
                            };

                            if race_started {
                                interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                    CreateInteractionResponseMessage::new()
                                        .content("Sorry, you cannot withdraw after the race has started.")
                                        .components(vec![])
                                )).await?;
                                return Ok(());
                            }

                            event::roles::Signup::update_status(&mut transaction, signup_id, event::roles::VolunteerSignupStatus::Aborted).await?;
                            transaction.commit().await?;

                            let _ = volunteer_requests::update_volunteer_post_for_race(
                                &pool,
                                ctx,
                                signup.race_id,
                            ).await;

                            interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content("✓ You have successfully withdrawn from this race. Thank you for letting us know!")
                                    .components(vec![])
                            )).await?;
                        } else if signup_id_str == "cancel" {
                            // User canceled the withdrawal confirmation
                            interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content("Withdrawal canceled.")
                                    .components(vec![])
                            )).await?;
                        } else {
                            // Initial withdraw button click — show confirmation prompt
                            let confirm_button = CreateButton::new(format!("volunteer_withdraw_confirm_{signup_id_str}"))
                                .label("Yes, withdraw")
                                .style(ButtonStyle::Danger);
                            let cancel_button = CreateButton::new("volunteer_withdraw_cancel")
                                .label("Cancel")
                                .style(ButtonStyle::Secondary);
                            let row = CreateActionRow::Buttons(vec![confirm_button, cancel_button]);
                            interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content("Are you sure you want to withdraw your signup from this race?")
                                    .components(vec![row])
                            )).await?;
                        }
                    } else if let Some(rest) = custom_id.strip_prefix("schedule_game_") {
                        // Button click from the BO3/5 schedule disambiguation prompt.
                        // custom_id format: "schedule_game_{game_number}_{unix_timestamp}"
                        let Some((game_str, ts_str)) = rest.split_once('_') else {
                            panic!("malformed schedule_game button custom_id: {custom_id:?}")
                        };
                        let game_num = game_str.parse::<i16>().expect("game number in schedule_game button custom_id");
                        let unix_ts = ts_str.parse::<i64>().expect("unix timestamp in schedule_game button custom_id");
                        let start = Utc.timestamp_opt(unix_ts, 0).single().expect("valid timestamp in schedule_game button custom_id");

                        interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("Processing...")
                                .components(vec![])
                        )).await?;

                        if let Some((mut transaction, race, team, _)) = check_scheduling_thread_permissions(ctx, interaction, Some(game_num), false, None, true, false, SchedulingRaceFilter::Upcoming).await? {
                            let event = race.event(&mut transaction).await?;
                            let is_organizer = event.organizers(&mut transaction).await?.into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                            let was_scheduled = !matches!(race.schedule, RaceSchedule::Unscheduled);
                            if speedgaming_export::LEGACY_IMPORT_ENABLED && let Some(speedgaming_slug) = &event.speedgaming_slug {
                                let response_content = if was_scheduled {
                                    format!("Please contact a tournament organizer to reschedule this race.")
                                } else {
                                    MessageBuilder::default()
                                        .push("Please use <https://speedgaming.org/")
                                        .push(speedgaming_slug)
                                        .push("/submit> to schedule races for this event.")
                                        .build()
                                };
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content(response_content)
                                ).await?;
                                transaction.rollback().await?;
                            } else if team.is_some() || is_organizer {
                                apply_live_schedule(ctx, interaction, transaction, race, event, was_scheduled, start, None).await?;
                            } else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Sorry, only participants in this race and organizers can use this command.")
                                ).await?;
                                transaction.rollback().await?;
                            }
                        }
                    } else if let Some(race_id_str) = custom_id.strip_prefix("draw_report_result_") {
                        // "Report final result" button on draw message — open a modal with time inputs
                        let race_id = race_id_str.parse::<u64>().expect("race_id in draw_report_result button");
                        let orig_msg_id = interaction.message.id;
                        let orig_channel_id = interaction.message.channel_id;
                        let (mut transaction, http_client) = {
                            let data = ctx.data.read().await;
                            (
                                data.get::<DbPool>().expect("database connection pool missing from Discord context").begin().await?,
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                            )
                        };
                        let race = Race::from_id(&mut transaction, &http_client, Id::from(race_id)).await
                            .map_err(|_| Error::Sql(sqlx::Error::RowNotFound))?;
                        let (name_a, name_b) = match &race.entrants {
                            Entrants::Two([a, b]) => {
                                let name_a = a.name(&mut transaction, ctx).await?
                                    .map(|n| n.into_owned())
                                    .unwrap_or_else(|| String::from("Team 1"));
                                let name_b = b.name(&mut transaction, ctx).await?
                                    .map(|n| n.into_owned())
                                    .unwrap_or_else(|| String::from("Team 2"));
                                (name_a, name_b)
                            }
                            _ => (String::from("Team 1"), String::from("Team 2")),
                        };
                        transaction.rollback().await?;
                        interaction.create_response(ctx, CreateInteractionResponse::Modal(
                            CreateModal::new(format!("draw_report_modal_{race_id}_{orig_channel_id}_{orig_msg_id}"), "Report Race Result")
                                .components(vec![
                                    CreateActionRow::InputText(
                                        CreateInputText::new(InputTextStyle::Short, format!("{name_a} time"), "time_a")
                                            .placeholder("HH:MM:SS.sss (milliseconds optional)")
                                            .required(true)
                                    ),
                                    CreateActionRow::InputText(
                                        CreateInputText::new(InputTextStyle::Short, format!("{name_b} time"), "time_b")
                                            .placeholder("HH:MM:SS.sss (milliseconds optional)")
                                            .required(true)
                                    ),
                                ])
                        )).await?;
                    } else if let Some(race_id_str) = custom_id.strip_prefix("draw_restart_race_") {
                        // "Restart race" button on draw message — show ephemeral confirmation
                        let race_id = race_id_str.parse::<u64>().expect("race_id in draw_restart_race button");
                        let msg_id = interaction.message.id;
                        let channel_id = interaction.message.channel_id;
                        interaction.create_response(ctx, CreateInteractionResponse::Message(CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .content("Are you sure you want to restart this race? This will reset the schedule, seed data, and draft for this game.")
                            .components(vec![
                                CreateActionRow::Buttons(vec![
                                    CreateButton::new(format!("draw_restart_confirm_{race_id}_{channel_id}_{msg_id}"))
                                        .label("Yes, restart")
                                        .style(ButtonStyle::Danger),
                                    CreateButton::new(format!("draw_restart_cancel_{race_id}"))
                                        .label("Cancel")
                                        .style(ButtonStyle::Secondary),
                                ])
                            ])
                        )).await?;
                    } else if custom_id.starts_with("draw_restart_cancel_") {
                        // Cancel restart — update ephemeral confirmation to "Cancelled."
                        interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("Cancelled.")
                                .components(vec![])
                        )).await?;
                    } else if let Some(params) = custom_id.strip_prefix("draw_restart_confirm_") {
                        // Confirm restart — reset the race and ping participants
                        // custom_id format: "draw_restart_confirm_{race_id}_{channel_id}_{msg_id}"
                        let mut parts = params.rsplitn(3, '_');
                        let msg_id = MessageId::new(parts.next().expect("msg_id in draw_restart_confirm").parse::<u64>().expect("msg_id parse"));
                        let orig_channel_id = ChannelId::new(parts.next().expect("channel_id in draw_restart_confirm").parse::<u64>().expect("channel_id parse"));
                        let race_id = parts.next().expect("race_id in draw_restart_confirm").parse::<u64>().expect("race_id parse");
                        // Acknowledge interaction — update ephemeral confirmation to show progress
                        interaction.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("Restarting race...")
                                .components(vec![])
                        )).await?;
                        let (mut transaction, http_client) = {
                            let data = ctx.data.read().await;
                            (
                                data.get::<DbPool>().expect("database connection pool missing from Discord context").begin().await?,
                                data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                            )
                        };
                        let race = Race::from_id(&mut transaction, &http_client, Id::from(race_id)).await
                            .map_err(|_| Error::Sql(sqlx::Error::RowNotFound))?;
                        let event = race.event(&mut transaction).await
                            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
                        let is_organizer = event.organizers(&mut transaction).await
                            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                            .into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                        if !is_organizer {
                            transaction.rollback().await?;
                            // Update ephemeral message with error
                            interaction.edit_response(ctx, EditInteractionResponse::new()
                                .content("You must be an event organizer to use this command.")
                            ).await?;
                            return Ok(());
                        }
                        // Reset draft if applicable
                        let draft = if_chain! {
                            if let Some(draft_kind) = event.draft_kind();
                            if let Some(ref existing_draft) = race.draft;
                            if let Entrants::Two([Entrant::MidosHouseTeam(team1), Entrant::MidosHouseTeam(team2)]) = &race.entrants;
                            then {
                                Some(existing_draft.reset(&mut transaction, &http_client, &draft_kind, &event, [team1, team2]).await?)
                            } else {
                                None
                            }
                        };
                        let scheduling_thread = race.scheduling_thread;
                        // Collect team member Discord IDs before consuming race
                        let team_discord_ids: Vec<PgSnowflake<UserId>> = {
                            let team_ids = race.teams().map(|t| t.id).collect_vec();
                            if team_ids.is_empty() {
                                vec![]
                            } else {
                                sqlx::query_scalar!(
                                    r#"SELECT DISTINCT u.discord_id AS "discord_id!: PgSnowflake<UserId>" FROM users u JOIN team_members tm ON u.id = tm.member WHERE tm.team = ANY($1) AND u.discord_id IS NOT NULL"#,
                                    &team_ids as _
                                ).fetch_all(&mut *transaction).await?
                            }
                        };
                        let race_id_typed = race.id;
                        let race = Race {
                            is_qualifier: race.is_qualifier,
                            qualifier_number: race.qualifier_number,
                            schedule: RaceSchedule::Unscheduled,
                            schedule_updated_at: Some(Utc::now()),
                            fpa_invoked: false,
                            breaks_used: false,
                            draft,
                            seed: seed::Data::default(),
                            notified: false,
                            async_notified_1: false,
                            async_notified_2: false,
                            async_notified_3: false,
                            // explicitly listing remaining fields so additions are handled correctly
                            id: race.id,
                            series: race.series,
                            event: race.event,
                            source: race.source,
                            entrants: race.entrants,
                            phase: race.phase,
                            round: race.round,
                            game: race.game,
                            scheduling_thread: race.scheduling_thread,
                            video_urls: race.video_urls,
                            restreamers: race.restreamers,
                            last_edited_by: race.last_edited_by,
                            last_edited_at: race.last_edited_at,
                            ignored: race.ignored,
                            schedule_locked: race.schedule_locked,
                            discord_scheduled_event_id: race.discord_scheduled_event_id,
                            volunteer_request_sent: race.volunteer_request_sent,
                            volunteer_request_message_id: race.volunteer_request_message_id,
                            racetime_goal_slug: race.racetime_goal_slug,
                            scheduling_deadline: race.scheduling_deadline,
                            restream_consent_required: race.restream_consent_required,
                            custom_title: race.custom_title,
                            custom_create_room: race.custom_create_room,
                            custom_baseline: race.custom_baseline,
                            custom_match_id: race.custom_match_id,
                            companion_race_id: race.companion_race_id,
                        };
                        race.save(&mut transaction).await
                            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
                        sqlx::query!(
                            "UPDATE races SET async_thread1 = NULL, async_thread2 = NULL, async_thread3 = NULL, async_seed1 = FALSE, async_seed2 = FALSE, async_seed3 = FALSE, async_ready1 = FALSE, async_ready2 = FALSE, async_ready3 = FALSE, seed_data = NULL WHERE id = $1",
                            race_id_typed as _
                        ).execute(&mut *transaction).await?;
                        sqlx::query!("DELETE FROM async_times WHERE race_id = $1", race_id_typed as _)
                            .execute(&mut *transaction).await?;
                        transaction.commit().await?;
                        // Ping participants in scheduling thread
                        if let Some(thread_id) = scheduling_thread {
                            if !team_discord_ids.is_empty() {
                                let mut msg = MessageBuilder::default();
                                for PgSnowflake(user_id) in &team_discord_ids {
                                    msg.mention(user_id);
                                    msg.push(' ');
                                }
                                msg.push("A rematch for this game has been triggered — please reschedule.");
                                thread_id.say(ctx, msg.build()).await?;
                            }
                        }
                        // Remove buttons from the original draw message
                        orig_channel_id.edit_message(ctx, msg_id, EditMessage::new().components(vec![])).await.ok();
                        // Update the ephemeral confirmation
                        interaction.edit_response(ctx, EditInteractionResponse::new()
                            .content("Race has been restarted.")
                        ).await?;
                    } else {
                        panic!("received message component interaction with unknown custom ID {custom_id:?}")
                    },
                },
                Interaction::Modal(interaction) => {
                    if let Some(params) = interaction.data.custom_id.strip_prefix("draw_report_modal_") {
                        let mut parts = params.rsplitn(3, '_');
                        let orig_msg_id = MessageId::new(parts.next().expect("msg_id in draw_report_modal").parse::<u64>().expect("msg_id parse"));
                        let orig_channel_id = ChannelId::new(parts.next().expect("channel_id in draw_report_modal").parse::<u64>().expect("channel_id parse"));
                        let race_id = parts.next().expect("race_id in draw_report_modal").parse::<u64>().expect("race_id parse");
                        // Extract time inputs from modal (synchronous — do before deferring)
                        let mut time_a_str = None;
                        let mut time_b_str = None;
                        for row in &interaction.data.components {
                            for component in &row.components {
                                if let ActionRowComponent::InputText(input) = component {
                                    match input.custom_id.as_str() {
                                        "time_a" => time_a_str = input.value.clone(),
                                        "time_b" => time_b_str = input.value.clone(),
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let (Some(time_a_str), Some(time_b_str)) = (time_a_str, time_b_str) else {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true).content("Error: missing time inputs.")
                            )).await?;
                            return Ok(());
                        };
                        let Some(time_a) = finish::parse(&time_a_str) else {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true)
                                    .content(format!("Invalid time format for first team: \"{time_a_str}\". Use HH:MM:SS or HH:MM:SS.sss (for example, 01:23:45.123)."))
                            )).await?;
                            return Ok(());
                        };
                        let Some(time_b) = finish::parse(&time_b_str) else {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true)
                                    .content(format!("Invalid time format for second team: \"{time_b_str}\". Use HH:MM:SS or HH:MM:SS.sss (for example, 01:23:45.123)."))
                            )).await?;
                            return Ok(());
                        };
                        if time_a == time_b {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true)
                                    .content("Error: the two times are identical — cannot determine a winner. Please enter different times.")
                            )).await?;
                            return Ok(());
                        }
                        // Times parsed successfully — defer the response
                        interaction.create_response(ctx, CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new()
                        )).await?;
                        let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
                            let (mut transaction, http_client) = {
                                let data = ctx.data.read().await;
                                (
                                    data.get::<DbPool>().expect("database connection pool missing from Discord context").begin().await?,
                                    data.get::<HttpClient>().expect("HTTP client missing from Discord context").clone(),
                                )
                            };
                            let race = Race::from_id(&mut transaction, &http_client, Id::from(race_id)).await
                                .map_err(|_| Error::Sql(sqlx::Error::RowNotFound))?;
                            let event = race.event(&mut transaction).await
                                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
                            let is_organizer = event.organizers(&mut transaction).await
                                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                                .into_iter().any(|organizer| organizer.discord.is_some_and(|discord| discord.id == interaction.user.id));
                            if !is_organizer {
                                transaction.rollback().await?;
                                return Err("You must be an event organizer to use this command.".into());
                            }
                            let Entrants::Two([entrant_a, entrant_b]) = race.entrants.clone() else {
                                transaction.rollback().await?;
                                return Err("Error: this race does not have exactly two teams.".into());
                            };
                            let room = match &race.schedule {
                                RaceSchedule::Live { room: Some(url), .. } => url.clone(),
                                _ => {
                                    transaction.rollback().await?;
                                    return Err("Error: could not determine race room URL from race record.".into());
                                }
                            };
                            let (winner, winner_time, loser, loser_time) = if time_a < time_b {
                                (entrant_a, time_a, entrant_b, time_b)
                            } else {
                                (entrant_b, time_b, entrant_a, time_a)
                            };
                            let global_state = ctx.data.read().await.get::<GlobalState>().expect("global state missing from Discord context").clone();
                            let (transaction, _) = racetime_bot::report::complete_1v1_result(
                                transaction,
                                &*global_state,
                                &race,
                                &event,
                                winner,
                                Some(winner_time),
                                room.clone(),
                                loser,
                                Some(loser_time),
                                room,
                            ).await.map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
                            transaction.commit().await?;
                            Ok(())
                        }.await;
                        match result {
                            Ok(()) => {
                                orig_channel_id.edit_message(ctx, orig_msg_id, EditMessage::new().components(vec![])).await.ok();
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Final results submitted")
                                ).await?;
                            }
                            Err(e) => {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content(format!("Error: {}", e))
                                ).await?;
                            }
                        }
                    } else if let Some(params) = interaction.data.custom_id.strip_prefix("async_result_modal_") {
                        // Extract modal fields before any async work
                        let mut time_str = None;
                        let mut link_str: Option<String> = None;
                        for row in &interaction.data.components {
                            for component in &row.components {
                                if let ActionRowComponent::InputText(input) = component {
                                    match input.custom_id.as_str() {
                                        "time" => time_str = input.value.clone(),
                                        "link" => link_str = input.value.clone().filter(|s| !s.is_empty()),
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let Some(time_str) = time_str else {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true).content("Error: missing time input.")
                            )).await?;
                            return Ok(());
                        };
                        let Some((_, pg_interval)) = parse_hms(&time_str) else {
                            interaction.create_response(ctx, CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().ephemeral(true)
                                    .content(format!("Invalid time format: \"{time_str}\". Use H:MM:SS or HH:MM:SS."))
                            )).await?;
                            return Ok(());
                        };
                        interaction.create_response(ctx, CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new()
                        )).await?;

                        if let Some(pool_params) = params.strip_prefix("pool_") {
                            let Some(ref link) = link_str else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Error: a VOD link is required for pooled qualifier results."))
                                    .await?;
                                return Ok(());
                            };
                            if Url::parse(link).is_err() {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Error: enter a valid VOD URL."))
                                    .await?;
                                return Ok(());
                            }
                            let mut parts = pool_params.rsplitn(2, '_');
                            let control_version: i64 = parts.next().and_then(|value| value.parse().ok()).unwrap_or(-1);
                            let attempt_id: i64 = parts.next().and_then(|value| value.parse().ok()).unwrap_or(-1);
                            let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
                                let pool = ctx.data.read().await.get::<DbPool>().expect("db pool missing").clone();
                                let mut transaction = pool.begin().await?;
                                let is_organizer = sqlx::query_scalar::<_, bool>(r#"SELECT EXISTS(
                                    SELECT 1 FROM qualifier_attempts attempt
                                    JOIN organizers organizer ON organizer.series = attempt.series AND organizer.event = attempt.event
                                    JOIN users ON users.id = organizer.organizer
                                    WHERE attempt.id = $1 AND attempt.control_version = $2
                                      AND attempt.discord_thread = $3 AND users.discord_id = $4
                                )"#)
                                    .bind(attempt_id)
                                    .bind(control_version)
                                    .bind(interaction.channel_id.get() as i64)
                                    .bind(interaction.user.id.get() as i64)
                                    .fetch_one(&mut *transaction).await?;
                                let user = User::from_discord(&mut *transaction, interaction.user.id).await?
                                    .ok_or("User not found.")?;
                                if !is_organizer && !user.is_global_admin() {
                                    transaction.rollback().await?;
                                    return Err("You must be an organizer for this event to record its result.".into());
                                }
                                event::pooled_qualifiers::finalize(
                                    &mut transaction,
                                    attempt_id,
                                    control_version,
                                    event::pooled_qualifiers::Outcome::Finished(
                                        Duration::from_micros(
                                            u64::try_from(pg_interval.microseconds)
                                                .map_err(|_| "Finish time must be positive.")?,
                                        ),
                                    ),
                                    link_str.as_deref(),
                                    Some(user.id.into()),
                                ).await?;
                                transaction.commit().await?;
                                Ok(())
                            }.await;
                            match result {
                                Ok(()) => {
                                    let run = async_race::AsyncRun::PooledQualifier { attempt_id, control_version };
                                    async_race::clear_message_with_button(ctx, interaction.channel_id, &run.button_id("org_result")).await;
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Time recorded: {time_str}"))
                                    ).await?;
                                }
                                Err(error) => {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Error: {error}"))
                                    ).await?;
                                }
                            }
                        } else if let Some(qual_params) = params.strip_prefix("qual_") {
                            let mut parts = qual_params.rsplitn(2, '_');
                            let control_ref = parts.next().unwrap_or("");
                            let team_id: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(-1);
                            let control_pool = ctx.data.read().await.get::<DbPool>().expect("database pool").clone();
                            let Some(async_id) = event::asyncs::resolve_control(&control_pool, team_id, control_ref).await? else {
                                interaction.edit_response(ctx, EditInteractionResponse::new()
                                    .content("Error: invalid async kind in modal ID.")
                                ).await?;
                                return Ok(());
                            };

                            let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
                                let pool = ctx.data.read().await.get::<DbPool>().expect("db pool missing").clone();
                                async_race::authorize_qualifier_result(&pool, interaction.user.id, interaction.channel_id, team_id, async_id).await?;
                                let mut transaction = pool.begin().await?;

                                let team = Team::from_id(&mut transaction, Id::from(team_id)).await?
                                    .ok_or("Team not found.")?;
                                let team_name = team.name(&mut transaction).await?
                                    .unwrap_or_else(|| "Unknown Team".to_string().into());

                                let already_submitted = sqlx::query_scalar!(
                                    "SELECT submitted FROM async_teams WHERE team = $1 AND async_id = $2",
                                    team_id as _,
                                    async_id as _,
                                ).fetch_optional(&mut *transaction).await?
                                    .flatten()
                                    .is_some();

                                if already_submitted {
                                    transaction.rollback().await?;
                                    return Err(format!(
                                        "A result already exists for **{}**. Use `/result-async` with race_id/async_part to override.",
                                        team_name
                                    ).into());
                                }

                                sqlx::query!(
                                    "UPDATE async_teams SET submitted = NOW(), finish_time = $1 WHERE team = $2 AND async_id = $3",
                                    pg_interval,
                                    team_id as _,
                                    async_id as _
                                ).execute(&mut *transaction).await?;

                                let members = team.members(&mut transaction).await?;
                                for member in members {
                                    sqlx::query!(
                                        "INSERT INTO async_players (series, event, player, async_id, time, vod) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (series, event, player, async_id) DO UPDATE SET time = EXCLUDED.time, vod = COALESCE(EXCLUDED.vod, async_players.vod)",
                                        team.series as _,
                                        team.event,
                                        member.id as _,
                                        async_id as _,
                                        pg_interval,
                                        link_str.as_deref()
                                    ).execute(&mut *transaction).await?;
                                }

                                transaction.commit().await?;
                                Ok(())
                            }.await;

                            match result {
                                Ok(()) => {
                                    let run = async_race::AsyncRun::Qualifier { team_id, async_id };
                                    async_race::clear_message_with_button(ctx, interaction.channel_id, &run.button_id("org_result")).await;
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Time recorded: {}", time_str))
                                    ).await?;
                                }
                                Err(e) => {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Error: {e}"))
                                    ).await?;
                                }
                            }
                        } else if let Some(bracket_params) = params.strip_prefix("bracket_") {
                            let mut parts = bracket_params.rsplitn(2, '_');
                            let async_part: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(-1);
                            let race_id: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(-1);

                            let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
                                let pool = ctx.data.read().await.get::<DbPool>().expect("db pool missing").clone();
                                let mut transaction = pool.begin().await?;

                                let is_organizer = sqlx::query!(
                                    r#"SELECT EXISTS(SELECT 1 FROM organizers eo JOIN users u ON eo.organizer = u.id WHERE u.discord_id = $1) AS "exists!""#,
                                    interaction.user.id.get() as i64
                                ).fetch_one(&mut *transaction).await?.exists;

                                if !is_organizer {
                                    transaction.rollback().await?;
                                    return Err("You must be an event organizer to use this.".into());
                                }

                                let race = Race::from_id(&mut transaction, &reqwest::Client::new(), Id::from(race_id as u64)).await
                                    .map_err(|_| "Race not found.")?;

                                let already_submitted = sqlx::query!(
                                    "SELECT finish_time FROM async_times WHERE race_id = $1 AND async_part = $2 AND recorded_at IS NOT NULL",
                                    race_id,
                                    async_part as i32,
                                ).fetch_optional(&mut *transaction).await?.is_some();

                                if already_submitted {
                                    transaction.rollback().await?;
                                    return Err("A result already exists for this half of the async. Use `/result-async` with race_id/async_part to override.".into());
                                }

                                let user = User::from_discord(&mut *transaction, interaction.user.id).await?
                                    .ok_or("User not found.")?;

                                async_race::record_bracket_result(
                                    &mut transaction, race_id, async_part as i32,
                                    Some(pg_interval), user.id, link_str.as_deref(),
                                ).await?;

                                let ignored_race_ids = finalize_async_if_complete(ctx, &mut transaction, race_id, &race).await?;

                                transaction.commit().await?;
                                refresh_ignored_async_games(ctx, ignored_race_ids).await;
                                Ok(())
                            }.await;

                            match result {
                                Ok(()) => {
                                    let run = async_race::AsyncRun::BracketRace { race_id, async_part: async_part as u8 };
                                    async_race::clear_message_with_button(ctx, interaction.channel_id, &run.button_id("org_result")).await;
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Time recorded: {}", time_str))
                                    ).await?;
                                }
                                Err(e) => {
                                    interaction.edit_response(ctx, EditInteractionResponse::new()
                                        .content(format!("Error: {e}"))
                                    ).await?;
                                }
                            }
                        }
                    }
                },
                _ => {}
            }
            Ok(())
            }.await;
            result.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{interaction_desc}: {e} (interaction_id={interaction_id}, age_at_handler_ms={age_at_handler_ms}, handler_duration_ms={})", handler_started.elapsed().as_millis()).into() })
        }))
        .on_voice_state_update(|ctx, _, new| Box::pin(async move {
            if let Some(source_channel) = new.channel_id {
                if new.guild_id == Some(MULTIWORLD_GUILD) && all::<Element>().any(|region| region.voice_channel() == source_channel) {
                    let target_channel = ctx.data.read().await.get::<Element>().and_then(|regions| regions.get(&new.user_id)).copied().unwrap_or(Element::Light).voice_channel();
                    if source_channel != target_channel {
                        MULTIWORLD_GUILD.move_member(ctx, new.user_id, target_channel).await?;
                    }
                }
            }
            Ok(())
        }))
        .on_guild_member_addition(|ctx, new_member| Box::pin(async move {
                          if let Err(e) = crate::discord_role_manager::handle_member_join(ctx, new_member.guild_id, new_member.user.id).await {
                eprintln!("Failed to handle member join for user {}: {}", new_member.user.id, e);
            }
            Ok(())
        }))
        .task(|ctx_fut, _| async move {
            let db_pool = ctx_fut.read().await.data.read().await.get::<DbPool>().expect("database connection pool missing from Discord context").clone();

            let mut shutdown = shutdown;
            // Clean up expired invites every hour
            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Err(e) = crate::discord_role_manager::cleanup_expired_invites(&db_pool).await {
                            eprintln!("Failed to cleanup expired Discord invites: {}", e);
                        }
                    }
                    () = &mut shutdown => break,
                }
            }
            serenity_utils::shut_down(&*ctx_fut.read().await).await;
        })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    StartggReport(#[from] racetime_bot::Error),
    #[error(transparent)]
    SeedRoll(#[from] racetime_bot::RollError),
    #[error(transparent)]
    Draft(#[from] draft::Error),
    #[error(transparent)]
    EventData(#[from] event::DataError),
    #[error(transparent)]
    Serenity(#[from] serenity::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(
        "attempted to create scheduling thread in Discord guild that hasn't been initialized yet"
    )]
    UninitializedDiscordGuild(GuildId),
    #[error("attempted to create scheduling thread in Discord guild without command IDs")]
    UnregisteredDiscordGuild(GuildId),
}

struct RunnerTimezone {
    name: String,
    timezone: Option<Tz>,
}

async fn runner_timezones_for_entrant(
    transaction: &mut Transaction<'_, Postgres>,
    ctx: &DiscordCtx,
    entrant: &Entrant,
) -> Result<Vec<RunnerTimezone>, Error> {
    Ok(match entrant {
        Entrant::MidosHouseTeam(team) => team
            .members(transaction)
            .await?
            .into_iter()
            .map(|member| RunnerTimezone {
                name: member.display_name().to_owned(),
                timezone: member.timezone,
            })
            .collect(),
        Entrant::Discord { id, .. } => {
            if let Some(user) = User::from_discord(&mut **transaction, *id).await? {
                vec![RunnerTimezone {
                    name: user.display_name().to_owned(),
                    timezone: user.timezone,
                }]
            } else {
                let user = id.to_user(ctx).await?;
                vec![RunnerTimezone {
                    name: user.global_name.unwrap_or(user.name),
                    timezone: None,
                }]
            }
        }
        Entrant::Named { name, .. } => vec![RunnerTimezone {
            name: name.clone(),
            timezone: None,
        }],
    })
}

async fn runner_timezones_for_race(
    transaction: &mut Transaction<'_, Postgres>,
    ctx: &DiscordCtx,
    race: &Race,
) -> Result<Vec<RunnerTimezone>, Error> {
    let entrants = match &race.entrants {
        Entrants::Two(entrants) => entrants.to_vec(),
        Entrants::Three(entrants) => entrants.to_vec(),
        Entrants::Many(teams) => teams.iter().cloned().map(Entrant::MidosHouseTeam).collect(),
        Entrants::Named(_) | Entrants::Open | Entrants::Count { .. } => Vec::new(),
    };
    let mut runners = Vec::default();
    for entrant in &entrants {
        runners.extend(runner_timezones_for_entrant(transaction, ctx, entrant).await?);
    }
    Ok(runners)
}

fn push_runner_timezones(
    content: &mut MessageBuilder,
    runners: &[RunnerTimezone],
    language: Language,
) {
    if runners.is_empty() {
        return;
    }
    let now = Utc::now();
    content.push_line("");
    content.push_line("");
    if runners.iter().any(|runner| runner.timezone.is_some()) {
        content.push(match language {
            French => "Fuseaux horaires :",
            English | German | Portuguese => "Timezones:",
        });
        content.push_line("");
        for runner in runners {
            content.push_safe(&runner.name);
            content.push(": ");
            if let Some(timezone) = runner.timezone {
                content.push_mono(timezone.to_string());
                content.push(" (");
                content.push(timezone_utc_offset(timezone, now));
                content.push(')');
            } else {
                content.push(match language {
                    French => "non défini",
                    English | German | Portuguese => "not set",
                });
            }
            content.push_line("");
        }
    }
    if runners.iter().any(|runner| runner.timezone.is_none()) {
        if runners.iter().any(|runner| runner.timezone.is_some()) {
            content.push_line("");
        }
        content.push(match language {
            French => "-# Vous pouvez définir votre fuseau horaire sur votre page de profil Hyrule Town Hall",
            English | German | Portuguese => "-# You can set your timezone on your Hyrule Town Hall profile page",
        });
        content.push(match language {
            French => ". Pour y accéder, connectez-vous puis cliquez sur votre nom d'utilisateur dans le coin supérieur droit. Une fois d\u{00e9}fini, il appara\u{00ee}tra dans les futurs fils de planification et sera utilis\u{00e9} comme fuseau horaire par d\u{00e9}faut pour vos horaires de planification lorsqu'aucun fuseau horaire n'est fourni",
            English | German | Portuguese => ". You can get there by logging in and clicking your username in the top right corner. Once set, it will show up in any future scheduling thread and be used as the default for your scheduling times when no timezone is provided",
        });
        content.push('.');
    }
}

pub(crate) fn split_discord_message(mut content: String) -> Vec<String> {
    const LIMIT: usize = 1_900;
    let mut chunks = Vec::new();
    while content.len() > LIMIT {
        let mut cutoff = LIMIT;
        while !content.is_char_boundary(cutoff) {
            cutoff -= 1
        }
        if let Some(line_break) = content[..cutoff].rfind('\n') {
            cutoff = line_break + 1;
        } else if let Some(space) = content[..cutoff].rfind(' ') {
            cutoff = space + 1;
        }
        chunks.push(content[..cutoff].trim_end().to_owned());
        content = content[cutoff..].trim_start().to_owned();
    }
    if !content.is_empty() {
        chunks.push(content);
    }
    chunks
}

/// Keep settings after the welcome paragraph, ahead of scheduling instructions.
pub(crate) fn insert_scheduling_settings(opening: &str, settings: &str) -> String {
    if settings.is_empty() {
        return opening.to_owned();
    }
    if let Some((welcome, instructions)) = opening.split_once("\n\n") {
        format!("{welcome}\n\n{settings}\n\n{instructions}")
    } else {
        format!("{opening}\n\n{settings}")
    }
}

pub(crate) async fn create_scheduling_thread<'a>(
    ctx: &DiscordCtx,
    mut transaction: Transaction<'a, Postgres>,
    races: &mut [Race],
    game_count: i16,
) -> Result<Transaction<'a, Postgres>, Error> {
    let event = races[0].event(&mut transaction).await?;
    let managed_delay = event::stream_delay::StreamDelayChoice::scheduled_for_event(&event);
    if !races[0].is_custom() {
        racetime_bot::baselines::validate_match(&event, game_count).map_err(sqlx::Error::Protocol)?;
    }
    // Save every game's decision before publishing the opening message. A Discord failure
    // must not roll back an outcome that players might already have seen.
    for race in races.iter() {
        race.save(&mut transaction).await?;
    }
    transaction.commit().await?;
    let pool = ctx.data.read().await.get::<DbPool>().expect("database pool missing").clone();
    transaction = pool.begin().await?;
    let mut choice_summaries = Vec::new();
    for race in races.iter() {
        if race.is_custom() {
            let summary = if let Some(generator) = &event.seed_gen_type {
                generator.scheduling_thread_str(&pool, race, event.round_modes.as_ref(), event.automated_asyncs && race.supports_async(), event.draft_kind_str.is_some(), managed_delay).await
            } else {
                None
            };
            if let Some(summary) = summary.or_else(|| race.completed_mode(&event).map(|mode| format!("Mode: {mode}"))) {
                let prefix = race.game.map(|game| format!("Game {game}\n")).unwrap_or_default();
                choice_summaries.push(format!("{prefix}{summary}"));
            }
        } else if let Some(snapshot) = racetime_bot::choice_resolution::read(&mut *transaction, race.id).await?
            .filter(|snapshot| snapshot.visible_at(racetime_bot::choice_resolution::Timing::RaceCreation)) {
            let prefix = race.game.map(|game| format!("Game {game}\n")).unwrap_or_default();
            choice_summaries.push(format!("{prefix}{}", snapshot.without_stream_delay(managed_delay).display(event.automated_asyncs || matches!(race.schedule, RaceSchedule::Async { .. }))));
        }
    }
    let race_ids = races.iter().map(|race| i64::from(race.id)).collect_vec();
    let race = &mut races[0];
    let (Some(guild_id), Some(scheduling_channel)) =
        (event.discord_guild, event.discord_scheduling_channel)
    else {
        return Ok(transaction);
    };
    let command_ids = match ctx
        .data
        .read()
        .await
        .get::<CommandIds>()
        .and_then(|command_ids| command_ids.get(&guild_id).copied())
    {
        None => return Err(Error::UninitializedDiscordGuild(guild_id)),
        Some(None) => return Err(Error::UnregisteredDiscordGuild(guild_id)),
        Some(Some(command_ids)) => command_ids,
    };
    let participant_chunks = if matches!(race.entrants, Entrants::Many(_)) {
        let mut participants = MessageBuilder::default();
        for team in race.teams() {
            participants
                .mention_team(&mut transaction, Some(guild_id), team)
                .await?;
            participants.push_line("");
        }
        split_discord_message(participants.build())
    } else {
        Vec::new()
    };
    let mut title = if_chain! {
        if let French = event.language;
        if let (Some(phase), Some(round)) = (race.phase.as_ref(), race.round.as_ref());
        if let Some(Some(info_prefix)) = sqlx::query_scalar!("SELECT display_fr FROM phase_round_options WHERE series = $1 AND event = $2 AND phase = $3 AND round = $4", event.series as _, &event.event, phase, round).fetch_optional(&mut *transaction).await?;
        then {
            match race.entrants {
                Entrants::Open | Entrants::Count { .. } => info_prefix,
                Entrants::Named(ref entrants) => format!("{info_prefix} : {entrants}"),
                Entrants::Two([ref team1, ref team2]) => format!(
                    "{info_prefix} : {} vs {}",
                    team1.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team2.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                ),
                Entrants::Three([ref team1, ref team2, ref team3]) => format!(
                    "{info_prefix} : {} vs {} vs {}",
                    team1.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team2.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team3.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                ),
                Entrants::Many(ref teams) => format!("{info_prefix} : {} entrants", teams.len()),
            }
        } else {
            let info_prefix = format!("{}{}{}",
                race.phase.as_deref().unwrap_or(""),
                if race.phase.is_none() || race.round.is_none() { "" } else { " " },
                race.round.as_deref().unwrap_or(""),
            );
            match race.entrants {
                Entrants::Open | Entrants::Count { .. } => if info_prefix.is_empty() { format!("Untitled Race") } else { info_prefix },
                Entrants::Named(ref entrants) => format!("{info_prefix}{}{entrants}", if info_prefix.is_empty() { "" } else { ": " }),
                Entrants::Two([ref team1, ref team2]) => format!(
                    "{info_prefix}{}{} vs {}",
                    if info_prefix.is_empty() { "" } else { ": " },
                    team1.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team2.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                ),
                Entrants::Three([ref team1, ref team2, ref team3]) => format!(
                    "{info_prefix}{}{} vs {} vs {}",
                    if info_prefix.is_empty() { "" } else { ": " },
                    team1.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team2.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                    team3.name(&mut transaction, ctx).await?.unwrap_or(Cow::Borrowed("(unnamed)")),
                ),
                Entrants::Many(ref teams) => format!("{info_prefix}{}{} entrants", if info_prefix.is_empty() { "" } else { ": " }, teams.len()),
            }
        }
    };
    if let Some(custom_title) = &race.custom_title {
        title.clone_from(custom_title);
    }
    let runner_timezones = runner_timezones_for_race(&mut transaction, ctx, race).await?;
    let mut settings = MessageBuilder::default();
    if !choice_summaries.is_empty() {
        if let Some(config) = event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config).filter(|_| !race.is_custom()) {
            if let Some(baseline) = config.pending_baseline(race, event.draft_kind_str.is_some()) {
                settings.push_line(baseline);
            }
        }
        settings.push(choice_summaries.join("\n\n"));
    } else if let Some(ref sgt) = event.seed_gen_type {
        let db_pool = ctx
            .data
            .read()
            .await
            .get::<DbPool>()
            .expect("database connection pool missing from Discord context")
            .clone();
        let is_async =
            event.automated_asyncs || matches!(race.schedule, RaceSchedule::Async { .. });
        if let Some(display_str) = sgt
            .scheduling_thread_str(&db_pool, race, event.round_modes.as_ref(), is_async, event.draft_kind_str.is_some(), managed_delay)
            .await
        {
            settings.push(display_str);
        }
    }
    let mut content = MessageBuilder::default();
    if_chain! {
        if let French = event.language;
        if let (Some(phase), Some(round)) = (race.phase.as_ref(), race.round.as_ref());
        if let Some(Some(phase_round)) = sqlx::query_scalar!("SELECT display_fr FROM phase_round_options WHERE series = $1 AND event = $2 AND phase = $3 AND round = $4", event.series as _, &event.event, phase, round).fetch_optional(&mut *transaction).await?;
        if game_count == 1;
        if event.asyncs_allowed();
        if race.supports_async();
        if let None | Some(draft::Kind::TournoiFrancoS3 | draft::Kind::TournoiFrancoS4) = event.draft_kind();
        then {
            if !matches!(race.entrants, Entrants::Many(_)) {
                for team in race.teams() {
                    content.mention_team(&mut transaction, Some(guild_id), team).await?;
                    content.push(' ');
                }
            }
            content.push("Bienvenue dans votre ");
            content.push_safe(phase_round);
            content.push(".");
            content.push_line("");
            content.push_line("");
            content.push("• ");
            content.mention_command(command_ids.schedule, "schedule");
            content.push(" — planifier (ou replanifier) votre race en live");
            content.push_line("");
            content.push("• ");
            content.mention_command(command_ids.schedule_async, "schedule-async");
            content.push(" — planifier votre async");
            content.push_line("");
            content.push("• ");
            content.mention_command(command_ids.schedule_remove, "schedule-remove");
            content.push(" — annuler");
            content.push_line("");
            content.push_line("");
            content.push("Vous pouvez entrer directement la date (par exemple `vendredi 20h UTC`, `demain 15h CET` ou `vendredi 20h Europe/Paris`) ou utiliser <https://hammertime.cyou/> pour générer un timestamp Discord. Si vous n'indiquez pas de fuseau horaire, votre fuseau horaire de profil sera utilisé s'il est défini ; sinon UTC sera utilisé.");
        } else {
            if !matches!(race.entrants, Entrants::Many(_)) {
                for team in race.teams() {
                    content.mention_team(&mut transaction, Some(guild_id), team).await?;
                    content.push(' ');
                }
            }
            content.push("Welcome to your ");
            if let Some(ref phase) = race.phase {
                content.push_safe(phase.clone());
                content.push(' ');
            }
            if let Some(ref round) = race.round {
                content.push_safe(round.clone());
                content.push(' ');
            }
            content.push("match.");
            if speedgaming_export::LEGACY_IMPORT_ENABLED && let Some(speedgaming_slug) = &event.speedgaming_slug {
                content.push_line("");
                content.push_line("");
                content.push("Use <https://speedgaming.org/");
                content.push(speedgaming_slug);
                if game_count > 1 {
                    content.push("/submit> to schedule your races.");
                } else {
                    content.push("/submit> to schedule your race.");
                }
            } else {
                content.push_line("");
                content.push_line("");
                content.push("• ");
                content.mention_command(command_ids.schedule, "schedule");
                if event.asyncs_allowed() && race.supports_async() {
                    content.push(" — schedule (or reschedule) as a live race");
                    content.push_line("");
                    content.push("• ");
                    content.mention_command(command_ids.schedule_async, "schedule-async");
                    content.push(" — schedule as an async");
                } else {
                    content.push(" — schedule or reschedule your race");
                }
                content.push_line("");
                content.push("• ");
                content.mention_command(command_ids.schedule_remove, "schedule-remove");
                content.push(" — cancel scheduling");
                content.push_line("");
                content.push_line("");
                content.push("You can enter a time in natural english language (e.g. `friday 8pm UTC`, `tomorrow 15:00 EST`, or `friday 20:00 Europe/Berlin`) or use <https://hammertime.cyou/> to generate a Discord timestamp. If no timezone is provided, your profile timezone is used if set; otherwise UTC is assumed.");
                if game_count > 1 {
                    content.push(" You can use the ");
                    content.push_mono("game:");
                    content.push(" parameter with these commands to schedule subsequent games ahead of time.");
                }
            }
        }
    };
    let timezone_chunks = if matches!(race.entrants, Entrants::Many(_)) {
        let mut timezones = MessageBuilder::default();
        push_runner_timezones(&mut timezones, &runner_timezones, event.language);
        split_discord_message(timezones.build())
    } else {
        push_runner_timezones(&mut content, &runner_timezones, event.language);
        Vec::new()
    };
    // Show settings choices that every scheduled participant selected.
    let mut choice_requirements = event.choice_requirements();
    if let Some(choice) = managed_delay {
        choice_requirements.retain(|(key, _)| *key != choice.key());
    }
    if event.seed_gen_type.as_ref().and_then(racetime_bot::choice_resolution::config).is_none() && !choice_requirements.is_empty() {
        if race.teams().count() > 1 {
            let (_, choices) =
                racetime_bot::choice_resolution::preferences_for_race(&mut *transaction, race).await?;
            let agreed = choice_requirements
                .into_iter()
                .filter_map(|(key, label)| {
                    racetime_bot::format_choice_label(
                        &label,
                        choices.get(key).copied().unwrap_or_default(),
                    )
                })
                .collect_vec();
            if !agreed.is_empty() {
                content.push_line("");
                content.push_line("");
                content.push("Both players agreed on: ");
                content.push_safe(agreed.join(", "));
                content.push('.');
            }
        }
    }
    if let Some(choice) = managed_delay {
        if let Some(teams) = race.teams_opt() {
            if teams.count() > 0 && !matches!(race.schedule, RaceSchedule::Async { .. }) {
                let uses_delay = choice.race_uses_delay(&mut transaction, race, None, event.allows_no_preference(choice.key())).await?;
                let delay = event::stream_delay::delay_label(race.stream_delay(&event), uses_delay);
                content.push_line("");
                content.push_line("");
                content.push(format!("Stream delay when this thread opened: {delay}."));
            }
        }
    }
    if let Some(deadline) = race.scheduling_deadline {
        content.push_line("");
        content.push_line("");
        content.push(format!(
            "You have until <t:{}:F> to schedule this race.",
            deadline.timestamp()
        ));
    }
    if title.len() > 100 {
        // Discord thread titles are limited to 100 characters, unclear on specifics, limit to 100 bytes to be safe
        let mut cutoff = 100 - "[…]".len();
        while !title.is_char_boundary(cutoff) {
            cutoff -= 1
        }
        title.truncate(cutoff);
        title.push_str("[…]");
    }
    if let Some(draft_kind) = event.draft_kind() {
        if !draft_kind.uses_button_draft() {
            if let Some(ref draft) = race.draft {
                let mut msg_ctx = draft::MessageContext::Discord {
                    teams: race.teams().cloned().collect(),
                    team: Team::dummy(),
                    transaction,
                    guild_id,
                    command_ids,
                };
                content.push_line("");
                content.push_line("");
                content.push(
                    draft
                        .next_step(&draft_kind, race.game, &mut msg_ctx)
                        .await?
                        .message,
                );
                transaction = msg_ctx.into_transaction();
            }
        }
    }
    let content = insert_scheduling_settings(&content.build(), &settings.build());
    let mut content_chunks = split_discord_message(content).into_iter();
    let opening_content = content_chunks.next().unwrap_or_default();
    let thread_id = if let Some(ChannelType::Forum) = scheduling_channel
        .to_channel(ctx)
        .await?
        .guild()
        .map(|c| c.kind)
    {
        scheduling_channel
            .create_forum_post(
                ctx,
                CreateForumPost::new(title, CreateMessage::default().content(opening_content))
                    .auto_archive_duration(AutoArchiveDuration::OneWeek),
            )
            .await?
            .id
    } else {
        let thread = scheduling_channel
            .create_thread(
                ctx,
                CreateThread::new(title)
                    .kind(ChannelType::PublicThread)
                    .auto_archive_duration(AutoArchiveDuration::OneWeek),
            )
            .await?;
        thread.say(ctx, opening_content).await?;
        thread.id
    };
    // Preserve the thread link even if delivery of a later message needs retrying.
    sqlx::query("UPDATE races SET scheduling_thread = $1 WHERE id = ANY($2)")
        .bind(thread_id.get() as i64).bind(&race_ids).execute(&mut *transaction).await?;
    transaction.commit().await?;
    transaction = pool.begin().await?;
    for chunk in content_chunks.chain(participant_chunks).chain(timezone_chunks) {
        thread_id.say(ctx, chunk).await?;
    }
    race.scheduling_thread = Some(thread_id);
    if let Some(draft_kind) = event.draft_kind() {
        if matches!(race.entrants, Entrants::Two(_) | Entrants::Three(_))
            && race.draft.is_some()
            && draft_kind.uses_button_draft()
        {
            thread_id
                .send_message(
                    ctx,
                    CreateMessage::new()
                        .content("Any participant may click **Start Draft** to start the draft.")
                        .button(
                            CreateButton::new("draft_start")
                                .label("Start Draft")
                                .style(ButtonStyle::Primary),
                        ),
                )
                .await?;
        }
    }
    for race in races.iter_mut() {
        race.scheduling_thread = Some(thread_id);
        sqlx::query("UPDATE races SET resolved_settings = jsonb_set(resolved_settings, '{announced}', 'true') WHERE id = $1 AND resolved_settings->>'timing' = 'race_creation'")
            .bind(i64::from(race.id)).execute(&mut *transaction).await?;
    }
    Ok(transaction)
}

pub(crate) async fn handle_race(
    discord_ctx: DiscordCtx,
    cal_event: cal::Event,
    event: event::Data<'_>,
) -> Result<(), Error> {
    let discord_ctx = discord_ctx.clone();
    let cal_event = cal_event.clone();
    let event = event.clone();

    let mut transaction = {
        let discord_data = discord_ctx.data.read().await;
        discord_data
            .get::<DbPool>()
            .expect("database connection pool missing from Discord context")
            .begin()
            .await?
    };

    // The async manager may observe the same due race more than once. Do not
    // repeat seed generation or organizer notifications for the same async part.
    let already_notified = match cal_event.kind {
        cal::EventKind::Async1 => {
            sqlx::query_scalar::<_, bool>("SELECT async_notified_1 FROM races WHERE id = $1")
        }
        cal::EventKind::Async2 => {
            sqlx::query_scalar::<_, bool>("SELECT async_notified_2 FROM races WHERE id = $1")
        }
        cal::EventKind::Async3 => {
            sqlx::query_scalar::<_, bool>("SELECT async_notified_3 FROM races WHERE id = $1")
        }
        cal::EventKind::Normal => panic!("attempted to handle a normal race as an async"),
    }
    .bind(i64::from(cal_event.race.id))
    .fetch_one(&mut *transaction)
    .await?;
    if already_notified {
        transaction.commit().await?;
        return Ok(());
    }

    let seed_prepared = cal_event.race.seed.files().is_some();
    let uses_seed = async_race::uses_seed(&cal_event.race.seed, event.seed_gen_type.is_some());

    if let Some(seed_gen_type) = event.seed_gen_type.as_ref().filter(|_| !seed_prepared) {
        transaction.commit().await?;
        let discord_data = discord_ctx.data.read().await;
        let global_state = discord_data
            .get::<GlobalState>()
            .expect("Global State missing from Discord context");
        let mut updates = global_state
            .clone()
            .roll_seed_for_event(seed_gen_type, &cal_event, &event)
            .await;

        // Loop until we get an update saying the seed data is done rolling.
        let (seed, resolved_randoms) = loop {
            match updates.recv().await {
                Some(racetime_bot::SeedRollUpdate::Done {
                    seed,
                    resolved_randoms: seed_resolved_randoms,
                    ..
                }) => {
                    break (seed, seed_resolved_randoms);
                }
                Some(racetime_bot::SeedRollUpdate::Error(e)) => return Err(e.into()),
                None => return Err(racetime_bot::RollError::ChannelClosed.into()),
                _ => {}
            }
        };

        transaction = global_state.db_pool.begin().await?;

        // Write seed to unified seed_data JSONB column
        if let Some(mut seed_data_json) = seed.to_seed_data() {
            if let Some(ref resolved_randoms) = resolved_randoms {
                seed_data_json["resolved_randoms"] = serde_json::json!(resolved_randoms);
            }
            sqlx::query!(
                "UPDATE races SET seed_data = $1 WHERE id = $2",
                seed_data_json,
                cal_event.race.id as _,
            )
            .execute(&mut *transaction)
            .await?;
        }
        // Also keep hash1..5 columns in sync (still present for display compatibility)
        if let Some([ref hash1, ref hash2, ref hash3, ref hash4, ref hash5]) = seed.file_hash {
            sqlx::query!("UPDATE races SET hash1 = $1, hash2 = $2, hash3 = $3, hash4 = $4, hash5 = $5 WHERE id = $6", hash1 as _, hash2 as _, hash3 as _, hash4 as _, hash5 as _, cal_event.race.id as _,).execute(&mut *transaction).await?;
        }
    }

    for team in cal_event.active_teams() {
        let mut content = MessageBuilder::default();
        content.push("Async preparation can begin for ");
        content
            .mention_team(&mut transaction, event.discord_guild, team)
            .await?;

        async_race::append_organizer_start_instructions(&mut content, uses_seed);

        let msg = content.build();
        if let Some(channel) = event.discord_organizer_channel {
            channel.say(&discord_ctx, msg).await?;
        }
    }

    match cal_event.kind {
        cal::EventKind::Async1 => {
            sqlx::query!(
                "UPDATE races SET async_notified_1 = TRUE WHERE id = $1",
                cal_event.race.id as _
            )
            .execute(&mut *transaction)
            .await?;
        }
        cal::EventKind::Async2 => {
            sqlx::query!(
                "UPDATE races SET async_notified_2 = TRUE WHERE id = $1",
                cal_event.race.id as _
            )
            .execute(&mut *transaction)
            .await?;
        }
        cal::EventKind::Async3 => {
            sqlx::query!(
                "UPDATE races SET async_notified_3 = TRUE WHERE id = $1",
                cal_event.race.id as _
            )
            .execute(&mut *transaction)
            .await?;
        }
        cal::EventKind::Normal => panic!("Why are we having a normal race in an async"),
    };

    transaction.commit().await?;
    Ok(())
}

/// Helper function to find race and async part from thread ID
async fn find_race_from_thread(
    transaction: &mut Transaction<'_, Postgres>,
    thread_id: i64,
) -> Result<Option<(i64, i32)>, sqlx::Error> {
    // Check each async thread column to find which one matches
    let race_row = sqlx::query!(
        r#"
        SELECT id,
               CASE
                   WHEN async_thread1 = $1 THEN 1
                   WHEN async_thread2 = $1 THEN 2
                   WHEN async_thread3 = $1 THEN 3
                   ELSE NULL
               END as async_part
        FROM races
        WHERE async_thread1 = $1 OR async_thread2 = $1 OR async_thread3 = $1
        "#,
        thread_id
    )
    .fetch_optional(&mut **transaction)
    .await?;

    Ok(race_row.map(|row| (row.id, row.async_part.unwrap_or(0))))
}

/// Helper function to find qualifier team and kind from thread ID
async fn find_qualifier_from_thread(
    transaction: &mut Transaction<'_, Postgres>,
    thread_id: i64,
) -> Result<Option<(Id<Teams>, i64)>, sqlx::Error> {
    sqlx::query!(
        r#"SELECT team AS "team: Id<Teams>", async_id
           FROM async_teams
           WHERE discord_thread = $1"#,
        thread_id
    )
    .fetch_optional(&mut **transaction)
    .await
    .map(|row| row.map(|r| (r.team, r.async_id)))
}

pub(crate) async fn result_async_command(
    ctx: &DiscordCtx,
    interaction: &CommandInteraction,
) -> Result<(), Error> {
    handle_async_command(ctx, interaction, false).await
}

pub(crate) async fn forfeit_async_command(
    ctx: &DiscordCtx,
    interaction: &CommandInteraction,
) -> Result<(), Error> {
    handle_async_command(ctx, interaction, true).await
}

fn async_result_error_response(error: &Error) -> EditInteractionResponse {
    let message = match error {
        Error::StartggReport(error) if racetime_bot::report::rejected_completed_set(error) => {
            "start.gg rejected the report because the set is already complete. HTH could not save the change. To add a missing recording to a confirmed race, use **Add missing VOD** on its HTH race details page."
        }
        Error::StartggReport(_) => {
            "HTH could not report the result to start.gg. Check the set on start.gg before trying again."
        }
        _ => "HTH could not save the async result. Please contact an admin if the error persists.",
    };
    EditInteractionResponse::new()
        .content(message)
        .components(vec![])
}

async fn confirm_bracket_async_override(
    ctx: &DiscordCtx,
    interaction: &ComponentInteraction,
    race_id: i64,
    async_part: i32,
    total_seconds: Option<i64>,
    nonce: u64,
) -> Result<(), Error> {
    interaction
        .create_response(
            ctx,
            CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
        )
        .await?;

    let result: Result<Option<String>, Error> = async {
        let pool = ctx
            .data
            .read()
            .await
            .get::<DbPool>()
            .expect("database connection pool missing from Discord context")
            .clone();
        let mut transaction = pool.begin().await?;
        let Some(user) = verify_organizer_for_button(ctx, interaction, &mut transaction).await? else {
            return Ok(None);
        };
        let Some(link) = pending_async_vods(ctx).await.lock().await.remove(&nonce) else {
            return Ok(Some(
                "This override has expired. Run the command again to make a new request.".into(),
            ));
        };
        let finish_time = total_seconds.map(|seconds| PgInterval {
            months: 0,
            days: 0,
            microseconds: seconds * 1_000_000,
        });
        let updated = sqlx::query!(
            "UPDATE async_times SET finish_time = $1, recorded_at = NOW(), recorded_by = $2, link = $3 WHERE race_id = $4 AND async_part = $5",
            finish_time,
            user.id as _,
            link,
            race_id,
            async_part,
        )
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(Some(
                "The async result no longer exists. Run the command again to review the current result.".into(),
            ));
        }
        let race = Race::from_id(
            &mut transaction,
            &reqwest::Client::new(),
            Id::from(race_id as u64),
        )
        .await
        .map_err(|_| Error::Sql(sqlx::Error::RowNotFound))?;
        let ignored_race_ids =
            finalize_async_if_complete(ctx, &mut transaction, race_id, &race).await?;
        transaction.commit().await?;
        refresh_ignored_async_games(ctx, ignored_race_ids).await;

        let display_order = get_display_order(&race, async_part);
        let ordinal = match display_order {
            1 => "1st",
            2 => "2nd",
            3 => "3rd",
            n => &format!("{n}th"),
        };
        Ok(Some(match total_seconds {
            Some(seconds) => format!(
                "Override confirmed. Time recorded for {ordinal} half: {:02}:{:02}:{:02}",
                seconds / 3600, (seconds % 3600) / 60, seconds % 60,
            ),
            None => format!("Override confirmed. Forfeit recorded for {ordinal} half."),
        }))
    }
    .await;

    match result {
        Ok(Some(message)) => {
            interaction
                .edit_response(
                    ctx,
                    EditInteractionResponse::new().content(message).components(vec![]),
                )
                .await?;
            async_race::clear_message_with_button(
                ctx,
                interaction.channel_id,
                &interaction.data.custom_id,
            )
            .await;
        }
        Ok(None) => {}
        Err(error) => {
            if let Err(response_error) = interaction
                .edit_response(ctx, async_result_error_response(&error))
                .await
            {
                log::error!("Failed to show async override error for race {race_id}: {response_error}");
            }
            return Err(error);
        }
    }
    Ok(())
}

// Use the same game aggregation and completion rules as live racetime results.
async fn report_async_race_to_external_platforms(
    transaction: &mut Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    startgg_token: &str,
    challonge_api_key: &str,
    race: &Race,
    event: &event::Data<'_>,
    winner_team: &Team,
) -> Result<Vec<Id<Races>>, Error> {
    let mut ignored_race_ids = Vec::new();
    if let cal::Source::StartGG {
        event: ref event_slug,
        ..
    } = race.source
    {
        let winner_id = winner_team.startgg_id.as_ref().ok_or_else(|| {
            racetime_bot::Error::Custom(
                "Cannot report async result: winner has no start.gg entrant ID".into(),
            )
        })?;
        let (decided, ignored) = racetime_bot::report::report_startgg_result(
            transaction,
            http_client,
            startgg_token,
            race,
            winner_id,
            event.startgg_double_rr,
            event.startgg_rr_play_all,
        )
        .await?;
        ignored_race_ids = ignored;
        if decided && event.swiss_standings {
            startgg::refresh_swiss_standings(
                http_client.clone(),
                event_slug.clone(),
                startgg_token.to_owned(),
            )
            .await;
        }
    }
    if let cal::Source::Challonge { ref id } = race.source {
        if let Some(ref winner_id) = winner_team.challonge_id {
            if let Err(e) = challonge::report::report_result(
                http_client,
                challonge_api_key,
                id,
                winner_id,
                &[(1, 0)],
            )
            .await
            {
                log::error!("Failed to report async race result to Challonge: {e:?}");
            }
        }
    }
    Ok(ignored_race_ids)
}

fn get_display_order(race: &Race, async_part: i32) -> i32 {
    match &race.schedule {
        RaceSchedule::Async {
            start1,
            start2,
            start3,
            ..
        } => {
            // Get all scheduled start times that are not None
            let mut scheduled_times = Vec::new();
            if let Some(time) = start1 {
                scheduled_times.push((1, *time));
            }
            if let Some(time) = start2 {
                scheduled_times.push((2, *time));
            }
            if let Some(time) = start3 {
                scheduled_times.push((3, *time));
            }

            // Sort by start time
            scheduled_times.sort_by_key(|&(_, time)| time);

            // Find the position of this async part in the sorted list
            if let Some(position) = scheduled_times
                .iter()
                .position(|&(part, _)| part == async_part as u8)
            {
                (position + 1) as i32 // Convert to 1-based display order
            } else {
                // Fallback to async_part number if not found
                async_part
            }
        }
        _ => async_part, // Fallback
    }
}

async fn handle_async_command(
    ctx: &DiscordCtx,
    interaction: &CommandInteraction,
    is_forfeit: bool,
) -> Result<(), Error> {
    // Defer the response immediately to prevent timeout
    interaction
        .create_response(
            ctx,
            CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new().ephemeral(false),
            ),
        )
        .await?;

    let pool = ctx
        .data
        .read()
        .await
        .get::<DbPool>()
        .expect("database connection pool missing from Discord context")
        .clone();
    let mut transaction = pool.begin().await?;

    // Check if user is an organizer
    let user_id = interaction.user.id;
    let is_organizer = sqlx::query!(
        r#"
        SELECT EXISTS(
            SELECT 1 FROM organizers eo
            JOIN users u ON eo.organizer = u.id
            WHERE u.discord_id = $1
        ) as "exists!"
        "#,
        user_id.get() as i64
    )
    .fetch_one(&mut *transaction)
    .await?
    .exists;

    if !is_organizer {
        interaction
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content("You must be an event organizer to use this command."),
            )
            .await?;
        transaction.rollback().await?;
        return Ok(());
    }

    // Try to get race_id and async_part from command options first (for backward compatibility)
    let (race_id, async_part) = if let (Some(race_id_opt), Some(async_part_opt)) = (
        interaction
            .data
            .options
            .iter()
            .find(|opt| opt.name == "race_id")
            .and_then(|opt| opt.value.as_str())
            .and_then(|s| s.parse::<i64>().ok()),
        interaction
            .data
            .options
            .iter()
            .find(|opt| opt.name == "async_part")
            .and_then(|opt| match opt.value {
                CommandDataOptionValue::Integer(part) => Some(part),
                _ => None,
            }),
    ) {
        (race_id_opt, async_part_opt)
    } else {
        // Try to get from thread context
        let thread_id = interaction.channel_id.get() as i64;
        match find_race_from_thread(&mut transaction, thread_id).await? {
            Some((race_id, async_part)) => (race_id, async_part as i64),
            None => {
                // Check if it's a qualifier thread
                if let Some((team_id, async_id)) =
                    find_qualifier_from_thread(&mut transaction, thread_id).await?
                {
                    // Check if request has link parameter
                    let link: Option<String> = interaction
                        .data
                        .options
                        .iter()
                        .find(|opt| opt.name == "link")
                        .and_then(|opt| opt.value.as_str())
                        .map(|s| s.to_string());

                    let team = Team::from_id(&mut transaction, team_id)
                        .await?
                        .ok_or(sqlx::Error::RowNotFound)?;
                    let team_name = team
                        .name(&mut transaction)
                        .await?
                        .unwrap_or_else(|| "Unknown Team".to_string().into());

                    // For result commands, parse time before checking for an existing submission
                    let (qual_time_str, qual_total_seconds, qual_pg_interval) = if !is_forfeit {
                        let time_str = interaction
                            .data
                            .options
                            .iter()
                            .find(|opt| opt.name == "time")
                            .and_then(|opt| opt.value.as_str())
                            .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?
                            .to_string();

                        let Some((total_seconds, pg_interval)) = parse_hms(&time_str) else {
                            interaction
                                .edit_response(
                                    ctx,
                                    EditInteractionResponse::new()
                                        .content("Time must be in format hh:mm:ss"),
                                )
                                .await?;
                            transaction.rollback().await?;
                            return Ok(());
                        };

                        (Some(time_str), Some(total_seconds), Some(pg_interval))
                    } else {
                        (None, None, None)
                    };

                    // Check if a result already exists
                    let already_submitted = sqlx::query_scalar!(
                        "SELECT submitted FROM async_teams WHERE team = $1 AND async_id = $2",
                        team_id as _,
                        async_id as _,
                    )
                    .fetch_optional(&mut *transaction)
                    .await?
                    .flatten()
                    .is_some();

                    if already_submitted {
                        let new_desc = if is_forfeit {
                            "forfeit".to_string()
                        } else {
                            qual_time_str.as_ref().unwrap().clone()
                        };
                        let nonce = interaction.id.get();

                        let confirm_id = if is_forfeit {
                            format!(
                                "async_override_qualifier_forfeit_{}_a{}_{}",
                                team_id, async_id, nonce
                            )
                        } else {
                            format!(
                                "async_override_qualifier_result_{}_a{}_{}_{}",
                                team_id,
                                async_id,
                                qual_total_seconds.unwrap(),
                                nonce
                            )
                        };

                        // Stash the vod link so the override-confirmation button click can persist it
                        // (it can't be safely encoded into the button's custom_id, see PendingAsyncVod)
                        transaction.rollback().await?;
                        pending_async_vods(ctx)
                            .await
                            .lock()
                            .await
                            .insert(nonce, link);

                        interaction
                            .edit_response(
                                ctx,
                                EditInteractionResponse::new()
                                    .content(format!(
                                        "A result already exists for **{}**. Override with **{}**?",
                                        team_name, new_desc
                                    ))
                                    .components(vec![override_confirm_buttons(confirm_id, nonce)]),
                            )
                            .await?;
                        return Ok(());
                    }

                    // No existing result — proceed with write
                    let qual_run = async_race::AsyncRun::Qualifier {
                        team_id: i64::from(team_id),
                        async_id,
                    };
                    if is_forfeit {
                        sqlx::query!("UPDATE async_teams SET submitted = NOW(), finish_time = NULL WHERE team = $1 AND async_id = $2", team_id as _, async_id as _).execute(&mut *transaction).await?;

                        let members = team.members(&mut transaction).await?;
                        for member in members {
                            sqlx::query!(
                                "INSERT INTO async_players (series, event, player, async_id, time, vod) VALUES ($1, $2, $3, $4, NULL, NULL) ON CONFLICT (series, event, player, async_id) DO UPDATE SET time = EXCLUDED.time, vod = COALESCE(EXCLUDED.vod, async_players.vod)",
                                team.series as _,
                                team.event,
                                member.id as _,
                                async_id as _
                            ).execute(&mut *transaction).await?;
                        }

                        interaction
                            .edit_response(
                                ctx,
                                EditInteractionResponse::new()
                                    .content(format!("Forfeit recorded for {}.", team_name)),
                            )
                            .await?;
                        async_race::clear_message_with_button(
                            ctx,
                            interaction.channel_id,
                            &qual_run.button_id("org_forfeit"),
                        )
                        .await;
                        async_race::clear_message_with_button(
                            ctx,
                            interaction.channel_id,
                            &qual_run.button_id("org_result"),
                        )
                        .await;
                    } else {
                        let pg_interval = qual_pg_interval.unwrap();
                        sqlx::query!("UPDATE async_teams SET submitted = NOW(), finish_time = $1 WHERE team = $2 AND async_id = $3", pg_interval, team_id as _, async_id as _).execute(&mut *transaction).await?;

                        let members = team.members(&mut transaction).await?;
                        for member in members {
                            sqlx::query!(
                                "INSERT INTO async_players (series, event, player, async_id, time, vod) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (series, event, player, async_id) DO UPDATE SET time = EXCLUDED.time, vod = COALESCE(EXCLUDED.vod, async_players.vod)",
                                team.series as _,
                                team.event,
                                member.id as _,
                                async_id as _,
                                pg_interval,
                                link
                            ).execute(&mut *transaction).await?;
                        }

                        interaction
                            .edit_response(
                                ctx,
                                EditInteractionResponse::new().content(format!(
                                    "Time recorded for {}: {}",
                                    team_name,
                                    qual_time_str.unwrap()
                                )),
                            )
                            .await?;
                        async_race::clear_message_with_button(
                            ctx,
                            interaction.channel_id,
                            &qual_run.button_id("org_result"),
                        )
                        .await;
                        async_race::clear_message_with_button(
                            ctx,
                            interaction.channel_id,
                            &qual_run.button_id("org_forfeit"),
                        )
                        .await;
                    }

                    transaction.commit().await?;
                    return Ok(());
                }

                interaction.edit_response(ctx, EditInteractionResponse::new()
                    .content("This command must be used in an async race thread, or you must provide race_id and async_part parameters.")
                ).await?;
                transaction.rollback().await?;
                return Ok(());
            }
        }
    };

    // Get the optional link parameter
    let link: Option<String> = interaction
        .data
        .options
        .iter()
        .find(|opt| opt.name == "link")
        .and_then(|opt| opt.value.as_str())
        .map(|s| s.to_string());

    // Get the user who ran the command
    let user = User::from_discord(&mut *transaction, user_id)
        .await?
        .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?;

    // Load race data early so we can use it for display order
    let race = Race::from_id(
        &mut transaction,
        &reqwest::Client::new(),
        Id::from(race_id as u64),
    )
    .await
    .map_err(|_e| Error::Sql(sqlx::Error::RowNotFound))?;

    // For result commands, parse time before checking for an existing record
    let (time_str, total_seconds, pg_interval) = if !is_forfeit {
        let time_str = interaction
            .data
            .options
            .iter()
            .find(|opt| opt.name == "time")
            .and_then(|opt| opt.value.as_str())
            .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?
            .to_string();

        let Some((total_seconds, pg_interval)) = parse_hms(&time_str) else {
            interaction
                .edit_response(
                    ctx,
                    EditInteractionResponse::new().content("Time must be in format hh:mm:ss"),
                )
                .await?;
            transaction.rollback().await?;
            return Ok(());
        };

        (Some(time_str), Some(total_seconds), Some(pg_interval))
    } else {
        (None, None, None)
    };

    // Check if a result already exists for this async part (recorded_at IS NOT NULL distinguishes
    // actual results from placeholder rows inserted when a player readies up)
    let existing = sqlx::query!(
        "SELECT finish_time FROM async_times WHERE race_id = $1 AND async_part = $2 AND recorded_at IS NOT NULL",
        race_id,
        async_part as i32,
    ).fetch_optional(&mut *transaction).await?;

    if let Some(existing_row) = existing {
        let existing_desc = if let Some(ft) = existing_row.finish_time {
            let secs = ft.microseconds / 1_000_000
                + (ft.days as i64) * 86400
                + (ft.months as i64) * 2592000;
            format!(
                "{:02}:{:02}:{:02}",
                secs / 3600,
                (secs % 3600) / 60,
                secs % 60
            )
        } else {
            "forfeit".to_string()
        };
        let new_desc = if is_forfeit {
            "forfeit".to_string()
        } else {
            time_str.as_ref().unwrap().clone()
        };
        let nonce = interaction.id.get();

        let display_order = get_display_order(&race, async_part as i32);
        let ordinal = match display_order {
            1 => "1st",
            2 => "2nd",
            3 => "3rd",
            n => &format!("{}th", n),
        };

        let confirm_id = if is_forfeit {
            format!(
                "async_override_forfeit_{}_{}_{}",
                race_id, async_part, nonce
            )
        } else {
            format!(
                "async_override_result_{}_{}_{}_{}",
                race_id,
                async_part,
                total_seconds.unwrap(),
                nonce
            )
        };

        // Stash the vod link so the override-confirmation button click can persist it
        // (it can't be safely encoded into the button's custom_id, see PendingAsyncVod)
        transaction.rollback().await?;
        pending_async_vods(ctx)
            .await
            .lock()
            .await
            .insert(nonce, link);

        interaction.edit_response(ctx, EditInteractionResponse::new()
            .content(format!(
                "A result already exists for the {} half of this async: **{}**. Override with **{}**?",
                ordinal, existing_desc, new_desc
            ))
            .components(vec![override_confirm_buttons(confirm_id, nonce)])
        ).await?;
        return Ok(());
    }

    // No existing result — proceed with write
    let bracket_run = async_race::AsyncRun::BracketRace {
        race_id,
        async_part: async_part as u8,
    };
    if is_forfeit {
        sqlx::query!(
            r#"
            INSERT INTO async_times (race_id, async_part, finish_time, recorded_by, link)
            VALUES ($1, $2, NULL, $3, $4)
            ON CONFLICT (race_id, async_part) DO UPDATE SET
                finish_time = NULL,
                recorded_at = NOW(),
                recorded_by = EXCLUDED.recorded_by,
                link = EXCLUDED.link
            "#,
            race_id,
            async_part as i32,
            user.id as _,
            link,
        )
        .execute(&mut *transaction)
        .await?;
    } else {
        sqlx::query!(
            r#"
            INSERT INTO async_times (race_id, async_part, finish_time, recorded_by, link)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (race_id, async_part) DO UPDATE SET
                finish_time = EXCLUDED.finish_time,
                recorded_at = NOW(),
                recorded_by = EXCLUDED.recorded_by,
                link = EXCLUDED.link
            "#,
            race_id,
            async_part as i32,
            pg_interval.unwrap(),
            user.id as _,
            link,
        )
        .execute(&mut *transaction)
        .await?;
    }

    let ignored_race_ids =
        match finalize_async_if_complete(ctx, &mut transaction, race_id, &race).await {
            Ok(ids) => ids,
            Err(error) => {
                drop(transaction);
                if let Err(response_error) = interaction
                    .edit_response(ctx, async_result_error_response(&error))
                    .await
                {
                    log::error!(
                        "Failed to show async result error for race {race_id}: {response_error}"
                    );
                }
                return Err(error);
            }
        };
    transaction.commit().await?;
    refresh_ignored_async_games(ctx, ignored_race_ids).await;
    let display_order = get_display_order(&race, async_part as i32);
    let ordinal = match display_order {
        1 => "1st",
        2 => "2nd",
        3 => "3rd",
        n => &format!("{n}th"),
    };
    let message = if is_forfeit {
        format!("Forfeit recorded for {ordinal} half of this async.")
    } else {
        format!(
            "Time recorded for {ordinal} half of this async: {}",
            time_str.unwrap()
        )
    };
    interaction
        .edit_response(ctx, EditInteractionResponse::new().content(message))
        .await?;
    for action in ["org_result", "org_forfeit"] {
        async_race::clear_message_with_button(
            ctx,
            interaction.channel_id,
            &bracket_run.button_id(action),
        )
        .await;
    }
    Ok(())
}

/// Refresh volunteer posts only after the transaction retiring unused games commits.
pub(crate) async fn refresh_ignored_async_games(ctx: &DiscordCtx, ids: Vec<Id<Races>>) {
    if ids.is_empty() {
        return;
    }
    let pool = ctx
        .data
        .read()
        .await
        .get::<DbPool>()
        .expect("database connection pool missing from Discord context")
        .clone();
    for id in ids {
        if let Err(error) = volunteer_requests::update_volunteer_post_for_race(&pool, ctx, id).await
        {
            log::error!("Failed to update volunteer post for unused async game {id}: {error}");
        }
    }
}

pub(crate) async fn finalize_async_if_complete(
    ctx: &DiscordCtx,
    transaction: &mut Transaction<'_, Postgres>,
    race_id: i64,
    race: &Race,
) -> Result<Vec<Id<Races>>, Error> {
    let async_times = sqlx::query!(
        r#"
        SELECT async_part, finish_time, link FROM async_times
        WHERE race_id = $1 AND recorded_by IS NOT NULL
        ORDER BY async_part
        "#,
        race_id
    )
    .fetch_all(&mut **transaction)
    .await?;

    let expected_parts = race.teams().count();
    if async_times.len() < expected_parts {
        return Ok(Vec::new());
    }

    // All parts are complete, finalize the race
    let event_name = race.event.clone();
    let event = event::Data::new(transaction, race.series, &event_name)
        .await?
        .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?;

    // Update race end times
    for async_time in &async_times {
        let start_time = match async_time.async_part {
            1 => {
                sqlx::query_scalar!("SELECT async_start1 FROM races WHERE id = $1", race_id)
                    .fetch_one(&mut **transaction)
                    .await?
            }
            2 => {
                sqlx::query_scalar!("SELECT async_start2 FROM races WHERE id = $1", race_id)
                    .fetch_one(&mut **transaction)
                    .await?
            }
            3 => {
                sqlx::query_scalar!("SELECT async_start3 FROM races WHERE id = $1", race_id)
                    .fetch_one(&mut **transaction)
                    .await?
            }
            _ => continue,
        };

        if let Some(start_time) = start_time {
            let end_time = if let Some(finish_time) = &async_time.finish_time {
                let finish_seconds = finish_time.microseconds / 1_000_000
                    + (finish_time.days as i64) * 86400
                    + (finish_time.months as i64) * 30 * 86400;

                start_time + chrono::Duration::seconds(finish_seconds)
            } else {
                // A forfeit has no finish duration, but it still ends this async part.
                sqlx::query_scalar::<_, DateTime<Utc>>(
                    "SELECT COALESCE(player_finished_at, recorded_at, NOW()) FROM async_times WHERE race_id = $1 AND async_part = $2",
                )
                    .bind(race_id)
                    .bind(async_time.async_part)
                    .fetch_one(&mut **transaction)
                    .await?
            };

            match async_time.async_part {
                1 => {
                    sqlx::query!(
                        "UPDATE races SET async_end1 = $1 WHERE id = $2",
                        end_time,
                        race_id
                    )
                    .execute(&mut **transaction)
                    .await?
                }
                2 => {
                    sqlx::query!(
                        "UPDATE races SET async_end2 = $1 WHERE id = $2",
                        end_time,
                        race_id
                    )
                    .execute(&mut **transaction)
                    .await?
                }
                3 => {
                    sqlx::query!(
                        "UPDATE races SET async_end3 = $1 WHERE id = $2",
                        end_time,
                        race_id
                    )
                    .execute(&mut **transaction)
                    .await?
                }
                _ => return Ok(Vec::new()),
            };
        }
    }

    // Report the results
    let results = async_times
        .iter()
        .filter_map(|at| {
            if let Some(finish_time) = &at.finish_time {
                let seconds = finish_time.microseconds / 1_000_000
                    + (finish_time.days as i64) * 86400
                    + (finish_time.months as i64) * 30 * 86400;
                Some((at.async_part, Duration::from_secs(seconds as u64)))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    // Find the winning and losing players
    let mut total_times: Vec<(i32, Option<Duration>, &Team)> = results
        .iter()
        .map(|(part, time)| {
            let team = match part {
                1 => race.teams().next(),
                2 => race.teams().nth(1),
                3 => race.teams().nth(2),
                _ => None,
            };
            (*part, Some(*time), team.unwrap())
        })
        .collect();

    for async_time in &async_times {
        if async_time.finish_time.is_none() {
            let team = match async_time.async_part {
                1 => race.teams().next(),
                2 => race.teams().nth(1),
                3 => race.teams().nth(2),
                _ => None,
            };
            if let Some(team) = team {
                total_times.push((async_time.async_part, None, team));
            }
        }
    }

    total_times.sort_by(|a, b| match (a.1, b.1) {
        (Some(a_time), Some(b_time)) => a_time.cmp(&b_time),
        (Some(_), None) => Less,
        (None, Some(_)) => Greater,
        (None, None) => Equal,
    });

    let (_winner_part, winner_time, winner_team) = &total_times[0];
    let (_loser_part, loser_time, loser_team) = &total_times[1];

    let winner_player = winner_team
        .members(transaction)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?;
    let loser_player = loser_team
        .members(transaction)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?;

    let (http_client, startgg_token, challonge_api_key) = {
        let data = ctx.data.read().await;
        (
            data.get::<HttpClient>()
                .expect("HTTP client missing from Discord context")
                .clone(),
            data.get::<StartggToken>()
                .expect("start.gg token missing from Discord context")
                .clone(),
            data.get::<ChallongeApiKey>()
                .expect("Challonge API key missing from Discord context")
                .clone(),
        )
    };
    let ignored_race_ids = report_async_race_to_external_platforms(
        transaction,
        &http_client,
        &startgg_token,
        &challonge_api_key,
        race,
        &event,
        winner_team,
    )
    .await?;

    let mut content = MessageBuilder::default();
    content.push("Async results for ");

    if let Some(phase) = &race.phase {
        content.push_safe(phase.clone());
        content.push(' ');
    }
    if let Some(round) = &race.round {
        content.push_safe(round.clone());
        content.push(' ');
    }

    if let Some(game) = race.game {
        content.push(format!("game {game} "));
    }

    content.mention_user(&winner_player);
    content.push(" (");
    if let Some(winner_time) = winner_time {
        content.push(format!(
            "{:02}:{:02}:{:02}",
            winner_time.as_secs() / 3600,
            (winner_time.as_secs() % 3600) / 60,
            winner_time.as_secs() % 60
        ));
    } else {
        content.push("DNF");
    }
    content.push(") defeats ");
    content.mention_user(&loser_player);
    content.push(" (");
    if let Some(loser_time) = loser_time {
        content.push(format!(
            "{:02}:{:02}:{:02}",
            loser_time.as_secs() / 3600,
            (loser_time.as_secs() % 3600) / 60,
            loser_time.as_secs() % 60
        ));
    } else {
        content.push("DNF");
    }
    content.push(")");

    let mut links_content = MessageBuilder::default();
    let mut has_links = false;

    for async_time in &async_times {
        if let Some(link) = &async_time.link {
            if !has_links {
                links_content.push_line("");
                links_content.push("**Recordings:**");
                has_links = true;
            }
            links_content.push_line("");
            let player = match async_time.async_part {
                1 => race.teams().next(),
                2 => race.teams().nth(1),
                3 => race.teams().nth(2),
                _ => None,
            };
            if let Some(player) = player {
                let player_name = player
                    .name(transaction)
                    .await?
                    .unwrap_or_else(|| "Unknown Player".to_string().into());
                links_content.push_safe(player_name);
                links_content.push(": <");
                links_content.push(link);
                links_content.push(">");
            }
        }
    }

    if has_links {
        content.push(links_content.build());
    }

    // A Discord delivery failure must not roll back a result already accepted
    // by start.gg.
    for channel in [event.discord_race_results_channel, race.scheduling_thread].into_iter().flatten() {
        if let Err(error) = channel.say(ctx, content.build()).await {
            log::error!("Failed to announce async result for race {race_id} in {channel}: {error}");
        }
    }

    // Mark the race itself complete only after every async result has been
    // confirmed and successfully reported. `team3`, rather than `async_start3`,
    // determines whether a third result is required: that entrant may not have
    // scheduled their part yet.
    sqlx::query!(
        r#"
        UPDATE races
        SET end_time = CASE
            WHEN team3 IS NULL THEN GREATEST(async_end1, async_end2)
            ELSE GREATEST(async_end1, async_end2, async_end3)
        END
        WHERE id = $1
          AND async_end1 IS NOT NULL
          AND async_end2 IS NOT NULL
          AND (team3 IS NULL OR async_end3 IS NOT NULL)
    "#,
        race_id
    )
    .execute(&mut **transaction)
    .await?;

    Ok(ignored_race_ids)
}

fn parse_hms(s: &str) -> Option<(i64, PgInterval)> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: i64 = parts[0].parse().ok()?;
    let m: i64 = parts[1].parse().ok()?;
    let s: i64 = parts[2].parse().ok()?;
    let total_seconds = h * 3600 + m * 60 + s;
    Some((
        total_seconds,
        PgInterval {
            months: 0,
            days: 0,
            microseconds: total_seconds * 1_000_000,
        },
    ))
}

async fn verify_organizer_for_button(
    ctx: &DiscordCtx,
    interaction: &ComponentInteraction,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<Option<User>, Error> {
    let user_id = interaction.user.id;
    let is_organizer = sqlx::query!(
        r#"SELECT EXISTS(SELECT 1 FROM organizers eo JOIN users u ON eo.organizer = u.id WHERE u.discord_id = $1) as "exists!""#,
        user_id.get() as i64
    ).fetch_one(&mut **transaction).await?.exists;

    if !is_organizer {
        interaction
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content("You must be an event organizer to use this command.")
                    .components(vec![]),
            )
            .await?;
        // Transaction will be auto-rolled back on drop when the caller returns.
        return Ok(None);
    }

    let user = User::from_discord(&mut **transaction, user_id)
        .await?
        .ok_or_else(|| Error::Sql(sqlx::Error::RowNotFound))?;
    Ok(Some(user))
}

async fn pending_async_vods(
    ctx: &DiscordCtx,
) -> Arc<tokio::sync::Mutex<HashMap<u64, Option<String>>>> {
    let data = ctx.data.read().await;
    data.get::<PendingAsyncVod>()
        .expect("pending async VOD cache missing from Discord context")
        .clone()
}

fn override_confirm_buttons(confirm_id: impl Into<String>, nonce: u64) -> CreateActionRow {
    CreateActionRow::Buttons(vec![
        CreateButton::new(confirm_id.into())
            .label("Yes, override")
            .style(ButtonStyle::Danger),
        CreateButton::new(format!("async_override_cancel_{nonce}"))
            .label("Cancel")
            .style(ButtonStyle::Secondary),
    ])
}
