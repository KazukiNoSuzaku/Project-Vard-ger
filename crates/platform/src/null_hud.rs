//! A HUD that is never available. Used until a native overlay exists, so every
//! confirm-gated action fails closed instead of running unapproved.

use std::sync::mpsc::Receiver;

use crate::{
    Annotation, ConfirmId, ConfirmPrompt, HudEvent, HudOverlay, HudStatus, PlatformError, Result,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct NullHud;

impl HudOverlay for NullHud {
    fn is_available(&self) -> bool {
        false
    }

    fn is_capture_excluded(&self) -> bool {
        false
    }

    fn set_status(&self, _status: &HudStatus) -> Result<()> {
        Err(PlatformError::HudUnavailable)
    }

    fn set_annotations(&self, _annotations: &[Annotation]) -> Result<()> {
        Err(PlatformError::HudUnavailable)
    }

    fn show_confirm(&self, _prompt: &ConfirmPrompt) -> Result<()> {
        Err(PlatformError::HudUnavailable)
    }

    fn dismiss_confirm(&self, _id: ConfirmId) -> Result<()> {
        Err(PlatformError::HudUnavailable)
    }

    fn button_rect(&self, _button: crate::HudButton) -> Option<vardoger_core::Rect> {
        None
    }

    fn subscribe(&self) -> Result<Receiver<HudEvent>> {
        Err(PlatformError::HudUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use vardoger_core::{Action, DaemonState, Point};

    use super::*;

    #[test]
    fn every_call_fails_closed() {
        let hud = NullHud;
        assert!(!hud.is_available());
        assert!(!hud.is_capture_excluded());
        assert_eq!(hud.button_rect(crate::HudButton::Confirm), None);
        let prompt = ConfirmPrompt {
            id: ConfirmId(1),
            action: Action::Move {
                to: Point::new(0, 0),
                modifiers: vec![],
                duration_ms: 0,
            },
            summary: String::new(),
            arm_delay: std::time::Duration::ZERO,
        };
        assert_eq!(
            hud.show_confirm(&prompt),
            Err(PlatformError::HudUnavailable)
        );
        assert_eq!(
            hud.set_status(&HudStatus {
                state: DaemonState::Idle,
                message: None
            }),
            Err(PlatformError::HudUnavailable)
        );
        assert!(hud.subscribe().is_err());
    }
}
