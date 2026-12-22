//! Risk classification for actions.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Whether an action may run directly or must pass the local, physical confirm gate.
///
/// Ordered so that `max` picks the stricter level: classifiers may only ever raise
/// risk, never lower it. There is deliberately no `Default`: every action must be
/// classified explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Safe,
    ConfirmRequired,
}

impl RiskLevel {
    /// The stricter of `self` and `other`.
    #[must_use]
    pub fn escalate(self, other: Self) -> Self {
        self.max(other)
    }

    pub const fn requires_confirm(self) -> bool {
        matches!(self, Self::ConfirmRequired)
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Safe => "safe",
            Self::ConfirmRequired => "confirm_required",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::RiskLevel::{ConfirmRequired, Safe};

    #[test]
    fn escalate_never_lowers() {
        assert_eq!(Safe.escalate(Safe), Safe);
        assert_eq!(Safe.escalate(ConfirmRequired), ConfirmRequired);
        assert_eq!(ConfirmRequired.escalate(Safe), ConfirmRequired);
        assert_eq!(ConfirmRequired.escalate(ConfirmRequired), ConfirmRequired);
    }

    #[test]
    fn requires_confirm() {
        assert!(!Safe.requires_confirm());
        assert!(ConfirmRequired.requires_confirm());
    }
}
