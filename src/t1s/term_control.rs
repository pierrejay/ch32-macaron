//! The T1S termination relay: a task owns its pins for the whole pulse; the console only
//! queues commands.
use crate::term::{Command, Snapshot};
#[cfg(not(test))]
mod relay {
    use super::*;
    use crate::term::Pins;
    use ch32_hal::gpio::{Level, Output, Speed};
    pub struct Gpio(Output<'static>, Output<'static>);
    impl Pins for Gpio {
        fn drive(&mut self, a: bool, b: bool) {
            self.0.set_level(a.into());
            self.1.set_level(b.into());
        }
    }
    // Only the cooperative thread executor accesses either object, never an ISR.
    static mut CONTROL: crate::term::Control = crate::term::Control::new();
    static mut COMMAND: crate::slot::Slot<bool> = crate::slot::Slot::new();
    fn command() -> &'static crate::slot::Slot<bool> {
        unsafe { &*core::ptr::addr_of!(COMMAND) }
    }
    fn control() -> &'static crate::term::Control {
        unsafe { &*core::ptr::addr_of!(CONTROL) }
    }
    pub fn access<T>(f: impl FnOnce(&crate::term::Control) -> T) -> T {
        f(control())
    }
    fn send(on: bool) {
        command().put(on);
    }
    pub fn execute(
        cmd: Command,
        out: &mut impl core::fmt::Write,
    ) -> Result<Option<u8>, core::fmt::Error> {
        access(|c| c.execute(cmd, out, send))
    }
    pub fn init(pins: crate::board::RelayPins, stored: u8, spawner: embassy_executor::Spawner) {
        let pins = Gpio(
            Output::new(pins.set, Level::Low, Speed::Low),
            Output::new(pins.reset, Level::Low, Speed::Low),
        );
        access(|c| c.restore(stored, send));
        spawner.spawn(term_task(pins).unwrap());
    }
    #[embassy_executor::task]
    async fn term_task(mut pins: Gpio) -> ! {
        loop {
            let on = command().wait().await;
            control()
                .pulse(&mut pins, on, || crate::system::after_ms(20))
                .await;
        }
    }
}
#[cfg(test)]
mod relay {
    use super::*;
    std::thread_local! {static CONTROL:crate::term::Control=const {crate::term::Control::new()};}
    pub fn access<T>(f: impl FnOnce(&crate::term::Control) -> T) -> T {
        CONTROL.with(f)
    }
    pub fn execute(
        cmd: Command,
        out: &mut impl core::fmt::Write,
    ) -> Result<Option<u8>, core::fmt::Error> {
        access(|c| c.execute(cmd, out, |_| {}))
    }
}
pub use relay::execute;
#[cfg(not(test))]
pub use relay::init;
pub fn snapshot() -> Snapshot {
    relay::access(|c| c.snapshot())
}
pub fn reset_stats() {
    relay::access(|c| c.reset_stats());
}

#[cfg(test)]
pub(crate) fn finish_test(on: bool) {
    relay::access(|c| c.finished(on));
}
