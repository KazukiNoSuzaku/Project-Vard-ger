//! The fail-closed local confirm gate.
//!
//! A `ConfirmRequired` action freezes the session in `AwaitingConfirm` and shows a
//! card on the HUD. The only way forward is a [`PhysicalApproval`], and the only code
//! that can create one is [`verify`] below, which builds it from a HUD click that
//! passes every check:
//!
//! 1. it names the card currently shown (stale or guessed ids are rejected);
//! 2. the HUD classified it as **physical** (synthetic and unknown are rejected);
//! 3. the input monitor can still verify origins at all;
//! 4. it came after the card's arm delay (a click already in flight cannot approve);
//! 5. the input monitor independently saw a physical left-button press after the card
//!    appeared and shortly before the click.
//!
//! The daemon's public API has no `approve` method and [`PhysicalApproval`] has no
//! public constructor, so neither MCP callers nor any other code holding a `Daemon`
//! can open the gate; the type system enforces it:
//!
//! ```compile_fail
//! // Fields are private and there is no constructor.
//! let _ = vardoger_daemon::PhysicalApproval { id: vardoger_platform::ConfirmId(1) };
//! ```
//!
//! ```compile_fail
//! // There is no way to approve from code.
//! fn approve(d: &vardoger_daemon::Daemon) { d.approve(vardoger_platform::ConfirmId(1)); }
//! ```

use std::time::Duration;

use vardoger_core::{Action, Timestamp};
use vardoger_platform::{ConfirmId, HudEvent, InputOrigin, OriginVerification};

/// Proof that a human physically clicked Confirm on one specific card.
///
/// Deliberately not `Clone`/`Copy` and impossible to construct outside this module:
/// one approval authorizes exactly one action.
#[derive(Debug, PartialEq, Eq)]
pub struct PhysicalApproval {
    id: ConfirmId,
    at: Timestamp,
}

impl PhysicalApproval {
    pub fn id(&self) -> ConfirmId {
        self.id
    }

    /// When the approving click happened.
    pub fn at(&self) -> Timestamp {
        self.at
    }
}

/// Why a click on Confirm did not approve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// No confirm card is open.
    NoPendingConfirm,
    /// The click names a different card than the one shown.
    StaleId {
        clicked: ConfirmId,
        pending: ConfirmId,
    },
    /// The HUD could not show the click was physical.
    NotPhysical(InputOrigin),
    /// The input monitor can no longer verify input origins.
    OriginUnverifiable,
    /// Clicked before the button armed.
    TooSoon,
    /// The input monitor saw no matching physical mouse press.
    NoPhysicalPress,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPendingConfirm => f.write_str("no confirm card is open"),
            Self::StaleId { clicked, pending } => write!(
                f,
                "click was for card {} but card {} is open",
                clicked.0, pending.0
            ),
            Self::NotPhysical(origin) => write!(f, "click was not physical ({origin:?})"),
            Self::OriginUnverifiable => f.write_str("input origin can no longer be verified"),
            Self::TooSoon => f.write_str("clicked before the button armed"),
            Self::NoPhysicalPress => {
                f.write_str("the input monitor saw no physical mouse press for this click")
            }
        }
    }
}

/// The card currently awaiting a decision.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pending {
    pub id: ConfirmId,
    pub shown_at: Timestamp,
    pub arm_delay: Duration,
    /// Latest physical left-button press the input monitor saw while this card was up.
    pub physical_press: Option<Timestamp>,
}

/// Check a Confirm click against the open card. The only constructor of
/// [`PhysicalApproval`].
pub(crate) fn verify(
    pending: Option<&Pending>,
    clicked: ConfirmId,
    event: &HudEvent,
    verification: OriginVerification,
    correlation_window: Duration,
) -> Result<PhysicalApproval, Rejection> {
    let p = pending.ok_or(Rejection::NoPendingConfirm)?;
    if clicked != p.id {
        return Err(Rejection::StaleId {
            clicked,
            pending: p.id,
        });
    }
    if event.origin != InputOrigin::Physical {
        return Err(Rejection::NotPhysical(event.origin));
    }
    if verification != OriginVerification::Verified {
        return Err(Rejection::OriginUnverifiable);
    }
    if event.at.saturating_since(p.shown_at) < p.arm_delay || event.at < p.shown_at {
        return Err(Rejection::TooSoon);
    }
    let pressed = p.physical_press.is_some_and(|press| {
        press >= p.shown_at
            && press <= event.at
            && event.at.saturating_since(press) <= correlation_window
    });
    if !pressed {
        return Err(Rejection::NoPhysicalPress);
    }
    Ok(PhysicalApproval {
        id: p.id,
        at: event.at,
    })
}

