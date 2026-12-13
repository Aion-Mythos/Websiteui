//! The three PPD profiles.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    // Order matters: PowerSaver < Balanced < Performance.
    PowerSaver,
    Balanced,
    Performance,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::PowerSaver, Profile::Balanced, Profile::Performance];

    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Performance => "performance",
            Profile::Balanced => "balanced",
            Profile::PowerSaver => "power-saver",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "performance" => Some(Profile::Performance),
            "balanced" => Some(Profile::Balanced),
            "power-saver" | "powersave" | "power-save" => Some(Profile::PowerSaver),
            _ => None,
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for p in Profile::ALL {
            assert_eq!(Profile::parse(p.as_str()), Some(p));
        }
        assert_eq!(Profile::parse("turbo"), None);
    }

    #[test]
    fn ordering() {
        assert!(Profile::PowerSaver < Profile::Balanced);
        assert!(Profile::Balanced < Profile::Performance);
    }
}
