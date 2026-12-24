use std::time::{Duration, Instant};

use common::platform::{Key, KeyEvent};

/// The kernel already repeats a held key after 250 ms, which an ordinary click can reach.
const POWER_OFF_HOLD: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerKeyAction {
    Click,
    Hold,
}

/// Tells a power click from a deliberate hold. A press that was never seen (the one that
/// booted the device) counts as neither.
#[derive(Debug, Default)]
pub struct PowerKey {
    pressed_at: Option<Instant>,
}

impl PowerKey {
    pub fn update(&mut self, event: KeyEvent, now: Instant) -> Option<PowerKeyAction> {
        match event {
            KeyEvent::Pressed(Key::Power) => {
                self.pressed_at = Some(now);
                None
            }
            KeyEvent::Autorepeat(Key::Power) => self
                .pressed_at
                .take_if(|pressed_at| now.duration_since(*pressed_at) >= POWER_OFF_HOLD)
                .map(|_| PowerKeyAction::Hold),
            KeyEvent::Released(Key::Power) => {
                self.pressed_at.take().map(|_| PowerKeyAction::Click)
            }
            _ => None,
        }
    }
}

/// Whether power or the lid woke the device before `deadline`. Other keys neither wake it
/// nor postpone the deadline.
pub async fn wait_for_wake(
    deadline: tokio::time::Instant,
    mut next_key: impl AsyncFnMut() -> KeyEvent,
) -> bool {
    tokio::time::timeout_at(deadline, async {
        while !matches!(
            next_key().await,
            KeyEvent::Released(Key::Power | Key::LidClose)
        ) {}
    })
    .await
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replays a press held for `held_ms` with the device's 250 ms delay and 33 ms period.
    fn hold(key: &mut PowerKey, held_ms: u64) -> Vec<PowerKeyAction> {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut actions = Vec::new();
        actions.extend(key.update(KeyEvent::Pressed(Key::Power), at(0)));
        for ms in (250..held_ms).step_by(33) {
            actions.extend(key.update(KeyEvent::Autorepeat(Key::Power), at(ms)));
        }
        actions.extend(key.update(KeyEvent::Released(Key::Power), at(held_ms)));
        actions
    }

    #[test]
    fn short_and_slow_clicks_sleep() {
        let mut key = PowerKey::default();
        for held_ms in [20, 100, 249, 300, 500, 800, 1000, 1490] {
            assert_eq!(hold(&mut key, held_ms), [PowerKeyAction::Click], "{held_ms} ms");
        }
    }

    #[test]
    fn deliberate_hold_powers_off_once_and_its_release_is_ignored() {
        let mut key = PowerKey::default();
        assert_eq!(hold(&mut key, 1600), [PowerKeyAction::Hold]);
        assert_eq!(hold(&mut key, 3000), [PowerKeyAction::Hold]);
        assert_eq!(hold(&mut key, 100), [PowerKeyAction::Click]);
    }

    #[test]
    fn releases_without_a_press_and_other_keys_do_nothing() {
        let mut key = PowerKey::default();
        let now = Instant::now();
        assert_eq!(key.update(KeyEvent::Autorepeat(Key::Power), now), None);
        assert_eq!(key.update(KeyEvent::Released(Key::Power), now), None);
        assert_eq!(key.update(KeyEvent::Pressed(Key::Menu), now), None);
        assert_eq!(key.update(KeyEvent::Released(Key::Menu), now), None);
    }

    #[tokio::test]
    async fn bumped_keys_do_not_postpone_the_sleep_deadline() {
        let start = tokio::time::Instant::now();
        let woke = wait_for_wake(start + Duration::from_millis(100), async || {
            tokio::time::sleep(Duration::from_millis(20)).await;
            KeyEvent::Released(Key::A)
        })
        .await;
        assert!(!woke);
        assert!(start.elapsed() < Duration::from_millis(1000));
    }

    #[tokio::test]
    async fn only_the_power_release_wakes_and_it_is_consumed() {
        let mut events = [
            KeyEvent::Pressed(Key::A),
            KeyEvent::Released(Key::A),
            KeyEvent::Pressed(Key::Power),
            KeyEvent::Autorepeat(Key::Power),
            KeyEvent::Released(Key::Power),
            KeyEvent::Pressed(Key::B),
        ]
        .into_iter();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(wait_for_wake(deadline, async || events.next().unwrap()).await);
        assert_eq!(events.next(), Some(KeyEvent::Pressed(Key::B)));
        let mut key = PowerKey::default();
        assert_eq!(hold(&mut key, 100), [PowerKeyAction::Click]);
        assert_eq!(key.update(KeyEvent::Released(Key::Power), Instant::now()), None);
    }
}
