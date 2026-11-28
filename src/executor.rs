//! One cooperative thread executor, using the platform spin loop.
#[cfg(not(test))]
type PlatformExecutor = embassy_executor::Executor;
#[cfg(not(test))]
pub struct Executor {
    inner: PlatformExecutor,
}
#[cfg(not(test))]
impl Executor {
    pub fn new() -> Self {
        Self {
            inner: PlatformExecutor::new(),
        }
    }
    pub fn run(&'static mut self, init: impl FnOnce(embassy_executor::Spawner)) -> ! {
        self.inner.run(init)
    }
}
