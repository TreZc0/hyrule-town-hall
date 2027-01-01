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

// Only expose the editable parts of a seed. In particular, web credentials
// and local spoiler log paths must never be included in the form.
#[derive(Default)]
struct SeedInputs {
    reference: String,
    hash: String,
    icons: Vec<String>,
}

impl SeedInputs {
    fn saved(seed: &seed::Data) -> Self {
        let mut values = Self::default();
        values.reference = match seed.files() {
            Some(Files::MmrWeb { id, hash, .. } | Files::OotrWeb { id, hash }) => {
                values.icons = hash;
                id
            }
            Some(Files::TwwrWeb { id, hash, .. }) => {
                values.hash = hash;
                id
            }
            Some(Files::TwwrPermalink {
                permalink,
                seed_hash,
            }) => {
                values.hash = seed_hash;
                permalink
            }
            Some(Files::AlttprDoorRando { uuid, .. } | Files::TriforceBlitz { uuid, .. }) => {
                uuid.to_string()
            }
            Some(Files::AvianartSeed { hash, seed_hash }) => {
                values.icons = seed
                    .file_hash
                    .clone()
                    .or(seed_hash)
                    .map(Vec::from)
                    .unwrap_or_default();
                hash
            }
            Some(Files::OotrLegacy { id, .. }) => id.to_string(),
            Some(Files::MidosHouse { file_stem, .. }) => file_stem.into_owned(),
            Some(Files::TfbSotd { ordinal, .. }) => {
                format!("https://www.triforceblitz.com/seed/daily/{ordinal}")
            }
            None => String::new(),
        };
        if values.icons.is_empty()
            && let Some(icons) = &seed.file_hash
        {
            values.icons = icons.to_vec();
        }
        values
    }

