//! `usb status`: USB control state, independent of frame admission and of the NCM
//! alternate setting.
use super::*;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

pub(crate) static STATE: State = State::new();
/// Control flags, then the bus resets and suspends the board saw since boot and the time of
/// the last of each (ms since boot): when a host loses the board, they tell whether the board
/// saw the bus go too.
pub(crate) struct State(AtomicU32, [AtomicU32; 4]);
impl State {
    const fn new() -> Self {
        Self(AtomicU32::new(0), [const { AtomicU32::new(0) }; 4])
    }
    fn event(&self, index: usize, now: u32) {
        let count = &self.1[index];
        count.store(count.load(Relaxed).wrapping_add(1), Relaxed);
        self.1[index + 1].store(now, Relaxed);
    }
    // USB callbacks share the executor; no interrupt writes these flags.
    fn flag(&self, bit: u32, set: bool) {
        let old = self.0.load(Relaxed);
        self.0
            .store(if set { old | bit } else { old & !bit }, Relaxed);
    }
    pub(crate) fn enabled(&self, enabled: bool) {
        if enabled {
            self.flag(1, true);
        } else {
            self.clear();
        }
    }
    // Configuration and suspend go; the controller stays initialized.
    fn clear(&self) {
        self.0.store(self.0.load(Relaxed) & 1, Relaxed);
    }
    pub(crate) fn reset(&self, now: u32) {
        self.clear();
        self.event(0, now);
    }
    pub(crate) fn configured(&self, configured: bool) {
        self.flag(2, configured);
    }
    pub(crate) fn suspended(&self, suspended: bool, now: u32) {
        self.flag(4, suspended);
        if suspended {
            self.event(2, now);
        }
    }
    #[inline(never)]
    #[optimize(size)]
    fn write(&self, out: &mut Response, now: u32) -> fmt::Result {
        let flags = self.0.load(Relaxed);
        let [resets, reset_ms, suspends, suspend_ms] = self.1.each_ref().map(|v| v.load(Relaxed));
        write!(
            out,
            "stat usb.initialized {}\r\nstat usb.session.active {}\r\nstat usb.bus-resets {resets}\r\nstat usb.bus-reset-ms {reset_ms}\r\nstat usb.suspends {suspends}\r\nstat usb.suspend-ms {suspend_ms}\r\nstat usb.now-ms {now}\r\nusb status end\r\n",
            u8::from(flags & 1 != 0),
            u8::from(flags & 6 == 2)
        )
    }
}

#[inline(never)]
#[optimize(size)]
pub(super) fn write_reply(command: Command, out: &mut Response) -> fmt::Result {
    match command {
        Command::UsbStatus => STATE.write(out, crate::system::now_ms() as u32),
        Command::UsbError => out.write_str("usb status err arg\r\n"),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ready_tracks_configuration_and_suspend_not_ncm_alt() {
        let state = State::new();
        for (event, expected) in [
            (0, 0),
            (1, 1),
            (2, 3),
            (3, 7),
            (4, 3),
            (5, 1),
            (2, 3),
            (6, 1),
        ] {
            match event {
                1 => state.enabled(true),
                2 => state.configured(true),
                3 => state.suspended(true, 30),
                4 => state.suspended(false, 40),
                5 => state.reset(50),
                6 => state.enabled(false),
                _ => (),
            }
            assert_eq!(state.0.load(Relaxed), expected);
        }
        state.configured(true);
        state.configured(false);
        assert_eq!(state.0.load(Relaxed), 1);
        // One suspend at 30 ms, one bus reset at 50 ms, reported next to the time now.
        let mut out = Response::new();
        state.write(&mut out, 70).unwrap();
        let text = core::str::from_utf8(out.bytes()).unwrap();
        assert!(text.contains("stat usb.bus-resets 1\r\nstat usb.bus-reset-ms 50\r\nstat usb.suspends 1\r\nstat usb.suspend-ms 30\r\nstat usb.now-ms 70\r\nusb status end"), "{text}");
        let mut parser = Parser::new();
        for (line, command) in [
            (b"!usb status\n".as_slice(), Command::UsbStatus),
            (b"!usb status extra\n".as_slice(), Command::UsbError),
            (b"!usb stats\n".as_slice(), Command::Unsupported),
        ] {
            let got = line.iter().filter_map(|b| parser.push(*b)).last();
            assert_eq!(got, Some(command));
        }
    }
}
