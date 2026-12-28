//! Whether the notification-area icon is there to bring a hidden window back.

/// Failed attempts in a row after which the icon counts as missing. Right after login the
/// taskbar can take a few seconds until it accepts icons.
const ATTEMPTS_UNTIL_MISSING: u32 = 5;

/// What the attempts to show the icon have come to.
#[derive(Default)]
pub(super) struct IconPresence {
    shown: bool,
    failures: u32,
}

impl IconPresence {
    /// Take in whether the latest attempt to add or change the icon worked.
    pub(super) fn after_attempt(&self, worked: bool) -> Self {
        Self {
            shown: worked,
            failures: if worked {
                0
            } else {
                self.failures.saturating_add(1)
            },
        }
    }

    pub(super) fn is_shown(&self) -> bool {
        self.shown
    }

    /// Whether a window must not hide behind the icon. Not yet true during the first
    /// attempts, so that a start at login does not flash the window.
    pub(super) fn is_missing(&self) -> bool {
        self.failures >= ATTEMPTS_UNTIL_MISSING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(attempts: &[bool]) -> IconPresence {
        attempts
            .iter()
            .fold(IconPresence::default(), |presence, worked| {
                presence.after_attempt(*worked)
            })
    }

    #[test]
    fn an_icon_that_never_appears_counts_as_missing() {
        assert!(!after(&[false; 4]).is_missing());
        assert!(after(&[false; 5]).is_missing());
        assert!(!after(&[false; 5]).is_shown());
    }

    #[test]
    fn an_icon_added_by_a_later_attempt_is_shown() {
        let presence = after(&[false, false, false, false, false, true]);

        assert!(presence.is_shown());
        assert!(!presence.is_missing());
    }

    #[test]
    fn an_icon_that_gets_lost_is_added_again() {
        let presence = after(&[true, false]);

        assert!(!presence.is_shown());
        assert!(!presence.is_missing());
    }
}
