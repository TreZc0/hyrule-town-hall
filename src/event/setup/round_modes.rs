use crate::prelude::*;

pub(super) fn editor(
    ctx: &Context<'_>,
    saved: Option<&HashMap<String, String>>,
) -> RawHtml<String> {
    let mut rows = ctx
        .field_values("round_name")
        .zip(ctx.field_values("round_preset"))
        .collect_vec();
    if rows.is_empty() {
        rows.extend(
            saved
                .into_iter()
                .flatten()
                .map(|(round, preset)| (round.as_str(), preset.as_str())),
        );
        rows.sort_unstable();
    }
    if rows.is_empty() {
        rows.push(("", ""));
    }
    html! {
        div(id = "round-modes") {
            h4 : "Fixed round modes";
            p(class = "help") : "For Boothisman seeds, set Draft Kind to None and enter the exact race round name and preset ID for each round. A race without a matching round cannot roll a seed. Clear all rows to enable drafting again.";
            div(id = "round-mode-rows") {
                @for (round, preset) in rows {
                    div(style = "display: flex; flex-wrap: wrap; align-items: center; gap: .6em; margin-bottom: .5em;") {
                        label {
                            : "Round ";
                            input(type = "text", name = "round_name", value = round, placeholder = "Round 1");
                        }
                        label {
                            : "Preset ID ";
                            input(type = "text", name = "round_preset", value = preset, placeholder = "classic");
                        }
                        button(type = "button", hidden) : "Remove";
                    }
                }
            }
            button(type = "button", id = "add-round-mode", hidden) : "Add round";
        }
    }
}

pub(super) fn parse(
    rounds: &[String],
    presets: &[String],
    saved: Option<&HashMap<String, String>>,
    generator: Option<&str>,
    config: Option<&serde_json::Value>,
    draft: Option<&str>,
) -> Result<Option<HashMap<String, String>>, String> {
    if rounds.len() != presets.len() {
        return Err("Each round needs one preset ID.".into());
    }
    // Older forms omit both fields. The editor sends a blank row to clear the map.
    let mut modes = if rounds.is_empty() {
        saved.cloned().unwrap_or_default()
    } else {
        HashMap::new()
    };
    for (round, preset) in rounds.iter().zip(presets) {
        let (round, preset) = (round.trim(), preset.trim());
        if round.is_empty() && preset.is_empty() {
            continue;
        }
        if round.is_empty() || preset.is_empty() {
            return Err("Enter both a round name and a preset ID or remove the row.".into());
        }
        if !preset
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(format!(
                "Use only letters, numbers, underscores or hyphens for the preset ID in {round}."
            ));
        }
        if modes.insert(round.to_owned(), preset.to_owned()).is_some() {
            return Err(format!("Round “{round}” appears more than once."));
        }
    }
    if modes.is_empty() {
        return Ok(None);
    }
    if draft.is_some() {
        return Err("Set Draft Kind to None or remove all fixed round modes.".into());
    }
    if !matches!(generator, Some("alttpr_dr" | "alttpr_dr_latest"))
        || config
            .and_then(|c| c.get("source"))
            .is_some_and(|s| s != "boothisman")
    {
        return Err("Fixed round modes require Door Rando with the Boothisman source.".into());
    }
    Ok(Some(modes))
}

#[cfg(test)]
mod tests {
    use super::super::SetupForm;
    use super::*;

    #[test]
    fn submitted_rows_replace_saved_rounds_and_survive_redisplay() {
        let form = Form::<Contextual<'_, SetupForm>>::parse(concat!(
            "display_name=Test&team_config=solo&language=en&default_game_count=1&open_stream_delay=0&invitational_stream_delay=0&qualifier_mode=none",
            "&round_name=Round 1&round_preset=classic&round_name=&round_preset=&round_name=Round 2&round_preset= open "
        )).unwrap();
        let value = form.value.as_ref().unwrap();
        let saved = HashMap::from([("Old".into(), "old".into())]);
        let modes = parse(
            &value.round_name,
            &value.round_preset,
            Some(&saved),
            Some("alttpr_dr_latest"),
            Some(&json!({"source":"boothisman"})),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(modes.len(), 2);
        assert_eq!(modes["Round 1"], "classic");
        assert_eq!(modes["Round 2"], "open");
        let html = editor(&form.context, Some(&saved)).0;
        assert!(html.contains("Round 2") && !html.contains("Old"));
        assert_eq!(html.matches("name=\"round_name\"").count(), 3);
    }

    #[test]
    fn clearing_all_rows_restores_drafting() {
        let saved = HashMap::from([("Round 1".into(), "classic".into())]);
        assert_eq!(
            parse(&[], &[], Some(&saved), Some("alttpr_dr"), None, None).unwrap(),
            Some(saved.clone())
        );
        assert_eq!(
            parse(
                &["".into()],
                &["".into()],
                Some(&saved),
                Some("alttpr_dr"),
                None,
                Some("ban_pick")
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn rejects_incomplete_duplicate_or_incompatible_rows() {
        let names = ["Round 1".into(), " Round 1 ".into()];
        let presets = ["open".into(), "classic".into()];
        for (r, p) in [
            (&names[..], &presets[..]),
            (&names[..1], &presets[..]),
            (&names[..1], &["".into()][..]),
            (&names[..1], &["open.php?boss=1".into()][..]),
        ] {
            assert!(parse(r, p, None, Some("alttpr_dr"), None, None).is_err());
        }
        let check = |config, draft| {
            parse(
                &names[..1],
                &presets[..1],
                None,
                Some("alttpr_dr"),
                config,
                draft,
            )
        };
        assert!(check(None, Some("ban_pick")).is_err());
        assert!(check(Some(&json!({"source":"mutual_choices"})), None).is_err());
    }
}
