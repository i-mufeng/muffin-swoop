pub(crate) fn normalize_sha256(input: &str) -> swoop_core::Result<Option<String>> {
    let mut value: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(swoop_core::Error::InvalidChecksum);
    }
    value.make_ascii_lowercase();
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_accepts_mixed_case_and_pasted_whitespace() {
        let value = format!(" {}\t\n{} ", "aB".repeat(16), "Cd".repeat(16));
        assert_eq!(normalize_sha256(&value).unwrap(), Some("ab".repeat(16) + &"cd".repeat(16)));
        assert_eq!(normalize_sha256(" \t\n").unwrap(), None);
    }

    #[test]
    fn sha256_requires_exactly_64_ascii_hex_digits() {
        for value in ["a".repeat(63), "0".repeat(65), "g".repeat(64), "Ａ".repeat(64)] {
            assert!(matches!(normalize_sha256(&value), Err(swoop_core::Error::InvalidChecksum)));
        }
    }
}
