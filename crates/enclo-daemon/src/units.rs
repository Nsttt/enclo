//! Durations and sizes as a person types them.
//!
//! - A duration: `90s`, `15m`, `2h`, `1d`, or a bare number of seconds.
//!   Zero is allowed and means "never" to the callers that take it, such as
//!   the idle timeout.
//! - An age in days: `14d` or a bare number of days.
//! - Memory: `2048MiB`, `2GiB`, or a bare number of MiB.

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

/// Reads an age in whole days: `14d` or `14`. Zero is allowed.
pub fn parse_days(text: &str) -> Result<u64, String> {
    let digits = text.strip_suffix('d').unwrap_or(text);
    let refuse = || format!("{text:?} is not a number of days. Give one such as 14d or 14");
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(refuse());
    }
    digits.parse().map_err(|_| refuse())
}

/// Reads a size of memory in MiB: `2048MiB`, `2GiB` or a bare `2048`.
pub fn parse_memory_mib(text: &str) -> Result<u32, String> {
    let refuse =
        || format!("{text:?} is not a size of memory. Give one such as 2048MiB, 2GiB or 2048");
    let (digits, scale) = if let Some(digits) = text.strip_suffix("GiB") {
        (digits, 1024)
    } else if let Some(digits) = text.strip_suffix("MiB") {
        (digits, 1)
    } else {
        (text, 1)
    };
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(refuse());
    }
    let number: u32 = digits.parse().map_err(|_| refuse())?;
    number.checked_mul(scale).ok_or_else(refuse)
}

/// A size of memory as config.json and `enclo config` write it.
pub fn show_memory_mib(mib: u32) -> String {
    format!("{mib}MiB")
}

/// A duration as config.json and `enclo config` write it: the largest unit
/// that divides it.
pub fn show_duration_secs(secs: u64) -> String {
    match secs {
        0 => "0".to_owned(),
        s if s % 86400 == 0 => format!("{}d", s / 86400),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// A size in binary units with one decimal, for a table.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_memory_are_read_as_written() {
        assert_eq!(parse_days("14d"), Ok(14));
        assert_eq!(parse_days("14"), Ok(14));
        assert_eq!(parse_days("0"), Ok(0));
        for bad in ["", "d", "2w", "-1", "1.5d", "14 d", "9999999"] {
            assert!(parse_days(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_memory_mib("2048MiB"), Ok(2048));
        assert_eq!(parse_memory_mib("2GiB"), Ok(2048));
        assert_eq!(parse_memory_mib("512"), Ok(512));
        for bad in ["", "MiB", "2G", "2gb", "1.5GiB", "-1", "9999999999"] {
            assert!(parse_memory_mib(bad).is_err(), "{bad}");
        }
        assert_eq!(show_memory_mib(1024), "1024MiB");
        assert_eq!(show_duration_secs(900), "15m");
        assert_eq!(show_duration_secs(86400 * 14), "14d");
        assert_eq!(show_duration_secs(90), "90s");
        assert_eq!(show_duration_secs(0), "0");
    }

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
