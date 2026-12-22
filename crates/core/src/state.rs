//! States of the single-writer safety daemon.
//!
//! Only the state *set* is defined here. The transition rules (takeover, double-Escape,
//! confirm gate) belong to `crates/daemon` and are built in Phase 2.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    /// No session.
    Idle,
    /// Session active; the daemon may inject input.
    Running,
    /// A human touched the physical mouse or keyboard; injection is suspended until
    /// an explicit resume.
    PausedByHuman,
    /// A `ConfirmRequired` action is frozen waiting for a physical click on the HUD.
    AwaitingConfirm,
    /// Session halted (e.g. double-Escape). Terminal for the session.
    Stopped,
}

impl DaemonState {
    pub const ALL: [Self; 5] = [
        Self::Idle,
        Self::Running,
        Self::PausedByHuman,
        Self::AwaitingConfirm,
        Self::Stopped,
    ];

    /// The only state in which synthetic input may be injected.
    pub const fn allows_injection(self) -> bool {
        matches!(self, Self::Running)
    }

    /// Whether the session is over.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::PausedByHuman => "paused_by_human",
            Self::AwaitingConfirm => "awaiting_confirm",
            Self::Stopped => "stopped",
        }
    }
}

impl fmt::Display for DaemonState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_running_allows_injection() {
        let allowed: Vec<_> = DaemonState::ALL
            .into_iter()
            .filter(|s| s.allows_injection())
            .collect();
        assert_eq!(allowed, vec![DaemonState::Running]);
    }

    #[test]
    fn only_stopped_is_terminal() {
        let terminal: Vec<_> = DaemonState::ALL
            .into_iter()
            .filter(|s| s.is_terminal())
            .collect();
        assert_eq!(terminal, vec![DaemonState::Stopped]);
    }

    #[test]
    fn serde_matches_display() {
        for s in DaemonState::ALL {
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::Value::String(s.to_string())
            );
        }
    }
}
