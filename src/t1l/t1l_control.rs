//! T1L admin requests, one pending at a time, and the background PHY observation.
//! Only the PHY task performs PHY transactions.
use crate::slot::Slot;
use crate::{
    dp83::{self, Port, Profile, Register},
    rmii_recovery::{Counter, Counters},
    t1l_config::{Config, Observation, Snapshot},
};
use core::cell::Cell;
pub struct Control {
    snapshot: Cell<Snapshot>,
    ready: Cell<bool>,
    persistence: Cell<Option<&'static dyn crate::settings_runtime::Persistence>>,
    requests: Slot<Config>,
    replies: Slot<bool>,
    observation_epoch: Cell<u32>,
}
impl Control {
    pub const fn new() -> Self {
        Self {
            snapshot: Cell::new(Snapshot::EMPTY),
            ready: Cell::new(false),
            persistence: Cell::new(None),
            requests: Slot::new(),
            replies: Slot::new(),
            observation_epoch: Cell::new(0),
        }
    }
    pub(crate) fn bind_settings(
        &self,
        settings: &'static dyn crate::settings_runtime::Persistence,
    ) {
        assert!(self.persistence.replace(Some(settings)).is_none());
    }
    pub fn load(&self, bytes: [u8; 2]) -> bool {
        let Some(c) = Config::decode(bytes) else {
            return false;
        };
        assert!(!self.ready.get());
        let mut s = self.snapshot.get();
        s.wanted = c;
        self.snapshot.set(s);
        true
    }
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.get()
    }
    pub fn booted(&self, id: u32) {
        let mut s = self.snapshot.get();
        s.id = id;
        s.applied = s.wanted;
        self.snapshot.set(s);
        self.ready.set(true);
    }
    pub fn submit(&self, c: Config) -> Result<(), &'static str> {
        if !c.valid() {
            return Err("invalid");
        }
        if !self.ready.get() {
            return Err("unavailable");
        }
        if !self.requests.is_empty() || !self.replies.is_empty() {
            return Err("busy");
        }
        let mut s = self.snapshot.get();
        s.wanted = c;
        s.pending = true;
        s.failed = false;
        self.snapshot.set(s);
        self.requests.put(c);
        Ok(())
    }
    pub async fn wait_request(&self) {
        core::future::poll_fn(|cx| self.requests.poll_full(cx)).await;
    }
    pub async fn completed(&self) -> bool {
        self.replies.wait().await
    }
    /// Take the reply of a request whose console connection went away.
    pub async fn drain(&self) {
        if !self.requests.is_empty() || !self.replies.is_empty() {
            self.replies.wait().await;
        }
    }
    fn finish(&self, ok: bool) {
        let c = self.requests.take().unwrap();
        let mut s = self.snapshot.get();
        s.pending = false;
        s.failed = !ok;
        s.observation.invalidate();
        self.observation_epoch
            .set(self.observation_epoch.get().wrapping_add(1));
        if ok {
            s.applied = c;
            if let Some(settings) = self.persistence.get() {
                settings.t1l_applied(c);
            }
        } else {
            s.wanted = s.applied;
        }
        self.snapshot.set(s);
        self.replies.put(ok);
    }
    pub async fn service<P: Port>(&self, p: &mut P, profile: &mut Profile, stats: &Counters) {
        let Some(c) = self.requests.peek() else {
            return;
        };
        stats.set(Counter::RepairLeft, 3);
        stats.set(Counter::Unrepaired, 0);
        let result = profile.apply(p, c).await;
        if let Err(error) = &result {
            dp83::count_io(error, stats);
        }
        self.finish(result.is_ok());
    }
}
static mut CONTROL: Control = Control::new();
pub fn control() -> &'static Control {
    // SAFETY: only the thread-mode executor uses this object; no interrupt handler does.
    unsafe { &*core::ptr::addr_of!(CONTROL) }
}
// One background PHY read (audit, quality or status) per period; the carrier read has
// its own deadline.
pub const BACKGROUND_MS: u64 = 62;
const STATUS_REGISTERS: [Register; 5] = [
    Register::Mmd(7, 0x200),
    Register::Mmd(7, 0x201),
    Register::Mmd(31, 0x60c),
    Register::Mmd(7, 0x20f),
    Register::Mmd(1, 0x8f6),
];
pub struct Observer {
    status_at: Option<u64>,
    quality_at: u64,
    words: [u16; 5],
    index: usize,
    valid: bool,
    next: u64,
    epoch: u32,
}
impl Observer {
    pub fn new(now: u64) -> Self {
        Self {
            status_at: None,
            quality_at: now,
            words: [0; 5],
            index: 0,
            valid: true,
            next: now,
            epoch: 0,
        }
    }
    pub fn deadline(&self) -> u64 {
        self.next
    }
    pub async fn step<P: Port>(
        &mut self,
        p: &mut P,
        control: &Control,
        profile: &mut Profile,
        stats: &Counters,
        now: u64,
        up: bool,
        link_valid: bool,
    ) {
        let mut s = control.snapshot.get();
        if s.observation.up != up || !link_valid || self.epoch != control.observation_epoch.get() {
            self.epoch = control.observation_epoch.get();
            s.observation.invalidate();
            s.observation.up = up;
            self.status_at = None;
            self.index = 0;
            self.valid = true;
            control.snapshot.set(s);
        }
        if now < self.next {
            return;
        }
        self.next = now.saturating_add(BACKGROUND_MS);
        // A partial status sweep keeps its index, but an incomplete set is never
        // published as valid.
        if profile.due(now) {
            profile.step(p, now, stats).await;
            return;
        }
        if s.observation.valid && up && now.saturating_sub(self.quality_at) >= 2000 {
            self.quality_at = now;
            s.observation.mse = match dp83::read_async(p, Register::Mmd(31, 0xa85)).await {
                Ok(v) => {
                    s.observation.mse_raw = v;
                    Some(v)
                }
                Err(e) => {
                    dp83::count_io(&e, stats);
                    None
                }
            };
        } else if link_valid
            && (self.index != 0
                || self
                    .status_at
                    .is_none_or(|at| now.saturating_sub(at) >= if up { 5000 } else { 1000 }))
        {
            match dp83::read_async(p, STATUS_REGISTERS[self.index]).await {
                Ok(v) => self.words[self.index] = v,
                Err(e) => {
                    self.valid = false;
                    dp83::count_io(&e, stats);
                }
            }
            self.index += 1;
            if self.index == STATUS_REGISTERS.len() {
                self.index = 0;
                self.status_at = Some(now);
                let previous = s.observation;
                s.observation = Observation::decode(s.applied, up, Some(self.words), previous.mse);
                if up {
                    s.observation.mse_raw = previous.mse_raw;
                }
                if !self.valid {
                    s.observation.valid = false;
                    s.observation.role = 0;
                    s.observation.level = None;
                    s.observation.mse = None;
                }
                self.valid = true;
            }
        }
        // An admin request can arrive during MDIO. Publish only observations.
        let mut current = control.snapshot.get();
        current.observation = s.observation;
        control.snapshot.set(current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::{Context, Poll, Waker};
    struct Phy {
        pause: bool,
        fail_mse: bool,
        reads: usize,
    }
    impl Port for Phy {
        type Error = ();
        fn read22(&mut self, _: u8) -> Result<u16, ()> {
            Ok(0)
        }
        fn write22(&mut self, _: u8, _: u16) -> Result<(), ()> {
            Ok(())
        }
        async fn delay_ms(&mut self, _: u64) {}
        async fn read22_async(&mut self, r: u8) -> Result<u16, ()> {
            self.reads += 1;
            core::future::poll_fn(|cx| {
                if self.pause {
                    self.pause = false;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            if r == 14 && self.fail_mse {
                Err(())
            } else {
                Ok(match r {
                    0x17 => 0xa1,
                    0x18 => 0x400,
                    _ => 7,
                })
            }
        }
    }
    fn run<T>(f: impl core::future::Future<Output = T>) -> T {
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("unexpected pause"),
        }
    }
    #[test]
    fn status_sweep_starts_one_mmd_per_62ms_and_publishes_only_a_complete_sample() {
        let c = Control::new();
        c.booted(0x20000181);
        let stats = Counters::new();
        let mut o = Observer::new(0);
        let mut profile = Profile::new(1_000_000);
        let mut p = Phy {
            pause: false,
            fail_mse: false,
            reads: 0,
        };
        run(o.step(&mut p, &c, &mut profile, &stats, 0, true, true));
        assert_eq!(
            p.reads, 1,
            "five background reads must not start in one burst"
        );
        for now in 1..62 {
            run(o.step(&mut p, &c, &mut profile, &stats, now, true, true));
        }
        assert_eq!(p.reads, 1);
        assert!(!c.snapshot().observation.valid);
        for (count, now) in [(2, 62), (3, 124), (4, 186), (5, 248)] {
            run(o.step(&mut p, &c, &mut profile, &stats, now, true, true));
            assert_eq!(p.reads, count);
            assert_eq!(c.snapshot().observation.valid, count == 5);
        }
        run(o.step(&mut p, &c, &mut profile, &stats, 5247, true, true));
        assert_eq!(p.reads, 6); // quality is due first
        run(o.step(&mut p, &c, &mut profile, &stats, 5309, true, true));
        assert_eq!(p.reads, 7);
    }
    #[test]
    fn audits_quality_and_status_share_one_background_cadence() {
        let c = Control::new();
        c.booted(0x20000181);
        let stats = Counters::new();
        let mut o = Observer::new(0);
        let mut profile = Profile::new(0);
        let mut p = Phy {
            pause: false,
            fail_mse: false,
            reads: 0,
        };
        let mut previous = None;
        for now in 0..2200 {
            let before = p.reads;
            run(o.step(&mut p, &c, &mut profile, &stats, now, true, true));
            if p.reads != before {
                assert_eq!(p.reads, before + 1);
                if let Some(at) = previous {
                    assert!(now - at >= BACKGROUND_MS);
                }
                previous = Some(now);
            }
        }
        assert_eq!(p.reads, 8);
        assert!(c.snapshot().observation.valid);
        assert_eq!(c.snapshot().observation.mse, Some(7));
        assert_eq!(stats.snapshot()[Counter::ProfileBad as usize], 0);
    }
    #[test]
    fn applied_configuration_restarts_a_partial_sweep_without_mixing_samples() {
        let c = Control::new();
        c.booted(0x20000181);
        let stats = Counters::new();
        let mut o = Observer::new(0);
        let mut profile = Profile::new(1_000_000);
        let mut p = Phy {
            pause: false,
            fail_mse: false,
            reads: 0,
        };
        for now in [0, 62] {
            run(o.step(&mut p, &c, &mut profile, &stats, now, true, true));
        }
        c.submit(Config {
            role: 1,
            ..Config::DEFAULT
        })
        .unwrap();
        c.finish(true);
        for now in [124, 186, 248, 310] {
            run(o.step(&mut p, &c, &mut profile, &stats, now, true, true));
            assert!(!c.snapshot().observation.valid);
        }
        run(o.step(&mut p, &c, &mut profile, &stats, 372, true, true));
        assert!(c.snapshot().observation.valid);
        assert_eq!(c.snapshot().applied.role, 1);
        assert_eq!(p.reads, 7);
    }
    #[test]
    fn observation_yields_do_not_overwrite_an_admin_request() {
        let c = Control::new();
        c.booted(0x20000181);
        let stats = Counters::new();
        let mut observer = Observer::new(0);
        let mut profile = Profile::new(1_000_000);
        let mut phy = Phy {
            pause: true,
            fail_mse: false,
            reads: 0,
        };
        let wanted = Config {
            role: 1,
            ..Config::DEFAULT
        };
        {
            let mut observation =
                std::pin::pin!(observer.step(&mut phy, &c, &mut profile, &stats, 1, true, true));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(observation.as_mut().poll(&mut cx).is_pending());
            c.submit(wanted).unwrap();
            assert!(observation.as_mut().poll(&mut cx).is_ready());
        }
        assert_eq!(c.snapshot().wanted, wanted);
        assert!(c.snapshot().pending);
    }
    #[test]
    fn cache_expiry_and_quality_failure_never_invent_a_valid_sample() {
        let c = Control::new();
        c.booted(0x20000181);
        let stats = Counters::new();
        let mut observer = Observer::new(0);
        let mut profile = Profile::new(1_000_000);
        let mut phy = Phy {
            pause: false,
            fail_mse: false,
            reads: 0,
        };
        for now in [1, 63, 125, 187, 249] {
            run(observer.step(&mut phy, &c, &mut profile, &stats, now, true, true));
        }
        assert!(c.snapshot().observation.valid);
        let count = phy.reads;
        run(observer.step(&mut phy, &c, &mut profile, &stats, 1999, true, true));
        assert_eq!(phy.reads, count);
        run(observer.step(&mut phy, &c, &mut profile, &stats, 2000, true, true));
        assert_eq!(c.snapshot().observation.mse, None);
        run(observer.step(&mut phy, &c, &mut profile, &stats, 2061, true, true));
        assert_eq!(c.snapshot().observation.mse, Some(7));
        phy.fail_mse = true;
        run(observer.step(&mut phy, &c, &mut profile, &stats, 4061, true, true));
        assert_eq!(c.snapshot().observation.mse, None);
        assert_eq!(c.snapshot().observation.mse_raw, 7);
        assert!(c.snapshot().observation.valid);
        run(observer.step(&mut phy, &c, &mut profile, &stats, 4062, false, false));
        let s = c.snapshot().observation;
        assert!(!s.valid);
        assert!(!s.up);
        assert_eq!(s.mse, None);
    }
    // The PHY task waits for its next timer or a console request: a request wakes it at once,
    // not at its next carrier check up to 250 ms later, whatever the traffic.
    #[test]
    fn a_console_request_wakes_the_phy_task_at_once() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };
        struct Wakes(AtomicU32);
        impl std::task::Wake for Wakes {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let c = Control::new();
        c.booted(0x20000181);
        let wakes = Arc::new(Wakes(AtomicU32::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut wait = std::pin::pin!(c.wait_request());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        c.submit(Config {
            role: 1,
            ..Config::DEFAULT
        })
        .unwrap();
        assert!(
            wakes.0.load(Ordering::Relaxed) > 0,
            "the request wakes the task"
        );
        assert!(wait.as_mut().poll(&mut cx).is_ready());
    }
}

#[cfg(test)]
#[test]
fn persistence_tracks_only_the_applied_t1l_configuration() {
    let fixture = crate::settings_flash::tests::runtime_tests::Fixture::new();
    let settings = Box::leak(Box::new(fixture.load()));
    let before = settings.config();
    let control = Control::new();
    control.bind_settings(settings);
    control.booted(1);
    let wanted = Config {
        role: 1,
        ..Config::DEFAULT
    };
    control.submit(wanted).unwrap();
    control.finish(false);
    assert_eq!(settings.config(), before);
    control.replies.take().unwrap();
    control.submit(wanted).unwrap();
    control.finish(true);
    assert_eq!(settings.config(), before.with_t1l(wanted.encode()));
}
