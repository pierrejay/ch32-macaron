//! T1S termination relay commands. The relay is bistable: its state is the last pulse
//! sent, not a measured contact.
use core::fmt::{self, Write};
pub trait Pins {
    fn drive(&mut self, set: bool, reset: bool);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unknown,
    Off,
    On,
}
impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Off => "off",
            Self::On => "on",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Status,
    Stats,
    Set(bool),
    Arg(&'static str),
    Unknown,
}
pub fn parse(words: &[&str]) -> Command {
    match words {
        ["status"] => Command::Status,
        ["stats"] => Command::Stats,
        ["on"] => Command::Set(true),
        ["off"] => Command::Set(false),
        ["status", ..] => Command::Arg("status"),
        ["stats", ..] => Command::Arg("stats"),
        ["on", ..] => Command::Arg("on"),
        ["off", ..] => Command::Arg("off"),
        _ => Command::Unknown,
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub state: State,
    pub busy: bool,
    pub pulses: u32,
    pub refused: u32,
}
pub struct Control(core::cell::Cell<Snapshot>);
impl Control {
    pub const fn new() -> Self {
        Self(core::cell::Cell::new(Snapshot {
            state: State::Unknown,
            busy: false,
            pulses: 0,
            refused: 0,
        }))
    }
    pub fn submit(&self, on: bool, send: impl FnOnce(bool)) -> bool {
        let mut s = self.0.get();
        if s.busy {
            s.refused = s.refused.wrapping_add(1);
            self.0.set(s);
            return false;
        }
        s.busy = true;
        s.state = State::Unknown;
        self.0.set(s);
        send(on);
        true
    }
    pub fn restore(&self, value: u8, send: impl FnOnce(bool)) {
        if value != 0 {
            self.submit(value == 2, send);
        }
    }
    pub async fn pulse<F: core::future::Future<Output = ()>>(
        &self,
        pins: &mut impl Pins,
        on: bool,
        delay: impl FnOnce() -> F,
    ) {
        pins.drive(on, !on);
        delay().await;
        pins.drive(false, false);
        self.finished(on);
    }
    pub fn finished(&self, on: bool) {
        let mut s = self.0.get();
        s.state = if on { State::On } else { State::Off };
        s.busy = false;
        s.pulses = s.pulses.wrapping_add(1);
        self.0.set(s);
    }
    pub fn reset_stats(&self) {
        let mut s = self.0.get();
        s.pulses = 0;
        s.refused = 0;
        self.0.set(s);
    }
    pub fn snapshot(&self) -> Snapshot {
        self.0.get()
    }
    pub fn execute(
        &self,
        cmd: Command,
        out: &mut impl Write,
        send: impl FnOnce(bool),
    ) -> Result<Option<u8>, fmt::Error> {
        let mut saved = None;
        let s = self.snapshot();
        match cmd {
            Command::Status => write!(
                out,
                "term state {}{}\r\n",
                s.state.name(),
                if s.busy { " pulsing" } else { "" }
            )?,
            Command::Stats => write!(
                out,
                "stat term.state {}\r\nstat term.pulsing {}\r\nstat term.pulse-ms 20\r\nstat term.pulses {}\r\nstat term.refused {}\r\nterm stats end\r\n",
                s.state.name(),
                u8::from(s.busy),
                s.pulses,
                s.refused
            )?,
            Command::Set(on) => {
                let verb = if on { "on" } else { "off" };
                if self.submit(on, send) {
                    saved = Some(if on { 2 } else { 1 });
                    write!(out, "term {verb} pulsing 20\r\n")?;
                } else {
                    write!(out, "term {verb} err busy\r\n")?;
                }
            }
            Command::Arg(verb) => write!(out, "term {verb} err arg\r\n")?,
            Command::Unknown => out.write_str("term err unknown\r\n")?,
        }
        Ok(saved)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use core::{
        cell::Cell,
        future::Future,
        task::{Context, Poll, Waker},
    };
    #[derive(Default)]
    struct Gpio(bool, bool, usize);
    impl Pins for Gpio {
        fn drive(&mut self, a: bool, b: bool) {
            assert!(!(a && b));
            self.0 = a;
            self.1 = b;
            self.2 += usize::from(a || b);
        }
    }
    #[test]
    fn unset_boot_and_reads_never_enqueue_or_pulse() {
        let c = Control::new();
        c.restore(0, |_| panic!("unset"));
        for cmd in [Command::Status, Command::Stats] {
            assert_eq!(
                c.execute(cmd, &mut String::new(), |_| panic!("read")),
                Ok(None)
            );
        }
        assert_eq!(
            c.snapshot(),
            Snapshot {
                state: State::Unknown,
                busy: false,
                pulses: 0,
                refused: 0
            }
        );
    }
    #[test]
    fn async_pulse_refuses_overlap_and_restoration_uses_the_same_queue() {
        for stored in [1, 2, 255] {
            let c = Control::new();
            let queue = Cell::new(None);
            let pins = core::cell::RefCell::new(Gpio::default());
            c.restore(stored, |on| queue.set(Some(on)));
            assert!(c.snapshot().busy);
            let on = queue.take().unwrap();
            let now = Cell::new(0);
            let delay = core::future::poll_fn(|_| {
                if now.get() >= 20 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            let mut gpio = pins.borrow_mut();
            let mut pulse = std::pin::pin!(c.pulse(&mut *gpio, on, || delay));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(pulse.as_mut().poll(&mut cx).is_pending());
            assert!(!c.submit(!on, |_| panic!("overlap")));
            now.set(19);
            assert!(pulse.as_mut().poll(&mut cx).is_pending());
            now.set(20);
            assert!(pulse.as_mut().poll(&mut cx).is_ready());
            assert_eq!(
                c.snapshot(),
                Snapshot {
                    state: if on { State::On } else { State::Off },
                    busy: false,
                    pulses: 1,
                    refused: 1
                }
            );
            c.reset_stats();
            assert_eq!(c.snapshot().pulses, 0);
            assert_eq!(c.snapshot().refused, 0);
        }
    }
}