    async fn for_form(
        seed: &seed::Data,
        visible: bool,
        ctx: Option<&Context<'_>>,
    ) -> Result<Self, seed::ExtraDataError> {
        if let Some(ctx) = ctx {
            return Ok(SeedInputs {
                reference: ctx
                    .field_value("seed_reference")
                    .unwrap_or_default()
                    .to_owned(),
                hash: ctx.field_value("seed_hash").unwrap_or_default().to_owned(),
                icons: ctx.field_values("seed_icons").map(str::to_owned).collect(),
            });
        }
        if !visible {
            return Ok(Self::default());
        }
        let mut saved = SeedInputs::saved(seed);
        if saved.icons.is_empty()
            && matches!(
                seed.files(),
                Some(Files::OotrLegacy { .. } | Files::MidosHouse { .. })
            )
        {
            saved.icons = seed
                .extra(Utc::now())
                .await?
                .file_hash
                .map(Vec::from)
                .unwrap_or_default();
        }
        Ok(saved)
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
    let visible = race.show_seed(transaction).await?;
    let icon_count = match race.seed.files() {
        Some(Files::MmrWeb { hash, .. }) if visible => hash.len(),
        _ => 5,
    };
    let values = SeedInputs::for_form(&race.seed, visible, ctx).await?;
    Ok(html! {
        fieldset(class = "race-seed-fields") {
            legend : "Seed and hash";
            @if visible {
                : seed::table_cell(Utc::now(), &race.seed, seed::TableLinks::SeedOnly, None, transaction, game_id, None).await?;
            }
            : form_field("seed_reference", errors, html! {
                label(for = "seed_reference") : kind.label();
                input(type = "text", name = "seed_reference", id = "seed_reference", value = &values.reference);
            });
            @if matches!(kind, Kind::Twwr | Kind::TwwrWeb) {
                label(for = "seed_hash") : "Seed hash";
                input(type = "text", id = "seed_hash", name = "seed_hash", value = &values.hash);
            } else {
                @let icons = HashIconData::all_for_game(transaction, game_id).await?;
                div(class = "race-hash-inputs") {
                    @for index in 0..icon_count {
                        label {
                            : format!("Icon {}", index + 1);
                            input(type = "text", list = "race-hash-icons", name = "seed_icons", value? = values.icons.get(index));
                        }
                    }
                }
                datalist(id = "race-hash-icons") {
                    @for icon in icons {
                        option(value = icon.name);
                    }
                }
            }
            small(class = "help") : "If you replace the seed, update the hash to match.";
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
    let saved = SeedInputs::saved(seed);
    // Compare with the original before parsing a replacement. Local files and
    // legacy IDs can be displayed without converting them to website seeds.
    let replacement = if reference.is_empty() || reference == saved.reference {
        None
    } else {
        Some(kind.reference(reference)?).filter(|id| *id != saved.reference)
    };
    let blank_icons = form.seed_icons.iter().all(|icon| icon.trim().is_empty());
    if replacement.is_none()
        && (text.is_empty() || text == saved.hash)
        && (blank_icons || form.seed_icons == saved.icons)
    {
        return Ok(());
    }
    let icons = if blank_icons {
        None
    } else {
        // MMR accepts hashes of different lengths. Keep the existing size.
        let count = form.seed_icons.len();
        if (count != 5 && !(kind == Kind::Mmr && count == saved.icons.len()))
            || form.seed_icons.iter().any(|icon| icon.trim().is_empty())
        {
            return Err("Choose all hash icons or leave them all blank.");
        }
        Some(
            form.seed_icons
                .iter()
                .map(|icon| icon.trim().to_owned())
                .collect_vec(),
        )
    };
    let text_hash = matches!(kind, Kind::Twwr | Kind::TwwrWeb);
    if (text_hash && icons.is_some()) || (!text_hash && !text.is_empty()) {
        return Err("The hash format does not match this generator.");
    }
    if let Some(id) = replacement {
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
        seed.seed_data = Some(data);
        seed.file_hash = None;
        seed.password = None;
    }
    if let Some(icons) = icons {
        if let Some(data) = &mut seed.seed_data {
            match data["type"].as_str() {
                Some("mmr" | "ootr_web") => data["hash"] = json!(icons),
                Some("alttpr_avianart") => data["seed_hash"] = json!(icons),
                _ => {}
            }
        }
        seed.file_hash = icons.try_into().ok();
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

    #[tokio::test]
    async fn prefill_respects_visibility_and_submitted_values() {
        let id = Uuid::new_v4();
        let data = json!({"type":"alttpr_dr", "uuid":id, "hash1":"Bow", "hash2":"Map",
            "hash3":"Hookshot", "hash4":"Key", "hash5":"Bomb"});
        let mut seed = seed::Data::from_seed_data_only(Some(data.clone()), None, false);
        let hidden = SeedInputs::for_form(&seed, false, None).await.unwrap();
        assert!(hidden.reference.is_empty() && hidden.icons.is_empty());
        let saved = SeedInputs::for_form(&seed, true, None).await.unwrap();
        assert_eq!(saved.reference, id.to_string());
        assert_eq!(saved.icons, ["Bow", "Map", "Hookshot", "Key", "Bomb"]);
        let unchanged =
            Form::<EditRaceForm>::parse(&format!("seed_reference={id}&{ICONS}")).unwrap();
        update(Kind::Door, &mut seed, &unchanged).unwrap();
        assert_eq!(seed.to_seed_data(), Some(data));

        let posted = Form::<Contextual<'_, EditRaceForm>>::parse(
            "seed_reference=&seed_icons=Map&seed_icons=&seed_icons=Key",
        )
        .unwrap();
        let retry = SeedInputs::for_form(&seed, true, Some(&posted.context))
            .await
            .unwrap();
        assert!(retry.reference.is_empty());
        assert_eq!(retry.icons, ["Map", "", "Key"]);
    }

    #[test]
    fn prefilled_legacy_id_does_not_convert_a_local_seed_on_save() {
        let data = json!({"type":"ootr_legacy","id":123,"gen_time":"2024-01-01T00:00:00Z","file_stem":"original"});
        let mut seed = seed::Data::from_seed_data_only(Some(data.clone()), None, false);
        assert_eq!(SeedInputs::saved(&seed).reference, "123");
        let form = Form::<EditRaceForm>::parse("seed_reference=123").unwrap();
        update(Kind::Ootr, &mut seed, &form).unwrap();
        assert_eq!(seed.to_seed_data(), Some(data));
    }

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
        let saved = SeedInputs::saved(&seed);
        assert_eq!(saved.reference, "123");
        assert_eq!(saved.icons, ["A"]);
        let change_hash =
            Form::<EditRaceForm>::parse(&format!("seed_reference=123&{ICONS}")).unwrap();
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
        let values = SeedInputs::saved(&seed);
        assert_eq!(values.reference, "Settings+Code");
        assert_eq!(values.hash, "Blue");
        assert!(seed.file_hash.is_none());
    }
}
