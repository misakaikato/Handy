//! Who owns the overlay and tray while dictations overlap.
//!
//! The newest session owns them while it records or processes. When it ends,
//! they show "working" for any older pipeline still running, and go idle after
//! the last one. Older pipelines never touch them directly.

use crate::tray::{set_tray_state, TrayIconState};
use crate::{overlay, utils};
use once_cell::sync::Lazy;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::AppHandle;

#[derive(Default)]
struct PipelineUi {
    session: u64,
    /// The newest session is still recording or processing.
    owner_alive: bool,
    /// The newest session stopped recording, so it counts among `pipelines`.
    owner_in_pipeline: bool,
    pipelines: usize,
    /// After a global cancel, pipelines winding down don't show as working.
    cancelled: bool,
}

/// What the overlay and tray should do after a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiSettle {
    Keep,
    ShowWorking,
    Idle,
}

impl PipelineUi {
    fn begin_session(&mut self) -> u64 {
        self.session += 1;
        self.owner_alive = true;
        self.owner_in_pipeline = false;
        self.cancelled = false;
        self.session
    }

    fn begin_pipeline(&mut self) -> u64 {
        self.pipelines += 1;
        self.owner_in_pipeline = true;
        self.session
    }

    /// Dictations still in flight besides the one the overlay is showing: all
    /// of them during a recording, and otherwise all but the one on display.
    fn backlog(&self) -> usize {
        if self.cancelled {
            0
        } else if self.owner_alive && !self.owner_in_pipeline {
            self.pipelines
        } else {
            self.pipelines.saturating_sub(1)
        }
    }

    fn abandon_session(&mut self) -> UiSettle {
        self.owner_alive = false;
        self.settle()
    }

    fn end_pipeline(&mut self, session: u64) -> UiSettle {
        self.pipelines = self.pipelines.saturating_sub(1);
        if session == self.session {
            self.owner_alive = false;
        }
        self.settle()
    }

    fn cancel_all(&mut self) {
        self.owner_alive = false;
        self.cancelled = true;
    }

    fn owns_ui(&self, session: u64) -> bool {
        self.owner_alive && session == self.session
    }

    fn settle(&self) -> UiSettle {
        if self.owner_alive {
            UiSettle::Keep
        } else if self.pipelines == 0 {
            UiSettle::Idle
        } else if self.cancelled {
            UiSettle::Keep
        } else {
            UiSettle::ShowWorking
        }
    }
}

/// Also held while a settle is applied, so the overlay and tray change in the
/// order the decisions were made and a new session can't begin in between.
static UI: Lazy<Mutex<PipelineUi>> = Lazy::new(Mutex::default);

fn lock_ui() -> MutexGuard<'static, PipelineUi> {
    // Taken in `FinishGuard::drop`, also while unwinding. The counters stay
    // consistent across a poison.
    UI.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The overlay part runs on the main thread, behind the shows and notices
/// already queued there, so it reads the notice state they leave and can't be
/// overtaken by them.
fn apply(app: &AppHandle, settle: UiSettle) {
    let (tray_state, show_working) = match settle {
        UiSettle::Keep => return,
        UiSettle::ShowWorking => (TrayIconState::Transcribing, true),
        UiSettle::Idle => (TrayIconState::Idle, false),
    };
    set_tray_state(app, tray_state);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if overlay::is_notice_showing() {
            return;
        }
        if show_working {
            utils::show_transcribing_overlay(&handle);
        } else {
            utils::hide_recording_overlay(&handle);
        }
    });
}

/// A new recording takes over the overlay and tray; returns its session.
pub fn begin_session(app: &AppHandle) -> u64 {
    let mut ui = lock_ui();
    let session = ui.begin_session();
    overlay::emit_backlog(app, ui.backlog());
    session
}

/// A recording stopped and its pipeline began; returns the session it belongs to.
pub fn begin_pipeline(app: &AppHandle) -> u64 {
    let mut ui = lock_ui();
    let session = ui.begin_pipeline();
    overlay::emit_backlog(app, ui.backlog());
    session
}

/// The current recording was dropped or failed to start.
pub fn abandon_session(app: &AppHandle) {
    let mut ui = lock_ui();
    let settle = ui.abandon_session();
    overlay::emit_backlog(app, ui.backlog());
    apply(app, settle);
}

/// A pipeline from `session` ended.
pub fn end_pipeline(app: &AppHandle, session: u64) {
    let mut ui = lock_ui();
    let settle = ui.end_pipeline(session);
    overlay::emit_backlog(app, ui.backlog());
    apply(app, settle);
}

/// Everything in flight was cancelled: go idle now, notice or not.
pub fn cancel_all(app: &AppHandle) {
    let mut ui = lock_ui();
    ui.cancel_all();
    overlay::emit_backlog(app, ui.backlog());
    set_tray_state(app, TrayIconState::Idle);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || utils::hide_recording_overlay(&handle));
}

