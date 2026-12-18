//! Idle detection on native page sources (no Flutter VM service).
//!
//! A single unchanged re-read is not enough: right after a launch the tree can
//! hold still for a moment between the launch window, a splash screen and the
//! first frame. [`Settle`] therefore needs the tree unchanged across several
//! consecutive samples spanning a minimum quiet window, and a (nearly) empty
//! tree, as on a launch / splash screen, must hold still three times as long.

use std::time::Duration;

/// Feeds page-source samples; reports when the UI counts as settled.
#[derive(Debug)]
pub struct Settle {
    need: u32,
    window: Duration,
    last: Option<String>,
    /// When the current run of identical samples started.
    run_start: Duration,
    /// Identical samples in the current run.
    stable: u32,
    empty: bool,
}

impl Settle {
    /// `need` consecutive identical samples (at least 2) spanning `window`.
    pub fn new(need: u32, window: Duration) -> Self {
        Self {
            need: need.max(2),
            window,
            last: None,
            run_start: Duration::ZERO,
            stable: 0,
            empty: false,
        }
    }

    /// Time between samples so that `need` samples span the window.
    pub fn interval(&self) -> Duration {
        (self.window / (self.need - 1)).max(Duration::from_millis(50))
    }

    /// The quiet window the current tree needs.
    pub fn required(&self) -> Duration {
        if self.empty {
            self.window * 3
        } else {
            self.window
        }
    }

    /// Adds a sample taken `at` (since the wait started); `empty` = the tree
    /// is (nearly) empty. Returns true once the UI counts as idle.
    pub fn push(&mut self, sample: String, empty: bool, at: Duration) -> bool {
        if self.last.as_ref() == Some(&sample) {
            self.stable += 1;
        } else {
            self.last = Some(sample);
            self.run_start = at;
            self.stable = 1;
            self.empty = empty;
        }
        self.stable >= self.need && at.saturating_sub(self.run_start) >= self.required()
    }

    /// Identical samples in the current run.
    pub fn stable(&self) -> u32 {
        self.stable
    }

    /// How long the current tree has been unchanged, as of `at`.
    pub fn stable_for(&self, at: Duration) -> Duration {
        at.saturating_sub(self.run_start)
    }

    /// The current tree is (nearly) empty.
    pub fn empty(&self) -> bool {
        self.empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// Runs samples `(tree, empty, at_ms)`; returns the index at which idle
    /// was first reported.
    fn first_idle(s: &mut Settle, samples: &[(&str, bool, u64)]) -> Option<usize> {
        samples
            .iter()
            .position(|(t, e, at)| s.push(t.to_string(), *e, ms(*at)))
    }

    #[test]
    fn one_unchanged_reread_is_not_idle() {
        let mut s = Settle::new(3, ms(1000));
        assert_eq!(s.interval(), ms(500));
        // The old behaviour stopped at the second sample (~0.5 s).
        assert_eq!(
            first_idle(&mut s, &[("home", false, 0), ("home", false, 500)]),
            None
        );
        assert!(s.push("home".into(), false, ms(1000)));
        assert_eq!(s.stable(), 3);
    }

    #[test]
    fn a_change_restarts_the_quiet_window() {
        let mut s = Settle::new(3, ms(1000));
        let seq = [
            ("launch", true, 0),
            ("splash", false, 500),
            ("splash", false, 1000),
            ("home", false, 1500), // transition
            ("home", false, 2000),
            ("home", false, 2500),
        ];
        assert_eq!(first_idle(&mut s, &seq), Some(5));
        assert_eq!(s.stable_for(ms(2500)), ms(1000));
    }

    #[test]
    fn enough_samples_but_too_short_a_window_is_not_idle() {
        let mut s = Settle::new(3, ms(1000));
        let seq = [("a", false, 0), ("a", false, 100), ("a", false, 200)];
        assert_eq!(first_idle(&mut s, &seq), None);
        assert!(s.push("a".into(), false, ms(1000)));
    }

    #[test]
    fn empty_launch_tree_must_hold_three_times_as_long() {
        let mut s = Settle::new(3, ms(1000));
        let seq = [
            ("<hierarchy/>", true, 0),
            ("<hierarchy/>", true, 500),
            ("<hierarchy/>", true, 1000),
            ("<hierarchy/>", true, 2000),
        ];
        assert_eq!(first_idle(&mut s, &seq), None);
        assert!(s.empty());
        assert_eq!(s.required(), ms(3000));
        assert!(s.push("<hierarchy/>".into(), true, ms(3000)));
    }

    #[test]
    fn at_least_two_samples() {
        let s = Settle::new(0, ms(10));
        assert_eq!(s.need, 2);
        assert_eq!(s.interval(), ms(50));
    }
}
