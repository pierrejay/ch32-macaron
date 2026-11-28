//! Reboot requests. Only the reboot task waits, for a 100 ms USB grace, before resetting.
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, signal::Signal};

pub struct Reboot {
    requests: Signal<NoopRawMutex, ()>,
}
impl Default for Reboot {
    fn default() -> Self {
        Self::new()
    }
}
impl Reboot {
    pub const fn new() -> Self {
        Self {
            requests: Signal::new(),
        }
    }
    pub fn request(&self, blocked: bool, prepare: impl FnOnce() -> bool) -> bool {
        if blocked || !prepare() {
            return false;
        }
        self.requests.signal(());
        true
    }
    pub async fn run_with<F: core::future::Future<Output = ()>>(
        &self,
        sleep: impl Fn(u32) -> F,
        blocked: impl Fn() -> bool,
        prepare: impl Fn() -> bool,
        reset: impl Fn(),
        cancelled: impl Fn(),
    ) -> ! {
        loop {
            self.requests.wait().await;
            // Another request during the grace period starts it again.
            while embassy_futures::select::select(self.requests.wait(), sleep(100))
                .await
                .is_first()
            {}
            if blocked() || !prepare() {
                cancelled();
            } else {
                reset();
            }
        }
    }
}
