//! Decompose an [`Action`] into primitive steps. Pure and deterministic.

use std::time::Duration;

use vardoger_core::{Action, Key, Modifier, MouseButton, Point, WindowId};
use vardoger_platform::{InputEvent, PressState};

use crate::DaemonConfig;

/// Characters per typed chunk; the daemon re-checks for takeover between chunks.
pub const TYPE_CHUNK_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Inject(InputEvent),
    Focus(WindowId),
    Sleep(Duration),
}

fn mv(to: Point) -> Step {
    Step::Inject(InputEvent::PointerMove { to })
}

fn key(k: Key, state: PressState) -> Step {
    Step::Inject(InputEvent::Key { key: k, state })
}

fn button(b: MouseButton, state: PressState) -> Step {
    Step::Inject(InputEvent::Button { button: b, state })
}

fn with_modifiers(mods: &[Modifier], body: Vec<Step>) -> Vec<Step> {
    let mut steps: Vec<Step> = mods
        .iter()
        .map(|m| key(Key::Modifier(*m), PressState::Down))
        .collect();
    steps.extend(body);
    steps.extend(
        mods.iter()
            .rev()
            .map(|m| key(Key::Modifier(*m), PressState::Up)),
    );
    steps
}

/// The point `step/steps` of the way from `from` to `to` (one axis).
fn lerp(from: i32, to: i32, step: u32, steps: u32) -> i32 {
    let delta = i64::from(to) - i64::from(from);
    let v = i64::from(from) + delta * i64::from(step) / i64::from(steps.max(1));
    i32::try_from(v).unwrap_or(to)
}

