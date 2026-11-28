//! DMA peripheral cleanup and finite pre/post-DMA register observation.
pub(super) trait Io {
    fn busy(&self) -> bool;
    fn stop(&self);
}

pub(super) fn wait_idle(io: &impl Io, polls: usize) -> bool {
    for _ in 0..polls {
        if !io.busy() {
            return true;
        }
    }
    false
}

pub(super) trait RxIo {
    fn pending(&self) -> bool;
    fn discard(&self);
}

/// At most `discards` data/status clear sequences; one final status observation.
pub(super) fn drain_rx(io: &impl RxIo, discards: usize) -> bool {
    for _ in 0..discards {
        if !io.pending() {
            return true;
        }
        io.discard();
    }
    !io.pending()
}

pub(super) struct Cleanup<I: Io>(I);

impl<I: Io> Cleanup<I> {
    pub(super) fn new(io: I) -> Self {
        Self(io)
    }
}

impl<I: Io> Drop for Cleanup<I> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    struct Model {
        remaining: Cell<usize>,
        reads: Cell<usize>,
        stopped: Cell<bool>,
    }
    impl Model {
        fn new(remaining: usize) -> Self {
            Self {
                remaining: Cell::new(remaining),
                reads: Cell::new(0),
                stopped: Cell::new(false),
            }
        }
    }
    impl Io for &Model {
        fn busy(&self) -> bool {
            self.reads.set(self.reads.get() + 1);
            let n = self.remaining.get();
            self.remaining.set(n.saturating_sub(1));
            n != 0
        }
        fn stop(&self) {
            self.stopped.set(true);
        }
    }

    #[test]
    fn busy_wait_finishes_or_consumes_only_its_budget() {
        let fast = Model::new(2);
        assert!(wait_idle(&&fast, 8));
        assert_eq!(fast.reads.get(), 3);
        let stuck = Model::new(usize::MAX);
        assert!(!wait_idle(&&stuck, 32));
        assert_eq!(stuck.reads.get(), 32);
    }

    struct RxModel {
        stale: Cell<usize>,
        clears: Cell<usize>,
        stuck: bool,
    }
    impl RxIo for &RxModel {
        fn pending(&self) -> bool {
            self.stuck || self.stale.get() != 0
        }
        fn discard(&self) {
            self.clears.set(self.clears.get() + 1);
            self.stale.set(self.stale.get().saturating_sub(1));
        }
    }

    #[test]
    fn stale_receive_drains_once_and_stuck_receive_has_a_finite_budget() {
        let stale = RxModel {
            stale: Cell::new(1),
            clears: Cell::new(0),
            stuck: false,
        };
        assert!(drain_rx(&&stale, 16));
        assert_eq!(stale.clears.get(), 1);
        assert!(drain_rx(&&stale, 16));
        assert_eq!(stale.clears.get(), 1);
        let stuck = RxModel {
            stale: Cell::new(0),
            clears: Cell::new(0),
            stuck: true,
        };
        assert!(!drain_rx(&&stuck, 16));
        assert_eq!(stuck.clears.get(), 16);
    }

    #[test]
    fn error_return_still_cleans_peripheral() {
        let io = Model::new(usize::MAX);
        let result = (|| {
            let _cleanup = Cleanup::new(&io);
            if !wait_idle(&&io, 8) {
                return Err(());
            }
            Ok(())
        })();
        assert_eq!(result, Err(()));
        assert!(io.stopped.get());
    }

    #[test]
    fn cancelled_await_cleans_peripheral_before_future_is_released() {
        use core::future::Future;
        use core::task::{Context, Poll, Waker};
        let io = Model::new(1);
        let mut future = Box::pin(async {
            let _cleanup = Cleanup::new(&io);
            core::future::pending::<()>().await;
        });
        assert_eq!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
        assert!(!io.stopped.get());
        drop(future);
        assert!(io.stopped.get());
    }
}
