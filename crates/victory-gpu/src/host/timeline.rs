//! One numbering of the host's submissions over two host queues
//! (`VICTORY_ASYNC_QUEUE=1`): the direct queue and a compute queue for the
//! title's compute work, so that the card runs that work beside the drawing
//! as the console does.
//!
//! Why: in a world frame on an RTX 3060 the card was 100% busy, 97 ms a frame
//! of the title's work, of which about 48 ms its compute queues' and 40 ms
//! mesh draws, all one after the other on the one host queue (runs
//! 2026-11-28 15:33 and 17:12). The two-queue plan of the same runs put all
//! nine compute submissions a frame on a compute queue, behind 13 waits.
//!
//! Every submission keeps its one number `n` (the host's `submitted`), as
//! with one queue. A submission run on the direct queue signals the direct
//! fence with `n`, one run on the compute queue the compute fence with `n`:
//! each fence only rises. "Everything up to `n` has run" is then the direct
//! fence at the last direct number up to `n` and the compute fence at the
//! last compute number up to `n` ([`Timeline::through`]). The flights are
//! still landed in their order; only the card runs them side by side.
//!
//! The book is pure (no D3D12): the host keeps it under its submission lock.

use std::collections::VecDeque;

/// A host queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Queue {
    Direct,
    Compute,
}

/// The numbers sent on each queue, lately, in order.
#[derive(Default, Debug)]
pub(crate) struct Timeline {
    /// Compute numbers still possibly in the air, in order (direct ones are
    /// everything else).
    compute: VecDeque<u64>,
    /// The last number sent on each queue.
    last: [u64; 2],
}

/// What to wait for so that everything up to a number has run: the value
/// each fence must reach (0: nothing on that queue).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Through {
    pub(crate) direct: u64,
    pub(crate) compute: u64,
}

impl Timeline {
    /// Submission `n` was sent on `queue` (numbers rise).
    pub(crate) fn sent(&mut self, n: u64, queue: Queue) {
        match queue {
            Queue::Direct => self.last[0] = self.last[0].max(n),
            Queue::Compute => {
                self.last[1] = self.last[1].max(n);
                self.compute.push_back(n);
            }
        }
    }

    /// The last number sent on `queue`.
    pub(crate) fn last(&self, queue: Queue) -> u64 {
        self.last[queue as usize]
    }

    /// The queue submission `n` ran on, while it is remembered: compute if
    /// it is among the compute numbers in the air, else direct.
    pub(crate) fn queue_of(&self, n: u64) -> Queue {
        if self.compute.binary_search(&n).is_ok() { Queue::Compute } else { Queue::Direct }
    }

    /// The fence values that say everything up to `n` has run.
    pub(crate) fn through(&self, n: u64) -> Through {
        // The last compute number at or below `n`.
        let compute = match self.compute.binary_search(&n) {
            Ok(i) => self.compute[i],
            Err(0) => 0,
            Err(i) => self.compute[i - 1],
        };
        // The last direct number at or below `n`: `n` itself unless it is a
        // compute one; then the highest number below it that is not.
        let mut direct = n.min(self.last[0]);
        while direct > 0 && self.compute.binary_search(&direct).is_ok() {
            direct -= 1;
        }
        Through { direct, compute }
    }

    /// The compute fence has reached `completed`: numbers up to it are let go.
    pub(crate) fn compute_done(&mut self, completed: u64) {
        while self.compute.front().is_some_and(|&n| n <= completed) {
            self.compute.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_queue_is_the_numbering_as_before() {
        let mut t = Timeline::default();
        for n in 1..=5 {
            t.sent(n, Queue::Direct);
        }
        assert_eq!(t.through(4), Through { direct: 4, compute: 0 });
        assert_eq!(t.queue_of(3), Queue::Direct);
    }

    #[test]
    fn a_wait_through_n_names_each_queues_last_number_up_to_it() {
        let mut t = Timeline::default();
        t.sent(1, Queue::Direct);
        t.sent(2, Queue::Compute);
        t.sent(3, Queue::Direct);
        t.sent(4, Queue::Compute);
        t.sent(5, Queue::Compute);
        t.sent(6, Queue::Direct);
        assert_eq!(t.through(1), Through { direct: 1, compute: 0 });
        assert_eq!(t.through(2), Through { direct: 1, compute: 2 });
        assert_eq!(t.through(3), Through { direct: 3, compute: 2 });
        assert_eq!(t.through(5), Through { direct: 3, compute: 5 });
        assert_eq!(t.through(6), Through { direct: 6, compute: 5 });
        assert_eq!(t.queue_of(4), Queue::Compute);
        assert_eq!(t.queue_of(6), Queue::Direct);
        assert_eq!((t.last(Queue::Direct), t.last(Queue::Compute)), (6, 5));
    }

    #[test]
    fn compute_numbers_that_ran_are_let_go_and_waits_stay_right() {
        let mut t = Timeline::default();
        t.sent(1, Queue::Compute);
        t.sent(2, Queue::Direct);
        t.sent(3, Queue::Compute);
        t.compute_done(1);
        // 1 ran: through(2) needs nothing more of the compute queue than 1,
        // which has been reached; 0 means nothing to wait for.
        assert_eq!(t.through(2), Through { direct: 2, compute: 0 });
        assert_eq!(t.through(3), Through { direct: 2, compute: 3 });
        t.compute_done(3);
        assert_eq!(t.through(3), Through { direct: 2, compute: 0 });
    }
}
