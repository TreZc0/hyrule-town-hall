//! Manual corrections in the race editor use the same seed formats as generated races.
use super::{EditRaceForm, HashIconData};
use crate::{prelude::*, racetime_bot::seed_gen_type::SeedGenType, seed::Files, zsr_web};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ootr,
    Mmr,
    TwwrWeb,
    Twwr,
    Door,
    Owr,
    Avianart,
    Blitz,
}

impl Kind {
    fn for_race(event: &event::Data<'_>, seed: &seed::Data) -> Self {
        match seed.files() {
            Some(Files::MmrWeb { .. }) => Self::Mmr,
            Some(Files::TwwrWeb { .. }) => Self::TwwrWeb,
            Some(Files::TwwrPermalink { .. }) => Self::Twwr,
            Some(Files::AvianartSeed { .. }) => Self::Avianart,
            Some(Files::AlttprDoorRando { is_owr, .. }) => {
                if is_owr {
                    Self::Owr
                } else {
                    Self::Door
                }
            }
            Some(Files::TriforceBlitz { .. } | Files::TfbSotd { .. }) => Self::Blitz,
            Some(Files::OotrWeb { .. } | Files::OotrLegacy { .. } | Files::MidosHouse { .. }) => {
                Self::Ootr
            }
            None => match &event.seed_gen_type {
                Some(SeedGenType::Mmr { .. }) => Self::Mmr,
                Some(SeedGenType::TwwrWeb { .. }) => Self::TwwrWeb,
                Some(SeedGenType::TWWR { .. }) => Self::Twwr,
                Some(SeedGenType::AlttprAvianart { .. }) => Self::Avianart,
                Some(SeedGenType::AlttprDoorRando { .. }) => Self::Door,
                Some(SeedGenType::Owr { .. }) => Self::Owr,
                Some(SeedGenType::OotrTriforceBlitz) => Self::Blitz,
                None if event.series == Series::TwwrMain => Self::Twwr,
                None if event.series == Series::MmrMain => Self::Mmr,
                None if event.series == Series::TriforceBlitz => Self::Blitz,
                None if event.series == Series::AlttprDe => Self::Avianart,
                _ => Self::Ootr,
            },
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ootr => "OoTR seed URL or ID",
            Self::Mmr => "MMR seed URL or ID",
            Self::TwwrWeb => "TWWR seed URL or ID",
            Self::Twwr => "TWWR permalink",
            Self::Door => "Door Rando seed UUID",
            Self::Owr => "OWR seed UUID",
            Self::Avianart => "Avianart seed URL or ID",
            Self::Blitz => "Triforce Blitz seed URL or UUID",
        }
    }

    fn reference(self, input: &str) -> Result<String, &'static str> {
        if self == Self::Twwr {
            return Ok(input.to_owned());
        }
        let invalid = "Enter a valid seed URL or identifier for this generator.";
        let id = if let Ok(url) = Url::parse(input) {
            if url.scheme() != "https" {
                return Err(invalid);
            }
            match (self, url.host_str(), url.path()) {
                (Self::Ootr, Some("ootrandomizer.com"), "/seed/get")
                | (Self::Mmr, Some("mmrandomizer.com"), "/seed/get")
                | (Self::TwwrWeb, Some("twwrandomizer.com"), "/seed/get") => url
                    .query_pairs()
                    .find(|(key, _)| key == "id")
                    .ok_or(invalid)?
                    .1
                    .into_owned(),
                (Self::Avianart, Some("avianart.games"), path) => {
                    path.strip_prefix("/perm/").ok_or(invalid)?.into()
                }
                (Self::Blitz, Some("www.triforceblitz.com" | "triforceblitz.com"), path) => {
                    path.strip_prefix("/seed/").ok_or(invalid)?.into()
                }
                _ => return Err(invalid),
            }
        } else {
            input.to_owned()
        };
        if matches!(self, Self::Door | Self::Owr | Self::Blitz) {
            return id
                .parse::<Uuid>()
                .map(|id| id.to_string())
                .map_err(|_| "Enter a valid seed UUID.");
        }
        zsr_web::is_valid_seed_id(&id).then_some(id).ok_or(invalid)
    }
}

