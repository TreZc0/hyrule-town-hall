use {
    crate::{
        discord_bot::ADMIN_USER,
        event::{Data, DataError, Role, SignupStatus, Tab, teams},
        prelude::*,
    },
    lazy_regex::Regex,
    racetime::model::EntrantStatusValue,
    serde_with::DeserializeAs,
};

#[derive(Debug, Clone)]
pub(crate) struct Flow {
    pub(crate) sections: Vec<Section>,
    requirements: Vec<RequirementEntry>,
    opens: Option<DateTime<Utc>>,
    closes: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignupWindow {
    NotOpen,
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ChoiceLockTiming {
    #[default]
    SchedulingThread,
    ScheduledLiveRace,
}

#[serde_as]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Section {
    pub(crate) id: String,
    #[serde_as(as = "DeserializeRawHtml")]
    pub(crate) label: RawHtml<String>,
    #[serde(default)]
    parent: Option<String>,
}

#[derive(Debug, Clone)]
struct RequirementEntry {
    section: Option<String>,
    requirement: Requirement,
}

#[derive(Clone, Copy)]
pub(crate) enum FlowDisplayItem<'a> {
    Section { section: &'a Section, depth: usize },
    Requirement(&'a Requirement),
}

enum DeserializeRawHtml {}

impl<'de> DeserializeAs<'de, RawHtml<String>> for DeserializeRawHtml {
    fn deserialize_as<D: Deserializer<'de>>(deserializer: D) -> Result<RawHtml<String>, D::Error> {
        String::deserialize(deserializer).map(RawHtml)
    }
}

enum DeserializeRegex {}

impl<'de> DeserializeAs<'de, Regex> for DeserializeRegex {
    fn deserialize_as<D: Deserializer<'de>>(deserializer: D) -> Result<Regex, D::Error> {
        Regex::new(&String::deserialize(deserializer)?).map_err(|e| D::Error::custom(e.to_string()))
    }
}

fn make_true() -> bool {
    true
}

impl<'de> Deserialize<'de> for Flow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct RawFlow {
            #[serde(default)]
            sections: Vec<Section>,
            requirements: Vec<serde_json::Value>,
            opens: Option<DateTime<Utc>>,
            closes: Option<DateTime<Utc>>,
        }

        let RawFlow {
            sections,
            requirements,
            opens,
            closes,
        } = RawFlow::deserialize(deserializer)?;
        let mut parsed_requirements = Vec::with_capacity(requirements.len());
        for mut value in requirements {
            let section = match value
                .as_object_mut()
                .and_then(|object| object.remove("section"))
            {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(section)) => Some(section),
                Some(_) => return Err(D::Error::custom("requirement section must be a string")),
            };
            let requirement = serde_json::from_value(value).map_err(D::Error::custom)?;
            parsed_requirements.push(RequirementEntry {
                section,
                requirement,
            });
        }

        let flow = Self {
            sections,
            requirements: parsed_requirements,
            opens,
            closes,
        };
        flow.validate().map_err(D::Error::custom)?;
        Ok(flow)
    }
}

impl Flow {
    pub(super) fn choice_requirement(&self, key: &str) -> Option<&Requirement> {
        self.iter_requirements()
            .find(|req| req.choice_key() == Some(key))
    }

    pub(crate) fn allows_no_preference(&self, key: &str) -> bool {
        self.choice_requirement(key)
            .is_some_and(Requirement::allows_no_preference)
    }

