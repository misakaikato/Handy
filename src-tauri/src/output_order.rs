//! The order dictations reach the cursor in.
//!
//! Each dictation takes a numbered ticket when its recording stops, on the
//! coordinator thread, so numbers follow speaking order. It outputs only while
//! its number is being served and no trigger key is down: a modifier the user
//! is holding could combine with the simulated paste or typing. Dropping a
//! ticket on any path (output done, failure, empty text, cancel, panic) moves
//! the line on, skipping numbers already dropped out of turn.

use log::warn;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use tokio::sync::watch;

/// Tickets issued and not yet served.
struct Line {
    next_ticket: u64,
    /// Dropped ahead of their turn.
    finished: BTreeSet<u64>,
}

/// What a waiting ticket watches.
#[derive(Clone, Copy)]
struct Gate {
    serving: u64,
    key_down: bool,
}

pub struct OutputOrder {
    line: Mutex<Line>,
    gate: watch::Sender<Gate>,
}

impl OutputOrder {
    pub fn new() -> Arc<Self> {
        let (gate, _) = watch::channel(Gate {
            serving: 1,
            key_down: false,
        });
        Arc::new(Self {
            line: Mutex::new(Line {
                next_ticket: 1,
                finished: BTreeSet::new(),
            }),
            gate,
        })
    }

    pub fn issue(self: &Arc<Self>) -> OutputTicket {
        let mut line = self.lock_line();
        let id = line.next_ticket;
        line.next_ticket += 1;
        OutputTicket {
            id,
            order: Arc::clone(self),
        }
    }

    /// Whether the coordinator believes a trigger key is down.
    pub fn set_key_down(&self, down: bool) {
        self.gate.send_if_modified(|gate| {
            let changed = gate.key_down != down;
            gate.key_down = down;
            changed
        });
    }

    fn lock_line(&self) -> MutexGuard<'_, Line> {
        // Runs in `OutputTicket::drop`, also while unwinding, where a second
        // panic would abort. The line stays consistent across a poison.
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, id: u64) {
        let mut line = self.lock_line();
        line.finished.insert(id);
        self.gate.send_modify(|gate| {
            while line.finished.remove(&gate.serving) {
                gate.serving += 1;
            }
        });
    }
}

/// A dictation's place in line, held until its output is done.
pub struct OutputTicket {
    id: u64,
    order: Arc<OutputOrder>,
}

impl OutputTicket {
    fn ready(&self, gate: &Gate) -> bool {
        gate.serving == self.id && !gate.key_down
    }

    /// It's this ticket's turn and no trigger key is down.
    pub fn may_output_now(&self) -> bool {
        self.ready(&self.order.gate.borrow())
    }

    /// Waits until [`may_output_now`](Self::may_output_now) holds.
    pub async fn wait_ready(&self) {
        let mut gate = self.order.gate.subscribe();
        if gate.wait_for(|gate| self.ready(gate)).await.is_err() {
            // `self.order` owns the sender, so it outlives this wait.
            warn!("Output order channel closed while waiting");
        }
    }
}

impl Drop for OutputTicket {
    fn drop(&mut self) {
        self.order.finish(self.id);
    }
}

/// The process's output line.
pub fn global() -> &'static Arc<OutputOrder> {
    static ORDER: OnceLock<Arc<OutputOrder>> = OnceLock::new();
    ORDER.get_or_init(OutputOrder::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::time::Duration;
    use tokio::time::timeout;

    const STILL_WAITING: Duration = Duration::from_millis(30);
    const WAKES_UP: Duration = Duration::from_secs(5);

    fn serving(order: &OutputOrder) -> u64 {
        order.gate.borrow().serving
    }

    async fn assert_waits_until(
        wait: impl Future<Output = ()>,
        release: impl FnOnce(),
        waiting_for: &str,
    ) {
        tokio::pin!(wait);
        assert!(
            timeout(STILL_WAITING, wait.as_mut()).await.is_err(),
            "must keep waiting for {waiting_for}"
        );
        release();
        timeout(WAKES_UP, wait.as_mut())
            .await
            .unwrap_or_else(|_| panic!("must finish after {waiting_for}"));
    }

    #[test]
    fn tickets_are_numbered_in_issue_order() {
        let order = OutputOrder::new();
        let first = order.issue();
        let second = order.issue();

        assert!(first.may_output_now());
        assert!(!second.may_output_now());
    }

    #[tokio::test]
    async fn second_ticket_waits_until_the_first_drops() {
        let order = OutputOrder::new();
        let first = order.issue();
        let second = order.issue();

        assert_waits_until(second.wait_ready(), || drop(first), "ticket 1 to drop").await;
        assert!(second.may_output_now());
    }

    #[test]
    fn dropping_out_of_turn_skips_the_number_once_reached() {
        let order = OutputOrder::new();
        let first = order.issue();
        let second = order.issue();
        let third = order.issue();

        drop(second);
        assert_eq!(serving(&order), 1, "ticket 1 is still being served");
        assert!(!third.may_output_now());

        drop(first);
        assert_eq!(serving(&order), 3, "ticket 2 already finished");
        assert!(third.may_output_now());
    }

    #[test]
    fn serving_passes_every_finished_ticket_when_the_last_one_drops() {
        let order = OutputOrder::new();
        let first = order.issue();
        let second = order.issue();

        drop(second);
        drop(first);

        assert_eq!(serving(&order), 3);
    }

    #[tokio::test]
    async fn key_down_holds_output_until_released() {
        let order = OutputOrder::new();
        let ticket = order.issue();

        order.set_key_down(true);
        assert!(!ticket.may_output_now());

        assert_waits_until(
            ticket.wait_ready(),
            || order.set_key_down(false),
            "the key to come up",
        )
        .await;
        assert!(ticket.may_output_now());
    }

    #[tokio::test]
    async fn wait_ready_returns_at_once_when_ready() {
        let order = OutputOrder::new();
        let ticket = order.issue();

        timeout(WAKES_UP, ticket.wait_ready())
            .await
            .expect("nothing to wait for");
    }

    #[test]
    fn a_panicking_holder_still_moves_the_line() {
        let order = OutputOrder::new();
        let first = order.issue();
        let second = order.issue();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = first;
            panic!("pipeline panic");
        }));

        assert!(unwound.is_err());
        assert!(second.may_output_now());
    }
}