/// The steps for `action`, given the pointer's current position.
pub fn plan(action: &Action, pointer: Point, cfg: &DaemonConfig) -> Vec<Step> {
    let settle = Step::Sleep(cfg.step_delay);
    match action {
        Action::Click {
            at,
            button: b,
            modifiers,
        } => {
            let mut steps = vec![mv(*at), settle];
            steps.extend(with_modifiers(
                modifiers,
                vec![button(*b, PressState::Down), button(*b, PressState::Up)],
            ));
            steps
        }
        Action::DoubleClick {
            at,
            button: b,
            modifiers,
        } => {
            let mut steps = vec![mv(*at), settle.clone()];
            steps.extend(with_modifiers(
                modifiers,
                vec![
                    button(*b, PressState::Down),
                    button(*b, PressState::Up),
                    settle,
                    button(*b, PressState::Down),
                    button(*b, PressState::Up),
                ],
            ));
            steps
        }
        Action::Move {
            to,
            modifiers,
            duration_ms,
        } => {
            let body = if *duration_ms == 0 {
                vec![mv(*to)]
            } else {
                let total = Duration::from_millis(u64::from(*duration_ms));
                let interval = cfg.move_step_interval.max(Duration::from_millis(1));
                let n = u32::try_from(total.as_millis() / interval.as_millis())
                    .unwrap_or(u32::MAX)
                    .max(1);
                (1..=n)
                    .flat_map(|i| {
                        let p =
                            Point::new(lerp(pointer.x, to.x, i, n), lerp(pointer.y, to.y, i, n));
                        [mv(p), Step::Sleep(interval)]
                    })
                    .collect()
            };
            with_modifiers(modifiers, body)
        }
        Action::Type { text } => {
            let chars: Vec<char> = text.chars().collect();
            chars
                .chunks(TYPE_CHUNK_CHARS)
                .map(|c| {
                    Step::Inject(InputEvent::Text {
                        text: c.iter().collect(),
                    })
                })
                .collect()
        }
        Action::KeyCombo { combo } => {
            let mut steps: Vec<Step> = combo
                .press_order()
                .map(|k| key(k, PressState::Down))
                .collect();
            steps.extend(combo.press_order().rev().map(|k| key(k, PressState::Up)));
            steps
        }
        Action::Scroll {
            at,
            dx,
            dy,
            modifiers,
        } => {
            let mut steps = vec![mv(*at), settle];
            steps.extend(with_modifiers(
                modifiers,
                vec![Step::Inject(InputEvent::Scroll { dx: *dx, dy: *dy })],
            ));
            steps
        }
        Action::FocusWindow { window } => vec![Step::Focus(*window)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZERO: Duration = Duration::ZERO;

    fn cfg() -> DaemonConfig {
        DaemonConfig {
            step_delay: Duration::from_millis(5),
            move_step_interval: Duration::from_millis(10),
            ..DaemonConfig::default()
        }
    }

    fn injects(steps: &[Step]) -> Vec<InputEvent> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Inject(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn shift_click_wraps_the_click_in_modifiers() {
        let a = Action::Click {
            at: Point::new(5, 6),
            button: MouseButton::Left,
            modifiers: vec![Modifier::Shift, Modifier::Meta],
        };
        let s = plan(&a, Point::default(), &cfg());
        assert_eq!(s[1], Step::Sleep(Duration::from_millis(5)));
        assert_eq!(
            injects(&s),
            vec![
                InputEvent::PointerMove {
                    to: Point::new(5, 6)
                },
                InputEvent::Key {
                    key: Key::Modifier(Modifier::Shift),
                    state: PressState::Down
                },
                InputEvent::Key {
                    key: Key::Modifier(Modifier::Meta),
                    state: PressState::Down
                },
                InputEvent::Button {
                    button: MouseButton::Left,
                    state: PressState::Down
                },
                InputEvent::Button {
                    button: MouseButton::Left,
                    state: PressState::Up
                },
                InputEvent::Key {
                    key: Key::Modifier(Modifier::Meta),
                    state: PressState::Up
                },
                InputEvent::Key {
                    key: Key::Modifier(Modifier::Shift),
                    state: PressState::Up
                },
            ]
        );
    }

    #[test]
    fn double_click_has_two_presses() {
        let a = Action::DoubleClick {
            at: Point::new(1, 1),
            button: MouseButton::Right,
            modifiers: vec![],
        };
        let downs = injects(&plan(&a, Point::default(), &cfg()))
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    InputEvent::Button {
                        state: PressState::Down,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(downs, 2);
    }

    #[test]
    fn smooth_move_interpolates_and_ends_exactly_on_target() {
        let a = Action::Move {
            to: Point::new(100, -50),
            modifiers: vec![],
            duration_ms: 50,
        };
        let s = plan(&a, Point::new(0, 0), &cfg());
        let moves = injects(&s);
        assert_eq!(moves.len(), 5);
        assert_eq!(
            moves[0],
            InputEvent::PointerMove {
                to: Point::new(20, -10)
            }
        );
        assert_eq!(
            moves[4],
            InputEvent::PointerMove {
                to: Point::new(100, -50)
            }
        );
        let slept: Duration = s
            .iter()
            .filter_map(|x| {
                if let Step::Sleep(d) = x {
                    Some(*d)
                } else {
                    None
                }
            })
            .sum();
        assert_eq!(slept, Duration::from_millis(50));
    }

    #[test]
    fn instant_move_is_one_step() {
        let a = Action::Move {
            to: Point::new(3, 3),
            modifiers: vec![],
            duration_ms: 0,
        };
        assert_eq!(
            plan(
                &a,
                Point::default(),
                &DaemonConfig {
                    step_delay: ZERO,
                    ..cfg()
                }
            ),
            vec![mv(Point::new(3, 3))]
        );
    }

    #[test]
    fn text_is_chunked() {
        let text: String = "x".repeat(TYPE_CHUNK_CHARS * 2 + 1);
        let s = plan(&Action::Type { text }, Point::default(), &cfg());
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn key_combo_presses_then_releases_in_reverse() {
        let a = Action::KeyCombo {
            combo: "ctrl+shift+t".parse().unwrap(),
        };
        let e = injects(&plan(&a, Point::default(), &cfg()));
        let ups: Vec<Key> = e
            .iter()
            .filter_map(|x| match x {
                InputEvent::Key {
                    key,
                    state: PressState::Up,
                } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(
            ups,
            vec![
                Key::Char('t'),
                Key::Modifier(Modifier::Ctrl),
                Key::Modifier(Modifier::Shift)
            ]
        );
    }

    #[test]
    fn lerp_never_overflows() {
        assert_eq!(lerp(i32::MIN, i32::MAX, 1, 1), i32::MAX);
        assert_eq!(lerp(0, 10, 0, 0), 0);
    }
}
