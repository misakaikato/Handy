//! The window a dictation's text belongs in.
//!
//! A dictation can take seconds to come back, and by then the user may be
//! working somewhere else. Each one remembers the window that had focus when
//! its recording stopped. If focus has moved by the time the text is ready,
//! Handy brings that window forward just for the paste and then hands focus back,
//! so the text lands where it was spoken and the user keeps their place.
//!
//! macOS only. Everywhere else, and whenever the focused window can't be read,
//! there's no target and text goes to the cursor, wherever it is by then.

use crate::ax_reader::FocusedWindow;
use log::debug;
use std::time::{Duration, Instant};

/// How long a window gets to take focus. Generous because switching to a window
/// in another Space waits for the swipe animation.
const FOCUS_TIMEOUT: Duration = Duration::from_millis(1500);
const FOCUS_POLL: Duration = Duration::from_millis(20);
/// Lets the app settle after it reports focus, before keystrokes reach it.
const FOCUS_SETTLE: Duration = Duration::from_millis(50);
/// Lets the app read the keystrokes before it loses focus again.
const OUTPUT_SETTLE: Duration = Duration::from_millis(150);

trait Focusable {
    fn has_focus(&self) -> bool;
    /// Whether it took focus.
    fn bring_forward(&self) -> bool;
}

impl Focusable for FocusedWindow {
    /// A failed read counts as focused: that's the behavior without a target.
    fn has_focus(&self) -> bool {
        FocusedWindow::current().is_none_or(|now| now.same_as(self))
    }

    fn bring_forward(&self) -> bool {
        if !self.raise() {
            return false;
        }
        let started = Instant::now();
        while !self.has_focus() {
            if started.elapsed() >= FOCUS_TIMEOUT {
                return false;
            }
            std::thread::sleep(FOCUS_POLL);
        }
        std::thread::sleep(FOCUS_SETTLE);
        true
    }
}

pub(crate) struct OutputTarget(FocusedWindow);

impl OutputTarget {
    /// The focused window, unless it's one of Handy's own.
    pub(crate) fn capture() -> Option<Self> {
        FocusedWindow::current()
            .filter(|window| window.pid() != std::process::id() as i32)
            .map(Self)
    }

    pub(crate) fn has_focus(&self) -> bool {
        self.0.has_focus()
    }
}

/// How an output went, as far as focus is concerned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The target already had focus, or there's no target.
    InPlace(Result<(), String>),
    /// Handy visited the target for this output, and focus has moved back.
    Visited(Result<(), String>),
    /// The target is gone or wouldn't take focus. Nothing was output.
    Unreachable,
}

/// Runs `output` with `target` focused. Call off the main thread: this sleeps,
/// and a paste into Handy's own windows needs the main thread free.
pub(crate) fn deliver(
    target: Option<&OutputTarget>,
    output: impl FnOnce() -> Result<(), String>,
) -> Delivery {
    match target {
        Some(target) => run_in_window(&target.0, FocusedWindow::current, output),
        None => Delivery::InPlace(output()),
    }
}

fn run_in_window<W: Focusable>(
    target: &W,
    focused_now: impl FnOnce() -> Option<W>,
    output: impl FnOnce() -> Result<(), String>,
) -> Delivery {
    if target.has_focus() {
        return Delivery::InPlace(output());
    }
    let previous = focused_now();
    let delivery = if target.bring_forward() {
        let result = output();
        std::thread::sleep(OUTPUT_SETTLE);
        Delivery::Visited(result)
    } else {
        Delivery::Unreachable
    };
    if let Some(previous) = previous {
        if !previous.bring_forward() {
            debug!("Couldn't hand focus back after visiting the output window");
        }
    }
    delivery
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Windows sharing a log of what happened to focus.
    struct FakeWindow<'a> {
        name: &'static str,
        focused: bool,
        reachable: bool,
        log: &'a RefCell<Vec<String>>,
    }

    impl Focusable for FakeWindow<'_> {
        fn has_focus(&self) -> bool {
            self.focused
        }

        fn bring_forward(&self) -> bool {
            self.log.borrow_mut().push(format!("focus {}", self.name));
            self.reachable
        }
    }

    fn window<'a>(
        name: &'static str,
        focused: bool,
        reachable: bool,
        log: &'a RefCell<Vec<String>>,
    ) -> FakeWindow<'a> {
        FakeWindow {
            name,
            focused,
            reachable,
            log,
        }
    }

    fn output(log: &RefCell<Vec<String>>) -> impl FnOnce() -> Result<(), String> + '_ {
        move || {
            log.borrow_mut().push("output".to_string());
            Ok(())
        }
    }

    #[test]
    fn a_focused_target_outputs_without_moving_focus() {
        let log = RefCell::new(Vec::new());
        let target = window("target", true, true, &log);

        let delivery = run_in_window(&target, || None, output(&log));

        assert_eq!(delivery, Delivery::InPlace(Ok(())));
        assert_eq!(*log.borrow(), ["output"]);
    }

    #[test]
    fn focus_visits_the_target_and_comes_back() {
        let log = RefCell::new(Vec::new());
        let target = window("target", false, true, &log);
        let current = window("current", true, true, &log);

        let delivery = run_in_window(&target, || Some(current), output(&log));

        assert_eq!(delivery, Delivery::Visited(Ok(())));
        assert_eq!(*log.borrow(), ["focus target", "output", "focus current"]);
    }

    #[test]
    fn a_failed_output_is_reported_after_focus_comes_back() {
        let log = RefCell::new(Vec::new());
        let target = window("target", false, true, &log);
        let current = window("current", true, true, &log);

        let delivery = run_in_window(&target, || Some(current), || Err("no".to_string()));

        assert_eq!(delivery, Delivery::Visited(Err("no".to_string())));
        assert_eq!(*log.borrow(), ["focus target", "focus current"]);
    }

    #[test]
    fn an_unreachable_target_gets_no_output_and_focus_still_comes_back() {
        let log = RefCell::new(Vec::new());
        let target = window("target", false, false, &log);
        let current = window("current", true, true, &log);

        let delivery = run_in_window(&target, || Some(current), output(&log));

        assert_eq!(delivery, Delivery::Unreachable);
        assert_eq!(*log.borrow(), ["focus target", "focus current"]);
    }
}
