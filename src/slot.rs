//! Single-value hand-offs between tasks of the one executor. IRQs never touch them.
use core::{
    cell::Cell,
    future::poll_fn,
    task::{Context, Poll, Waker},
};

/// At most one value between two tasks, and the waker of the side waiting for it.
pub(crate) struct Slot<T: Copy> {
    value: Cell<Option<T>>,
    waker: Cell<Option<Waker>>,
}
impl<T: Copy> Slot<T> {
    pub(crate) const fn new() -> Self {
        Self {
            value: Cell::new(None),
            waker: Cell::new(None),
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.value.get().is_none()
    }
    pub(crate) fn peek(&self) -> Option<T> {
        self.value.get()
    }
    pub(crate) fn take(&self) -> Option<T> {
        self.value.take()
    }
    /// Hands a value over; the slot must be empty.
    pub(crate) fn put(&self, value: T) {
        assert!(self.value.get().is_none());
        self.set(value);
    }
    /// Replaces any value not yet taken, like a signal: the latest wins.
    pub(crate) fn set(&self, value: T) {
        self.value.set(Some(value));
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
    pub(crate) fn poll_full(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.value.get().is_some() {
            return Poll::Ready(());
        }
        let waker = match self.waker.take() {
            Some(waker) if waker.will_wake(cx.waker()) => waker,
            _ => cx.waker().clone(),
        };
        self.waker.set(Some(waker));
        Poll::Pending
    }
    pub(crate) async fn wait(&self) -> T {
        poll_fn(|cx| self.poll_full(cx)).await;
        self.value.take().unwrap()
    }
}