    fn validate(&self) -> Result<(), String> {
        if self
            .opens
            .as_ref()
            .zip(self.closes.as_ref())
            .is_some_and(|(opens, closes)| opens >= closes)
        {
            return Err("signup opening time must be before the closing time".to_owned());
        }
        let mut section_ids = HashSet::new();
        for section in &self.sections {
            if section.id.trim().is_empty() {
                return Err("section IDs must not be empty".to_owned());
            }
            if !section_ids.insert(section.id.as_str()) {
                return Err(format!("duplicate section ID: {}", section.id));
            }
        }
        for section in &self.sections {
            if let Some(parent) = section.parent.as_deref() {
                if !section_ids.contains(parent) {
                    return Err(format!(
                        "section {} references missing parent section {parent}",
                        section.id
                    ));
                }
                let mut seen = HashSet::from([section.id.as_str()]);
                let mut current = Some(parent);
                while let Some(id) = current {
                    if !seen.insert(id) {
                        return Err(format!("section hierarchy contains a cycle involving {id}"));
                    }
                    current = self
                        .sections
                        .iter()
                        .find(|candidate| candidate.id == id)
                        .and_then(|candidate| candidate.parent.as_deref());
                }
            }
        }
        for entry in &self.requirements {
            if let Requirement::BooleanChoice { key, lock_timing: ChoiceLockTiming::ScheduledLiveRace, .. }
            | Requirement::RadioChoice { key, lock_timing: ChoiceLockTiming::ScheduledLiveRace, .. } = &entry.requirement {
                if !super::stream_delay::StreamDelayChoice::is_key(key) {
                    return Err("only stream-delay choices can lock when a live race is scheduled".to_owned());
                }
            }
            if let Some(section) = entry.section.as_deref() {
                if !section_ids.contains(section) {
                    return Err(format!("requirement references missing section {section}"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.requirements.is_empty()
    }

    pub(crate) fn iter_requirements(&self) -> impl Iterator<Item = &Requirement> {
        self.requirements.iter().map(|entry| &entry.requirement)
    }

    fn signup_window(&self, now: DateTime<Utc>) -> SignupWindow {
        if self.opens.as_ref().is_some_and(|opens| now < *opens) {
            SignupWindow::NotOpen
        } else if self.closes.as_ref().is_some_and(|closes| now >= *closes) {
            SignupWindow::Closed
        } else {
            SignupWindow::Open
        }
    }

    pub(crate) fn display_items(
        &self,
        include: impl Fn(&Requirement) -> bool,
    ) -> Vec<FlowDisplayItem<'_>> {
        fn section_has_items(
            flow: &Flow,
            section_id: &str,
            include: &impl Fn(&Requirement) -> bool,
        ) -> bool {
            flow.requirements.iter().any(|entry| {
                entry.section.as_deref() == Some(section_id) && include(&entry.requirement)
            }) || flow
                .sections
                .iter()
                .filter(|section| section.parent.as_deref() == Some(section_id))
                .any(|section| section_has_items(flow, &section.id, include))
        }

        fn append_section<'a>(
            flow: &'a Flow,
            section: &'a Section,
            depth: usize,
            include: &impl Fn(&Requirement) -> bool,
            items: &mut Vec<FlowDisplayItem<'a>>,
        ) {
            if !section_has_items(flow, &section.id, include) {
                return;
            }
            items.push(FlowDisplayItem::Section { section, depth });
            items.extend(
                flow.requirements
                    .iter()
                    .filter(|entry| {
                        entry.section.as_deref() == Some(section.id.as_str())
                            && include(&entry.requirement)
                    })
                    .map(|entry| FlowDisplayItem::Requirement(&entry.requirement)),
            );
            for child in flow
                .sections
                .iter()
                .filter(|candidate| candidate.parent.as_deref() == Some(section.id.as_str()))
            {
                append_section(flow, child, depth + 1, include, items);
            }
        }

        let mut items = self
            .requirements
            .iter()
            .filter(|entry| entry.section.is_none() && include(&entry.requirement))
            .map(|entry| FlowDisplayItem::Requirement(&entry.requirement))
            .collect::<Vec<_>>();
        for section in self
            .sections
            .iter()
            .filter(|section| section.parent.is_none())
        {
            append_section(self, section, 0, &include, &mut items);
        }
        items
    }
}

pub(crate) fn section_heading(section: &Section, depth: usize) -> RawHtml<String> {
    html! {
        @if depth == 0 {
            h3(class = "enter-flow-heading") : section.label.clone();
        } else {
            h4(class = "enter-flow-subheading") : section.label.clone();
        }
    }
}

fn choice_help_insertion_index(items: &[FlowDisplayItem<'_>]) -> Option<usize> {
    let first_choice = items.iter().position(|item| {
        matches!(
            item,
            FlowDisplayItem::Requirement(
                Requirement::BooleanChoice { .. } | Requirement::RadioChoice { .. }
            )
        )
    })?;
    Some(
        items[..first_choice]
            .iter()
            .rposition(|item| matches!(item, FlowDisplayItem::Section { .. }))
            .unwrap_or(first_choice),
    )
}

fn choice_help(
    has_boolean_choices: bool,
    has_radio_choices: bool,
    has_no_preference: bool,
) -> RawHtml<String> {
    html! {
        aside(class = "enter-choice-help") {
            h4 : "How these choices work";
            p : "Choose one answer for each option. Your answers are combined with the other participants’ answers for each match.";
            @if has_radio_choices {
                p {
                    strong : "Never";
                    : " vetoes an option. ";
                    strong : "Random";
                    : " allows a 50/50 decision if nobody vetoes it. ";
                    strong : "Always";
                    : " requests the option, but only applies it if everyone agrees; another participant’s Random or Never takes precedence.";
                }
            }
            @if has_boolean_choices {
                p {
                    strong : "Yes";
                    : " allows an option when everyone agrees. ";
                    strong : "No";
                    : " vetoes it for the match.";
                }
            }
            @if has_no_preference {
                p {
                    strong : "No preference";
                    : " lets the other participants’ answers decide. If everyone chooses No preference, the default applies.";
                }
            }
            p : "Event rules determine which options apply when choices conflict or depend on the selected mode.";
        }
    }
}

pub(crate) const NO_PREFERENCE: &str = "no_preference";

/// Requirements to enter an event
#[serde_as]
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum Requirement {
    /// Must have a racetime.gg account connected to their Mido's House account
    RaceTime,
    /// Must be on a list of invited racetime.gg users
    #[serde(rename_all = "camelCase")]
    RaceTimeInvite {
        invites: HashSet<String>,
        #[serde(default)]
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        text: Option<RawHtml<String>>,
        error_text: Option<String>,
    },
    /// Must have a Twitch account connected to their racetime.gg account
    Twitch,
    /// Must have a Discord account connected to their Mido's House account
    Discord,
    /// Must be in the event's Discord guild
    #[serde(rename_all = "camelCase")]
    DiscordGuild {
        name: String,
        #[serde(default)]
        role_id: Option<i64>,
    },
    /// Must have a Challonge account connected to their Mido's House account
    Challonge,
    /// Must have a start.gg account connected to their Mido's House account
    StartGG {
        #[serde(default)]
        optional: bool,
    },
    /// Must be signed up to a specific start.gg event
    #[serde(rename_all = "camelCase")]
    StartGGEventSignup {
        event_slug: String,
        #[serde(default)]
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        text: Option<RawHtml<String>>,
        error_text: Option<String>,
    },
    /// Must fill a custom text field
    #[serde(rename_all = "camelCase")]
    TextField {
        #[serde_as(as = "DeserializeRawHtml")]
        label: RawHtml<String>,
        #[serde(default)]
        long: bool,
        #[serde_as(as = "DeserializeRegex")]
        regex: Regex,
        #[serde_as(as = "serde_with::Map<DeserializeRegex, _>")]
        regex_error_messages: Vec<(Regex, String)>,
        fallback_error_message: String,
    },
    /// Must fill a custom text field
    #[serde(rename_all = "camelCase")]
    TextField2 {
        #[serde_as(as = "DeserializeRawHtml")]
        label: RawHtml<String>,
        #[serde(default)]
        long: bool,
        #[serde_as(as = "DeserializeRegex")]
        regex: Regex,
        #[serde_as(as = "serde_with::Map<DeserializeRegex, _>")]
        regex_error_messages: Vec<(Regex, String)>,
        fallback_error_message: String,
    },
    /// Must answer a custom yes/no question
    YesNo {
        #[serde_as(as = "DeserializeRawHtml")]
        label: RawHtml<String>,
    },
    /// Must answer a custom yes/no question, stored in `custom_choices`
    #[serde(rename_all = "camelCase")]
    BooleanChoice {
        key: String,
        #[serde_as(as = "DeserializeRawHtml")]
        label: RawHtml<String>,
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        #[serde(default)]
        prompt: Option<RawHtml<String>>,
        /// If true, players cannot change this choice after the event has started.
        #[serde(default)]
        locked: bool,
        #[serde(default)]
        lock_timing: ChoiceLockTiming,
        #[serde(default)]
        allow_no_preference: bool,
    },
    /// Must answer a custom never/random/always question, stored in `custom_choices`
    #[serde(rename_all = "camelCase")]
    RadioChoice {
        key: String,
        #[serde_as(as = "DeserializeRawHtml")]
        label: RawHtml<String>,
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        #[serde(default)]
        prompt: Option<RawHtml<String>>,
        /// If true, players cannot change this choice after the event has started.
        #[serde(default)]
        locked: bool,
        #[serde(default)]
        lock_timing: ChoiceLockTiming,
        #[serde(default)]
        allow_no_preference: bool,
    },
    /// Must agree to the event rules
    Rules { document: Option<Url> },
    /// Must submit a response to a custom poll
    Poll { document: Option<Url> },
    /// Must agree to be restreamed
    RestreamConsent {
        #[serde(default)]
        optional: bool,
        #[serde(default)]
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        note: Option<RawHtml<String>>,
    },
    /// Must either request and submit the qualifier seed as an async, or participate in the live qualifier
    #[serde(rename_all = "camelCase")]
    Qualifier {
        async_start: DateTime<Utc>,
        async_end: DateTime<Utc>,
        live_start: DateTime<Utc>,
    },
    /// Must either request and submit at least one of the qualifier seeds as an async, or participate in at least one of the live qualifiers
    #[serde(rename_all = "camelCase")]
    TripleQualifier {
        async_starts: [DateTime<Utc>; 3],
        async_ends: [DateTime<Utc>; 3],
        live_starts: [DateTime<Utc>; 3],
    },
    /// Must place within the top n players after all races in the `Qualifier` phase
    #[serde(rename_all = "camelCase")]
    QualifierPlacement {
        num_players: usize,
        #[serde(default)]
        min_races: usize,
        /// If this is set, a DNF does not count towards the minimum required races.
        #[serde(default)]
        need_finish: bool,
        /// Check qualifiers for a different event in this series
        event: Option<String>,
        /// Must not place within this range, e.g. for Challenge Cup
        #[serde(default)]
        exclude_players: usize,
    },
    /// Must finish at least 3 races on the RSL leaderboard for this season
    RslLeaderboard,
    /// A signup requirement that cannot be checked automatically
    #[serde(rename_all = "camelCase")]
    External {
        #[serde(default)]
        #[serde_as(as = "Option<DeserializeRawHtml>")]
        html: Option<RawHtml<String>>,
        text: Option<String>,
        #[serde(default = "make_true")]
        blocks_submit: bool,
    },
}

struct RequirementStatus {
    blocks_submit: bool,
    html_content: Box<dyn FnOnce(&mut Vec<&form::Error<'_>>) -> RawHtml<String> + Send>,
}

enum RequirementDisplay {
    Content(RawHtml<String>),
    Requirement {
        is_choice: bool,
        is_checked: Option<bool>,
        html_content: Box<dyn FnOnce(&mut Vec<&form::Error<'_>>) -> RawHtml<String> + Send>,
    },
}

impl Requirement {
    pub(super) fn choice_key(&self) -> Option<&str> {
        match self {
            Self::BooleanChoice { key, .. } | Self::RadioChoice { key, .. } => Some(key),
            _ => None,
        }
    }

    pub(super) fn allows_no_preference(&self) -> bool {
        matches!(
            self,
            Self::BooleanChoice { allow_no_preference: true, .. }
                | Self::RadioChoice { allow_no_preference: true, .. }
        )
    }

    pub(super) fn choice_options(&self) -> impl Iterator<Item = (&'static str, &'static str)> + use<> {
        let options: &[(&str, &str)] = match self {
            Self::BooleanChoice { .. } => &[("yes", "Yes"), ("no", "No")],
            Self::RadioChoice { .. } => &[
                ("never", "Never"),
                ("random", "Random"),
                ("always", "Always"),
            ],
            _ => &[],
        };
        options.iter().copied().chain(
            self.allows_no_preference()
                .then_some((NO_PREFERENCE, "No preference")),
        )
    }

    async fn is_checked(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        discord_ctx: &RwFuture<DiscordCtx>,
        me: &User,
        data: &Data<'_>,
        config: &Config,
    ) -> Result<Option<bool>, Error> {
        let mut cache = teams::Cache::new(http_client.clone());
        Ok(match self {
            Self::RaceTime => Some(me.racetime.is_some()),
            Self::RaceTimeInvite { invites, .. } => Some(
                me.racetime
                    .as_ref()
                    .is_some_and(|racetime| invites.contains(&racetime.id)),
            ),
            Self::Twitch => Some(
                if let Some(Some(racetime_user_data)) = me.racetime_user_data(http_client).await? {
                    racetime_user_data.twitch_channel.is_some()
                } else {
                    false
                },
            ),
            Self::Discord => Some(me.discord.is_some()),
            Self::DiscordGuild { role_id, .. } => Some({
                let discord_guild = data.discord_guild.ok_or(Error::DiscordGuild)?;
                if let Some(ref discord) = me.discord {
                    if let Ok(member) = discord_guild
                        .member(&*discord_ctx.read().await, discord.id)
                        .await
                    {
                        if let Some(required_role) = role_id {
                            member.roles.contains(&RoleId::new(*required_role as u64))
                        } else {
                            true // No specific role required, just membership
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }),
            Self::Challonge => Some(me.challonge_id.is_some()),
            Self::StartGG { .. } => Some(me.startgg_id.is_some()),
            Self::StartGGEventSignup { event_slug, .. } => {
                Some(if let Some(startgg_id) = &me.startgg_id {
                    let entrants =
                        startgg::fetch_event_entrants(http_client, config, event_slug).await?;
                    entrants.iter().any(|(_, _, user_ids)| {
                        user_ids
                            .iter()
                            .filter_map(|id| id.as_ref())
                            .any(|id| id == startgg_id)
                    })
                } else {
                    false
                })
            }
            Self::TextField { .. } => Some(false),
            Self::TextField2 { .. } => Some(false),
            Self::YesNo { .. } => Some(false),
            Self::BooleanChoice { .. } => Some(false),
            Self::RadioChoice { .. } => Some(false),
            Self::Rules { .. } => Some(false),
            Self::Poll { .. } => Some(false),
            Self::RestreamConsent { .. } => Some(false),
            Self::Qualifier { .. } => Some(false),
            Self::TripleQualifier { .. } => Some('checked: {
                if let Some(racetime) = &me.racetime {
                    for race in Race::for_event(transaction, http_client, data).await? {
                        if race.is_qualifier {
                            if let Ok(room) = race.rooms().exactly_one() {
                                let room_data = cache.race_data(&room).await?;
                                if room_data.entrants.iter().any(|entrant| {
                                    entrant.status.value == EntrantStatusValue::Done
                                        && entrant
                                            .user
                                            .as_ref()
                                            .is_some_and(|user| user.id == racetime.id)
                                }) {
                                    break 'checked true;
                                }
                            }
                        }
                    }
                }
                false
            }),
            Self::QualifierPlacement {
                num_players,
                min_races,
                need_finish,
                event,
                exclude_players,
            } => Some(if_chain! {
                let data = if let Some(event) = event {
                    &Data::new(&mut *transaction, data.series, event).await?.ok_or(Error::NoSuchEvent)?
                } else {
                    data
                };
                let qualifier_kind = data.qualifier_kind(&mut *transaction, Some(me)).await?;
                // call signups_sorted with worst_case_extrapolation = true to calculate whether the player has secured a spot ahead of time
                let teams = teams::signups_sorted(transaction, &mut cache, None, data, false, qualifier_kind, Some(&teams::MemberUser::MidosHouse(me.clone())), true, false).await?;
                if let Some((placement, team)) = teams.iter().enumerate().find(|(_, team)| team.members.iter().any(|member| member.user == *me));
                if let teams::Qualification::Multiple { num_entered, num_finished, .. } = team.qualification;
                then {
                    teams.iter()
                        .take(*exclude_players)
                        .all(|team| team.members.iter().all(|member| member.is_confirmed))
                    && teams.iter()
                        .enumerate()
                        .find(|(_, team)| team.members.iter().any(|member| member.user == teams::MemberUser::Newcomer))
                        .is_none_or(|(newcomer_placement, _)| placement < newcomer_placement) // Newcomer can represent any number of teams
                    && placement < *num_players
                    && if *need_finish { num_finished } else { num_entered } >= *min_races
                } else {
                    false
                }
            }),
            Self::RslLeaderboard => Some(if let Some(racetime) = &me.racetime {
                let rsl::Leaderboard {
                    metadata,
                    qualified,
                    ..
                } = rsl::Leaderboard::get(http_client).await?;
                if metadata.season != data.event {
                    return Ok(None);
                }
                qualified
                    .iter()
                    .any(|iter_player| iter_player.userid == racetime.id)
            } else {
                false
            }),
            Self::External { .. } => None,
        })
    }

    async fn check_get(
        &self,
        http_client: &reqwest::Client,
        discord_ctx: &RwFuture<DiscordCtx>,
        data: &Data<'_>,
        is_checked: Option<bool>,
        redirect_uri: rocket::http::uri::Origin<'_>,
        defaults: &pic::EnterFormDefaults<'_>,
        me: &User,
        _config: &Config,
    ) -> Result<RequirementStatus, Error> {
        Ok(match self {
            Self::RaceTime => {
                let mut html_content = html! {
                    : "Connect a racetime.gg account to your Hyrule Town Hall account";
                };
                if !is_checked.unwrap() {
                    //TODO offer to merge accounts like on profile
                    html_content = html! {
                        a(href = uri!(crate::auth::racetime_login(Some(redirect_uri))), target = "_blank") : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            Self::RaceTimeInvite { text, .. } => {
                let text = text.clone();
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| {
                        html! {
                            @if let Some(text) = text {
                                : text;
                            } else {
                                : "You must be on a list of invited racetime.gg users";
                            }
                        }
                    }),
                }
            }
            Self::Twitch => {
                let mut html_content = html! {
                    : "Connect a Twitch account to your racetime.gg account";
                };
                if !is_checked.unwrap() {
                    html_content = html! {
                        a(href = format!("https://{}/account/connections", racetime_host()), target = "_blank") : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            Self::Discord => {
                let mut html_content = html! {
                    : "Connect a Discord account to your Hyrule Town Hall account";
                };
                if !is_checked.unwrap() {
                    //TODO offer to merge accounts like on profile
                    html_content = html! {
                        a(href = uri!(crate::auth::discord_login(Some(redirect_uri))), target = "_blank") : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            Self::DiscordGuild { name, role_id } => {
                let name = name.clone();
                let role_id = *role_id;
                let invite_url = data.discord_invite_url.as_ref().map(|url| url.to_string());

                let role_name = if let (Some(rid), Some(guild_id)) = (role_id, data.discord_guild) {
                    guild_id
                        .roles(&*discord_ctx.read().await)
                        .await
                        .ok()
                        .and_then(|roles| {
                            roles.get(&RoleId::new(rid as u64)).map(|r| r.name.clone())
                        })
                } else {
                    None
                };

                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| {
                        html! {
                            @if let Some(role_name) = role_name {
                                @if let Some(invite_url) = invite_url {
                                    a(href = invite_url, target = "_blank") {
                                        : "You must have the ";
                                        strong : role_name;
                                        : " role in the ";
                                        bdi : name;
                                        : " Discord server";
                                    }
                                } else {
                                    : "You must have the ";
                                    strong : role_name;
                                    : " role in the ";
                                    bdi : name;
                                    : " Discord server";
                                }
                            } else {
                                @if let Some(invite_url) = invite_url {
                                    a(href = invite_url, target = "_blank") {
                                        : "Join the ";
                                        bdi : name;
                                        : " Discord server";
                                    }
                                } else {
                                    : "Join the ";
                                    bdi : name;
                                    : " Discord server";
                                }
                            }
                        }
                    }),
                }
            }
            Self::Challonge => {
                let mut html_content = html! {
                    : "Connect a Challonge account to your Hyrule Town Hall account";
                };
                if !is_checked.unwrap() {
                    html_content = html! {
                        a(href = uri!(crate::auth::challonge_login(Some(redirect_uri))), target = "_blank") : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            Self::StartGG { optional: false } => {
                let mut html_content = html! {
                    : "Connect a start.gg account to your Hyrule Town Hall account";
                };
                if !is_checked.unwrap() {
                    html_content = html! {
                        a(href = uri!(crate::auth::startgg_login(Some(redirect_uri))), target = "_blank") : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            Self::StartGG { optional: true } => {
                let yes_checked = defaults
                    .field_value("startgg_radio")
                    .is_none_or(|value| value == "yes");
                let html_content = html! {
                    @if is_checked.unwrap() {
                        : "Enter with your connected start.gg account"; //TODO show name and link to profile
                    } else {
                        a(href = uri!(crate::auth::startgg_login(Some(redirect_uri)))) : "Connect a start.gg account to your Hyrule Town Hall account";
                    }
                };
                let no_checked = defaults
                    .field_value("startgg_radio")
                    .is_some_and(|value| value == "no");
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("startgg_radio", errors, html! {
                                input(id = "startgg_radio-yes", type = "radio", name = "startgg_radio", value = "yes", checked? = yes_checked);
                                label(for = "startgg_radio-yes") : html_content;
                                br;
                                input(id = "startgg_radio-no", type = "radio", name = "startgg_radio", value = "no", checked? = no_checked);
                                label(for = "startgg_radio-no") : "Enter without connecting a start.gg account";
                            });
                        }
                    }),
                }
            }
            Self::StartGGEventSignup {
                event_slug, text, ..
            } => {
                let event_slug = event_slug.clone();
                let text = text.clone();
                let mut html_content = if let Some(text) = text {
                    text
                } else {
                    html! {
                        : "Sign up to ";
                        a(href = format!("https://start.gg/{}", event_slug), target = "_blank") : "the event on start.gg";
                    }
                };
                if !is_checked.unwrap() && me.startgg_id.is_none() {
                    html_content = html! {
                        a(href = uri!(crate::auth::startgg_login(Some(redirect_uri))), target = "_blank") : "Connect a start.gg account to your Hyrule Town Hall account";
                        : " and ";
                        : html_content;
                    };
                }
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap(),
                    html_content: Box::new(move |_| html_content),
                }
            }
            &Self::TextField {
                ref label, long, ..
            } => {
                let label = label.clone();
                let value = defaults
                    .field_value("text_field")
                    .map(|value| value.to_owned());
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : label;
                            : form_field("text_field", errors, html! {
                                @if long {
                                    textarea(name = "text_field") : value;
                                } else {
                                    input(type = "text", name = "text_field", value? = value);
                                }
                            });
                        }
                    }),
                }
            }
            &Self::TextField2 {
                ref label, long, ..
            } => {
                let label = label.clone();
                let value = defaults
                    .field_value("text_field2")
                    .map(|value| value.to_owned());
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : label;
                            : form_field("text_field2", errors, html! {
                                @if long {
                                    textarea(name = "text_field2") : value;
                                } else {
                                    input(type = "text", name = "text_field2", value? = value);
                                }
                            });
                        }
                    }),
                }
            }
            Self::YesNo { label } => {
                let label = label.clone();
                let yes_checked = defaults
                    .field_value("yes_no")
                    .is_some_and(|value| value == "yes");
                let no_checked = defaults
                    .field_value("yes_no")
                    .is_some_and(|value| value == "no");
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("yes_no", errors, html! {
                                label(for = "yes_no") : label;
                                br;
                                input(id = "yes_no-yes", type = "radio", name = "yes_no", value = "yes", checked? = yes_checked);
                                label(for = "yes_no-yes") : "Yes";
                                input(id = "yes_no-no", type = "radio", name = "yes_no", value = "no", checked? = no_checked);
                                label(for = "yes_no-no") : "No";
                            });
                        }
                    }),
                }
            }
            Self::BooleanChoice {
                key, label, prompt, ..
            }
            | Self::RadioChoice {
                key, label, prompt, ..
            } => {
                let field_name = format!("custom_choices[{key}]");
                let display = prompt.as_ref().unwrap_or(label).clone();
                let selected = defaults.field_value(&field_name).map(str::to_owned);
                let options = self.choice_options();
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            div(class = "enter-choice") {
                                : form_field(&field_name, errors, html! {
                                    legend : display;
                                    div(class = "enter-choice-options") {
                                        @for (value, label) in options {
                                            label(class = "enter-choice-option") {
                                                input(type = "radio", name = &field_name, value = value, checked? = selected.as_deref() == Some(value));
                                                span : label;
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }),
                }
            }
            Self::Rules { document } => {
                let checked = defaults
                    .field_value("confirm")
                    .is_some_and(|value| value == "on");
                let team_config = data.team_config;
                let rules_url = if let Some(document) = document {
                    document.to_string()
                } else {
                    uri!(crate::event::info(data.series, &*data.event)).to_string()
                };
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("confirm", errors, html! {
                                input(type = "checkbox", id = "confirm", name = "confirm", checked? = checked);
                                label(for = "confirm") {
                                    @if let TeamConfig::Solo = team_config {
                                        : "I have read and agree to ";
                                    } else {
                                        : "We have read and agree to ";
                                    }
                                    a(href = rules_url, target = "_blank") : "the event rules";
                                    : ".";
                                }
                            });
                        }
                    }),
                }
            }
            Self::Poll { document } => {
                let checked = defaults
                    .field_value("confirm")
                    .is_some_and(|value| value == "on");
                let team_config = data.team_config;
                let poll_url = if let Some(document) = document {
                    document.to_string()
                } else {
                    uri!(crate::event::info(data.series, &*data.event)).to_string()
                };
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("confirm", errors, html! {
                                input(type = "checkbox", id = "confirm", name = "confirm", checked? = checked);
                                label(for = "confirm") {
                                    @if let TeamConfig::Solo = team_config {
                                        : "I have submitted a response to ";
                                    } else {
                                        : "We have submitted a response to  ";
                                    }
                                    a(href = poll_url, target = "_blank") : "the settings poll";
                                    : ".";
                                }
                            });
                        }
                    }),
                }
            }
            Self::RestreamConsent {
                optional: false,
                note,
            } => {
                let checked = defaults
                    .field_value("restream_consent")
                    .is_some_and(|value| value == "on");
                let team_config = data.team_config;
                let note = note.clone();
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("restream_consent", errors, html! {
                                input(type = "checkbox", id = "restream_consent", name = "restream_consent", checked? = checked);
                                label(for = "restream_consent") {
                                    @if let TeamConfig::Solo = team_config {
                                        : "I am okay with being restreamed.";
                                    } else {
                                        : "We are okay with being restreamed.";
                                    }
                                    @if let Some(note) = note {
                                        br;
                                        : note;
                                    }
                                }
                            });
                        }
                    }),
                }
            }
            Self::RestreamConsent {
                optional: true,
                note,
            } => {
                let yes_checked = defaults
                    .field_value("restream_consent_radio")
                    .is_some_and(|value| value == "yes");
                let no_checked = defaults
                    .field_value("restream_consent_radio")
                    .is_some_and(|value| value == "no");
                let note = note.clone();
                RequirementStatus {
                    blocks_submit: false,
                    html_content: Box::new(move |errors| {
                        html! {
                            : form_field("restream_consent_radio", errors, html! {
                                label(for = "restream_consent_radio") {
                                    : "Let us know whether you are okay with being restreamed:";
                                }
                                br;
                                input(id = "restream_consent_radio-yes", type = "radio", name = "restream_consent_radio", value = "yes", checked? = yes_checked);
                                label(for = "restream_consent_radio-yes") : "Yes";
                                input(id = "restream_consent_radio-no", type = "radio", name = "restream_consent_radio", value = "no", checked? = no_checked);
                                label(for = "restream_consent_radio-no") : "No";
                                @if let Some(note) = note {
                                    br;
                                    label(for = "restream_consent_radio") : note;
                                }
                            });
                        }
                    }),
                }
            }
            &Self::Qualifier {
                async_start,
                async_end,
                live_start,
            } => {
                let now = Utc::now();
                let async_available = now >= async_start && now < async_end;
                let series = data.series;
                let checked = defaults
                    .field_value("confirm")
                    .is_some_and(|value| value == "on");
                RequirementStatus {
                    blocks_submit: !async_available,
                    html_content: Box::new(move |errors| {
                        html! {
                            @if async_available {
                                : "Play the qualifier seed, either live on ";
                                : format_datetime(live_start, DateTimeFormat { long: true, running_text: true });
                                : " or request it as an async using this form by ";
                                : format_datetime(async_end, DateTimeFormat { long: true, running_text: true });
                                : ".";
                                @match series {
                                    Series::TriforceBlitz => : tfb::qualifier_async_rules();
                                    _ => @unimplemented
                                }
                                : form_field("confirm", errors, html! {
                                    input(type = "checkbox", id = "confirm", name = "confirm", checked? = checked);
                                    label(for = "confirm") : "I have read the above and am ready to play the seed";
                                });
                            } else {
                                : "Play the qualifier seed, either live on ";
                                : format_datetime(live_start, DateTimeFormat { long: true, running_text: true });
                                : " or async between ";
                                : format_datetime(async_start, DateTimeFormat { long: false, running_text: true });
                                : " and ";
                                : format_datetime(async_end, DateTimeFormat { long: false, running_text: true });
                                @if now < async_start {
                                    : ". The form to request the async will appear on this page.";
                                }
                            }
                        }
                    }),
                }
            }
            &Self::TripleQualifier {
                async_starts,
                async_ends,
                live_starts,
            } => {
                let now = Utc::now();
                let async_available = async_starts
                    .into_iter()
                    .zip_eq(async_ends)
                    .any(|(async_start, async_end)| now >= async_start && now < async_end);
                let series = data.series;
                let checked = defaults
                    .field_value("confirm")
                    .is_some_and(|value| value == "on");
                RequirementStatus {
                    blocks_submit: !is_checked.unwrap() && !async_available,
                    html_content: Box::new(move |errors| {
                        html! {
                            @if is_checked.unwrap() {
                                : "Play at least one of the 3 qualifier seeds, either live or async.";
                                br;
                                : "If you would like to play additional asyncs, enter the event and request them from your status page.";
                            } else if async_available {
                                : "Play at least one of the 3 qualifier seeds, either live or by requesting as an async using this form: ";
                            } else {
                                : "Play at least one of the 3 qualifier seeds, either live or async. The form to request an async will appear on this page.";
                            }
                            ol {
                                @for ((async_start, async_end), live_start) in async_starts.into_iter().zip_eq(async_ends).zip(live_starts) {
                                    li {
                                        : "Live at ";
                                        : format_datetime(live_start, DateTimeFormat { long: true, running_text: true });
                                        : " or async between ";
                                        : format_datetime(async_start, DateTimeFormat { long: false, running_text: true });
                                        : " and ";
                                        : format_datetime(async_end, DateTimeFormat { long: false, running_text: true });
                                    }
                                }
                            }
                            @if !is_checked.unwrap() && async_available {
                                @match series {
                                    Series::TriforceBlitz => : tfb::qualifier_async_rules();
                                    _ => @unimplemented
                                }
                                : form_field("confirm", errors, html! {
                                    input(type = "checkbox", id = "confirm", name = "confirm", checked? = checked);
                                    label(for = "confirm") : "I have read the above and am ready to play the seed";
                                });
                            }
                        }
                    }),
                }
            }
            &Self::QualifierPlacement {
                num_players,
                min_races,
                need_finish,
                exclude_players,
                event: _,
            } => RequirementStatus {
                blocks_submit: !is_checked.unwrap(),
                html_content: Box::new(move |_| {
                    html! {
                        @if min_races == 0 {
                            : "Place";
                        } else {
                            @if need_finish {
                                : "Finish at least ";
                            } else {
                                : "Enter at least ";
                            }
                            : min_races;
                            : " qualifier races and place";
                        }
                        @if exclude_players == 0 {
                            : " in the top ";
                            : num_players.to_string();
                        } else {
                            : " ";
                            : lang::english_ordinal(exclude_players + 1);
                            : " to ";
                            : lang::english_ordinal(num_players);
                        }
                        : " of qualifier scores.";
                        br;
                        : "Note: You may be eligible to enter even if you don't initially place ";
                        @if exclude_players == 0 {
                            : "in the top ";
                            : num_players.to_string();
                        } else {
                            : " in this range";
                        }
                        : " due to other players opting out. You will be notified by an organizer if this is the case.";
                    }
                }),
            },
            Self::RslLeaderboard => {
                let rsl::Leaderboard {
                    metadata: rsl::LeaderboardMetadata { required_races, .. },
                    ..
                } = rsl::Leaderboard::get(http_client).await?;
                RequirementStatus {
                    blocks_submit: is_checked.is_none_or(|is_checked| !is_checked),
                    html_content: Box::new(move |_| {
                        html! {
                            : "Have ";
                            : required_races;
                            : " finishes on ";
                            a(href = "https://rsl.one/") : "the RSL leaderboard";
                        }
                    }),
                }
            }
            Self::External {
                html,
                text,
                blocks_submit,
            } => {
                let html = html.clone();
                let text = text.clone();
                RequirementStatus {
                    blocks_submit: *blocks_submit,
                    html_content: Box::new(move |_| {
                        html! {
                        : html;
                        : text;
                        }
                    }),
                }
            }
        })
    }

    async fn check_form(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        discord_ctx: &RwFuture<DiscordCtx>,
        me: &User,
        data: &Data<'_>,
        form_ctx: &mut Context<'_>,
        value: &EnterForm,
        config: &Config,
    ) -> Result<(), Error> {
        match self {
            Self::StartGG { optional: false } => {
                if !self
                    .is_checked(transaction, http_client, discord_ctx, me, data, config)
                    .await?
                    .unwrap_or(false)
                {
                    form_ctx.push_error(form::Error::validation(
                        "A start.gg account is required to enter this event.",
                    )); //TODO link to /login/startgg
                }
            }
            Self::StartGG { optional: true } => match value.startgg_radio {
                Some(BoolRadio::Yes) => {
                    if !self
                        .is_checked(transaction, http_client, discord_ctx, me, data, config)
                        .await?
                        .unwrap_or(false)
                    {
                        form_ctx.push_error(
                            form::Error::validation(
                                "Sign in with start.gg or opt out of start.gg integration.",
                            )
                            .with_name("startgg_radio"),
                        ); //TODO link to /login/startgg
                    }
                }
                Some(BoolRadio::No) => {}
                None => form_ctx.push_error(
                    form::Error::validation("Please select one of the options.")
                        .with_name("startgg_radio"),
                ),
            },
            Self::StartGGEventSignup { .. } => {
                if !self
                    .is_checked(transaction, http_client, discord_ctx, me, data, config)
                    .await?
                    .unwrap_or(false)
                {
                    form_ctx.push_error(form::Error::validation(
                        "You must be signed up to the event on start.gg to enter.",
                    ));
                }
            }
            Self::TextField {
                regex,
                regex_error_messages,
                fallback_error_message,
                ..
            } => {
                if !regex.is_match(&value.text_field) {
                    let error_message = if let Some((_, error_message)) = regex_error_messages
                        .iter()
                        .find(|(regex, _)| regex.is_match(&value.text_field))
                    {
                        error_message.clone()
                    } else {
                        fallback_error_message.clone()
                    };
                    form_ctx
                        .push_error(form::Error::validation(error_message).with_name("text_field"));
                }
            }
            Self::TextField2 {
                regex,
                regex_error_messages,
                fallback_error_message,
                ..
            } => {
                if !regex.is_match(&value.text_field2) {
                    let error_message = if let Some((_, error_message)) = regex_error_messages
                        .iter()
                        .find(|(regex, _)| regex.is_match(&value.text_field2))
                    {
                        error_message.clone()
                    } else {
                        fallback_error_message.clone()
                    };
                    form_ctx.push_error(
                        form::Error::validation(error_message).with_name("text_field2"),
                    );
                }
            }
            Self::YesNo { .. } => {
                if value.yes_no.is_none() {
                    form_ctx.push_error(
                        form::Error::validation("Please select one of the options.")
                            .with_name("yes_no"),
                    );
                }
            }
            Self::BooleanChoice { key, .. } | Self::RadioChoice { key, .. } => {
                if !value.custom_choices.contains_key(key) {
                    form_ctx.push_error(
                        form::Error::validation("Please select one of the options.")
                            .with_name(format!("custom_choices[{key}]")),
                    );
                }
            }
            Self::Rules { .. } => {
                if !value.confirm {
                    form_ctx.push_error(
                        form::Error::validation("This field is required.").with_name("confirm"),
                    );
                }
            }
            Self::Poll { .. } => {
                if !value.confirm {
                    form_ctx.push_error(
                        form::Error::validation("This field is required.").with_name("confirm"),
                    );
                }
            }
            Self::RestreamConsent {
                optional: false, ..
            } => {
                if !value.restream_consent {
                    form_ctx.push_error(
                        form::Error::validation(
                            "Restream consent is required to enter this event.",
                        )
                        .with_name("restream_consent"),
                    );
                }
            }
            Self::RestreamConsent { optional: true, .. } => {
                if value.restream_consent_radio.is_none() {
                    form_ctx.push_error(
                        form::Error::validation("Please select one of the options.")
                            .with_name("restream_consent_radio"),
                    );
                }
            }
            Self::Qualifier {
                async_start,
                async_end,
                ..
            } => {
                let now = Utc::now();
                if now >= *async_start && now < *async_end {
                    if !value.confirm {
                        form_ctx.push_error(
                            form::Error::validation("This field is required.").with_name("confirm"),
                        );
                    }
                } else {
                    form_ctx.push_error(form::Error::validation(
                        "The qualifier seed is not yet available.",
                    ));
                }
            }
            Self::TripleQualifier {
                async_starts,
                async_ends,
                ..
            } => {
                if !self
                    .is_checked(transaction, http_client, discord_ctx, me, data, config)
                    .await?
                    .unwrap_or(false)
                {
                    let now = Utc::now();
                    if (*async_starts)
                        .into_iter()
                        .zip_eq(*async_ends)
                        .any(|(async_start, async_end)| now >= async_start && now < async_end)
                    {
                        if !value.confirm {
                            form_ctx.push_error(
                                form::Error::validation("This field is required.")
                                    .with_name("confirm"),
                            );
                        }
                    } else {
                        form_ctx.push_error(form::Error::validation(
                            "No qualifier seed is currently available.",
                        ));
                    }
                }
            }
            Self::External { blocks_submit, .. } => {
                if *blocks_submit {
                    form_ctx.push_error(form::Error::validation(
                        "Please complete event entry via the external method.",
                    ));
                }
            }
            _ => {
                if !self
                    .is_checked(transaction, http_client, discord_ctx, me, data, config)
                    .await?
                    .unwrap_or(false)
                {
                    form_ctx.push_error(form::Error::validation(match self {
                    Self::RaceTime => Cow::Borrowed("A racetime.gg account is required to enter this event. Go to your Hyrule Town Hall profile and select 'Connect a racetime.gg account'."), //TODO direct link?
                    Self::RaceTimeInvite { error_text, .. } => if me.racetime.is_some() {
                        if let Some(error_text) = error_text {
                            Cow::Owned(error_text.clone())
                        } else {
                            Cow::Borrowed("This is an invitational event and it looks like you're not invited.")
                        }
                    } else {
                        Cow::Borrowed("This event uses an invite list of racetime.gg users. Go to your Hyrule Town Hall profile and select 'Connect a racetime.gg account' to check whether you're invited.") //TODO direct link?
                    },
                    Self::Twitch => Cow::Borrowed("A Twitch account is required to enter this event. Go to the 'Twitch & connections' section of your racetime.gg settings to connect one."), //TODO direct link?
                    Self::Discord => Cow::Borrowed("A Discord account is required to enter this event. Go to your Hyrule Town Hall profile and select 'Connect a Discord account'."), //TODO direct link?
                    Self::DiscordGuild { role_id, .. } => if role_id.is_some() {
                        Cow::Borrowed("You must have the required role in the event's Discord server to enter.")
                    } else {
                        Cow::Borrowed("You must join the event's Discord server to enter.")
                    }, //TODO invite link?
                    Self::Challonge => Cow::Borrowed("A Challonge account is required to enter this event."), //TODO link to /login/challonge
                    Self::StartGGEventSignup { error_text, .. } => if me.startgg_id.is_some() {
                        if let Some(error_text) = error_text {
                            Cow::Owned(error_text.clone())
                        } else {
                            Cow::Borrowed("You must be signed up to the event on start.gg to enter.")
                        }
                    } else {
                        Cow::Borrowed("Connect a start.gg account to your Hyrule Town Hall profile and sign up to the event on start.gg.") //TODO direct link?
                    },
                    Self::QualifierPlacement { .. } => Cow::Borrowed("You have not secured a qualifying placement."), //TODO different message if the player has overqualified or overqualifying due to opt-outs is still possible
                    Self::RslLeaderboard => Cow::Borrowed("You have not finished the required number of races on the RSL leaderboard."), //TODO link to rsl.one
                    | Self::StartGG { .. }
                    | Self::TextField { .. }
                    | Self::TextField2 { .. }
                    | Self::YesNo { .. }
                    | Self::Rules { .. }
                    | Self::Poll { .. }
                    | Self::RestreamConsent { .. }
                    | Self::Qualifier { .. }
                    | Self::TripleQualifier { .. }
                    | Self::BooleanChoice { .. }
                    | Self::RadioChoice { .. }
                    | Self::External { .. }
                        => unreachable!(),
                }));
                }
            }
        }
        Ok(())
    }

    async fn request_qualifier(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        http_client: &reqwest::Client,
        discord_ctx: &RwFuture<DiscordCtx>,
        me: &User,
        data: &Data<'_>,
        config: &Config,
    ) -> Result<Option<i64>, Error> {
        Ok(match self {
            Requirement::Qualifier { .. } => sqlx::query_scalar("SELECT id FROM asyncs WHERE series=$1 AND event=$2 AND kind='qualifier' ORDER BY id LIMIT 1")
                .bind(data.series).bind(&*data.event).fetch_optional(&mut **transaction).await?,
            Requirement::TripleQualifier {
                async_starts,
                async_ends,
                ..
            } => {
                let now = Utc::now();
                if self
                    .is_checked(transaction, http_client, discord_ctx, me, data, config)
                    .await?
                    .unwrap_or(false)
                {
                    None
                } else {
                    let idx = (*async_starts).into_iter().zip_eq(*async_ends)
                        .position(|(start, end)| now >= start && now < end);
                    if let Some(idx) = idx {
                        sqlx::query_scalar("SELECT id FROM asyncs WHERE series=$1 AND event=$2 AND kind='qualifier' ORDER BY id LIMIT 1 OFFSET $3")
                            .bind(data.series).bind(&*data.event).bind(idx as i64).fetch_optional(&mut **transaction).await?
                    } else { None }
                }
            }
            _ => None,
        })
    }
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
    Notification(#[from] crate::notification::Error),
    #[error(transparent)]
    Page(#[from] PageError),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Serenity(#[from] serenity::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    StartGG(#[from] startgg::Error),
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error("event has a discordGuild entry requirement but no Discord guild")]
    DiscordGuild,
    #[error("no such event")]
    NoSuchEvent,
}

