//! Console PLCA and NCN counter requests, run by the T1S owner between data transactions.
//! An accepted PLCA setting is reapplied after recovery. Registers: NCN26010 pp. 43–44.
use crate::slot::Slot;
use crate::{ncn_init::Port, tc6_frames::Engine};
use core::{cell::Cell, future::poll_fn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub enabled: bool,
    pub id: u8,
    pub nodes: u8,
    pub totmr: u8,
    pub bcount: u8,
    pub btimer: u8,
}
impl Config {
    pub const DEFAULT: Self = Self {
        enabled: false,
        id: 255,
        nodes: 8,
        // IEEE 802.3 (30.16.1.1.5) and most other vendors use 32; the NCN26010 resets to 24.
        // Every node of a segment must use the same value.
        totmr: 32,
        bcount: 0,
        btimer: 128,
    };
    pub fn bytes(self) -> [u8; 6] {
        [
            u8::from(self.enabled),
            self.id,
            self.nodes,
            self.totmr,
            self.bcount,
            self.btimer,
        ]
    }
    pub fn from_bytes(b: [u8; 6]) -> Self {
        Self {
            enabled: b[0] != 0,
            id: b[1],
            nodes: b[2],
            totmr: b[3],
            bcount: b[4],
            btimer: b[5],
        }
    }
    pub fn words(self) -> [u32; 5] {
        [
            0,
            self.totmr as u32,
            ((self.bcount as u32) << 8) | self.btimer as u32,
            ((self.nodes as u32) << 8) | self.id as u32,
            if self.enabled { 0x8000 } else { 0 },
        ]
    }
    /// The node count is the coordinator's (ID 0) alone: a follower's chip ignores it, and a
    /// follower cannot know the segment's, so a follower ID is not checked against it.
    pub fn valid(self) -> bool {
        self.nodes != 0
            && self.totmr != 0
            && (self.bcount == 0 || self.btimer >= 128)
            && (self.id != 255 || !self.enabled)
    }
    /// `key=value` words (en, id, nodes, totmr, bcount, btimer): decimal only, no duplicate,
    /// `en` required, the others default.
    pub fn parse(words: &[&str]) -> Option<Self> {
        let mut c = Self::DEFAULT;
        let mut seen = 0;
        for word in words {
            let (key, value) = word.split_once('=')?;
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let v: u8 = value.parse().ok()?;
            let bit = match key {
                "en" if v <= 1 => {
                    c.enabled = v != 0;
                    1
                }
                "id" => {
                    c.id = v;
                    2
                }
                "nodes" => {
                    c.nodes = v;
                    4
                }
                "totmr" => {
                    c.totmr = v;
                    8
                }
                "bcount" => {
                    c.bcount = v;
                    16
                }
                "btimer" => {
                    c.btimer = v;
                    32
                }
                _ => return None,
            };
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
        }
        (seen & 1 != 0 && c.valid()).then_some(c)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Read,
    Set(Config),
    Counters,
    Reset { since_ms: u32 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub config: Config,
    pub pst: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Arg,
    Busy,
    Unavailable,
    Exhausted,
    Io,
    Readback,
    Map,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub kind: Kind,
    /// Set once a write or a clearing read was attempted: the PHY may have changed.
    pub partial: bool,
    pub register: u16,
}
impl Failure {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            partial: false,
            register: 0,
        }
    }
    pub fn name(self) -> &'static str {
        match self.kind {
            Kind::Arg => "arg",
            Kind::Busy => "busy",
            Kind::Unavailable => "unavailable",
            Kind::Exhausted => "generation",
            Kind::Io => "io",
            Kind::Readback => "readback",
            Kind::Map => "map",
        }
    }
    pub fn fatal(self) -> bool {
        matches!(self.kind, Kind::Io | Kind::Readback | Kind::Map)
    }
    /// Whether the port must stop and recover: a transport failure, or a value that differs
    /// once a write began. An unexpected value read before any write (a read-only request,
    /// or the check before applying) is only reported: a status poll must not cut the link.
    pub fn stops_owner(self) -> bool {
        self.kind == Kind::Io || (self.fatal() && self.partial)
    }
}
// The NCN26010 clear-on-read counters the firmware reports: the counter reset reads each of
// them, including the four that `t1s counters` adds up.
pub const COUNTER_REGISTERS: [(u8, u16); 19] = [
    (2, 0x08f6),
    (2, 0x08f5),
    (1, 0x003c),
    (1, 0x003d),
    (1, 0x003e),
    (1, 0x003f),
    (1, 0x0040),
    (1, 0x004c),
    (1, 0x004d),
    (1, 0x004e),
    (1, 0x0052),
    (1, 0x003b),
    (1, 0x0032),
    (1, 0x0043),
    (1, 0x0033),
    (1, 0x0034),
    (1, 0x0044),
    (1, 0x0045),
    (1, 0x0051),
];
pub const RESET_STEP_MS: u32 = 10;
pub const RESET_TIMEOUT_MS: u32 = 1000;
type Reply = Result<Snapshot, Failure>;
#[derive(Clone, Copy)]
enum ResultValue {
    Plca(Reply),
    Hardware(Result<(), Failure>),
}
/// Console requests to the T1S owner, on one executor; interrupts never access it or the
/// Device. Cancelling the console's wait cannot cancel or replay an accepted request.
pub(crate) struct Control {
    pub stats: crate::tc6_stats::Published,
    pub recovery: crate::tc6_recovery::Published,
    pub counters: crate::wire_counters::Totals,
    requests: Slot<(u32, Request)>,
    replies: Slot<(u32, ResultValue)>,
    next: Cell<u32>,
    ready: Cell<bool>,
    last_set: Cell<Option<(u32, Result<(), Failure>)>>,
    desired: Cell<Config>,
    persistence: Cell<Option<&'static dyn crate::settings_runtime::Persistence>>,
    reset_index: Cell<usize>,
    reset_step: Cell<u32>,
    soft_reset: Cell<bool>,
}
impl Control {
    pub const fn new() -> Self {
        Self {
            stats: crate::tc6_stats::Published::new(),
            recovery: crate::tc6_recovery::Published::new(),
            counters: crate::wire_counters::Totals::new(),
            requests: Slot::new(),
            replies: Slot::new(),
            next: Cell::new(0),
            ready: Cell::new(false),
            last_set: Cell::new(None),
            desired: Cell::new(Config::DEFAULT),
            persistence: Cell::new(None),
            reset_index: Cell::new(0),
            reset_step: Cell::new(0),
            soft_reset: Cell::new(false),
        }
    }
    pub(crate) fn bind_settings(
        &self,
        settings: &'static dyn crate::settings_runtime::Persistence,
    ) {
        assert!(self.persistence.replace(Some(settings)).is_none());
    }
    fn persist_intent(&self) {
        if let Some(settings) = self.persistence.get() {
            settings.plca_intent(self.desired.get());
        }
    }
    pub fn load(&self, config: Config) -> bool {
        assert!(!self.ready.get() && self.requests.is_empty());
        if !config.valid() {
            return false;
        }
        self.desired.set(config);
        true
    }
    pub fn desired(&self) -> Config {
        self.desired.get()
    }
    pub fn desired_words(&self) -> [u32; 5] {
        self.desired.get().words()
    }
    pub fn has_request(&self, now: impl FnOnce() -> u32) -> bool {
        if self.requests.is_empty() {
            return false;
        }
        match self.take() {
            Some((_, Request::Reset { since_ms })) => {
                let now = now();
                self.reset_index.get() == 0
                    || now.wrapping_sub(self.reset_step.get()) >= RESET_STEP_MS
                    || now.wrapping_sub(since_ms) > RESET_TIMEOUT_MS
            }
            _ => true,
        }
    }
    pub async fn wait_request(&self, now: u32) {
        poll_fn(|cx| self.requests.poll_full(cx)).await;
        if let Some((_, Request::Reset { since_ms })) = self.take()
            && !self.has_request(|| now)
        {
            // A counter reset reads one register every RESET_STEP_MS: sleep until the next
            // step so data, IRQ and the 50 ms idle timer get their turn.
            let delay = RESET_STEP_MS
                .saturating_sub(now.wrapping_sub(self.reset_step.get()))
                .min((RESET_TIMEOUT_MS + 1).saturating_sub(now.wrapping_sub(since_ms)));
            crate::system::after_ms(u64::from(delay)).await;
        }
    }
    fn defer_software_reset(&self) {
        self.stats.reset_counters();
        self.soft_reset.set(true);
    }
    pub fn apply_deferred_reset(&self, engine: &mut Engine) {
        if self.soft_reset.replace(false) {
            engine.reset_counters();
            self.stats.engine_counters_cleared();
        }
    }
    fn clear_engine_counters(&self, engine: &mut Engine) {
        self.soft_reset.set(false);
        engine.reset_counters();
        self.stats.engine_counters_cleared();
    }
    pub fn owner_ready(&self) {
        self.ready.set(true);
    }
    pub fn owner_stopped(&self) {
        // A port that was running is reset by its recovery, which drops unread counts.
        if self.ready.replace(false) {
            self.counters.chip_reset();
        }
        if let Some((id, request)) = self.requests.peek() {
            let error = Failure::new(Kind::Unavailable);
            if matches!(request, Request::Reset { .. }) {
                self.defer_software_reset();
                self.finish_hw(id, Err(Failure::new(Kind::Io)));
            } else if request == Request::Counters {
                self.finish_hw(id, Err(error));
            } else {
                self.finish(id, request, Err(error));
            }
        }
    }
    pub fn submit(&self, request: Request) -> Result<u32, Failure> {
        if matches!(request, Request::Set(c) if !c.valid()) {
            return Err(Failure::new(Kind::Arg));
        }
        if !self.ready.get() {
            if matches!(request, Request::Reset { .. }) {
                self.defer_software_reset();
            }
            return Err(Failure::new(if matches!(request, Request::Reset { .. }) {
                Kind::Io
            } else {
                Kind::Unavailable
            }));
        }
        if !self.requests.is_empty() || !self.replies.is_empty() {
            return Err(Failure::new(Kind::Busy));
        }
        let id = self
            .next
            .get()
            .checked_add(1)
            .ok_or(Failure::new(Kind::Exhausted))?;
        self.next.set(id);
        if let Request::Reset { since_ms } = request {
            self.reset_index.set(0);
            self.reset_step.set(since_ms);
        }
        self.requests.put((id, request));
        Ok(id)
    }
    fn take(&self) -> Option<(u32, Request)> {
        // The request stays in its slot until the reply is published, so no running flag
        // is needed and nothing else can execute it.
        self.requests.peek()
    }
    /// A SET becomes the configuration (saved, and applied again after a port recovery) only
    /// once its readback succeeded: one the user was told failed never takes effect later.
    fn finish(&self, id: u32, request: Request, reply: Reply) {
        if let Request::Set(config) = request {
            self.last_set.set(Some((id, reply.map(|_| ()))));
            if reply.is_ok() {
                self.desired.set(config);
                self.persist_intent();
            }
        }
        self.reply(id, ResultValue::Plca(reply));
    }
    fn finish_hw(&self, id: u32, reply: Result<(), Failure>) {
        self.reply(id, ResultValue::Hardware(reply));
    }
    fn reply(&self, id: u32, reply: ResultValue) {
        assert_eq!(self.requests.take().map(|r| r.0), Some(id));
        self.replies.put((id, reply));
    }
    pub async fn completed_hw(&self, id: u32) -> Result<(), Failure> {
        match self.replies.wait().await {
            (n, ResultValue::Hardware(r)) if n == id => r,
            _ => Err(Failure::new(Kind::Unavailable)),
        }
    }
    pub fn last_set(&self) -> Option<(u32, Result<(), Failure>)> {
        self.last_set.get()
    }
    pub async fn completed(&self, id: u32) -> Reply {
        match self.replies.wait().await {
            (n, ResultValue::Plca(r)) if n == id => r,
            _ => Err(Failure::new(Kind::Unavailable)),
        }
    }
    /// Console only: waits out an accepted request even after the terminal closed (DTR low).
    pub async fn drain(&self) {
        if !self.requests.is_empty() || !self.replies.is_empty() {
            let _ = self.replies.wait().await;
        }
    }
}