/// One line for the confirm card.
pub(crate) fn summarize(action: &Action, reason: Option<&str>) -> String {
    let what = match action {
        Action::Type { text } => {
            let shown: String = text.chars().take(40).collect();
            let more = if text.chars().count() > 40 { "…" } else { "" };
            format!("Type \"{}{more}\"", shown.replace('\n', "⏎"))
        }
        Action::KeyCombo { combo } => format!("Press {combo}"),
        Action::Click { at, .. } => format!("Click at ({}, {})", at.x, at.y),
        Action::DoubleClick { at, .. } => format!("Double-click at ({}, {})", at.x, at.y),
        Action::Move { to, .. } => format!("Move the pointer to ({}, {})", to.x, to.y),
        Action::Scroll { at, .. } => format!("Scroll at ({}, {})", at.x, at.y),
        Action::FocusWindow { window } => format!("Focus {window}"),
    };
    match reason {
        Some(why) => format!("{what}: {why}"),
        None => what,
    }
}

#[cfg(test)]
mod tests {
    use vardoger_platform::HudEventKind;

    use super::*;

    const WINDOW: Duration = Duration::from_secs(5);

    fn pending() -> Pending {
        Pending {
            id: ConfirmId(7),
            shown_at: Timestamp::from_millis(1_000),
            arm_delay: Duration::from_millis(500),
            physical_press: Some(Timestamp::from_millis(1_900)),
        }
    }

    fn click(origin: InputOrigin, at_ms: u64) -> HudEvent {
        HudEvent {
            at: Timestamp::from_millis(at_ms),
            origin,
            kind: HudEventKind::ConfirmClicked { id: ConfirmId(7) },
        }
    }

    fn check(p: Option<&Pending>, id: u64, e: &HudEvent) -> Result<PhysicalApproval, Rejection> {
        verify(p, ConfirmId(id), e, OriginVerification::Verified, WINDOW)
    }

    #[test]
    fn a_verified_physical_click_approves_exactly_that_card() {
        let p = pending();
        let a = check(Some(&p), 7, &click(InputOrigin::Physical, 2_000)).unwrap();
        assert_eq!(a.id(), ConfirmId(7));
        assert_eq!(a.at(), Timestamp::from_millis(2_000));
    }

    #[test]
    fn every_check_rejects_on_its_own() {
        let p = pending();
        let ok = click(InputOrigin::Physical, 2_000);
        assert_eq!(check(None, 7, &ok), Err(Rejection::NoPendingConfirm));
        assert_eq!(
            check(Some(&p), 6, &ok),
            Err(Rejection::StaleId {
                clicked: ConfirmId(6),
                pending: ConfirmId(7)
            })
        );
        for origin in [InputOrigin::Synthetic, InputOrigin::Unknown] {
            assert_eq!(
                check(Some(&p), 7, &click(origin, 2_000)),
                Err(Rejection::NotPhysical(origin))
            );
        }
        assert_eq!(
            verify(
                Some(&p),
                ConfirmId(7),
                &ok,
                OriginVerification::Unavailable,
                WINDOW
            ),
            Err(Rejection::OriginUnverifiable)
        );
        assert_eq!(
            check(Some(&p), 7, &click(InputOrigin::Physical, 1_499)),
            Err(Rejection::TooSoon)
        );
        let no_press = Pending {
            physical_press: None,
            ..p
        };
        assert_eq!(
            check(Some(&no_press), 7, &ok),
            Err(Rejection::NoPhysicalPress)
        );
    }

    #[test]
    fn the_monitored_press_must_belong_to_this_click() {
        let p = pending();
        // Press before the card appeared.
        let early = Pending {
            physical_press: Some(Timestamp::from_millis(900)),
            ..p
        };
        // Press after the click (impossible for a real click).
        let late = Pending {
            physical_press: Some(Timestamp::from_millis(2_100)),
            ..p
        };
        // Press long before the click.
        let stale = Pending {
            physical_press: Some(Timestamp::from_millis(1_100)),
            ..p
        };
        let e = click(InputOrigin::Physical, 2_000);
        assert_eq!(check(Some(&early), 7, &e), Err(Rejection::NoPhysicalPress));
        assert_eq!(check(Some(&late), 7, &e), Err(Rejection::NoPhysicalPress));
        let much_later = click(InputOrigin::Physical, 1_100 + 5_001);
        assert_eq!(
            check(Some(&stale), 7, &much_later),
            Err(Rejection::NoPhysicalPress)
        );
    }

    #[test]
    fn summaries_are_short_and_single_line() {
        let s = summarize(
            &Action::Type {
                text: format!("rm -rf ~/x\n{}", "a".repeat(100)),
            },
            Some("deletes files recursively"),
        );
        assert!(s.starts_with("Type \"rm -rf ~/x⏎"));
        assert!(s.contains('…'));
        assert!(!s.contains('\n'));
        assert!(s.ends_with(": deletes files recursively"));
    }
}
