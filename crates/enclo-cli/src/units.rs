//! Durations as a person types them: `90s`, `15m`, `2h`, `1d`, or a bare
//! number of seconds. Zero is allowed and means "never" to the callers that
//! take it, such as the idle timeout.

/// The longest duration accepted: a year. A larger number is a mistake,
/// and it would overflow the deadlines it is turned into.
pub const MAX_DURATION_SECS: u64 = 366 * 24 * 60 * 60;

/// Reads a duration in seconds.
pub fn parse_duration_secs(text: &str) -> Result<u64, String> {
    let refuse = || {
        format!(
            "{text:?} is not a duration. Give a number of seconds, or a number followed by s, \
             m, h or d, such as 90s, 15m or 2h"
        )
    };
    let (digits, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, ""),
    };
    if digits.is_empty() || digits.len() > 12 {
        return Err(refuse());
    }
    let number: u64 = digits.parse().map_err(|_| refuse())?;
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err(refuse()),
    };
    let secs = number.checked_mul(scale).ok_or_else(refuse)?;
    if secs > MAX_DURATION_SECS {
        return Err(format!(
            "{text:?} is longer than a year, which is the most a duration may be"
        ));
    }
    Ok(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_seconds_and_the_four_units() {
        for (text, secs) in [
            ("0", 0),
            ("3", 3),
            ("90", 90),
            ("90s", 90),
            ("15m", 900),
            ("2h", 7200),
            ("1d", 86400),
            ("0m", 0),
        ] {
            assert_eq!(parse_duration_secs(text), Ok(secs), "{text}");
        }
    }

    #[test]
    fn anything_else_is_refused_with_the_forms_that_work() {
        for text in [
            "", "s", "-1", "+1", "1.5h", "15 m", " 15m", "15M", "1w", "1ms", "m15", "1h30m", "0x10",
        ] {
            let err = parse_duration_secs(text).unwrap_err();
            assert!(err.contains("15m"), "{text}: {err}");
        }
        assert!(parse_duration_secs("367d").unwrap_err().contains("a year"));
        assert!(parse_duration_secs("99999999999999999999").is_err());
        assert!(parse_duration_secs("999999999999d").is_err());
    }
}