fn read<P: Port>(p: &mut P, register: u16, partial: bool) -> Result<u32, Failure> {
    p.read(4, register).map_err(|_| Failure {
        kind: Kind::Io,
        partial,
        register,
    })
}
// One register access takes about 12 µs; applying a configuration makes 22 of them,
// 295 µs measured in one go, more than the 270 µs the T1L receive ring covers.
// The sequences yield after each read or write/readback pair, so a T1L MAC task that is
// ready runs in between.
async fn snapshot<P: Port>(p: &mut P, partial: bool) -> Reply {
    // The map identity first, then each register against its allowed bits:
    // reject the first reserved/reset bit before attempting another register.
    let mut values = [0; 6];
    for (slot, (register, mask)) in values.iter_mut().zip([
        (0xca00, 0xffff),
        (0xca01, 0x8000),
        (0xca02, 0xffff),
        (0xca03, 0x8000),
        (0xca04, 255),
        (0xca05, 0xffff),
    ]) {
        let word = read(p, register, partial)?;
        let kind = if register == 0xca00 {
            (word != 0x0a10).then_some(Kind::Map)
        } else {
            (word & !mask != 0).then_some(Kind::Readback)
        };
        if let Some(kind) = kind {
            return Err(Failure {
                kind,
                partial,
                register,
            });
        }
        *slot = word;
        embassy_futures::yield_now().await;
    }
    let [_, c0, c1, status, to, burst] = values;
    Ok(Snapshot {
        config: Config {
            enabled: c0 != 0,
            id: c1 as u8,
            nodes: (c1 >> 8) as u8,
            totmr: to as u8,
            bcount: (burst >> 8) as u8,
            btimer: burst as u8,
        },
        pst: status != 0,
    })
}
async fn apply<P: Port>(p: &mut P, c: Config) -> Reply {
    // Confirm the expected map and a determinate pre-state before any effect.
    snapshot(p, false).await?;
    let words = c.words();
    for (&register, &value) in crate::ncn_init::PLCA_REGISTERS
        .iter()
        .zip(&words)
        .take(if c.enabled { 5 } else { 4 })
    {
        p.write(4, register, value).map_err(|_| Failure {
            kind: Kind::Io,
            partial: true,
            register,
        })?;
        if read(p, register, true)? != value {
            return Err(Failure {
                kind: Kind::Readback,
                partial: true,
                register,
            });
        }
        embassy_futures::yield_now().await;
    }
    let actual = snapshot(p, true).await?;
    if actual.config != c {
        return Err(Failure {
            kind: Kind::Readback,
            partial: true,
            register: 0,
        });
    }
    Ok(actual)
}
/// Runs the pending console request. Called only by the T1S owner, between data transactions
/// and once STATUS0 is acknowledged; until then an accepted request stays queued. It only
/// accesses registers, so returned chunks still unread behind a frame a bridge keeps for the
/// USB, pending RX or TX, a partial frame and the IRQ level do not delay it.
pub(crate) async fn service<P: Port>(
    control: &Control,
    p: &mut P,
    engine: &mut Engine,
) -> Result<(), Failure> {
    if control.requests.is_empty() {
        return Ok(());
    }
    if let Some((id, Request::Reset { since_ms })) = control.take()
        && (p.now_ms() as u32).wrapping_sub(since_ms) > RESET_TIMEOUT_MS
    {
        control.clear_engine_counters(engine);
        control.finish_hw(id, Err(Failure::new(Kind::Io)));
        return Ok(()); // A diagnostic deadline does not reset a healthy port.
    }
    if engine.status_access().is_err() || engine.extended_status() {
        return Ok(()); // status first; the request stays queued with its id
    }
    let Some((id, request)) = control.take() else {
        return Ok(());
    };
    if let Request::Reset { since_ms } = request {
        let now = p.now_ms() as u32;
        if !control.has_request(|| now) {
            return Ok(());
        }
        let index = control.reset_index.get();
        let (map, register) = COUNTER_REGISTERS[index];
        let reply = p
            .read(map, register)
            .map(|value| control.counters.absorb(map, register, value))
            .map_err(|_| Failure {
                kind: Kind::Io,
                partial: true,
                register,
            });
        control.reset_step.set(p.now_ms() as u32);
        if let Err(error) = reply {
            control.clear_engine_counters(engine);
            control.finish_hw(id, Err(error));
            control.owner_stopped();
            return Err(error);
        }
        if (p.now_ms() as u32).wrapping_sub(since_ms) > RESET_TIMEOUT_MS {
            control.clear_engine_counters(engine);
            control.finish_hw(id, Err(Failure::new(Kind::Io)));
            return Ok(());
        }
        control.reset_index.set(index + 1);
        if index + 1 == COUNTER_REGISTERS.len() {
            control.clear_engine_counters(engine);
            // Only now: a reset that stops halfway keeps the totals, with what its clearing
            // reads found.
            control.counters.clear();
            control.finish_hw(id, Ok(()));
        }
        return Ok(());
    }
    if request == Request::Counters {
        let reply = control.counters.sample(p).await;
        control.finish_hw(id, reply);
        if let Err(error) = reply {
            if error.stops_owner() {
                control.owner_stopped();
                return Err(error);
            }
        }
        return Ok(());
    }
    let reply = match request {
        Request::Read => snapshot(p, false).await,
        Request::Set(c) => apply(p, c).await,
        Request::Counters | Request::Reset { .. } => unreachable!(),
    };
    control.finish(id, request, reply);
    if let Err(e) = reply {
        if e.stops_owner() {
            control.owner_stopped();
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plca_request_id_exhaustion_does_not_overwrite_or_wrap() {
        let c = Control::new();
        c.owner_ready();
        c.next.set(u32::MAX);
        assert_eq!(c.submit(Request::Read).unwrap_err().kind, Kind::Exhausted);
        assert!(c.requests.is_empty());
        assert!(c.replies.is_empty());
    }
}

#[cfg(test)]
#[test]
fn persistence_saves_only_a_plca_configuration_that_was_applied() {
    let fixture = crate::settings_flash::tests::runtime_tests::Fixture::new();
    let settings = Box::leak(Box::new(fixture.load()));
    let before = settings.config();
    let control = Control::new();
    control.bind_settings(settings);
    control.owner_ready();
    let wanted = Config {
        id: 0,
        nodes: 3,
        enabled: true,
        ..Config::DEFAULT
    };
    let id = control.submit(Request::Set(wanted)).unwrap();
    assert_eq!(settings.config(), before);
    control.finish(id, Request::Set(wanted), Err(Failure::new(Kind::Io)));
    assert_eq!(settings.config(), before);
    assert_eq!(control.desired(), Config::DEFAULT);
    control.replies.take().unwrap();
    let next = Config { id: 1, ..wanted };
    let id = control.submit(Request::Set(next)).unwrap();
    assert_eq!(settings.config(), before);
    let applied = Snapshot {
        config: next,
        pst: false,
    };
    control.finish(id, Request::Set(next), Ok(applied));
    assert_eq!(settings.config(), before.with_plca(next.bytes()));
    assert_eq!(control.desired(), next);
}
