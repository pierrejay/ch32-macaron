//! Reset history and progress checks, independent of packet counts or USB activity.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
#[cfg(not(test))]
mod hardware;

pub const TIMEOUT_MS: u32 = 4000;
/// Heartbeat LED: 800 ms off then 200 ms on while the watchdog is fed, off otherwise.
#[derive(Default)]
pub struct Led {
    since: u32,
    on: bool,
}
impl Led {
    pub fn poll(&mut self, now: u32, fed: bool) -> bool {
        if !fed {
            self.on = false;
            self.since = now;
            return false;
        }
        if now.wrapping_sub(self.since) >= if self.on { 200 } else { 800 } {
            self.since = now;
            self.on = !self.on;
        }
        self.on
    }
}
pub const PROGRESS_MS: u32 = 1000;
/// Each owner must show progress of its own work; one task waking cannot vouch for another.
/// The value is the owner's place in `OWNERS` and its bit in `stale`, in every variant.
#[derive(Clone, Copy)]
pub enum Owner {
    #[cfg(feature = "t1s")]
    T1s = 0,
    /// The T1L frame service: each pass over the MAC rings, busy or idle.
    #[cfg(any(test, feature = "mac-port"))]
    T1lMac = 1,
    /// The MAC port's PHY side: the T1L PHY task (carrier, profile audit, admin requests), or
    /// the internal PHY's link task.
    #[cfg(feature = "mac-port")]
    T1lPhy = 2,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    Stopped,
}
#[derive(Clone, Copy)]
pub struct Progress {
    pub state: State,
    pub last: u32,
}
impl Progress {
    pub fn healthy(self, now: u32) -> bool {
        self.state == State::Stopped || now.wrapping_sub(self.last) <= PROGRESS_MS
    }
}
struct Heartbeat {
    state: AtomicU32,
    last: AtomicU32,
}
impl Heartbeat {
    const fn new(enabled: bool) -> Self {
        Self {
            state: AtomicU32::new(if enabled { 0 } else { 2 }),
            last: AtomicU32::new(0),
        }
    }
    fn snapshot(&self) -> Progress {
        Progress {
            state: match self.state.load(Relaxed) {
                1 => State::Running,
                2 => State::Stopped,
                _ => State::Starting,
            },
            last: self.last.load(Relaxed),
        }
    }
}
static OWNERS: [Heartbeat; 3] = [
    Heartbeat::new(cfg!(feature = "t1s")),
    Heartbeat::new(cfg!(feature = "mac-port")),
    Heartbeat::new(cfg!(feature = "mac-port")),
];
static ARMED: AtomicU32 = AtomicU32::new(0);
static INIT_FAULT: AtomicU32 = AtomicU32::new(0);
static RESET_CAUSE: AtomicU32 = AtomicU32::new(0);
static REBOOT_CANCELLED: AtomicU32 = AtomicU32::new(0);
pub fn reboot_cancelled() -> u32 {
    REBOOT_CANCELLED.load(Relaxed)
}
pub fn cancel_reboot() {
    REBOOT_CANCELLED.store(reboot_cancelled().wrapping_add(1), Relaxed);
}
pub fn reset_stats() {
    REBOOT_CANCELLED.store(0, Relaxed);
}
#[cfg(test)]
pub fn reboot() -> ! {
    panic!("simulated MCU reset")
}

/// Milliseconds since boot. `Instant::as_millis` uses the runtime's 64-bit division, which
/// loops longer once the count passes 2^32 µs (71.6 minutes); the frame path reads the clock
/// several times per frame, so this divides by multiplying.
pub fn now_ms() -> u64 {
    ms(embassy_time::Instant::now().as_micros())
}
/// Microseconds to milliseconds, rounded down.
pub fn ms(us: u64) -> u64 {
    // floor((2^64 - 1) / 1000) is rounded down, so this is the quotient or one below it.
    const RECIPROCAL: u64 = u64::MAX / 1000;
    let ms = mul_high(us, RECIPROCAL);
    if us - ms * 1000 >= 1000 { ms + 1 } else { ms }
}
/// The high 64 bits of a 128-bit product, from 32-bit multiplications.
fn mul_high(a: u64, b: u64) -> u64 {
    let (a1, a0) = (a >> 32, a & 0xffff_ffff);
    let (b1, b0) = (b >> 32, b & 0xffff_ffff);
    let middle = (a0 * b0 >> 32) + (a1 * b0 & 0xffff_ffff) + (a0 * b1 & 0xffff_ffff);
    a1 * b1 + (a1 * b0 >> 32) + (a0 * b1 >> 32) + (middle >> 32)
}