impl<E: Into<Error>> From<E> for StatusOrError<Error> {
    fn from(e: E) -> Self {
        Self::Err(e.into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, FromFormField)]
enum BoolRadio {
    Yes,
    No,
}

#[derive(FromForm, CsrfForm)]
pub(crate) struct EnterForm {
    #[field(default = String::new())]
    csrf: String,
    confirm: bool,
    racetime_team: Option<String>,
    #[field(default = String::new())]
    team_name: String,
    my_role: Option<pic::Role>,
    teammate: Option<Id<Users>>,
    step2: bool,
    roles: HashMap<String, Role>,
    /// Mapping from racetime.gg user IDs to start.gg user slugs.
    /// Slugs are used in the profile URL and on the profile page itself; not to be confused with the start.gg user IDs returned by the GraphQL API.
    startgg_id: HashMap<String, String>,
    mw_impl: Option<mw::Impl>,
    startgg_radio: Option<BoolRadio>,
    restream_consent: bool,
    restream_consent_radio: Option<BoolRadio>,
    yes_no: Option<BoolRadio>,
    all_dungeons_ok: Option<BoolRadio>,
    flute_ok: Option<BoolRadio>,
    hard_settings_ok: Option<BoolRadio>,
    hover_ok: Option<BoolRadio>,
    inverted_ok: Option<BoolRadio>,
    keydrop_ok: Option<BoolRadio>,
    lite_ok: Option<BoolRadio>,
    mq_ok: Option<BoolRadio>,
    mirror_scroll_ok: Option<BoolRadio>,
    no_delay_ok: Option<BoolRadio>,
    pb_ok: Option<BoolRadio>,
    zw_ok: Option<BoolRadio>,
    #[field(default = String::new())]
    text_field: String,
    #[field(default = String::new())]
    text_field2: String,
    custom_choices: HashMap<String, String>,
}

pub(crate) async fn enter_form(
    mut transaction: Transaction<'_, Postgres>,
    http_client: &reqwest::Client,
    discord_ctx: &RwFuture<DiscordCtx>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<&CsrfToken>,
    data: Data<'_>,
    defaults: pic::EnterFormDefaults<'_>,
    config: &Config,
) -> Result<RawHtml<String>, Error> {
    //TODO if already entered, redirect to status page
    let my_invites = if let Some(ref me) = me {
        sqlx::query_scalar!(r#"SELECT team AS "team: Id<Teams>" FROM teams, team_members WHERE series = $1 AND event = $2 AND member = $3 AND status = 'unconfirmed'"#, data.series as _, &*data.event, me.id as _).fetch_all(&mut *transaction).await?
    } else {
        Vec::default()
    };
    let pooled_config =
        super::pooled_qualifiers::Config::load(&mut transaction, data.series, &data.event).await?;
    let content = if pooled_config
        .as_ref()
        .is_some_and(|config| config.signup_closed())
    {
        html! { article { p : "The pooled qualifier signup deadline has passed."; } }
    } else if data.is_started(&mut transaction).await? {
        html! {
            article {
                p : "You can no longer enter this event since it has already started.";
            }
        }
    } else if data
        .enter_flow
        .as_ref()
        .is_some_and(|flow| flow.signup_window(Utc::now()) == SignupWindow::NotOpen)
    {
        html! { article { p : "Signups for this event are not open yet."; } }
    } else if data
        .enter_flow
        .as_ref()
        .is_some_and(|flow| flow.signup_window(Utc::now()) == SignupWindow::Closed)
    {
        html! { article { p : "The deadline to enter this event has passed."; } }
    } else {
        match (data.series, &*data.event) {
            (Series::BattleRoyale, "1") => ohko::enter_form(),
            (Series::Standard, "w") => s::weeklies_enter_form(me.as_ref()),
            _ => match data.team_config {
                TeamConfig::Solo => {
                    if let Some(ref flow) = data.enter_flow {
                        let opted_out = if let Some(racetime) = me.as_ref().and_then(|me| me.racetime.as_ref()) {
                            sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM opt_outs WHERE series = $1 AND event = $2 AND racetime_id = $3) AS "exists!""#, data.series as _, &data.event, racetime.id).fetch_one(&mut *transaction).await?
                        } else {
                            false
                        };
                        let is_blocked = if let Some(racetime) = me.as_ref().and_then(|me| me.racetime.as_ref()) {
                            sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM event_blocks WHERE series = $1 AND event = $2 AND racetime_id = $3) AS "exists!""#, data.series as _, &data.event, racetime.id).fetch_one(&mut *transaction).await?
                        } else {
                            false
                        };
                        if is_blocked {
                            html! {
                                article {
                                    p : "You have been blocked from entering this event. Please contact the organizers if you believe this is an error.";
                                }
                            }
                        } else if opted_out {
                            html! {
                                article {
                                    p : "You can no longer enter this event since you have already opted out.";
                                }
                            }
                        } else if flow.is_empty() {
                            if data.is_single_race() {
                                html! {
                                    article {
                                        p {
                                            @if let Some(ref url) = data.url {
                                                : "Enter ";
                                                a(href = url.to_string()) : "the race room";
                                                : " to participate in this race.";
                                            } else {
                                                : "The race room will be opened around 1 hour before the scheduled starting time. ";
                                                @if me.as_ref().is_some_and(|me| me.racetime.is_some()) {
                                                    : "You don't need to sign up beforehand.";
                                                } else {
                                                    : "You will need a ";
                                                    a(href = format!("https://{}/", racetime_host())) : "racetime.gg";
                                                    : " account to participate.";
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                full_form(uri!(post(data.series, &*data.event)), csrf, html! {}, defaults.errors(), "Enter")
                            }
                        } else if let Some(ref me) = me {
                            let mut can_submit = true;
                            let mut request_qualifier = false;
                            let display_items = flow.display_items(|_| true);
                            let choice_help_index = choice_help_insertion_index(&display_items);
                            let mut requirements_display = Vec::with_capacity(display_items.len() + usize::from(choice_help_index.is_some()));
                            let has_boolean_choices = flow.iter_requirements().any(|requirement| matches!(requirement, Requirement::BooleanChoice { .. }));
                            let has_radio_choices = flow.iter_requirements().any(|requirement| matches!(requirement, Requirement::RadioChoice { .. }));
                            for (i, item) in display_items.into_iter().enumerate() {
                                if choice_help_index == Some(i) {
                                    let has_no_preference = flow.iter_requirements().any(Requirement::allows_no_preference);
                                    requirements_display.push(RequirementDisplay::Content(choice_help(has_boolean_choices, has_radio_choices, has_no_preference)));
                                }
                                match item {
                                    FlowDisplayItem::Section { section, depth } => requirements_display.push(RequirementDisplay::Content(section_heading(section, depth))),
                                    FlowDisplayItem::Requirement(requirement) => {
                                        let is_checked = requirement.is_checked(&mut transaction, http_client, discord_ctx, me, &data, config).await?;
                                        let status = requirement.check_get(http_client, discord_ctx, &data, is_checked, uri!(get(data.series, &*data.event, defaults.my_role(), defaults.teammate())), &defaults, me, config).await?;
                                        if status.blocks_submit { can_submit = false }
                                        if requirement.request_qualifier(&mut transaction, http_client, discord_ctx, me, &data, config).await?.is_some() { request_qualifier = true }
                                        let is_choice = matches!(requirement, Requirement::BooleanChoice { .. } | Requirement::RadioChoice { .. });
                                        requirements_display.push(RequirementDisplay::Requirement { is_choice, is_checked, html_content: status.html_content });
                                    }
                                }
                            }
                            let preface = html! {
                                @if data.show_opt_out {
                                    p {
                                        : "If you would like to enter this event, please fill out the form below. If not, please ";
                                        a(href = uri!(super::opt_out(data.series, &*data.event))) : "opt out";
                                        : ".";
                                    }
                                } else {
                                    p : "To enter this event:";
                                }
                            };
                            if can_submit {
                                let mut errors = defaults.errors();
                                full_form(uri!(post(data.series, &*data.event)), csrf, html! {
                                    : preface;
                                    @for display in requirements_display {
                                        @match display {
                                            RequirementDisplay::Content(heading) => : heading;
                                            RequirementDisplay::Requirement { is_choice, is_checked, html_content } => div(class = if is_choice { "enter-choice-item" } else { "check-item" }) {
                                                @if !is_choice {
                                                    div(class = "checkmark") {
                                                        @match is_checked {
                                                            Some(true) => : "✓";
                                                            Some(false) => {}
                                                            None => : "?";
                                                        }
                                                    }
                                                }
                                                div : html_content(&mut errors);
                                            }
                                        }
                                    }
                                }, errors, if request_qualifier { "Enter and Request Seed" } else { "Enter" })
                            } else {
                                html! {
                                    article {
                                        : preface;
                                        @for display in requirements_display {
                                            @match display {
                                                RequirementDisplay::Content(heading) => : heading;
                                                RequirementDisplay::Requirement { is_choice, is_checked, html_content } => div(class = if is_choice { "enter-choice-item" } else { "check-item" }) {
                                                    @if !is_choice {
                                                        div(class = "checkmark") {
                                                            @match is_checked {
                                                                Some(true) => : "✓";
                                                                Some(false) => {}
                                                                None => : "?";
                                                            }
                                                        }
                                                    }
                                                    div : html_content(&mut Vec::default());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            html! {
                                article {
                                    p {
                                        a(href = uri!(auth::login(Some(uri!(get(data.series, &*data.event, defaults.my_role(), defaults.teammate())))))) : "Sign in or create a Hyrule Town Hall account";
                                        : " to enter";
                                        @if data.show_opt_out {
                                            : " or opt out of";
                                        }
                                        : " this event.";
                                    }
                                }
                            }
                        }
                    } else if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams WHERE series = $1 AND event = $2) AS "exists!""#, data.series as _, &*data.event).fetch_one(&mut *transaction).await? {
                        if me.is_none() {
                            html! {
                                article {
                                    p {
                                        : "This is an invitational event. ";
                                        a(href = uri!(auth::login(Some(uri!(get(data.series, &*data.event, defaults.my_role(), defaults.teammate())))))) : "Sign in or create a Hyrule Town Hall account";
                                        : " to see if you're invited.";
                                    }
                                }
                            }
                        } else if my_invites.is_empty() {
                            html! {
                                article {
                                    p : "This is an invitational event and it looks like you're not invited.";
                                }
                            }
                        } else {
                            html! {} // invite should be rendered above this content
                        }
                    } else {
                        html! {
                            article {
                                p : "Signups for this event aren't open yet."; //TODO option to be notified when signups open
                            }
                        }
                    }
                }
                TeamConfig::Pictionary => {
                    return Ok(pic::enter_form(transaction, me, uri, csrf, data, defaults).await?);
                }
                TeamConfig::CoOp | TeamConfig::TfbCoOp | TeamConfig::Multiworld => {
                    return Ok(mw::enter_form(
                        transaction,
                        me,
                        uri,
                        csrf,
                        data,
                        defaults.into_context(),
                        http_client,
                    )
                    .await?);
                }
            },
        }
    };
    let header = data
        .header(&mut transaction, me.as_ref(), Tab::Enter, false)
        .await?;
    let invites = html! {
        @for team_id in my_invites {
            : crate::notification::team_invite(&mut transaction, me.as_ref().expect("got a team invite while not logged in"), csrf, defaults.errors(), crate::notification::TeamInviteSource::Enter, team_id).await?;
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
        &format!("Enter — {}", data.display_name),
        html! {
            : header;
            @if let Some(config) = &pooled_config { : super::pooled_qualifiers::standings_notice(config); }
            : invites;
            div(class = "enter-page") : content;
        },
    )
    .await?)
}

fn enter_form_step2<'a, 'b: 'a, 'c: 'a, 'd: 'a>(
    mut transaction: Transaction<'a, Postgres>,
    me: Option<User>,
    uri: Origin<'b>,
    http_client: &reqwest::Client,
    csrf: Option<&'a CsrfToken>,
    data: Data<'c>,
    defaults: mw::EnterFormStep2Defaults<'d>,
) -> Pin<Box<dyn Future<Output = Result<RawHtml<String>, Error>> + Send + 'a>> {
    let team_members = defaults.racetime_members(http_client);
    Box::pin(async move {
        let header = data
            .header(&mut transaction, me.as_ref(), Tab::Enter, true)
            .await?;
        let page_content = {
            let team_config = data.team_config;
            let team_members = team_members.await?;
            let mut errors = defaults.errors();
            html! {
                : header;
                : full_form(uri!(post(data.series, &*data.event)), csrf, html! {
                    input(type = "hidden", name = "step2", value = "true");
                    : form_field("racetime_team", &mut errors, html! {
                        label(for = "racetime_team") {
                            : "racetime.gg Team: ";
                            a(href = format!("https://{}/team/{}", racetime_host(), defaults.racetime_team_slug().expect("missing racetime team slug"))) : defaults.racetime_team_name().expect("missing racetime team name");
                            : " • ";
                            a(href = uri!(get(data.series, &*data.event, _, _))) : "Change";
                        }
                        input(type = "hidden", name = "racetime_team", value = defaults.racetime_team_slug());
                        input(type = "hidden", name = "racetime_team_name", value = defaults.racetime_team_name());
                    });
                    @for (member_idx, team_member) in team_members.into_iter().enumerate() {
                        @if team_config.has_distinct_roles() {
                            : form_field(&format!("roles[{}]", team_member.id), &mut errors, html! {
                                label(for = &format!("roles[{}]", team_member.id)) : &team_member.name; //TODO Mido's House display name, falling back to racetime display name if no Mido's House account
                                @for (role, display_name) in team_config.roles() {
                                    @let css_class = role.css_class().expect("tried to render enter_form_step2 for a solo event");
                                    input(id = &format!("roles[{}]-{css_class}", team_member.id), class = css_class, type = "radio", name = &format!("roles[{}]", team_member.id), value = css_class, checked? = defaults.role(&team_member.id) == Some(*role));
                                    label(class = css_class, for = &format!("roles[{}]-{css_class}", team_member.id)) : display_name;
                                }
                            });
                        }
                        : form_field(&format!("startgg_id[{}]", team_member.id), &mut errors, html! {
                            label(for = &format!("startgg_id[{}]", team_member.id)) {
                                : "start.gg User ID (";
                                : &team_member.name; //TODO Mido's House display name, falling back to racetime display name if no Mido's House account
                                : "):";
                            }
                            input(type = "text", name = &format!("startgg_id[{}]", team_member.id), value? = defaults.startgg_id(&team_member.id));
                            label(class = "help") {
                                : "(Optional. Can be copied by going to your ";
                                a(href = "https://start.gg/") : "start.gg";
                                : " profile and clicking your name.)";
                            }
                        });
                        @if let Series::CoOp = data.series {
                            @let field_name = match member_idx {
                                0 => "text_field",
                                1 => "text_field2",
                                _ => unreachable!("co-op event with team size > 2"),
                            };
                            : form_field(field_name, &mut errors, html! {
                                label(for = field_name) {
                                    : "Nationality (";
                                    : &team_member.name; //TODO Mido's House display name, falling back to racetime display name if no Mido's House account
                                    : "):";
                                }
                                input(type = "text", name = field_name, value? = defaults.field_value(field_name));
                            });
                        }
                    }
                    @if let TeamConfig::Multiworld = team_config {
                        : form_field("mw_impl", &mut errors, html! {
                            label(for = "mw_impl") : "Multiworld plugin:";
                            input(id = "mw_impl-bizhawk_co_op", type = "radio", name = "mw_impl", value = "bizhawk_co_op", checked? = defaults.mw_impl() == Some(mw::Impl::BizHawkCoOp));
                            label(for = "mw_impl-bizhawk_co_op") : "bizhawk-co-op";
                            input(id = "mw_impl-midos_house", type = "radio", name = "mw_impl", value = "midos_house", checked? = defaults.mw_impl() == Some(mw::Impl::MidosHouse));
                            label(for = "mw_impl-midos_house") : "HTH Multiworld";
                        });
                    }
                    : form_field("restream_consent_radio", &mut errors, html! {
                        label(for = "restream_consent_radio") {
                            @match data.series {
                                Series::CoOp => {
                                    : "Do you consent to your matches being restreamed by our restream partners (see ";
                                    a(href = "https://zsr.link/coops3rules") : "rules document";
                                    : ")? If you change your mind later, please let organizers know.";
                                }
                                Series::Multiworld => {
                                    //TODO allow changing on Status page during Swiss, except revoking while a restream is planned
                                    //TODO change text depending on tournament structure
                                    : "We are okay with being restreamed. (Optional for Swiss, required for top 8. Can be changed later.)";
                                }
                                _ => : "We are okay with being restreamed. (Optional. Can be changed later.)";
                            }
                        }
                        br;
                        input(id = "restream_consent_radio-yes", type = "radio", name = "restream_consent_radio", value = "yes", checked? = defaults.restream_consent() == Some(true));
                        label(for = "restream_consent_radio-yes") : "Yes";
                        input(id = "restream_consent_radio-no", type = "radio", name = "restream_consent_radio", value = "no", checked? = defaults.restream_consent() == Some(false));
                        label(for = "restream_consent_radio-no") : "No";
                    });
                }, errors, "Enter");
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
            &format!("Enter — {}", data.display_name),
            page_content,
        )
        .await?)
    })
}

#[rocket::get("/event/<series>/<event>/enter?<my_role>&<teammate>")]
pub(crate) async fn get(
    config: &State<Config>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: Option<User>,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    my_role: Option<pic::Role>,
    teammate: Option<Id<Users>>,
) -> Result<RawHtml<String>, StatusOrError<Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    Ok(enter_form(
        transaction,
        http_client,
        discord_ctx,
        me,
        uri,
        csrf.as_ref(),
        data,
        pic::EnterFormDefaults::Values { my_role, teammate },
        config,
    )
    .await?)
}

#[rocket::post("/event/<series>/<event>/enter", data = "<form>")]
pub(crate) async fn post(
    config: &State<Config>,
    pool: &State<PgPool>,
    http_client: &State<reqwest::Client>,
    discord_ctx: &State<RwFuture<DiscordCtx>>,
    me: User,
    uri: Origin<'_>,
    csrf: Option<CsrfToken>,
    series: Series,
    event: &str,
    form: Form<Contextual<'_, EnterForm>>,
) -> Result<RedirectOrContent, StatusOrError<Error>> {
    let mut transaction = pool.begin().await?;
    let data = Data::new(&mut transaction, series, event)
        .await?
        .ok_or(StatusOrError::Status(Status::NotFound))?;
    let mut form = form.into_inner();
    form.verify(&csrf);
    if let Some(ref value) = form.value {
        data.validate_choice_answers(&value.custom_choices, &mut form.context);
        let signup_window_open = match data
            .enter_flow
            .as_ref()
            .map(|flow| flow.signup_window(Utc::now()))
        {
            Some(SignupWindow::NotOpen) => {
                form.context.push_error(form::Error::validation(
                    "Signups for this event are not open yet.",
                ));
                false
            }
            Some(SignupWindow::Closed) => {
                form.context.push_error(form::Error::validation(
                    "The deadline to enter this event has passed.",
                ));
                false
            }
            Some(SignupWindow::Open) | None => true,
        };
        if data.qualifier_mode == "pooled_by_mode" {
            super::pooled_qualifiers::lock_event(&mut transaction, series, event).await?;
            let closed =
                super::pooled_qualifiers::signup_closed_in(&mut transaction, series, event).await?;
            if closed {
                form.context.push_error(form::Error::validation(
                    "The pooled qualifier signup deadline has passed.",
                ));
            }
        }
        if data.is_started(&mut transaction).await? {
            form.context.push_error(form::Error::validation(
                "You can no longer enter this event since it has already started.",
            ));
        }
        match data.team_config {
            TeamConfig::Solo => {
                let mut request_qualifier = None;
                if let Some(ref flow) = data.enter_flow {
                    if flow.is_empty() {
                        if data.is_single_race() {
                            form.context.push_error(form::Error::validation(
                                "Signups for this event are not handled by Hyrule Town Hall.",
                            ));
                        }
                    } else if signup_window_open {
                        for requirement in flow.iter_requirements() {
                            requirement
                                .check_form(
                                    &mut transaction,
                                    http_client,
                                    discord_ctx,
                                    &me,
                                    &data,
                                    &mut form.context,
                                    value,
                                    config,
                                )
                                .await?;
                            if let Some(async_id) = requirement
                                .request_qualifier(
                                    &mut transaction,
                                    http_client,
                                    discord_ctx,
                                    &me,
                                    &data,
                                    config,
                                )
                                .await?
                            {
                                request_qualifier = Some(async_id);
                            }
                        }
                    }
                } else {
                    form.context.push_error(form::Error::validation(
                        "Signups for this event aren't open yet.",
                    ));
                }
                if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams, team_members WHERE
                    id = team
                    AND series = $1
                    AND event = $2
                    AND member = $3
                    AND NOT resigned
                    AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                ) AS "exists!""#, series as _, event, me.id as _).fetch_one(&mut *transaction).await? {
                    form.context.push_error(form::Error::validation("You are already signed up for this event."));
                }
                // Requirements may involve external services. Recheck after
                // validation, while still holding the event lock, before signup.
                if data.qualifier_mode == "pooled_by_mode"
                    && super::pooled_qualifiers::signup_closed_in(&mut transaction, series, event)
                        .await?
                {
                    form.context.push_error(form::Error::validation(
                        "The pooled qualifier signup deadline has passed.",
                    ));
                }
                if form.context.errors().next().is_none() {
                    // Check if there's an existing resigned team to reactivate
                    let existing_resigned_team = sqlx::query_scalar!(r#"SELECT id AS "id: Id<Teams>" FROM teams, team_members WHERE
                        id = team
                        AND series = $1
                        AND event = $2
                        AND member = $3
                        AND resigned
                        AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                    "#, series as _, event, me.id as _).fetch_optional(&mut *transaction).await?;

                    // Merge old-style boolean choices into custom_choices
                    let mut custom_choices = value.custom_choices.clone();
                    if value.all_dungeons_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("all_dungeons"))
                            .or_insert(format!("yes"));
                    }
                    if value.flute_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("flute"))
                            .or_insert(format!("yes"));
                    }
                    if value.hard_settings_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("hard_settings"))
                            .or_insert(format!("yes"));
                    }
                    if value.hover_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("hovering"))
                            .or_insert(format!("yes"));
                    }
                    if value.inverted_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("inverted"))
                            .or_insert(format!("yes"));
                    }
                    if value.keydrop_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("keydrop"))
                            .or_insert(format!("yes"));
                    }
                    if value.lite_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("lite"))
                            .or_insert(format!("yes"));
                    }
                    if value.mirror_scroll_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("mirror_scroll"))
                            .or_insert(format!("yes"));
                    }
                    if value.mq_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("mq"))
                            .or_insert(format!("yes"));
                    }
                    if value.no_delay_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("no_delay"))
                            .or_insert(format!("yes"));
                    }
                    if value.pb_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("pseudoboots"))
                            .or_insert(format!("yes"));
                    }
                    if value.zw_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("zw"))
                            .or_insert(format!("yes"));
                    }

                    let mut delay_notices = Vec::new();
                    let id = if let Some(existing_id) = existing_resigned_team {
                        let delay_choice = super::stream_delay::StreamDelayChoice::scheduled_for_event(&data);
                        if let Some(choice) = delay_choice {
                            super::stream_delay::lock_event(&mut transaction, series, event).await?;
                            let race_state = super::team_choice_races(&mut transaction, series, event, existing_id).await?;
                            let locked = data.enter_flow.as_ref().is_some_and(|flow| flow.iter_requirements().any(|req| match req {
                                Requirement::BooleanChoice { key, locked, .. } | Requirement::RadioChoice { key, locked, .. } => {
                                    key == choice.key() && super::signup_choice_locked(key, *locked, delay_choice, race_state)
                                }
                                _ => false,
                            }));
                            if locked {
                                let answers = super::stream_delay::load_answers(&mut transaction, &[i64::from(existing_id)]).await?;
                                if let Some(existing) = answers.get(&existing_id).and_then(|answers| answers.get(choice.key())).and_then(|answer| answer.as_str()) {
                                    custom_choices.insert(choice.key().to_owned(), existing.to_owned());
                                } else {
                                    custom_choices.remove(choice.key());
                                }
                            }
                            delay_notices = super::stream_delay::preference_notices(
                                &mut transaction, &data, choice, existing_id, custom_choices.get(choice.key()).map(String::as_str),
                            ).await?;
                        }
                        // Reactivate the existing resigned team
                        sqlx::query!(
                            "UPDATE teams SET resigned = FALSE, restream_consent = $2, text_field = $3, text_field2 = $4, yes_no = $5, mw_impl = $6, custom_choices = $7 WHERE id = $1",
                            existing_id as _,
                            value.restream_consent || value.restream_consent_radio == Some(BoolRadio::Yes),
                            value.text_field,
                            value.text_field2,
                            value.yes_no == Some(BoolRadio::Yes),
                            value.mw_impl as _,
                            sqlx::types::Json(&custom_choices) as _,
                        ).execute(&mut *transaction).await?;
                        existing_id
                    } else {
                        // Create a new team
                        let id = Id::<Teams>::new(&mut transaction).await?;
                        sqlx::query!(
                            "INSERT INTO teams (id, series, event, plural_name, restream_consent, text_field, text_field2, yes_no, mw_impl, custom_choices) VALUES ($1, $2, $3, FALSE, $4, $5, $6, $7, $8, $9)",
                            id as _,
                            series as _,
                            event,
                            value.restream_consent || value.restream_consent_radio == Some(BoolRadio::Yes),
                            value.text_field,
                            value.text_field2,
                            value.yes_no == Some(BoolRadio::Yes),
                            value.mw_impl as _,
                            sqlx::types::Json(&custom_choices) as _,
                        ).execute(&mut *transaction).await?;
                        sqlx::query!("INSERT INTO team_members (team, member, status, role) VALUES ($1, $2, 'created', 'none')", id as _, me.id as _).execute(&mut *transaction).await?;
                        id
                    };
                    if let Some(async_id) = request_qualifier {
                        match super::asyncs::request(&mut transaction, id, async_id).await {
                            Ok(_) => (), // Preserve an existing request when rejoining.
                            Err(super::asyncs::RequestError::Sql(error)) => return Err(error.into()),
                            Err(error) => {
                                form.context.push_error(form::Error::validation(error.to_string()));
                                transaction.rollback().await?;
                                return Ok(RedirectOrContent::Content(enter_form(
                                    pool.begin().await?, http_client, discord_ctx, Some(me), uri,
                                    csrf.as_ref(), data, pic::EnterFormDefaults::Context(form.context), config,
                                ).await?));
                            }
                        }
                    }
                    if let (Some(discord_user), Some(discord_guild)) =
                        (me.discord.as_ref(), data.discord_guild)
                    {
                        let discord_ctx = discord_ctx.read().await;
                        if let Some(PgSnowflake(participant_role)) = sqlx::query_scalar!(r#"SELECT id AS "id: PgSnowflake<RoleId>" FROM discord_roles WHERE guild = $1 AND series = $2 AND event = $3"#, PgSnowflake(discord_guild) as _, series as _, event).fetch_optional(&mut *transaction).await? {
                            if let Ok(member) = discord_guild.member(&*discord_ctx, discord_user.id).await {
                                if let Err(e) = member.add_role(&*discord_ctx, participant_role).await {
                                    let msg = MessageBuilder::default()
                                        .push("Failed to assign participant role ")
                                        .mention(&participant_role)
                                        .push(" to ")
                                        .mention_user(&me)
                                        .push(" when entering ")
                                        .push_safe(&data.display_name)
                                        .push(": ")
                                        .push_safe(e.to_string())
                                        .build();
                                    if let Ok(ch) = ADMIN_USER.create_dm_channel(&*discord_ctx).await {
                                        let _ = ch.say(&*discord_ctx, msg).await;
                                    }
                                }
                            }
                        }
                    }
                    let challonge_info = if let MatchSource::Challonge {
                        community,
                        tournament,
                    } = data.match_source()
                    {
                        Some((community.map(str::to_owned), tournament.to_owned()))
                    } else {
                        None
                    };
                    let flow = data.enter_flow.as_ref().expect("checked above");
                    for requirement in flow.iter_requirements() {
                        if let Requirement::Challonge = requirement {
                            if let Some((ref community, ref tournament)) = challonge_info {
                                let challonge_username = me.challonge_id.as_deref();
                                let display_name = me.display_name();
                                match challonge::import::create_participant(
                                    http_client,
                                    config,
                                    community.as_deref(),
                                    tournament,
                                    &display_name,
                                    challonge_username,
                                )
                                .await
                                {
                                    Ok(participant_id) => {
                                        sqlx::query!(
                                            "UPDATE teams SET challonge_id = $1 WHERE id = $2",
                                            participant_id,
                                            id as _,
                                        )
                                        .execute(&mut *transaction)
                                        .await?;
                                    }
                                    Err(e) => {
                                        log::error!(
                                            "Failed to create Challonge participant for {}: {e}",
                                            display_name
                                        );
                                    }
                                }
                            }
                        }
                        if let Requirement::StartGG { optional } = requirement {
                            let discord_ctx = discord_ctx.read().await;
                            if !optional || value.startgg_radio == Some(BoolRadio::Yes) {
                                // enter event on start.gg with user ID
                                // this is currently not possible to automate, see conversation ending at <https://discord.com/channels/339548254704369677/541015301618401301/1346621619787006083> for details
                                // temporary workaround until this is automated:
                                let startgg_id =
                                    me.startgg_id.as_ref().expect("checked by requirement");
                                let mut msg = MessageBuilder::default();
                                msg.mention_user(&me);
                                msg.push(" signed up for ");
                                msg.push_safe(&data.display_name);
                                let response = startgg::query_cached::<startgg::UserSlugQuery>(
                                    http_client,
                                    &config.startgg,
                                    startgg::user_slug_query::Variables {
                                        id: startgg_id.clone(),
                                    },
                                )
                                .await?;
                                if let startgg::user_slug_query::ResponseData {
                                    user:
                                        Some(startgg::user_slug_query::UserSlugQueryUser {
                                            discriminator: Some(slug),
                                            ..
                                        }),
                                } = response
                                {
                                    msg.push(" with start.gg user slug ");
                                    msg.push_mono_safe(slug);
                                    msg.push(".");
                                } else {
                                    msg.push(" with unknown start.gg user ID ");
                                    msg.push_mono_safe(&startgg_id.0);
                                    msg.push(". ");
                                    msg.mention(&ADMIN_USER);
                                    msg.push(" please investigate.");
                                }
                                let built_msg = msg.build();
                                if let Some(organizer_channel) = data.discord_organizer_channel {
                                    if let Err(e) =
                                        organizer_channel.say(&*discord_ctx, &built_msg).await
                                    {
                                        let dm_msg = MessageBuilder::default()
                                            .push("Failed to post to organizer channel (")
                                            .push_safe(e.to_string())
                                            .push("). Please handle manually: ")
                                            .push_safe(&built_msg)
                                            .build();
                                        if let Ok(ch) =
                                            ADMIN_USER.create_dm_channel(&*discord_ctx).await
                                        {
                                            let _ = ch.say(&*discord_ctx, dm_msg).await;
                                        }
                                    }
                                } else {
                                    ADMIN_USER
                                        .create_dm_channel(&*discord_ctx)
                                        .await?
                                        .say(&*discord_ctx, built_msg)
                                        .await?;
                                }
                            } else {
                                // enter event on start.gg anonymously
                                // this is currently not possible to automate, see conversation ending at <https://discord.com/channels/339548254704369677/541015301618401301/1346621619787006083> for details
                                // temporary workaround until this is automated:
                                let msg = MessageBuilder::default()
                                    .mention_user(&me)
                                    .push(" signed up for ")
                                    .push_safe(&data.display_name)
                                    .push(" without start.gg account.")
                                    .build();
                                if let Some(organizer_channel) = data.discord_organizer_channel {
                                    if let Err(e) = organizer_channel.say(&*discord_ctx, &msg).await
                                    {
                                        let dm_msg = MessageBuilder::default()
                                            .push("Failed to post to organizer channel (")
                                            .push_safe(e.to_string())
                                            .push("). Please handle manually: ")
                                            .push_safe(&msg)
                                            .build();
                                        if let Ok(ch) =
                                            ADMIN_USER.create_dm_channel(&*discord_ctx).await
                                        {
                                            let _ = ch.say(&*discord_ctx, dm_msg).await;
                                        }
                                    }
                                } else {
                                    ADMIN_USER
                                        .create_dm_channel(&*discord_ctx)
                                        .await?
                                        .say(&*discord_ctx, msg)
                                        .await?;
                                }
                            }
                        }
                    }
                    transaction.commit().await?;
                    super::stream_delay::publish_notices(discord_ctx, delay_notices).await;
                    return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                        super::status(series, event)
                    ))));
                }
            }
            TeamConfig::Pictionary => {
                let (my_role, teammate) = match (value.my_role, value.teammate) {
                    (Some(my_role), Some(teammate)) => {
                        if sqlx::query_scalar!(
                            r#"SELECT EXISTS (SELECT 1 FROM teams, team_members WHERE
                            id = team
                            AND series = $1
                            AND event = $2
                            AND member = $3
                            AND NOT resigned
                            AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $4)
                        ) AS "exists!""#,
                            series as _,
                            event,
                            me.id as _,
                            teammate as _
                        )
                        .fetch_one(&mut *transaction)
                        .await?
                        {
                            form.context.push_error(form::Error::validation("A team with these members is already proposed for this race. Check your notifications to accept the invite, or ask your teammate to do so.")); //TODO linkify notifications? More specific message based on whether viewer has confirmed?
                        }
                        if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams, team_members WHERE
                            id = team
                            AND series = $1
                            AND event = $2
                            AND member = $3
                            AND NOT resigned
                            AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                        ) AS "exists!""#, series as _, event, me.id as _).fetch_one(&mut *transaction).await? {
                            form.context.push_error(form::Error::validation("You are already signed up for this race."));
                        }
                        if !value.team_name.is_empty() && sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams WHERE
                            series = $1
                            AND event = $2
                            AND name = $3
                            AND NOT resigned
                            AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                        ) AS "exists!""#, series as _, event, value.team_name).fetch_one(&mut *transaction).await? {
                            form.context.push_error(form::Error::validation("A team with this name is already signed up for this race.").with_name("team_name"));
                        }
                        if my_role == pic::Role::Sheikah && me.racetime.is_none() {
                            form.context.push_error(form::Error::validation("A racetime.gg account is required to enter as runner. Go to your profile and select 'Connect a racetime.gg account'.").with_name("my_role")); //TODO direct link?
                        }
                        if teammate == me.id {
                            form.context.push_error(
                                form::Error::validation("You cannot be your own teammate.")
                                    .with_name("teammate"),
                            );
                        }
                        if !sqlx::query_scalar!(
                            r#"SELECT EXISTS (SELECT 1 FROM users WHERE id = $1) AS "exists!""#,
                            teammate as _
                        )
                        .fetch_one(&mut *transaction)
                        .await?
                        {
                            form.context.push_error(
                                form::Error::validation("There is no user with this ID.")
                                    .with_name("teammate"),
                            );
                        }
                        if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams, team_members WHERE
                            id = team
                            AND series = $1
                            AND event = $2
                            AND member = $3
                            AND NOT resigned
                            AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                        ) AS "exists!""#, series as _, event, teammate as _).fetch_one(&mut *transaction).await? {
                            form.context.push_error(form::Error::validation("This user is already signed up for this race.").with_name("teammate"));
                        }
                        //TODO check to make sure the teammate hasn't blocked the user submitting the form (or vice versa) or the event
                        (Some(my_role), Some(teammate))
                    }
                    (Some(_), None) => {
                        form.context.push_error(
                            form::Error::validation("This field is required.")
                                .with_name("teammate"),
                        );
                        (None, None)
                    }
                    (None, Some(_)) => {
                        form.context.push_error(
                            form::Error::validation("This field is required.").with_name("my_role"),
                        );
                        (None, None)
                    }
                    (None, None) => {
                        form.context.push_error(
                            form::Error::validation("This field is required.").with_name("my_role"),
                        );
                        form.context.push_error(
                            form::Error::validation("This field is required.")
                                .with_name("teammate"),
                        );
                        (None, None)
                    }
                };
                if form.context.errors().next().is_none() {
                    let id = Id::<Teams>::new(&mut transaction).await?;
                    // Merge old-style boolean choices into custom_choices
                    let mut custom_choices = value.custom_choices.clone();
                    if value.all_dungeons_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("all_dungeons"))
                            .or_insert(format!("yes"));
                    }
                    if value.flute_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("flute"))
                            .or_insert(format!("yes"));
                    }
                    if value.hard_settings_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("hard_settings"))
                            .or_insert(format!("yes"));
                    }
                    if value.hover_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("hovering"))
                            .or_insert(format!("yes"));
                    }
                    if value.inverted_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("inverted"))
                            .or_insert(format!("yes"));
                    }
                    if value.keydrop_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("keydrop"))
                            .or_insert(format!("yes"));
                    }
                    if value.lite_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("lite"))
                            .or_insert(format!("yes"));
                    }
                    if value.mirror_scroll_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("mirror_scroll"))
                            .or_insert(format!("yes"));
                    }
                    if value.mq_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("mq"))
                            .or_insert(format!("yes"));
                    }
                    if value.no_delay_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("no_delay"))
                            .or_insert(format!("yes"));
                    }
                    if value.pb_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("pseudoboots"))
                            .or_insert(format!("yes"));
                    }
                    if value.zw_ok == Some(BoolRadio::Yes) {
                        custom_choices
                            .entry(format!("zw"))
                            .or_insert(format!("yes"));
                    }
                    sqlx::query!(
                    "INSERT INTO teams (id, series, event, name, restream_consent, text_field, text_field2, yes_no, mw_impl, custom_choices) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                        id as _,
                        series as _,
                        event,
                        (!value.team_name.is_empty()).then(|| &value.team_name),
                        value.restream_consent || value.restream_consent_radio == Some(BoolRadio::Yes),
                        value.text_field,
                        value.text_field2,
                        value.yes_no == Some(BoolRadio::Yes),
                        value.mw_impl as _,
                        sqlx::types::Json(&custom_choices) as _,
                    ).execute(&mut *transaction).await?;
                    sqlx::query!("INSERT INTO team_members (team, member, status, role) VALUES ($1, $2, 'created', $3)", id as _, me.id as _, Role::from(my_role.expect("validated")) as _).execute(&mut *transaction).await?;
                    sqlx::query!("INSERT INTO team_members (team, member, status, role) VALUES ($1, $2, 'unconfirmed', $3)", id as _, teammate.expect("validated") as _, match my_role.expect("validated") { pic::Role::Sheikah => Role::Gerudo, pic::Role::Gerudo => Role::Sheikah } as _).execute(&mut *transaction).await?;
                    transaction.commit().await?;
                    return Ok(RedirectOrContent::Redirect(Redirect::to(uri!(
                        super::status(series, event)
                    ))));
                }
            }
            team_config => {
                let racetime_team = if let Some(ref racetime_team) = value.racetime_team {
                    match me.racetime_user_data(http_client).await? {
                        Some(Some(user)) => {
                            if user.teams.iter().any(|team| team.slug == *racetime_team) {
                                let team = http_client
                                    .get(format!(
                                        "https://{}/team/{racetime_team}/data",
                                        racetime_host()
                                    ))
                                    .send()
                                    .await?
                                    .detailed_error_for_status()
                                    .await?
                                    .json_with_text_in_error::<mw::RaceTimeTeamData>()
                                    .await?;
                                let expected_size = team_config.roles().len();
                                if team.members.len() != expected_size {
                                    form.context.push_error(form::Error::validation(format!("Teams for this event must have exactly {expected_size} members, but this team has {}", team.members.len())))
                                }
                                //TODO get each team member's Mido's House account for displaying in step 2
                                Some(team)
                            } else {
                                form.context.push_error(
                                    form::Error::validation(
                                        "This racetime.gg team does not exist or you're not in it.",
                                    )
                                    .with_name("racetime_team"),
                                );
                                None
                            }
                        }
                        Some(None) => {
                            form.context.push_error(form::Error::validation("Your racetime.gg profile is not public. Please connect a Twitch or Patreon account to your racetime.gg account or participate in a recorded race."));
                            None
                        }
                        None => {
                            form.context.push_error(form::Error::validation("A racetime.gg account is required to enter this event. Go to your profile and select 'Connect a racetime.gg account'.")); //TODO direct link?
                            None
                        }
                    }
                } else {
                    form.context.push_error(
                        form::Error::validation("This field is required.")
                            .with_name("racetime_team"),
                    );
                    None
                };
                let (team_slug, team_name, users, roles, startgg_ids) = if value.step2 {
                    if let Some(ref racetime_team) = racetime_team {
                        let mut all_accounts_exist = true;
                        let mut users = Vec::default();
                        let mut roles = if team_config.has_distinct_roles() {
                            Vec::default()
                        } else {
                            team_config.roles().iter().map(|&(role, _)| role).collect()
                        };
                        let mut startgg_ids = Vec::default();
                        for member in &racetime_team.members {
                            if let Some(user) =
                                User::from_racetime(&mut *transaction, &member.id).await?
                            {
                                if let Some(ref discord) = user.discord {
                                    if let Some(discord_guild) = data.discord_guild {
                                        if discord_guild
                                            .member(&*discord_ctx.read().await, discord.id)
                                            .await
                                            .is_err()
                                        {
                                            //TODO only check if Requirement::DiscordGuild is present
                                            form.context.push_error(form::Error::validation("This user has not joined the tournament's Discord server.").with_name(format!("roles[{}]", member.id)));
                                        }
                                    }
                                } else {
                                    //TODO only check if Requirement::Discord is present
                                    form.context.push_error(form::Error::validation("This Hyrule Town Hall account is not associated with a Discord account.").with_name(format!("roles[{}]", member.id)));
                                }
                                if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams, team_members WHERE
                                    id = team
                                    AND series = $1
                                    AND event = $2
                                    AND member = $3
                                    AND NOT resigned
                                    AND NOT EXISTS (SELECT 1 FROM team_members WHERE team = id AND status = 'unconfirmed')
                                ) AS "exists!""#, series as _, event, user.id as _).fetch_one(&mut *transaction).await? {
                                    form.context.push_error(form::Error::validation("This user is already signed up for this tournament."));
                                }
                                users.push(user);
                            } else {
                                form.context.push_error(form::Error::validation("This racetime.gg account is not associated with a Hyrule Town Hall account.").with_name(format!("roles[{}]", member.id)));
                                all_accounts_exist = false;
                            }
                            if team_config.has_distinct_roles() {
                                if let Some(&role) = value.roles.get(&member.id) {
                                    roles.push(role);
                                } else {
                                    form.context.push_error(
                                        form::Error::validation("This field is required.")
                                            .with_name(format!("roles[{}]", member.id)),
                                    );
                                }
                            }
                            if let Some(id) = value.startgg_id.get(&member.id) {
                                if id.is_empty() {
                                    startgg_ids.push(None);
                                } else if !regex_is_match!("^[0-9a-f]{8}$", id) {
                                    form.context.push_error(form::Error::validation("User IDs on start.gg are exactly 8 characters in length and consist only of digits and the letters a–f. You can find a start.gg user's ID on their profile next to their name.").with_name(format!("startgg_id[{}]", member.id)));
                                } else {
                                    startgg_ids.push(Some(id.clone()));
                                }
                            } else {
                                startgg_ids.push(None);
                            }
                        }
                        if all_accounts_exist {
                            match &*users {
                                [u1, u2] => if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams WHERE
                                    series = $1
                                    AND event = $2
                                    AND NOT resigned
                                    AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $3)
                                    AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $4)
                                ) AS "exists!""#, series as _, event, u1.id as _, u2.id as _).fetch_one(&mut *transaction).await? {
                                    form.context.push_error(form::Error::validation("A team with these members is already proposed for this tournament. Check your notifications to accept the invite, or ask your teammate to do so.")); //TODO linkify notifications? More specific message based on whether viewer has confirmed?
                                },
                                [u1, u2, u3] => if sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM teams WHERE
                                    series = $1
                                    AND event = $2
                                    AND NOT resigned
                                    AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $3)
                                    AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $4)
                                    AND EXISTS (SELECT 1 FROM team_members WHERE team = id AND member = $5)
                                ) AS "exists!""#, series as _, event, u1.id as _, u2.id as _, u3.id as _).fetch_one(&mut *transaction).await? {
                                    form.context.push_error(form::Error::validation("A team with these members is already proposed for this tournament. Check your notifications to accept the invite, and/or ask your teammates to do so.")); //TODO linkify notifications? More specific message based on whether viewer has confirmed?
                                },
                                _ => unimplemented!("exact proposed team check for {} members", users.len()),
                            }
                        }
                        for (required_role, label) in team_config.roles() {
                            let mut found = false;
                            for (member_id, role) in &value.roles {
                                if role == required_role {
                                    if found {
                                        form.context.push_error(
                                            form::Error::validation(
                                                "Each team member must have a different role.",
                                            )
                                            .with_name(format!("roles[{member_id}]")),
                                        );
                                    } else {
                                        found = true;
                                    }
                                }
                            }
                            if !found {
                                form.context.push_error(form::Error::validation(format!(
                                    "No team member is assigned as {label}."
                                )));
                            }
                        }
                        match team_config {
                            TeamConfig::CoOp => {
                                if value.text_field.is_empty() {
                                    form.context.push_error(
                                        form::Error::validation("This field is required.")
                                            .with_name("text_field"),
                                    );
                                }
                                if value.text_field2.is_empty() {
                                    form.context.push_error(
                                        form::Error::validation("This field is required.")
                                            .with_name("text_field2"),
                                    );
                                }
                            }
                            TeamConfig::Multiworld => {
                                if value.mw_impl.is_none() {
                                    form.context.push_error(
                                        form::Error::validation("This field is required.")
                                            .with_name("mw_impl"),
                                    );
                                }
                            }
                            _ => {}
                        }
                        (
                            racetime_team.slug.clone(),
                            racetime_team.name.clone(),
                            users,
                            roles,
                            startgg_ids,
                        )
                    } else {
                        Default::default()
                    }
                } else {
                    Default::default()
                };
                if form.context.errors().next().is_none() {
                    return Ok(if value.step2 {
                        let id = Id::<Teams>::new(&mut transaction).await?;
                        // Merge old-style boolean choices into custom_choices
                        let mut custom_choices = value.custom_choices.clone();
                        if value.all_dungeons_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("all_dungeons"))
                                .or_insert(format!("yes"));
                        }
                        if value.flute_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("flute"))
                                .or_insert(format!("yes"));
                        }
                        if value.hard_settings_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("hard_settings"))
                                .or_insert(format!("yes"));
                        }
                        if value.hover_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("hovering"))
                                .or_insert(format!("yes"));
                        }
                        if value.inverted_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("inverted"))
                                .or_insert(format!("yes"));
                        }
                        if value.keydrop_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("keydrop"))
                                .or_insert(format!("yes"));
                        }
                        if value.lite_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("lite"))
                                .or_insert(format!("yes"));
                        }
                        if value.mirror_scroll_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("mirror_scroll"))
                                .or_insert(format!("yes"));
                        }
                        if value.mq_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("mq"))
                                .or_insert(format!("yes"));
                        }
                        if value.no_delay_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("no_delay"))
                                .or_insert(format!("yes"));
                        }
                        if value.pb_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("pseudoboots"))
                                .or_insert(format!("yes"));
                        }
                        if value.zw_ok == Some(BoolRadio::Yes) {
                            custom_choices
                                .entry(format!("zw"))
                                .or_insert(format!("yes"));
                        }
                        sqlx::query!(
                            "INSERT INTO teams (id, series, event, name, racetime_slug, restream_consent, text_field, text_field2, yes_no, mw_impl, custom_choices) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                            id as _,
                            series as _,
                            event,
                            (!team_name.is_empty()).then(|| team_name),
                            team_slug,
                            value.restream_consent || value.restream_consent_radio == Some(BoolRadio::Yes),
                            value.text_field,
                            value.text_field2,
                            value.yes_no == Some(BoolRadio::Yes),
                            value.mw_impl as _,
                        sqlx::types::Json(&custom_choices) as _,
                        ).execute(&mut *transaction).await?;
                        for ((user, role), startgg_id) in
                            users.into_iter().zip_eq(roles).zip_eq(startgg_ids)
                        {
                            sqlx::query!(
                                "INSERT INTO team_members (team, member, status, role, startgg_id) VALUES ($1, $2, $3, $4, $5)",
                                id as _, user.id as _, if user == me { SignupStatus::Created } else { SignupStatus::Unconfirmed } as _, role as _, startgg_id,
                            ).execute(&mut *transaction).await?;
                        }
                        transaction.commit().await?;
                        RedirectOrContent::Redirect(Redirect::to(uri!(super::status(
                            series, event
                        ))))
                    } else {
                        RedirectOrContent::Content(
                            enter_form_step2(
                                transaction,
                                Some(me),
                                uri,
                                http_client,
                                csrf.as_ref(),
                                data,
                                mw::EnterFormStep2Defaults::Values {
                                    racetime_team: racetime_team.expect("validated"),
                                },
                            )
                            .await?,
                        )
                    });
                }
            }
        }
        if value.step2 {
            return Ok(RedirectOrContent::Content(
                enter_form_step2(
                    transaction,
                    Some(me),
                    uri,
                    http_client,
                    csrf.as_ref(),
                    data,
                    mw::EnterFormStep2Defaults::Context(form.context),
                )
                .await?,
            ));
        }
    }
    Ok(RedirectOrContent::Content(
        enter_form(
            transaction,
            http_client,
            discord_ctx,
            Some(me),
            uri,
            csrf.as_ref(),
            data,
            pic::EnterFormDefaults::Context(form.context),
            config,
        )
        .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signup_window_honors_opening_and_closing_times() {
        let flow: Flow = serde_json::from_str(
            r#"{
                "opens": "2027-01-01T00:00:00Z",
                "closes": "2027-02-01T00:00:00Z",
                "requirements": []
            }"#,
        )
        .expect("signup window should deserialize");

        assert_eq!(
            flow.signup_window("2026-12-31T23:59:59Z".parse().unwrap()),
            SignupWindow::NotOpen
        );
        assert_eq!(
            flow.signup_window("2027-01-01T00:00:00Z".parse().unwrap()),
            SignupWindow::Open
        );
        assert_eq!(
            flow.signup_window("2027-02-01T00:00:00Z".parse().unwrap()),
            SignupWindow::Closed
        );
    }

    #[test]
    fn signup_window_rejects_opening_at_or_after_closing() {
        for opens in ["2027-02-01T00:00:00Z", "2027-03-01T00:00:00Z"] {
            let json = format!(
                r#"{{"opens":"{opens}","closes":"2027-02-01T00:00:00Z","requirements":[]}}"#
            );
            assert!(serde_json::from_str::<Flow>(&json).is_err());
        }
    }

    #[test]
    fn legacy_enter_flow_without_sections_still_deserializes() {
        let flow: Flow = serde_json::from_str(
            r#"{
            "requirements": [
                {"type": "raceTime"},
                {"type": "booleanChoice", "key": "hard_mode", "label": "Hard Mode"}
            ]
        }"#,
        )
        .expect("legacy enter flow should deserialize");

        assert!(flow.sections.is_empty());
        assert_eq!(flow.iter_requirements().count(), 2);
        assert_eq!(flow.display_items(|_| true).len(), 2);
    }

    #[test]
    fn sectioned_flow_orders_and_filters_requirements() {
        let flow: Flow = serde_json::from_str(r#"{
            "sections": [
                {"id": "open", "label": "Open"},
                {"id": "open-specific", "label": "Mode Specific", "parent": "open"},
                {"id": "unused", "label": "Unused"}
            ],
            "requirements": [
                {"type": "raceTime"},
                {"type": "booleanChoice", "key": "general", "label": "General", "section": "open"},
                {"type": "radioChoice", "key": "specific", "label": "Specific", "section": "open-specific"},
                {"type": "rules", "document": null, "section": "unused"}
            ]
        }"#).expect("sectioned enter flow should deserialize");

        let items = flow.display_items(|requirement| {
            matches!(
                requirement,
                Requirement::BooleanChoice { .. } | Requirement::RadioChoice { .. }
            )
        });
        let labels = items
            .into_iter()
            .map(|item| match item {
                FlowDisplayItem::Section { section, depth } => {
                    format!("section:{depth}:{}", section.id)
                }
                FlowDisplayItem::Requirement(
                    Requirement::BooleanChoice { key, .. } | Requirement::RadioChoice { key, .. },
                ) => format!("requirement:{key}"),
                FlowDisplayItem::Requirement(_) => {
                    unreachable!("display filter only includes choices")
                }
            })
            .collect_vec();

        assert_eq!(
            labels,
            [
                "section:0:open",
                "requirement:general",
                "section:1:open-specific",
                "requirement:specific",
            ]
        );
    }

    #[test]
    fn choice_help_precedes_the_section_containing_the_first_choice() {
        let flow: Flow = serde_json::from_str(
            r#"{
                "sections": [
                    {"id": "accounts", "label": "Accounts"},
                    {"id": "options", "label": "Options"}
                ],
                "requirements": [
                    {"type": "raceTime", "section": "accounts"},
                    {"type": "discord", "section": "options"},
                    {"type": "booleanChoice", "key": "hard_mode", "label": "Hard Mode", "section": "options"}
                ]
            }"#,
        )
        .expect("sectioned enter flow should deserialize");
        let items = flow.display_items(|_| true);

        assert_eq!(choice_help_insertion_index(&items), Some(2));
        assert!(matches!(
            items[2],
            FlowDisplayItem::Section {
                section: Section { id, .. },
                ..
            } if id == "options"
        ));
    }

    #[test]
    fn choice_help_keeps_its_inline_position_for_unsectioned_choices() {
        let flow: Flow = serde_json::from_str(
            r#"{
                "requirements": [
                    {"type": "raceTime"},
                    {"type": "booleanChoice", "key": "hard_mode", "label": "Hard Mode"}
                ]
            }"#,
        )
        .expect("legacy enter flow should deserialize");
        let items = flow.display_items(|_| true);

        assert_eq!(choice_help_insertion_index(&items), Some(1));
        assert!(matches!(
            items[1],
            FlowDisplayItem::Requirement(Requirement::BooleanChoice { .. })
        ));
    }

    #[test]
    fn choice_help_precedes_a_nested_choice_section() {
        let flow: Flow = serde_json::from_str(
            r#"{
                "sections": [
                    {"id": "entry", "label": "Entry"},
                    {"id": "options", "label": "Options", "parent": "entry"}
                ],
                "requirements": [
                    {"type": "raceTime", "section": "entry"},
                    {"type": "radioChoice", "key": "mode", "label": "Mode", "section": "options"}
                ]
            }"#,
        )
        .expect("nested enter flow should deserialize");
        let items = flow.display_items(|_| true);

        assert_eq!(choice_help_insertion_index(&items), Some(2));
        assert!(matches!(
            items[2],
            FlowDisplayItem::Section {
                section: Section { id, .. },
                depth: 1,
            } if id == "options"
        ));
    }

    #[test]
    fn choice_help_is_omitted_without_custom_choices() {
        let flow: Flow = serde_json::from_str(r#"{"requirements": [{"type": "raceTime"}]}"#)
            .expect("enter flow should deserialize");

        assert_eq!(
            choice_help_insertion_index(&flow.display_items(|_| true)),
            None
        );
    }

    #[test]
    fn invalid_section_references_are_rejected() {
        let error = serde_json::from_str::<Flow>(r#"{
            "requirements": [
                {"type": "booleanChoice", "key": "hard_mode", "label": "Hard Mode", "section": "missing"}
            ]
        }"#).expect_err("missing section reference should fail");

        assert!(error.to_string().contains("missing section"));
    }

    #[test]
    fn cyclic_section_hierarchy_is_rejected() {
        let error = serde_json::from_str::<Flow>(
            r#"{
            "sections": [
                {"id": "one", "label": "One", "parent": "two"},
                {"id": "two", "label": "Two", "parent": "one"}
            ],
            "requirements": []
        }"#,
        )
        .expect_err("cyclic section hierarchy should fail");

        assert!(error.to_string().contains("cycle"));
    }
}
