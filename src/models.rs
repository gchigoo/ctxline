pub const MILLION_WINDOW: u64 = 1_000_000;
pub const FLASH_WINDOW: u64 = 128_000;
pub const UNKNOWN_WINDOW: u64 = 200_000;

pub fn context_window_for_model(model_name: Option<&str>) -> u64 {
    model_name
        .and_then(known_context_window_for_model)
        .unwrap_or(UNKNOWN_WINDOW)
}

pub fn context_window_for_model_candidates(
    model_id: Option<&str>,
    display_name: Option<&str>,
) -> u64 {
    model_id
        .and_then(known_context_window_for_model)
        .or_else(|| display_name.and_then(known_context_window_for_model))
        .unwrap_or(UNKNOWN_WINDOW)
}

fn known_context_window_for_model(name: &str) -> Option<u64> {
    if name.eq_ignore_ascii_case("deepseek-v4-pro[1m]")
        || name.eq_ignore_ascii_case("deepseek-v4-pro")
    {
        return Some(MILLION_WINDOW);
    }
    if name.eq_ignore_ascii_case("deepseek-v4-flash") {
        return Some(FLASH_WINDOW);
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("claude") && lower.contains("1m") {
        return Some(MILLION_WINDOW);
    }
    if lower.contains("gemini") {
        return Some(MILLION_WINDOW);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_mapping_matches_known_windows() {
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model(Some("deepseek-v4-pro[1m]"))
        );
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model(Some("deepseek-v4-pro"))
        );
        assert_eq!(
            FLASH_WINDOW,
            context_window_for_model(Some("deepseek-v4-flash"))
        );
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model(Some("claude-opus-4.1m"))
        );
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model(Some("Gemini 4 Argon (Medium)"))
        );
        assert_eq!(
            UNKNOWN_WINDOW,
            context_window_for_model(Some("random-unknown-model"))
        );
        assert_eq!(UNKNOWN_WINDOW, context_window_for_model(None));
    }

    #[test]
    fn model_candidates_prefer_id_then_display_name() {
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model_candidates(Some("deepseek-v4-pro[1m]"), Some("DeepSeek Pro"))
        );
        assert_eq!(
            MILLION_WINDOW,
            context_window_for_model_candidates(Some("custom-alias"), Some("Claude Opus 1M"))
        );
        assert_eq!(
            UNKNOWN_WINDOW,
            context_window_for_model_candidates(Some("unknown-id"), Some("Unknown Display"))
        );
    }
}