/// One shared copy of the timer setup, instead of one inlined at every await.
#[inline(never)]
pub fn after_ms(ms: u64) -> embassy_time::Timer {
    embassy_time::Timer::after_millis(ms)
}

/// Control-plane futures (console, settings, PHY and chip setup) compiled for size.
/// The executor inlines a task's whole async body into its poll; a body awaited
/// through this wrapper is inlined into the wrapper's poll instead, which is
/// optimized for size. Never wrap the frame path: it must stay optimized for speed.
pub(crate) struct Cold<F>(pub(crate) F);
impl<F: core::future::Future> core::future::Future for Cold<F> {
    type Output = F::Output;
    #[cold]
    #[inline(never)]
    #[optimize(size)]
    fn poll(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        // SAFETY: the wrapper never moves its inner future after it is pinned.
        unsafe { self.map_unchecked_mut(|this| &mut this.0) }.poll(cx)
    }
}

pub fn progress(owner: Owner, now: u32) {
    let h = &OWNERS[owner as usize];
    h.last.store(now, Relaxed);
    h.state.store(1, Relaxed);
}
#[cfg(feature = "mac-port")]
pub fn stopped(owner: Owner) {
    OWNERS[owner as usize].state.store(2, Relaxed);
}
pub fn stale(owners: [Progress; 3], now: u32) -> u32 {
    owners.into_iter().enumerate().fold(0, |mask, (i, p)| {
        mask | if p.healthy(now) { 0 } else { 1 << i }
    })
}