pub(super) async fn fields(
    transaction: &mut Transaction<'_, Postgres>,
    event: &event::Data<'_>,
    race: &Race,
    ctx: Option<&Context<'_>>,
    errors: &mut Vec<&form::Error<'_>>,
) -> Result<RawHtml<String>, event::Error> {
    let kind = Kind::for_race(event, &race.seed);
    let game_id = event.game(transaction).await?.map_or(1, |game| game.id);
    let submitted = ctx
        .into_iter()
        .flat_map(|ctx| ctx.field_values("seed_icons"))
        .collect_vec();
    Ok(html! {
        fieldset(class = "race-seed-fields") {
            legend : "Seed and hash";
            @if race.show_seed(transaction).await? {
                : seed::table_cell(Utc::now(), &race.seed, seed::TableLinks::SeedOnly, None, transaction, game_id, None).await?;
            }
            p(class = "help") : "Leave both fields blank to keep the current seed and hash. To correct only the hash, leave the seed blank.";
            : form_field("seed_reference", errors, html! {
                label(for = "seed_reference") : kind.label();
                input(type = "text", name = "seed_reference", id = "seed_reference", value? = ctx.and_then(|ctx| ctx.field_value("seed_reference")));
            });
            @if matches!(kind, Kind::Twwr | Kind::TwwrWeb) {
                label(for = "seed_hash") : "Seed hash";
                input(type = "text", id = "seed_hash", name = "seed_hash", value? = ctx.and_then(|ctx| ctx.field_value("seed_hash")));
            } else {
                p(class = "help") : "Choose all five icons in order or leave all five blank.";
                @let icons = HashIconData::all_for_game(transaction, game_id).await?;
                div(class = "race-hash-inputs") {
                    @for index in 0..5 {
                        label {
                            : format!("Icon {}", index + 1);
                            input(type = "text", list = "race-hash-icons", name = "seed_icons", value? = submitted.get(index).copied());
                        }
                    }
                }
                datalist(id = "race-hash-icons") {
                    @for icon in icons {
                        option(value = icon.name);
                    }
                }
            }
        }
    })
}

pub(super) fn apply(
    event: &event::Data<'_>,
    seed: &mut seed::Data,
    form: &EditRaceForm,
) -> Result<(), &'static str> {
    update(Kind::for_race(event, seed), seed, form)
}

