//! Durations for `pbctl hold`: `90s`, `30m`, `2h`, `1h30m`, `1d`. A bare
//! number means minutes. `forever` / `0` mean no expiry.

/// `Ok(None)` = no expiry.
pub fn parse_duration(s: &str) -> Result<Option<u64>, String> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if matches!(s.as_str(), "forever" | "indefinite" | "0") {
        return Ok(None);
    }
    if let Ok(mins) = s.parse::<u64>() {
        return Ok(Some(mins * 60));
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let mult = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return Err(format!("bad duration '{s}': unknown unit '{c}'")),
        };
        let n: u64 = num.parse().map_err(|_| format!("bad duration '{s}'"))?;
        total += n * mult;
        num.clear();
    }
    if !num.is_empty() {
        return Err(format!("bad duration '{s}': number without unit at the end"));
    }
    if total == 0 {
        return Ok(None);
    }
    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        assert_eq!(parse_duration("90s"), Ok(Some(90)));
        assert_eq!(parse_duration("30m"), Ok(Some(1800)));
        assert_eq!(parse_duration("2h"), Ok(Some(7200)));
        assert_eq!(parse_duration("1h30m"), Ok(Some(5400)));
        assert_eq!(parse_duration("1d"), Ok(Some(86400)));
        assert_eq!(parse_duration("45"), Ok(Some(2700)), "bare = minutes");
    }

    #[test]
    fn forever_and_errors() {
        assert_eq!(parse_duration("forever"), Ok(None));
        assert_eq!(parse_duration("0"), Ok(None));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("5x").is_err());
        assert!(parse_duration("1h30").is_err());
        assert!(parse_duration("h").is_err());
    }
}