pub fn reset_cause(raw: u32) -> u32 {
    if raw & (1 << 29) != 0 {
        4
    } else if raw & (1 << 28) != 0 {
        3
    } else if raw & (1 << 27) != 0 {
        1
    } else if raw & (1 << 26) != 0 {
        2
    } else {
        0
    }
}
pub fn cause_name(cause: u32) -> &'static str {
    match cause {
        1 => "power-on",
        2 => "pin",
        3 => "software",
        4 => "watchdog",
        _ => "unknown",
    }
}
pub fn init_fault_name(fault: u32) -> &'static str {
    match fault {
        1 => "lsi-timeout",
        2 => "pvu-timeout",
        3 => "rvu-timeout",
        _ => "none",
    }
}
fn checksum(words: &[u32], magic: u32) -> u32 {
    words
        .iter()
        .fold(0x811c9dc5u32, |h, w| (h ^ w).wrapping_mul(16777619))
        ^ magic
}
const RESET_MAGIC: u32 = 0x5e5e7107;
const FAULT_MAGIC: u32 = 0xfa017ecd;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Journal {
    pub magic: u32,
    pub total: u32,
    pub watchdog: u32,
    pub last: u32,
    pub check: u32,
}
impl Journal {
    pub fn valid(self) -> bool {
        self.magic == RESET_MAGIC
            && self.last <= 4
            && self.check == checksum(&[self.total, self.watchdog, self.last], RESET_MAGIC)
    }
    pub fn next(self, cause: u32) -> Self {
        let old = if self.valid() && cause != 1 {
            self
        } else {
            Self::default()
        };
        let mut next = Self {
            magic: RESET_MAGIC,
            total: old.total.wrapping_add(1),
            watchdog: old.watchdog.wrapping_add(u32::from(cause == 4)),
            last: cause,
            check: 0,
        };
        next.check = checksum(&[next.total, next.watchdog, next.last], RESET_MAGIC);
        next
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Fault {
    pub magic: u32,
    pub mcause: u32,
    pub mepc: u32,
    pub count: u32,
    pub kind: u32,
    pub code: u32,
    pub check: u32,
}
impl Fault {
    pub fn valid(self) -> bool {
        self.magic == FAULT_MAGIC
            // 0 hard fault, 1 NMI, 2 panic, 3 interrupt, 4 watchdog, 5 clock, 6 settings Flash.
            && self.kind <= 6
            && self.check
                == checksum(
                    &[self.mcause, self.mepc, self.count, self.kind, self.code],
                    FAULT_MAGIC,
                )
    }
    pub fn next(self, kind: u32, mcause: u32, mepc: u32, code: u32) -> Self {
        let mut next = Self {
            magic: FAULT_MAGIC,
            mcause,
            mepc,
            count: if self.valid() {
                self.count.wrapping_add(1)
            } else {
                1
            },
            kind,
            code,
            check: 0,
        };
        next.check = checksum(
            &[next.mcause, next.mepc, next.count, next.kind, next.code],
            FAULT_MAGIC,
        );
        next
    }
    pub fn name(self) -> &'static str {
        match self.kind {
            0 => "hardfault",
            1 => "nmi",
            2 => "panic",
            3 => "interrupt",
            5 => {
                crate::clock_boot::Fault::from_code(self.code).map_or("clock-unknown", |f| f.name())
            }
            6 => "settings-flash",
            _ => "watchdog",
        }
    }
}
#[repr(C)]
struct Retained {
    journal: Journal,
    fault: Fault,
}
// All fields accept every SRAM bit pattern. Startup must not initialize this section.
// Host tests keep an ordinary static: a Mach-O section name has another form.
#[cfg_attr(target_arch = "riscv32", unsafe(link_section = ".uninit.health"))]
#[unsafe(no_mangle)]
static mut HEALTH_RETAINED: Retained = Retained {
    journal: Journal {
        magic: 0,
        total: 0,
        watchdog: 0,
        last: 0,
        check: 0,
    },
    fault: Fault {
        magic: 0,
        mcause: 0,
        mepc: 0,
        count: 0,
        kind: 0,
        code: 0,
        check: 0,
    },
};
const _: () = assert!(core::mem::size_of::<Retained>() == 48);
unsafe fn publish_words<T: Copy>(target: *mut T, value: T) {
    // Invalidate before touching the payload; publish the magic only after its checksum.
    let dst = target.cast::<u32>();
    let src = (&value as *const T).cast::<u32>();
    unsafe {
        dst.write_volatile(0);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        for i in 1..core::mem::size_of::<T>() / 4 {
            dst.add(i).write_volatile(src.add(i).read());
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        dst.write_volatile(src.read());
    }
}
pub fn clear_fault() {
    critical_section::with(|_| unsafe {
        core::ptr::addr_of_mut!(HEALTH_RETAINED.fault.magic).write_volatile(0)
    });
}
#[derive(Clone, Copy)]
pub struct Snapshot {
    pub journal: Journal,
    pub fault: Fault,
    pub cause: u32,
    pub armed: bool,
    pub init_fault: u32,
    pub stale: u32,
}
pub fn snapshot(now: u32) -> Snapshot {
    critical_section::with(|_| unsafe {
        Snapshot {
            journal: core::ptr::addr_of!(HEALTH_RETAINED.journal).read_volatile(),
            fault: core::ptr::addr_of!(HEALTH_RETAINED.fault).read_volatile(),
            cause: RESET_CAUSE.load(Relaxed),
            armed: ARMED.load(Relaxed) != 0,
            init_fault: INIT_FAULT.load(Relaxed),
            stale: stale(OWNERS.each_ref().map(Heartbeat::snapshot), now),
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    Reset,
    Key,
    Prescaler,
    Reload,
    Status,
}
pub trait Io {
    fn read(&self, r: Register) -> u32;
    fn write(&mut self, r: Register, value: u32);
}
pub fn configure(io: &mut impl Io, limit: u32) -> u32 {
    use Register::*;
    let reset = io.read(Reset);
    io.write(Reset, reset | 1);
    let wait = |io: &dyn Io, r: Register, mask: u32, value: u32| {
        (0..limit).any(|_| io.read(r) & mask == value)
    };
    if !wait(io, Reset, 2, 2) {
        return 1;
    }
    io.write(Key, 0x5555);
    io.write(Prescaler, 4); // 40 kHz / 64, 2500 ticks = 4 seconds.
    if !wait(io, Status, 1, 0) {
        return 2;
    }
    io.write(Reload, 2499);
    if !wait(io, Status, 2, 0) {
        return 3;
    }
    io.write(Key, 0xaaaa);
    io.write(Key, 0xcccc);
    0
}
#[cfg(not(test))]
pub use hardware::{boot, maintain, reboot, start, trap};
#[cfg(not(test))]
pub fn clock_error(fault: crate::clock_boot::Fault) {
    if fault.reset_required() {
        trap(5, fault as u32);
    }
    hardware::record(5, fault as u32);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn milliseconds_divide_exactly_at_any_uptime() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut values = vec![0, 1, 999, 1000, 1001, u64::MAX, u64::MAX - 1];
        for k in [1u64 << 32, 1 << 42, 1000 << 32, u64::MAX / 1000] {
            values.extend([k * 1000 - 1, k * 1000, (k * 1000).saturating_add(999)]);
        }
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            values.extend([x, x >> (x % 64)]);
        }
        for us in values {
            assert_eq!(ms(us), us / 1000, "{us}");
        }
    }
    #[test]
    fn heartbeat_blinks_on_time_and_stays_off_when_feeding_stops() {
        let mut led = Led::default();
        assert!(!led.poll(799, true));
        assert!(led.poll(800, true));
        assert!(led.poll(999, true));
        assert!(!led.poll(1000, true));
        assert!(!led.poll(1799, true));
        assert!(led.poll(1800, true));
        assert!(!led.poll(1801, false));
        assert!(!led.poll(99999, false));
        assert!(!led.poll(100798, true));
        assert!(led.poll(100799, true));
        let mut wrap = Led {
            since: u32::MAX - 399,
            on: false,
        };
        assert!(wrap.poll(400, true));
        assert!(!wrap.poll(600, true));
    }
    #[test]
    fn ports_not_started_cannot_hide_behind_an_absent_usb_session() {
        let starting = Progress {
            state: State::Starting,
            last: 0,
        };
        assert_eq!(stale([starting; 3], 1000), 0);
        assert_eq!(stale([starting; 3], 1001), 7);
    }
    #[test]
    fn absent_phy_or_deliberately_stopped_owner_is_healthy() {
        let stopped = Progress {
            state: State::Stopped,
            last: 1,
        };
        assert_eq!(stale([stopped; 3], u32::MAX), 0);
        assert_eq!(
            stale(
                [
                    stopped,
                    Progress {
                        state: State::Running,
                        last: 100000
                    },
                    stopped
                ],
                100999
            ),
            0
        );
    }
    #[test]
    fn only_a_running_owner_that_stops_progress_blocks_feeding_including_wrap() {
        let p = Progress {
            state: State::Running,
            last: u32::MAX - 500,
        };
        assert!(p.healthy(499));
        assert!(!p.healthy(500));
        assert_eq!(stale([p; 3], 500), 7);
        assert_eq!(
            stale(
                [
                    Progress {
                        state: State::Stopped,
                        ..p
                    },
                    p,
                    Progress {
                        state: State::Stopped,
                        ..p
                    }
                ],
                500
            ),
            2
        );
    }
    #[test]
    fn t1l_phy_progress_alone_leaves_the_mac_owner_stale() {
        let stopped = Progress {
            state: State::Stopped,
            last: 0,
        };
        let mac = Progress {
            state: State::Running,
            last: 0,
        };
        for now in (1250..=12000).step_by(250) {
            let phy = Progress {
                state: State::Running,
                last: now,
            };
            assert_eq!(stale([stopped, mac, phy], now), 1 << Owner::T1lMac as u32);
        }
    }
    #[test]
    fn reset_precedence_and_checked_journal() {
        assert_eq!(reset_cause(0xfc000000), 4);
        assert_eq!(reset_cause(0x1c000000), 3);
        let a = Journal::default().next(1);
        let b = a.next(4);
        let c = b.next(3);
        assert!(c.valid());
        assert_eq!((c.total, c.watchdog, c.last), (3, 1, 3));
        assert_eq!(c.next(1), a);
        for i in 0..5 {
            let mut words = unsafe { core::mem::transmute::<Journal, [u32; 5]>(c) };
            words[i] ^= 1;
            assert!(!unsafe { core::mem::transmute::<[u32; 5], Journal>(words) }.valid());
        }
    }
    #[test]
    fn trace_rejects_residue_corruption_and_every_torn_publication() {
        let a = Fault::default().next(0, 2, 0x8100, 0);
        let b = a.next(2, 7, 0x9000, 123);
        assert!(a.valid() && b.valid());
        assert_eq!((b.count, b.kind, b.code), (2, 2, 123));
        let words = unsafe { core::mem::transmute::<Fault, [u32; 7]>(b) };
        for i in 0..7 {
            let mut bad = words;
            bad[i] ^= 1;
            assert!(!unsafe { core::mem::transmute::<[u32; 7], Fault>(bad) }.valid());
        }
        for n in 0..7 {
            let mut torn = [0; 7];
            torn[1..=n].copy_from_slice(&words[1..=n]);
            assert!(!unsafe { core::mem::transmute::<[u32; 7], Fault>(torn) }.valid());
        }
        let mut target = Fault::default();
        unsafe { publish_words(&mut target, b) };
        assert_eq!(target, b);
        assert!(
            !Fault {
                magic: FAULT_MAGIC,
                ..Fault::default()
            }
            .valid()
        );
    }
    #[test]
    fn clock_steps_fit_the_existing_checked_fault_record() {
        let mut record = Fault::default();
        for code in 1..=6 {
            record = record.next(5, 7, 0x8100, code);
            assert!(record.valid());
            assert_eq!(record.count, code);
            assert_eq!(
                record.name(),
                crate::clock_boot::Fault::from_code(code).unwrap().name()
            );
            assert_eq!((record.mcause, record.mepc, record.code), (7, 0x8100, code));
            let mut corrupt = record;
            corrupt.code ^= 1;
            assert!(!corrupt.valid());
        }
        assert_eq!(core::mem::size_of::<Retained>(), 48);
    }
    #[test]
    fn settings_flash_fault_survives_as_a_valid_record() {
        let record = Fault::default().next(6, 0, 0, 2 << 16 | 0x34);
        assert!(record.valid());
        assert_eq!(record.name(), "settings-flash");
        assert!(!Fault::default().next(7, 0, 0, 0).valid());
    }
    #[test]
    fn real_iwdg_sequence_is_bounded_and_never_arms_after_failed_configuration() {
        struct Fake {
            fail: u32,
            writes: std::vec::Vec<(Register, u32)>,
        }
        impl Io for Fake {
            fn read(&self, r: Register) -> u32 {
                match r {
                    Register::Reset => {
                        if self.fail == 1 {
                            0
                        } else {
                            2
                        }
                    }
                    Register::Status => {
                        if self.fail == 2 {
                            1
                        } else if self.fail == 3 {
                            2
                        } else {
                            0
                        }
                    }
                    _ => 0,
                }
            }
            fn write(&mut self, r: Register, v: u32) {
                self.writes.push((r, v));
            }
        }
        for fail in 0..=3 {
            let mut f = Fake {
                fail,
                writes: std::vec::Vec::new(),
            };
            assert_eq!(configure(&mut f, 3), fail);
            assert_eq!(f.writes.contains(&(Register::Key, 0xcccc)), fail == 0);
            if fail == 0 {
                assert_eq!(
                    &f.writes[1..],
                    &[
                        (Register::Key, 0x5555),
                        (Register::Prescaler, 4),
                        (Register::Reload, 2499),
                        (Register::Key, 0xaaaa),
                        (Register::Key, 0xcccc)
                    ]
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn running_owners_with_fresh_progress_are_healthy() {
    assert_eq!(
        stale(
            [Progress {
                state: State::Running,
                last: 10
            }; 3],
            20
        ),
        0
    );
}