fn update(kind: Kind, seed: &mut seed::Data, form: &EditRaceForm) -> Result<(), &'static str> {
    let reference = form.seed_reference.as_deref().unwrap_or_default().trim();
    let text = form.seed_hash.as_deref().unwrap_or_default().trim();
    let icons: Option<[String; 5]> = if form.seed_icons.iter().all(|s| s.trim().is_empty()) {
        None
    } else {
        if form.seed_icons.len() != 5 || form.seed_icons.iter().any(|s| s.trim().is_empty()) {
            return Err("Choose all five hash icons or leave all five blank.");
        }
        Some(std::array::from_fn(|i| {
            form.seed_icons[i].trim().to_owned()
        }))
    };
    if reference.is_empty() && text.is_empty() && icons.is_none() {
        return Ok(());
    }
    let text_hash = matches!(kind, Kind::Twwr | Kind::TwwrWeb);
    if (text_hash && icons.is_some()) || (!text_hash && !text.is_empty()) {
        return Err("The hash format does not match this generator.");
    }
    if !reference.is_empty() {
        let id = kind.reference(reference)?;
        let data = match kind {
            Kind::Ootr | Kind::Mmr => {
                let hash = icons
                    .as_ref()
                    .ok_or("Enter all five hash icons with this web seed.")?;
                json!({"type": if kind == Kind::Mmr { "mmr" } else { "ootr_web" }, "id": id, "hash": hash})
            }
            Kind::TwwrWeb | Kind::Twwr if text.is_empty() => {
                return Err("Enter the seed hash with this seed.");
            }
            Kind::TwwrWeb => json!({"type":"twwr_web", "id":id, "hash":text}),
            Kind::Twwr => json!({"type":"twwr", "permalink":id, "seed_hash":text}),
            Kind::Avianart => json!({"type":"alttpr_avianart", "hash":id}),
            Kind::Door | Kind::Owr => {
                json!({"type":if kind == Kind::Owr { "alttpr_owr" } else { "alttpr_dr" }, "uuid":id})
            }
            Kind::Blitz => json!({"type":"ootr_tfb", "uuid":id}),
        };
        // Keep metadata (including unlocking credentials) only for the same seed.
        let key = match kind {
            Kind::Avianart => "hash",
            Kind::Twwr => "permalink",
            Kind::Door | Kind::Owr | Kind::Blitz => "uuid",
            Kind::Mmr | Kind::Ootr | Kind::TwwrWeb => "id",
        };
        let same_seed = seed
            .seed_data
            .as_ref()
            .is_some_and(|old| old["type"] == data["type"] && old[key] == data[key]);
        if !same_seed {
            seed.seed_data = Some(data);
            seed.file_hash = None;
            seed.password = None;
        }
    }
    if let Some(icons) = icons {
        if let Some(data) = &mut seed.seed_data {
            match data["type"].as_str() {
                Some("mmr" | "ootr_web") => data["hash"] = json!(icons),
                Some("alttpr_avianart") => data["seed_hash"] = json!(icons),
                _ => {}
            }
        }
        seed.file_hash = Some(icons);
    } else if !text.is_empty() {
        let data = seed
            .seed_data
            .as_mut()
            .ok_or("Enter the seed with its hash.")?;
        data[if kind == Kind::Twwr {
            "seed_hash"
        } else {
            "hash"
        }] = json!(text);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICONS: &str =
        "seed_icons=Bow&seed_icons=Map&seed_icons=Hookshot&seed_icons=Key&seed_icons=Bomb";

    #[test]
    fn seed_edits_keep_unrelated_fields_and_existing_credentials() {
        let data = json!({"type":"mmr","id":"123","hash":["A"],"seed_page_secret":"abc123def","locked":true});
        let mut seed = seed::Data::from_seed_data_only(Some(data.clone()), None, false);
        let empty = Form::<EditRaceForm>::parse(
            "seed_reference=&seed_icons=&seed_icons=&seed_icons=&seed_icons=&seed_icons=",
        )
        .unwrap();
        update(Kind::Mmr, &mut seed, &empty).unwrap();
        assert_eq!(seed.to_seed_data(), Some(data));
        let change_hash = Form::<EditRaceForm>::parse(ICONS).unwrap();
        update(Kind::Mmr, &mut seed, &change_hash).unwrap();
        let data = seed.to_seed_data().unwrap();
        assert_eq!(data["hash"][2], "Hookshot");
        assert_eq!(data["seed_page_secret"], "abc123def");
        assert_eq!(data["locked"], true);

        let change_seed = Form::<EditRaceForm>::parse(&format!(
            "seed_reference=https://mmrandomizer.com/seed/get?id=456&{ICONS}"
        ))
        .unwrap();
        update(Kind::Mmr, &mut seed, &change_seed).unwrap();
        assert!(
            matches!(seed.files(), Some(Files::MmrWeb {id,seed_page_secret:None,..}) if id == "456")
        );
    }

    #[test]
    fn invalid_or_partial_edits_do_not_replace_a_seed() {
        let mut seed = seed::Data::default();
        for input in [
            "seed_reference=abc&seed_icons=Key",
            "seed_reference=https://example.org/seed/get?id=2",
            "seed_reference=123",
        ] {
            let form = Form::<EditRaceForm>::parse(input).unwrap();
            assert!(update(Kind::Ootr, &mut seed, &form).is_err());
            assert!(seed.files().is_none());
        }
        assert!(Kind::Owr.reference("not-a-uuid").is_err());
        assert!(
            Kind::Ootr
                .reference("https://mmrandomizer.com/seed/get?id=1")
                .is_err()
        );
    }

    #[test]
    fn manual_hashes_round_trip_in_the_generator_format() {
        let mut seed = seed::Data::default();
        let id = Uuid::new_v4();
        let form = Form::<EditRaceForm>::parse(&format!("seed_reference={id}&{ICONS}")).unwrap();
        update(Kind::Owr, &mut seed, &form).unwrap();
        let stored = seed::Data::from_seed_data_only(seed.to_seed_data(), None, false);
        assert!(
            matches!(stored.files(), Some(Files::AlttprDoorRando {uuid, is_owr:true}) if uuid == id)
        );
        assert_eq!(stored.file_hash.unwrap()[1], "Map");
        let form = Form::<EditRaceForm>::parse_encoded(rocket::http::RawStr::new(
            "seed_reference=Settings%2BCode&seed_hash=Blue",
        ))
        .unwrap();
        update(Kind::Twwr, &mut seed, &form).unwrap();
        assert!(
            matches!(seed.files(), Some(Files::TwwrPermalink {permalink, seed_hash}) if permalink == "Settings+Code" && seed_hash == "Blue")
        );
        assert!(seed.file_hash.is_none());
    }
}
