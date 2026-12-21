/// Service-issued, non-secret identifiers only. Neither value is a credential or an ordered counter.
pub fn valid_model_apply_id(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return false;
    }
    // Reject credential-shaped values.
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("ghu_")
        || lower.starts_with("ghs_")
        || lower.starts_with("ghr_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxa-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("xoxr-")
        || lower.starts_with("xoxs-")
        || lower.starts_with("eyj")
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::valid_model_apply_id;

    #[test]
    fn accepts_valid_service_identifiers_up_to_128_bytes() {
        let max_len = "a".repeat(128);
        for value in [
            "a",
            "0",
            "eff-1",
            "rev_2:3.4",
            "A1-b_2.c:3",
            max_len.as_str(),
        ] {
            assert!(valid_model_apply_id(Some(value)), "expected valid: {value}");
        }
    }

    #[test]
    fn rejects_missing_empty_oversized_non_alnum_leading_and_illegal_chars() {
        let over_len = "a".repeat(129);
        assert!(!valid_model_apply_id(None));
        for value in [
            "",
            over_len.as_str(),
            "-lead",
            "_lead",
            ".lead",
            ":lead",
            "bad id!",
            "a/b",
            "a b",
        ] {
            assert!(
                !valid_model_apply_id(Some(value)),
                "expected invalid: {value}"
            );
        }
    }

    #[test]
    fn rejects_credential_shaped_prefixes_case_insensitively() {
        for value in [
            concat!("sk", "-123456"),
            concat!("SK", "-123456"),
            concat!("ghp", "_secret"),
            concat!("GHP", "_secret"),
            concat!("gho", "_secret"),
            concat!("ghu", "_secret"),
            concat!("ghs", "_secret"),
            concat!("ghr", "_secret"),
            concat!("github", "_pat_123"),
            concat!("GitHub", "_Pat_123"),
            concat!("xox", "b-123"),
            concat!("xox", "a-123"),
            concat!("xox", "p-123"),
            concat!("xox", "r-123"),
            concat!("xox", "s-123"),
            concat!("eyJ", "hbGciOiJIUzI1NiJ9"),
            concat!("eyj", "123"),
        ] {
            assert!(
                !valid_model_apply_id(Some(value)),
                "expected credential rejected: {value}"
            );
        }
    }
}
