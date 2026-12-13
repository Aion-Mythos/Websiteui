//! Battery health: how much of its design capacity the pack still holds.

/// `full ÷ design`, capped at 1.0. `None` when either is missing or zero.
pub fn health(full: Option<f64>, design: Option<f64>) -> Option<f64> {
    match (full, design) {
        (Some(f), Some(d)) if f > 0.0 && d > 0.0 => Some((f / d).min(1.0)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio() {
        assert_eq!(health(Some(40.0), Some(50.0)), Some(0.8));
    }

    #[test]
    fn capped_at_one() {
        assert_eq!(health(Some(52.0), Some(50.0)), Some(1.0));
    }

    #[test]
    fn missing_or_zero() {
        assert_eq!(health(None, Some(50.0)), None);
        assert_eq!(health(Some(40.0), None), None);
        assert_eq!(health(Some(40.0), Some(0.0)), None);
        assert_eq!(health(Some(0.0), Some(50.0)), None);
    }
}
