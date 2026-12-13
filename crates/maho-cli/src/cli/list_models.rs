use maho_core::model_registry::ModelRegistry;
pub fn format_token_count(count: u64) -> String {
    let count = count as f64;
    let (value, suffix) = if count >= 1_000_000.0 {
        (count / 1_000_000.0, "M")
    } else if count >= 1_000.0 {
        (count / 1_000.0, "K")
    } else {
        return count.to_string();
    };
    if value.fract() == 0.0 {
        return format!("{value}{suffix}");
    }
    // JS `toFixed(1)` rounds an exact decimal tie up where Rust's formatter rounds it to even; at
    // one decimal an exact binary tie only occurs on quarters (x.25, x.75).
    if (value * 4.0).fract() == 0.0 && (value * 10.0).fract() == 0.5 {
        return format!("{:.1}{suffix}", (value * 10.0).ceil() / 10.0);
    }
    format!("{value:.1}{suffix}")
}

/// senpi `listModels`: the table the engine's shared listing core renders (senpi#7891). The registry is
/// the listing's source because its available set is what each row now also answers; the printed columns
/// are unchanged.
pub fn list_models(registry: &ModelRegistry, search: Option<&str>) -> String {
    // senpi `listModels`: an empty catalog answers the no-models guidance before any search applies.
    if registry.get_all().is_empty() {
        return maho_core::auth_guidance::format_no_models_available_message();
    }
    let listing = maho_core::model_listing::list_models_of(
        registry.get_all(),
        &registry.get_available(),
        &maho_core::model_listing::ModelsListInput {
            pattern: search.map(str::to_owned),
            available_only: false,
        },
    );
    if listing.models.is_empty() {
        return format!("No models matching \"{}\"", search.unwrap_or_default());
    }
    // The table keeps the CLI's own collation order (senpi `listModels` sorts with the collator, not
    // bytes): a mixed-case id such as `GPT-5` sorts beside `gpt-5`, as a reader expects.
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default())
        .expect("compiled collation data is available");
    let mut models = listing.models;
    models.sort_by(|left, right| {
        collator
            .compare(&left.provider, &right.provider)
            .then_with(|| collator.compare(&left.id, &right.id))
    });
    let mut rows = vec![[
        "provider".to_owned(),
        "model".to_owned(),
        "context".to_owned(),
        "max-out".to_owned(),
        "thinking".to_owned(),
        "images".to_owned(),
    ]];
    for model in models {
        rows.push([
            model.provider,
            model.id,
            format_token_count(model.context_window),
            format_token_count(model.max_tokens),
            if model.reasoning { "yes" } else { "no" }.to_owned(),
            if model.images { "yes" } else { "no" }.to_owned(),
        ]);
    }
    let widths: [usize; 6] = std::array::from_fn(|i| {
        rows.iter()
            .map(|row| row[i].encode_utf16().count())
            .max()
            .unwrap_or(0)
    });
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .map(|(i, cell)| {
                    let padding = widths[i].saturating_sub(cell.encode_utf16().count());
                    format!("{cell}{}", " ".repeat(padding))
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