/// Whether `session` still owns the overlay and tray.
pub fn owns_ui(session: u64) -> bool {
    lock_ui().owns_ui(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_pipeline_ending_during_a_new_recording_keeps_the_ui() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        let a = ui.begin_pipeline();
        ui.begin_session();

        assert_eq!(ui.end_pipeline(a), UiSettle::Keep);
    }

    #[test]
    fn current_session_ending_before_an_older_one_shows_working_then_idle() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        let a = ui.begin_pipeline();
        ui.begin_session();
        let b = ui.begin_pipeline();

        assert_eq!(ui.end_pipeline(b), UiSettle::ShowWorking);
        assert_eq!(ui.end_pipeline(a), UiSettle::Idle);
    }

    #[test]
    fn abandoning_a_recording_with_a_pipeline_in_flight_shows_working() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        let a = ui.begin_pipeline();
        ui.begin_session();

        assert_eq!(ui.abandon_session(), UiSettle::ShowWorking);
        assert_eq!(ui.end_pipeline(a), UiSettle::Idle);
    }

    #[test]
    fn abandoning_the_only_recording_goes_idle() {
        let mut ui = PipelineUi::default();
        ui.begin_session();

        assert_eq!(ui.abandon_session(), UiSettle::Idle);
    }

    #[test]
    fn after_cancel_all_only_the_last_pipeline_settles_to_idle() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        let a = ui.begin_pipeline();
        ui.begin_session();
        let b = ui.begin_pipeline();

        ui.cancel_all();

        assert_eq!(ui.end_pipeline(a), UiSettle::Keep);
        assert_eq!(ui.end_pipeline(b), UiSettle::Idle);
    }

    #[test]
    fn the_last_of_two_pipelines_is_idle_in_either_order() {
        let setup = || {
            let mut ui = PipelineUi::default();
            ui.begin_session();
            let a = ui.begin_pipeline();
            ui.begin_session();
            let b = ui.begin_pipeline();
            (ui, a, b)
        };

        let (mut ui, a, b) = setup();
        ui.end_pipeline(a);
        assert_eq!(ui.end_pipeline(b), UiSettle::Idle);

        let (mut ui, a, b) = setup();
        ui.end_pipeline(b);
        assert_eq!(ui.end_pipeline(a), UiSettle::Idle);
    }

    #[test]
    fn a_new_session_clears_the_cancelled_state() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        let a = ui.begin_pipeline();
        ui.cancel_all();
        ui.begin_session();

        assert_eq!(ui.abandon_session(), UiSettle::ShowWorking);
        assert_eq!(ui.end_pipeline(a), UiSettle::Idle);
    }

    #[test]
    fn only_the_newest_living_session_owns_the_ui() {
        let mut ui = PipelineUi::default();
        let a = ui.begin_session();
        assert!(ui.owns_ui(a));

        ui.begin_pipeline();
        let b = ui.begin_session();
        assert!(!ui.owns_ui(a));
        assert!(ui.owns_ui(b));

        ui.abandon_session();
        assert!(!ui.owns_ui(b));
    }

    #[test]
    fn cancel_all_ends_ownership() {
        let mut ui = PipelineUi::default();
        let a = ui.begin_session();
        ui.begin_pipeline();

        ui.cancel_all();

        assert!(!ui.owns_ui(a));
    }

    #[test]
    fn first_recording_has_no_backlog() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        assert_eq!(ui.backlog(), 0);

        ui.begin_pipeline();
        assert_eq!(ui.backlog(), 0, "its own pipeline is the one on display");
    }

    #[test]
    fn recording_counts_every_pipeline_ahead_of_it() {
        let mut ui = PipelineUi::default();
        let a = ui.begin_session();
        ui.begin_pipeline();
        ui.begin_session();
        assert_eq!(ui.backlog(), 1);

        ui.begin_pipeline();
        ui.begin_session();
        assert_eq!(ui.backlog(), 2);

        ui.end_pipeline(a);
        assert_eq!(ui.backlog(), 1);
    }

    #[test]
    fn stopped_recording_stops_counting_itself() {
        let mut ui = PipelineUi::default();
        let a = ui.begin_session();
        ui.begin_pipeline();
        let b = ui.begin_session();
        ui.begin_pipeline();
        assert_eq!(ui.backlog(), 1);

        ui.end_pipeline(a);
        assert_eq!(ui.backlog(), 0);
        ui.end_pipeline(b);
        assert_eq!(ui.backlog(), 0);
    }

    #[test]
    fn abandoned_recording_leaves_only_what_shows_as_working() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        ui.begin_pipeline();
        ui.begin_session();
        assert_eq!(ui.backlog(), 1);

        ui.abandon_session();
        assert_eq!(ui.backlog(), 0, "the pill itself shows the one left");
    }

    #[test]
    fn cancel_all_clears_the_backlog() {
        let mut ui = PipelineUi::default();
        ui.begin_session();
        ui.begin_pipeline();
        ui.begin_session();
        ui.begin_pipeline();

        ui.cancel_all();

        assert_eq!(ui.backlog(), 0);
    }
}
