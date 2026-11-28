//! DP83TD510E 10BASE-T1L PHY: bring-up over Clause 22 and MMD (RMII 50 MHz, rev 1.2) with the
//! saved configuration, and a periodic audit that repairs drift without touching the clock output.
use crate::mdio_c22::is_dp83td510e;
use crate::rmii_recovery::Counter;

// Only used on the single-threaded executor: the futures need not be Send.
#[allow(async_fn_in_trait)]
pub trait Port {
    type Error;
    fn read22(&mut self, reg: u8) -> Result<u16, Self::Error>;
    fn write22(&mut self, reg: u8, value: u16) -> Result<(), Self::Error>;
    fn no_response(_error: &Self::Error) -> bool {
        false
    }
    async fn delay_ms(&mut self, ms: u64);
    async fn read22_async(&mut self, reg: u8) -> Result<u16, Self::Error> {
        self.read22(reg)
    }
    async fn write22_async(&mut self, reg: u8, value: u16) -> Result<(), Self::Error> {
        self.write22(reg, value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Register {
    C22(u8),
    Mmd(u8, u16),
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Io(E),
    Address,
    InvalidRead(Register),
    WrongId(u16, u16),
    ResetTimeout,
    Readback {
        register: Register,
        expected: u16,
        actual: u16,
        mask: u16,
    },
}
#[derive(Debug)]
pub struct Report {
    pub id1: u16,
    pub id2: u16,
    pub mac1: u16,
    pub mac2: u16,
    pub clock_output: u16,
    pub reset_samples: u8,
}

// Identity reads at power-up, 1 ms apart.
const ID_ATTEMPTS: u32 = 200;

fn valid<E>(register: Register, value: u16) -> Result<u16, Error<E>> {
    if value == 0xffff {
        Err(Error::InvalidRead(register))
    } else {
        Ok(value)
    }
}
fn read22<P: Port>(p: &mut P, reg: u8) -> Result<u16, Error<P::Error>> {
    valid(Register::C22(reg), p.read22(reg).map_err(Error::Io)?)
}
fn select<P: Port>(p: &mut P, dev: u8, reg: u16) -> Result<(), Error<P::Error>> {
    if dev > 31 {
        return Err(Error::Address);
    }
    p.write22(13, dev as u16).map_err(Error::Io)?;
    p.write22(14, reg).map_err(Error::Io)?;
    p.write22(13, 0x4000 | dev as u16).map_err(Error::Io)
}
pub fn read_mmd<P: Port>(p: &mut P, dev: u8, reg: u16) -> Result<u16, Error<P::Error>> {
    select(p, dev, reg)?;
    valid(Register::Mmd(dev, reg), p.read22(14).map_err(Error::Io)?)
}
fn write_mmd<P: Port>(p: &mut P, dev: u8, reg: u16, value: u16) -> Result<(), Error<P::Error>> {
    select(p, dev, reg)?;
    p.write22(14, value).map_err(Error::Io)
}
fn check<E>(register: Register, expected: u16, actual: u16, mask: u16) -> Result<(), Error<E>> {
    if actual & mask != expected & mask {
        Err(Error::Readback {
            register,
            expected,
            actual,
            mask,
        })
    } else {
        Ok(())
    }
}
fn patch22<P: Port>(
    p: &mut P,
    reg: u8,
    mask: u16,
    value: u16,
    status: u16,
) -> Result<u16, Error<P::Error>> {
    let before = read22(p, reg)?;
    let expected = (before & !mask) | value;
    if before & mask != value {
        // MAC_CFG_1 FIFO status is W0C: write ones to preserve both event latches.
        p.write22(reg, expected | status).map_err(Error::Io)?;
    }
    let actual = read22(p, reg)?;
    check(Register::C22(reg), expected, actual, !status)?;
    Ok(actual)
}
/// Brings the PHY up with the default configuration. The identity (up to 200 reads) and
/// the reset (up to 100 samples) are polled 1 ms apart. On error the caller must pass no
/// Ethernet traffic.
pub fn initialize<P: Port>(
    p: &mut P,
) -> impl core::future::Future<Output = Result<Report, Error<P::Error>>> {
    initialize_config(p, crate::t1l_config::Config::DEFAULT)
}
pub async fn initialize_config<P: Port>(
    p: &mut P,
    config: crate::t1l_config::Config,
) -> Result<Report, Error<P::Error>> {
    // The datasheet's full power-up-to-SMI delay: the time since power-up is unknown.
    p.delay_ms(60).await;
    // A read that fails or gives another identity is tried again, 1 ms apart, for up to
    // 200 ms: one bad answer at power-up must not leave the port down.
    let mut attempts = 0;
    let (id1, id2) = loop {
        let error = match (read22(p, 2), read22(p, 3)) {
            (Ok(id1), Ok(id2)) if is_dp83td510e(id1, id2) => break (id1, id2),
            (Ok(id1), Ok(id2)) => Error::WrongId(id1, id2),
            (Err(error), _) | (_, Err(error)) => error,
        };
        attempts += 1;
        if attempts == ID_ATTEMPTS {
            return Err(error);
        }
        p.delay_ms(1).await;
    };
    let clock_output = read_mmd(p, 31, 0x463)?;
    p.write22(0, 0x8000).map_err(Error::Io)?;
    // The BMCR reset clears the digital logic and registers 0..0xF, not all vendor
    // configuration, so the MAC and AN settings are written explicitly once it ends.
    // A PHY in reset need not answer: a failed or all-ones read is one more sample of the
    // same 100, not an error.
    let mut reset_samples = 0;
    for sample in 1..=100 {
        if matches!(read22(p, 0), Ok(bmcr) if bmcr & 0x8000 == 0) {
            reset_samples = sample;
            break;
        }
        p.delay_ms(1).await;
    }
    if reset_samples == 0 {
        return Err(Error::ResetTimeout);
    }
    let after = read_mmd(p, 31, 0x463)?;
    check(Register::Mmd(31, 0x463), clock_output, after, u16::MAX)?;
    // The BMCR reset restores registers 0..0xF only. Clear what a previous run, or a restart
    // in the middle of an MDIO write, may have left set elsewhere that would keep the link
    // dead: BISCR loopbacks; PMA loopback and low power; transmit disabled and EEE, and with
    // autonegotiation a forced 2.4 Vpp level (PMA_CTRL; without it the configuration below
    // sets that bit); test modes; PCS loopback.
    patch22(p, 0x16, 0x007f, 0, 0)?;
    for (dev, reg, bits) in [
        (1, 0x0000, 0x0801),
        (1, 0x08f6, 0x4c01 | if config.an { 0x1000 } else { 0 }),
        (1, 0x08f8, 0xe000),
        (3, 0x0000, 0x4000),
    ] {
        let before = read_mmd(p, dev, reg)?;
        if before & bits != 0 {
            write_mmd(p, dev, reg, before & !bits)?;
            check(
                Register::Mmd(dev, reg),
                before & !bits,
                read_mmd(p, dev, reg)?,
                bits,
            )?;
        }
    }
    // RMII50MHz external clock, MII/RGMII off, RMII rev1.2, elastic buffer01.
    let mac1 = patch22(p, 0x17, PROFILE[0].1, PROFILE[0].2, PROFILE[0].3)?;
    // CRS_DV selection. The read-only error bits change on their own and are
    // excluded from the readback.
    let mac2 = patch22(p, 0x18, PROFILE[1].1, PROFILE[1].2, PROFILE[1].3)?;
    let (patches, n) = config.patches(true);
    for patch in &patches[..n] {
        let before = read_mmd(p, patch.mmd, patch.reg)?;
        let expected = (before & !patch.mask) | patch.value;
        let restart = patch.mmd == 7 && patch.reg == 0x200;
        if before != expected || restart && config.an {
            write_mmd(p, patch.mmd, patch.reg, expected)?;
        }
        let actual = read_mmd(p, patch.mmd, patch.reg)?;
        check(
            Register::Mmd(patch.mmd, patch.reg),
            expected,
            actual,
            patch.mask & if restart { !0x200 } else { u16::MAX },
        )?;
        p.delay_ms(1).await;
    }
    let after = read_mmd(p, 31, 0x463)?;
    check(Register::Mmd(31, 0x463), clock_output, after, u16::MAX)?;
    Ok(Report {
        id1,
        id2,
        mac1,
        mac2,
        clock_output,
        reset_samples,
    })
}

/// Fresh vendor carrier observation (not BMSR's latched historical link bit).
pub fn link<P: Port>(p: &mut P) -> Result<bool, Error<P::Error>> {
    link_status(p.read22(0x10).map_err(Error::Io)?)
}
pub fn link_status<E>(value: u16) -> Result<bool, Error<E>> {
    Ok(valid(Register::C22(0x10), value)? & 1 != 0)
}

// (register, owned bits, their value, status bits written as one and ignored on readback),
// shared by bring-up and the audit.
const PROFILE: [(Register, u16, u16, u16); 2] = [
    (Register::C22(0x17), 0x02f3, 0x00a1, 0x000c),
    (Register::C22(0x18), 0x0400, 0x0400, 0x0300),
];
fn profile_patch(config: crate::t1l_config::Config, index: usize) -> (Register, u16, u16, u16) {
    if index < 2 {
        return PROFILE[index];
    }
    let (patches, _) = config.patches(false);
    let p = patches[index - 2];
    (Register::Mmd(p.mmd, p.reg), p.mask, p.value, 0)
}
/// An autonegotiation restart a repair owes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    Done,
    /// An advertisement or role register was rewritten; the restart write has not succeeded.
    Write,
    /// The restart was written; its enable bit has not read back yet.
    Verify,
}
pub struct Profile {
    index: usize,
    matches: usize,
    left: u8,
    last: u64,
    config: crate::t1l_config::Config,
    // A failed apply may have written part of the new settings: the next apply writes all
    // of its settings, even the ones the PHY had before.
    partial: bool,
    // A restart owed by a repair is finished at the next steps, even if the registers now all
    // read right; each restart write after the repair's own costs a repair from the budget.
    restart: Restart,
}
impl Profile {
    pub fn new(now: u64) -> Self {
        Self::with_config(now, crate::t1l_config::Config::DEFAULT)
    }
    pub fn with_config(now: u64, config: crate::t1l_config::Config) -> Self {
        Self {
            index: 0,
            matches: 0,
            left: 3,
            last: now,
            config,
            partial: false,
            restart: Restart::Done,
        }
    }
    pub fn renew(&mut self) {
        self.left = 3;
    }
    pub fn due(&self, now: u64) -> bool {
        now.saturating_sub(self.last) >= 1000
    }
    pub async fn apply<P: Port>(
        &mut self,
        p: &mut P,
        config: crate::t1l_config::Config,
    ) -> Result<(), Error<P::Error>> {
        self.renew();
        if config == self.config && !self.partial {
            return Ok(());
        }
        let result = apply_config(p, config).await;
        self.index = 0;
        self.matches = 0;
        self.partial = result.is_err();
        if result.is_ok() {
            self.config = config;
            // Applying restarted autonegotiation already: an owed restart would interrupt it.
            self.restart = Restart::Done;
        }
        result
    }
    pub async fn step<P: Port>(
        &mut self,
        p: &mut P,
        now: u64,
        stats: &crate::rmii_recovery::Counters,
    ) {
        stats.set(Counter::RepairLeft, self.left as u32);
        if !self.due(now) {
            return;
        }
        self.last = now;
        match self.restart {
            Restart::Done => {}
            _ if !self.config.an => self.restart = Restart::Done,
            Restart::Verify => match drifted(p, AN_CONTROL, 0x1000, 0x1000).await {
                Ok(None) => {
                    self.restart = Restart::Done;
                    stats.bump(Counter::Repair);
                    return;
                }
                // Autonegotiation really reads off: write it again (from the budget).
                Ok(Some(_)) => {
                    self.restart = Restart::Write;
                    stats.bump(Counter::RepairFail);
                    if self.left == 0 {
                        stats.set(Counter::Unrepaired, 1);
                    }
                    return;
                }
                // AN_CONTROL unreadable: check again next time, and audit the other registers
                // meanwhile.
                Err(error) => count_io(&error, stats),
            },
            Restart::Write if self.left > 0 => {
                self.left -= 1;
                match write_async(p, AN_CONTROL, 0x1200).await {
                    Ok(()) => self.restart = Restart::Verify,
                    Err(error) => {
                        stats.bump(Counter::RepairFail);
                        count_io(&error, stats);
                    }
                }
                stats.set(Counter::RepairLeft, self.left as u32);
                return;
            }
            // No repair left: the audit goes on, reading only.
            Restart::Write => {}
        }
        let count = self.config.patches(false).1 + 2;
        let (register, mask, value, _) = profile_patch(self.config, self.index);
        self.index = (self.index + 1) % count;
        let observed = read_async(p, register).await;
        match observed {
            Err(error) => {
                self.matches = 0;
                count_io(&error, stats);
            }
            Ok(word) if word & mask == value => {
                self.matches += 1;
                if self.index == 0 {
                    if self.matches == count {
                        self.left = 3;
                        stats.set(Counter::Unrepaired, 0);
                    }
                    self.matches = 0;
                }
            }
            Ok(_) => {
                self.matches = 0;
                // One wrong read on a long, noisy MDIO line is not drift: read again, and
                // repair only a value that is wrong twice.
                match read_async(p, register).await {
                    Ok(word) if word & mask != value => {}
                    Ok(_) => return,
                    Err(error) => {
                        count_io(&error, stats);
                        return;
                    }
                }
                stats.bump(Counter::ProfileBad);
                if self.left == 0 {
                    // Wrong now and no longer rewritten: health says so until a whole clean
                    // audit or a new configuration.
                    stats.set(Counter::Unrepaired, 1);
                    return;
                }
                self.left -= 1;
                if let Err(error) = repair(p, self.config, &mut self.restart).await {
                    stats.bump(Counter::RepairFail);
                    count_io(&error, stats);
                    // The last repair read its register back wrong: nothing will rewrite it.
                    if self.left == 0 && matches!(error, Error::Readback { .. }) {
                        stats.set(Counter::Unrepaired, 1);
                    }
                } else {
                    stats.bump(Counter::Repair);
                }
                self.index = 0;
            }
        }
        stats.set(Counter::RepairLeft, self.left as u32);
    }
}

pub(crate) fn count_io<E>(error: &Error<E>, stats: &crate::rmii_recovery::Counters) {
    match error {
        Error::Io(_) => stats.bump(Counter::MdioErr),
        Error::InvalidRead(_) => stats.bump(Counter::MdioFfff),
        _ => {}
    }
}
async fn select_async<P: Port>(p: &mut P, dev: u8, reg: u16) -> Result<(), Error<P::Error>> {
    for (register, value) in [(13, dev as u16), (14, reg), (13, 0x4000 | dev as u16)] {
        p.write22_async(register, value).await.map_err(Error::Io)?;
    }
    Ok(())
}
pub(crate) async fn read_async<P: Port>(
    p: &mut P,
    register: Register,
) -> Result<u16, Error<P::Error>> {
    let reg = match register {
        Register::C22(reg) => reg,
        Register::Mmd(dev, reg) => {
            select_async(p, dev, reg).await?;
            14
        }
    };
    valid(register, p.read22_async(reg).await.map_err(Error::Io)?)
}
pub(crate) async fn write_async<P: Port>(
    p: &mut P,
    register: Register,
    value: u16,
) -> Result<(), Error<P::Error>> {
    let reg = match register {
        Register::C22(reg) => reg,
        Register::Mmd(dev, reg) => {
            select_async(p, dev, reg).await?;
            14
        }
    };
    p.write22_async(reg, value).await.map_err(Error::Io)
}
async fn apply_config<P: Port>(
    p: &mut P,
    config: crate::t1l_config::Config,
) -> Result<(), Error<P::Error>> {
    let (patches, n) = config.patches(true);
    for patch in &patches[..n] {
        let register = Register::Mmd(patch.mmd, patch.reg);
        let before = read_async(p, register).await?;
        let expected = (before & !patch.mask) | patch.value;
        let restart = patch.mmd == 7 && patch.reg == 0x200;
        if before != expected || restart && config.an {
            write_async(p, register, expected).await?;
        }
        check(
            register,
            expected,
            read_async(p, register).await?,
            patch.mask & if restart { !0x200 } else { u16::MAX },
        )?;
    }
    Ok(())
}
/// Reads a register twice and gives its value only if both reads disagree with the owned
/// bits: a single wrong read on the bit-banged line is not drift.
async fn drifted<P: Port>(
    p: &mut P,
    register: Register,
    mask: u16,
    value: u16,
) -> Result<Option<u16>, Error<P::Error>> {
    if read_async(p, register).await? & mask == value {
        return Ok(None);
    }
    let again = read_async(p, register).await?;
    Ok((again & mask != value).then_some(again))
}
const AN_CONTROL: Register = Register::Mmd(7, 0x200);
/// Rewrites, after a second read, only what drifted. Autonegotiation restarts (dropping the
/// link while it runs) only if an advertisement or role register was rewritten, not for a
/// MAC-side repair; `restart` keeps that restart owed until it is written and reads back.
async fn repair<P: Port>(
    p: &mut P,
    config: crate::t1l_config::Config,
    restart: &mut Restart,
) -> Result<(), Error<P::Error>> {
    for (register, mask, value, status) in PROFILE {
        if let Some(before) = drifted(p, register, mask, value).await? {
            let expected = (before & !mask) | value;
            // Preserve the FIFO event latches while restoring the MAC profile.
            write_async(p, register, expected | status).await?;
            check(register, expected, read_async(p, register).await?, mask)?;
        }
    }
    let (patches, n) = config.patches(false);
    for patch in &patches[..n] {
        let register = Register::Mmd(patch.mmd, patch.reg);
        if let Some(before) = drifted(p, register, patch.mask, patch.value).await? {
            let expected = (before & !patch.mask) | patch.value;
            *restart = Restart::Write;
            if config.an && register == AN_CONTROL {
                // The restart write below sets the enable bit too.
                continue;
            }
            write_async(p, register, expected).await?;
            check(
                register,
                expected,
                read_async(p, register).await?,
                patch.mask,
            )?;
        }
    }
    if *restart == Restart::Write {
        if !config.an {
            *restart = Restart::Done;
            return Ok(());
        }
        // Enable and restart in one write: AN_CONTROL holds nothing else (TI 6.7.38), and a
        // read-modify-write would turn one wrong read into autonegotiation switched off.
        write_async(p, AN_CONTROL, 0x1200).await?;
        *restart = Restart::Verify;
    }
    if *restart == Restart::Verify {
        if let Some(again) = drifted(p, AN_CONTROL, 0x1000, 0x1000).await? {
            // Read off twice: the restart did not take, and is owed again.
            *restart = Restart::Write;
            check(AN_CONTROL, 0x1000, again, 0x1000)?;
        }
        *restart = Restart::Done;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[derive(Debug, PartialEq, Eq)]
    enum Fault {
        Wire,
    }
    struct Model {
        c22: BTreeMap<u8, u16>,
        mmd: BTreeMap<(u8, u16), u16>,
        selector: u16,
        address: u16,
        ops: Vec<(bool, u8, u16)>,
        writes: Vec<(Register, u16)>,
        now: u64,
        reset_reads: usize,
        stuck: bool,
        fail: Option<usize>,
        corrupt: Option<(u8, u16)>,
        // One wrong read of a clause 22 register, (0, register), then right ones.
        corrupt_once: Option<(u8, u16)>,
        // The nth read (1 is the next) of an MMD register comes back with bit 12 flipped.
        corrupt_nth: Option<((u8, u16), usize)>,
        // Writes to AN_CONTROL never set the enable bit.
        an_stuck_off: bool,
        // An MMD register that always reads 0xFFFF.
        unreadable: Option<(u8, u16)>,
    }
    impl Model {
        fn new() -> Self {
            Self {
                c22: [
                    (0, 0x1100),
                    (2, 0x2000),
                    (3, 0x0181),
                    (0x10, 1),
                    (0x17, 0x6af5),
                    (0x18, 0x0343),
                ]
                .into(),
                mmd: [
                    ((31, 0x463), 1),
                    ((7, 0x202), 0x9111),
                    ((7, 0x203), 0x8010),
                    ((7, 0x204), 0x9001),
                    ((7, 0x20e), 0x9002),
                    ((7, 0x200), 0x9000),
                ]
                .into(),
                selector: 0,
                address: 0,
                ops: vec![],
                writes: vec![],
                now: 0,
                reset_reads: 2,
                stuck: false,
                fail: None,
                corrupt: None,
                corrupt_once: None,
                corrupt_nth: None,
                an_stuck_off: false,
                unreadable: None,
            }
        }
        fn op(&mut self, write: bool, reg: u8, value: u16) -> Result<(), Fault> {
            self.ops.push((write, reg, value));
            if self.fail == Some(self.ops.len()) {
                Err(Fault::Wire)
            } else {
                Ok(())
            }
        }
    }
    impl Port for Model {
        type Error = Fault;
        fn read22(&mut self, reg: u8) -> Result<u16, Fault> {
            self.op(false, reg, 0)?;
            if reg == 0 && self.c22[&0] & 0x8000 != 0 && !self.stuck {
                if self.reset_reads == 0 {
                    self.c22.insert(0, 0x1100);
                } else {
                    self.reset_reads -= 1;
                }
            }
            if reg == 14 {
                let k = ((self.selector & 31) as u8, self.address);
                let v = *self.mmd.get(&k).unwrap_or(&0);
                if self.unreadable == Some(k) {
                    return Ok(0xffff);
                }
                if let Some((key, n)) = self.corrupt_nth
                    && key == k
                {
                    if n == 1 {
                        self.corrupt_nth = None;
                        return Ok(v ^ 0x1000);
                    }
                    self.corrupt_nth = Some((key, n - 1));
                }
                return Ok(v ^ if self.corrupt == Some(k) { 1 } else { 0 });
            }
            if self.corrupt_once == Some((0, reg as u16)) {
                self.corrupt_once = None;
                // Bit 0 is owned in 0x17, bit 10 in 0x18.
                return Ok(*self.c22.get(&reg).unwrap_or(&0) ^ 0x0401);
            }
            Ok(*self.c22.get(&reg).unwrap_or(&0))
        }
        fn write22(&mut self, reg: u8, v: u16) -> Result<(), Fault> {
            self.op(true, reg, v)?;
            if reg == 13 {
                self.selector = v;
            } else if reg == 14 {
                if self.selector & 0x4000 == 0 {
                    self.address = v;
                } else {
                    let k = ((self.selector & 31) as u8, self.address);
                    self.writes.push((Register::Mmd(k.0, k.1), v));
                    let v = match (k == (7, 0x200), self.an_stuck_off) {
                        (true, true) => v & !0x1200,
                        (true, false) => v & !0x200,
                        _ => v,
                    };
                    self.mmd.insert(k, v);
                }
            } else {
                self.writes.push((Register::C22(reg), v));
                // Real W0C semantics, not a RAM model that could accept replay.
                let v = if reg == 0x17 {
                    (v & !0xc) | (self.c22[&reg] & v & 0xc)
                } else {
                    v
                };
                self.c22.insert(reg, v);
            }
            Ok(())
        }
        async fn delay_ms(&mut self, ms: u64) {
            self.now += ms;
        }
    }
    fn run<T>(f: impl core::future::Future<Output = T>) -> T {
        use core::task::{Context, Poll, Waker};
        match std::pin::pin!(f)
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(r) => r,
            Poll::Pending => panic!("model unexpectedly blocked"),
        }
    }
    #[test]
    fn bootstrap_preserves_unowned_bits_and_clock_and_commits_an_last() {
        let mut p = Model::new();
        let r = run(initialize(&mut p)).unwrap();
        assert_eq!(
            (r.id1, r.id2, r.reset_samples, r.clock_output),
            (0x2000, 0x181, 3, 1)
        );
        assert_eq!(r.mac1 & 0x2f3, 0xa1);
        assert_eq!(r.mac1 & !0x2f3, 0x6af5 & !0x2f3);
        assert_eq!(r.mac2, 0x743);
        assert_eq!(
            p.writes,
            vec![
                (Register::C22(0), 0x8000),
                (Register::C22(0x17), 0x68ad),
                (Register::C22(0x18), 0x743),
                (Register::Mmd(7, 0x202), 0x8111),
                (Register::Mmd(7, 0x203), 0xc010),
                (Register::Mmd(7, 0x204), 0xa001),
                (Register::Mmd(7, 0x20e), 0xa002),
                (Register::Mmd(7, 0x200), 0x9200)
            ]
        );
        assert_eq!(p.now, 67);
        assert_eq!(p.mmd[&(31, 0x463)], 1);
    }
    #[test]
    fn mmd_codec_is_exact_and_invalid_device_has_no_side_effects() {
        let mut p = Model::new();
        assert_eq!(read_mmd(&mut p, 31, 0x463), Ok(1));
        assert_eq!(
            p.ops,
            vec![
                (true, 13, 31),
                (true, 14, 0x463),
                (true, 13, 0x401f),
                (false, 14, 0)
            ]
        );
        p.ops.clear();
        assert_eq!(read_mmd(&mut p, 32, 0), Err(Error::Address));
        assert!(p.ops.is_empty());
    }
    #[test]
    fn wrong_id_and_nonresponse_never_reset_or_configure() {
        let mut p = Model::new();
        p.c22.insert(2, 0);
        assert_eq!(
            run(initialize(&mut p)).unwrap_err(),
            Error::WrongId(0, 0x181)
        );
        assert!(p.writes.is_empty());
        let mut p = Model::new();
        p.c22.insert(3, 0xffff);
        assert_eq!(
            run(initialize(&mut p)).unwrap_err(),
            Error::InvalidRead(Register::C22(3))
        );
        assert!(p.writes.is_empty());
    }
    #[test]
    fn a_failed_or_wrong_identity_read_is_tried_again_1_ms_later() {
        let mut clean = Model::new();
        run(initialize(&mut clean)).unwrap();
        for n in 1..=2 {
            let mut p = Model::new();
            p.fail = Some(n);
            run(initialize(&mut p)).unwrap();
            assert_eq!(p.now, clean.now + 1);
            assert_eq!(p.ops.len(), clean.ops.len() + 2);
            assert_eq!(p.writes, clean.writes);
        }
        // An identity that stays wrong: 200 attempts over 200 ms, then the last answer.
        let mut p = Model::new();
        p.c22.insert(2, 0);
        assert_eq!(
            run(initialize(&mut p)).unwrap_err(),
            Error::WrongId(0, 0x181)
        );
        assert_eq!(p.ops.iter().filter(|(w, r, _)| !w && *r == 2).count(), 200);
        assert_eq!(p.now, 60 + 199);
    }
    #[test]
    fn stuck_reset_stops_after_exactly_100_samples_before_mac_or_an() {
        let mut p = Model::new();
        p.stuck = true;
        assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::ResetTimeout);
        assert_eq!(p.now, 160);
        assert_eq!(p.writes, vec![(Register::C22(0), 0x8000)]);
        assert_eq!(p.ops.iter().filter(|(w, r, _)| !w && *r == 0).count(), 100);
    }
    #[test]
    fn every_bus_failure_after_the_identity_stops_at_the_first_error_without_replay() {
        let mut good = Model::new();
        run(initialize(&mut good)).unwrap();
        // The two identity reads and the BMCR reads during the reset are tried again (tests
        // above and below); any other failure is final.
        for n in 3..=good.ops.len() {
            if good.ops[n - 1] == (false, 0, 0) {
                continue;
            }
            let mut p = Model::new();
            p.fail = Some(n);
            assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::Io(Fault::Wire));
            assert_eq!(p.ops.len(), n);
        }
    }
    #[test]
    fn a_failed_bmcr_read_during_the_reset_is_one_more_sample() {
        let mut good = Model::new();
        run(initialize(&mut good)).unwrap();
        let first = good.ops.iter().position(|op| *op == (false, 0, 0)).unwrap() + 1;
        let mut p = Model::new();
        p.fail = Some(first);
        run(initialize(&mut p)).unwrap();
        assert_eq!(p.writes, good.writes);
        assert_eq!(p.now, good.now + 1);
    }
    #[test]
    fn readback_mismatch_is_terminal_before_an_restart() {
        let mut p = Model::new();
        p.corrupt = Some((7, 0x203));
        // Corrupting both reads would preserve the wrong unowned bit; inject
        // a failed acknowledgment on the write through a dedicated wrapper.
        struct Corrupt(Model);
        impl Port for Corrupt {
            type Error = Fault;
            fn read22(&mut self, r: u8) -> Result<u16, Fault> {
                let v = self.0.read22(r)?;
                Ok(
                    if r == 14
                        && self.0.selector == 0x4007
                        && self.0.address == 0x203
                        && self
                            .0
                            .writes
                            .iter()
                            .any(|(r, _)| *r == Register::Mmd(7, 0x203))
                    {
                        v ^ 0x4000
                    } else {
                        v
                    },
                )
            }
            fn write22(&mut self, r: u8, v: u16) -> Result<(), Fault> {
                self.0.write22(r, v)
            }
            async fn delay_ms(&mut self, ms: u64) {
                self.0.delay_ms(ms).await;
            }
        }
        let mut p = Corrupt(p);
        assert!(matches!(
            run(initialize(&mut p)),
            Err(Error::Readback {
                register: Register::Mmd(7, 0x203),
                ..
            })
        ));
        assert!(
            !p.0.writes
                .iter()
                .any(|(r, _)| *r == Register::Mmd(7, 0x200))
        );
    }
    #[test]
    fn carrier_is_a_fresh_vendor_bit_and_invalid_reads_are_not_link_up() {
        let mut p = Model::new();
        assert_eq!(link(&mut p), Ok(true));
        p.c22.insert(0x10, 0x80);
        assert_eq!(link(&mut p), Ok(false));
        p.c22.insert(0x10, 0xffff);
        assert_eq!(link(&mut p), Err(Error::InvalidRead(Register::C22(0x10))));
    }
    #[test]
    fn fifo_status_is_never_cleared_or_recreated_by_configuration() {
        for flags in [0, 4, 8, 12] {
            let mut p = Model::new();
            p.c22.insert(0x17, 0x6af1 | flags);
            let r = run(initialize(&mut p)).unwrap();
            assert_eq!(r.mac1 & 12, flags);
            let written = p
                .writes
                .iter()
                .find(|(r, _)| *r == Register::C22(0x17))
                .unwrap()
                .1;
            assert_eq!(written & 12, 12);
        }
    }
    #[test]
    fn mac_profile_drift_is_repaired_without_phy_reset_or_an_restart() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
        let clock = p.mmd[&(31, 0x463)];
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        run(profile.step(&mut p, 1000, &stats));
        assert_eq!(p.c22[&0x17] & 0x2f3, 0xa1);
        assert_eq!(p.writes.len(), 1);
        assert!(!p.writes.iter().any(|w| w.0 == Register::C22(0)));
        assert_eq!(p.mmd[&(31, 0x463)], clock);
        assert_eq!(profile.left, 2);
    }
    #[test]
    fn advertisement_drift_is_rewritten_then_an_restarts() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.mmd.insert((7, 0x203), p.mmd[&(7, 0x203)] & !0x4000);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        // The audit reaches 7.0x203 at its fourth step (0x17, 0x18, 7.0x202, 7.0x203).
        for n in 1..=4 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        assert_eq!(p.writes[0], (Register::Mmd(7, 0x203), p.mmd[&(7, 0x203)]));
        assert_eq!(p.mmd[&(7, 0x203)] & 0x4000, 0x4000);
        let last = *p.writes.last().unwrap();
        assert_eq!(last.0, Register::Mmd(7, 0x200));
        assert_ne!(last.1 & 0x200, 0);
    }
    #[test]
    fn bring_up_clears_loopbacks_low_power_tx_disable_eee_and_test_modes_left_by_a_previous_run() {
        let mut p = Model::new();
        p.c22.insert(0x16, 0x0104);
        for (key, value) in [
            ((1, 0x0000), 0x0801),
            ((1, 0x08f6), 0x5c01),
            ((1, 0x08f8), 0x2000),
            ((3, 0x0000), 0x4000),
        ] {
            p.mmd.insert(key, value);
        }
        run(initialize(&mut p)).unwrap();
        assert_eq!(p.c22[&0x16], 0x0100);
        assert_eq!(p.mmd[&(1, 0x0000)], 0);
        // With autonegotiation (the default) no forced 2.4 Vpp level is kept either.
        assert_eq!(p.mmd[&(1, 0x08f6)], 0);
        assert_eq!(p.mmd[&(1, 0x08f8)], 0);
        assert_eq!(p.mmd[&(3, 0x0000)], 0);
    }
    #[test]
    fn a_wrong_an_control_read_during_the_restart_never_switches_autonegotiation_off() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.mmd.insert((7, 0x203), p.mmd[&(7, 0x203)] & !0x4000);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        // The repair reads AN_CONTROL once (no drift); its next read, around the restart, is
        // wrong (autonegotiation appears off).
        p.corrupt_nth = Some(((7, 0x200), 2));
        for n in 1..=4 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        // The wrong read was read again before anything was rewritten: one restart only.
        assert_ne!(p.mmd[&(7, 0x200)] & 0x1000, 0);
        assert_eq!(profile.restart, Restart::Done);
        let restarts = p
            .writes
            .iter()
            .filter(|w| w.0 == Register::Mmd(7, 0x200))
            .count();
        assert_eq!(restarts, 1);
    }
    #[test]
    fn an_enable_bit_that_never_reads_back_costs_restarts_from_the_budget_only() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.an_stuck_off = true;
        p.mmd.insert((7, 0x203), p.mmd[&(7, 0x203)] & !0x4000);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        // Repair and first restart at 4, restarts at 5 and 7, the last check reads off at 8.
        for n in 1..=7 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        assert_eq!(stats.snapshot()[Counter::Unrepaired as usize], 0);
        run(profile.step(&mut p, 8000, &stats));
        assert_eq!(profile.left, 0);
        assert_eq!(stats.snapshot()[Counter::Unrepaired as usize], 1);
        for n in 9..=40 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        assert_eq!(stats.snapshot()[Counter::Unrepaired as usize], 1);
        let restarts = p
            .writes
            .iter()
            .filter(|w| w.0 == Register::Mmd(7, 0x200))
            .count();
        assert_eq!(restarts, 3);
        assert_eq!(profile.left, 0);
        let counters = stats.snapshot();
        assert_eq!(counters[Counter::RepairLeft as usize], 0);
        assert_eq!(counters[Counter::RepairFail as usize], 3);
        assert_eq!(counters[Counter::Repair as usize], 0);
        // With no repair left the audit still reads the whole profile, MAC registers included.
        assert_audit_visits_the_mac_registers(&mut profile, &mut p, 41, &stats);
        assert_eq!(p.writes.len(), restarts + 1);
    }
    fn assert_audit_visits_the_mac_registers(
        profile: &mut Profile,
        p: &mut Model,
        from: u64,
        stats: &crate::rmii_recovery::Counters,
    ) {
        p.ops.clear();
        // Seven steps cover the default profile: 0x17, 0x18 and five MMD registers.
        for n in from..from + 7 {
            run(profile.step(p, n * 1000, stats));
        }
        for reg in [0x17, 0x18] {
            assert!(p.ops.contains(&(false, reg, 0)), "0x{reg:x} not audited");
        }
    }
    #[test]
    fn an_unreadable_an_control_while_verifying_does_not_stop_the_audit() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        profile.restart = Restart::Verify;
        p.unreadable = Some((7, 0x200));
        assert_audit_visits_the_mac_registers(&mut profile, &mut p, 1, &stats);
        assert_eq!(profile.restart, Restart::Verify);
        p.unreadable = None;
        run(profile.step(&mut p, 8000, &stats));
        assert_eq!(profile.restart, Restart::Done);
    }
    #[test]
    fn a_failed_verify_read_then_an_audit_finding_an_off_restarts_once() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.mmd.insert((7, 0x200), 0);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        profile.restart = Restart::Verify;
        // The audit is at AN_CONTROL; the verify read fails on the bus, once.
        profile.index = 6;
        p.fail = Some(p.ops.len() + 1);
        run(profile.step(&mut p, 1000, &stats));
        assert_eq!(p.writes, vec![(Register::Mmd(7, 0x200), 0x1200)]);
        assert_eq!(profile.left, 2);
        assert_eq!(profile.restart, Restart::Done);
        let counters = stats.snapshot();
        assert_eq!(counters[Counter::MdioErr as usize], 1);
        assert_eq!(counters[Counter::Repair as usize], 1);
        assert_eq!(counters[Counter::RepairFail as usize], 0);
    }
    #[test]
    fn an_enable_bit_found_off_is_restored_by_the_restart_write_alone() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.mmd.insert((7, 0x200), 0);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        // AN_CONTROL is the seventh register of the audit.
        for n in 1..=7 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        assert_eq!(p.writes, vec![(Register::Mmd(7, 0x200), 0x1200)]);
        assert_eq!(profile.restart, Restart::Done);
        assert_eq!(stats.snapshot()[Counter::Repair as usize], 1);
    }
    #[test]
    fn a_wrong_read_of_another_register_during_a_repair_is_not_rewritten() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        run(profile.step(&mut p, 1000, &stats));
        p.writes.clear();
        // The next MAC drift is repaired while 0x18 gives one wrong read.
        p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
        p.corrupt_once = Some((0, 0x18));
        profile.index = 0;
        run(profile.step(&mut p, 2000, &stats));
        assert!(p.corrupt_once.is_none(), "0x18 was read during the repair");
        assert!(p.writes.iter().all(|w| w.0 == Register::C22(0x17)));
        assert_eq!(profile.restart, Restart::Done);
    }
    #[test]
    fn applying_a_configuration_settles_an_owed_restart() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        let mut profile = Profile::new(0);
        profile.restart = Restart::Write;
        let other = crate::t1l_config::Config {
            high: true,
            ..crate::t1l_config::Config::DEFAULT
        };
        run(profile.apply(&mut p, other)).unwrap();
        assert_eq!(profile.restart, Restart::Done);
    }
    #[test]
    fn an_owed_an_restart_is_done_at_the_next_step_even_with_clean_registers() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        // As if the advertisement was rewritten and the restart then failed on the bus.
        profile.restart = Restart::Write;
        run(profile.step(&mut p, 1000, &stats));
        assert_eq!(p.writes.len(), 1);
        assert_eq!(p.writes[0].0, Register::Mmd(7, 0x200));
        assert_ne!(p.writes[0].1 & 0x200, 0);
        assert_eq!(profile.restart, Restart::Verify);
        assert_eq!(profile.left, 2);
        run(profile.step(&mut p, 2000, &stats));
        assert_eq!(p.writes.len(), 1);
        assert_eq!(profile.restart, Restart::Done);
    }
    #[test]
    fn a_wrong_read_that_reads_right_the_second_time_is_not_repaired() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        p.corrupt_once = Some((0, 0x17));
        run(profile.step(&mut p, 1000, &stats));
        assert!(p.writes.is_empty());
        assert_eq!(profile.left, 3);
        assert_eq!(stats.snapshot()[Counter::ProfileBad as usize], 0);
    }
    #[test]
    fn three_repairs_exhaust_the_budget_until_a_whole_clean_audit() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        for n in 1..=3 {
            p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
            run(profile.step(&mut p, n * 1000, &stats));
            assert_eq!(profile.left, 3 - n as u8);
        }
        // The third repair worked: no budget left, but nothing reads wrong, so health is fine.
        let unrepaired =
            |stats: &crate::rmii_recovery::Counters| stats.snapshot()[Counter::Unrepaired as usize];
        assert_eq!(unrepaired(&stats), 0);
        let writes = p.writes.len();
        p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
        run(profile.step(&mut p, 4000, &stats));
        assert_eq!(p.writes.len(), writes);
        assert_eq!(unrepaired(&stats), 1);
        p.c22.insert(0x17, (p.c22[&0x17] & !0x2f3) | 0xa1);
        for n in 5..=17 {
            run(profile.step(&mut p, n * 1000, &stats));
        }
        assert_eq!(profile.left, 3);
        assert_eq!(unrepaired(&stats), 0);
        assert_eq!(p.writes.len(), writes);
    }
    #[test]
    fn an_unreadable_audit_is_not_drift_and_does_not_repair_or_renew_budget() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        profile.left = 1;
        let before = p.ops.len();
        p.fail = Some(before + 1);
        run(profile.step(&mut p, 1000, &stats));
        assert_eq!(p.ops.len(), before + 1);
        assert!(p.writes.is_empty());
        assert_eq!(profile.left, 1);
        assert_eq!(profile.matches, 0);
    }

    #[test]
    fn failed_repair_stops_at_the_first_write_error_and_consumes_only_three_attempts() {
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        p.c22.insert(0x17, p.c22[&0x17] ^ 0x20);
        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        for n in 1..=3 {
            p.fail = Some(p.ops.len() + 3);
            run(profile.step(&mut p, n * 1000, &stats));
            assert!(p.writes.is_empty());
            assert_eq!(profile.left, 3 - n as u8);
        }
        // With no repair left the wrong value is still read twice before it counts.
        let before = p.ops.len();
        run(profile.step(&mut p, 4000, &stats));
        assert_eq!(p.ops.len(), before + 2);
        assert_eq!(
            &stats.snapshot()[Counter::ProfileBad as usize..=Counter::Unrepaired as usize],
            &[4, 0, 3, 0, 1]
        );
    }

    #[test]
    fn persisted_t1l_policy_programs_boot_and_audit_uses_the_verified_policy() {
        use crate::t1l_config::Config;
        for role in 0..5 {
            for an in [false, true] {
                for (high, only_1v) in [(false, false), (true, false), (false, true)] {
                    let config = Config {
                        role,
                        an,
                        high,
                        only_1v,
                    };
                    if !config.valid() {
                        continue;
                    }
                    let bytes = crate::settings::format::Config::DEFAULT.with_t1l(config.encode());
                    let loaded = Config::decode(bytes.t1l()).unwrap();
                    let mut p = Model::new();
                    run(initialize_config(&mut p, loaded)).unwrap();
                    let (patches, n) = loaded.patches(false);
                    for patch in &patches[..n] {
                        assert_eq!(
                            p.mmd.get(&(patch.mmd, patch.reg)).copied().unwrap_or(0) & patch.mask,
                            patch.value
                        );
                    }
                    let mut profile = Profile::with_config(0, loaded);
                    let stats = crate::rmii_recovery::Counters::new();
                    p.writes.clear();
                    for i in 1..=2 * (n + 2) {
                        run(profile.step(&mut p, i as u64 * 1000, &stats));
                    }
                    assert!(p.writes.is_empty());
                }
            }
        }
        for role in 0..=255 {
            for flags in 0..=255 {
                let result = Config::decode([role, flags]);
                // Bit 2 is 1.0 Vpp only, refused together with bit 1 (2.4 Vpp).
                assert_eq!(
                    result.is_some(),
                    flags & !7 == 0 && flags & 6 != 6 && role < 5 && (flags & 1 != 0 || role >= 3)
                );
            }
        }
    }
    #[test]
    fn t1l_admin_readback_precedes_reply_and_only_success_can_be_persisted() {
        use crate::{t1l_config::Config, t1l_control::Control};
        let mut p = Model::new();
        run(initialize(&mut p)).unwrap();
        p.writes.clear();
        let control = Control::new();
        control.booted(0x20000181);
        let persisted = Box::leak(Box::new(
            crate::settings_flash::tests::runtime_tests::Fixture::new().load(),
        ));
        control.bind_settings(persisted);

        let stats = crate::rmii_recovery::Counters::new();
        let mut profile = Profile::new(0);
        let c = Config {
            role: 2,
            ..Config::DEFAULT
        };
        control.submit(c).unwrap();
        assert!(control.snapshot().pending);
        assert_eq!(persisted.config().t1l(), Config::DEFAULT.encode());
        run(control.service(&mut p, &mut profile, &stats));
        assert!(run(control.completed()));
        assert_eq!(persisted.config().t1l(), c.encode());
        assert_eq!(control.snapshot().applied, c);
        assert_eq!(p.writes.last().unwrap().0, Register::Mmd(7, 0x200));
        p.writes.clear();
        control.submit(c).unwrap();
        run(control.service(&mut p, &mut profile, &stats));
        assert!(run(control.completed()));
        assert!(p.writes.is_empty());
        p.fail = Some(p.ops.len() + 1);
        control.submit(Config::DEFAULT).unwrap();
        run(control.service(&mut p, &mut profile, &stats));
        assert!(!run(control.completed()));
        assert_eq!(control.snapshot().wanted, c);
        assert_eq!(control.snapshot().applied, c);
        assert!(control.snapshot().failed);
        assert_eq!(persisted.config().t1l(), c.encode());
    }
    #[test]
    fn returning_to_the_settings_after_a_partial_apply_writes_them_again() {
        use crate::t1l_config::Config;
        let high = Config {
            high: true,
            ..Config::DEFAULT
        };
        // Fail at the first operation that follows a write.
        let (mut p, mut profile) = (1..)
            .find_map(|n| {
                let mut p = Model::new();
                run(initialize(&mut p)).unwrap();
                p.writes.clear();
                let mut profile = Profile::new(0);
                p.fail = Some(p.ops.len() + n);
                let failed = run(profile.apply(&mut p, high)).is_err();
                (failed && !p.writes.is_empty()).then_some((p, profile))
            })
            .unwrap();
        assert_eq!(p.mmd[&(7, 0x204)] & 0x1000, 0x1000);
        p.fail = None;
        run(profile.apply(&mut p, Config::DEFAULT)).unwrap();
        let (patches, n) = Config::DEFAULT.patches(false);
        for patch in &patches[..n] {
            assert_eq!(
                p.mmd.get(&(patch.mmd, patch.reg)).copied().unwrap_or(0) & patch.mask,
                patch.value
            );
        }
        p.writes.clear();
        run(profile.apply(&mut p, Config::DEFAULT)).unwrap();
        assert!(p.writes.is_empty());
    }
}

#[cfg(test)]
mod cooperative_status_tests {
    use super::*;
    #[test]
    fn mdio_coop_carrier_value_reuses_exact_invalid_read_and_up_bit_contract() {
        for value in 0..=u16::MAX {
            let v = link_status::<()>(value);
            if value == u16::MAX {
                assert_eq!(v, Err(Error::InvalidRead(Register::C22(0x10))));
            } else {
                assert_eq!(v, Ok(value & 1 != 0));
            }
        }
    }
}

/// The last valid carrier reading, kept through up to one second of failed reads.
pub struct LinkCache {
    up: bool,
    last: Option<u64>,
}
impl LinkCache {
    pub const fn new() -> Self {
        Self {
            up: false,
            last: None,
        }
    }
    pub fn valid(&self, now: u64) -> bool {
        self.last.is_some_and(|at| now.saturating_sub(at) < 1000)
    }
    pub fn sample<E>(
        &mut self,
        now: u64,
        result: Result<u16, E>,
        stats: &crate::rmii_recovery::Counters,
    ) -> bool {
        match result {
            Ok(word) if word != 0xffff => {
                self.up = word & 1 != 0;
                self.last = Some(now);
            }
            Ok(_) => stats.bump(Counter::MdioFfff),
            Err(_) => stats.bump(Counter::MdioErr),
        }
        if self
            .last
            .is_some_and(|last| now.saturating_sub(last) >= 1000)
        {
            self.up = false;
            self.last = None;
            stats.bump(Counter::LinkExpired);
        }
        self.up
    }
}
#[cfg(test)]
mod link_cache_tests {
    use super::*;
    use crate::rmii_recovery::Counters;
    #[test]
    fn one_failed_read_keeps_the_confirmed_link_and_valid_read_renews_the_deadline() {
        let mut cache = LinkCache::new();
        let stats = Counters::new();
        assert!(cache.sample(0, Ok::<_, ()>(1), &stats));
        assert!(cache.sample(250, Err(()), &stats));
        assert!(cache.sample(999, Err(()), &stats));
        assert!(cache.sample(999, Ok::<_, ()>(1), &stats));
        assert!(cache.sample(1500, Err(()), &stats));
    }
    #[test]
    fn unreadable_expires_at_one_second_and_recovers_without_reset() {
        let mut cache = LinkCache::new();
        let stats = Counters::new();
        assert!(cache.sample(100, Ok::<_, ()>(1), &stats));
        assert!(cache.sample(1099, Ok::<_, ()>(0xffff), &stats));
        assert!(!cache.sample(1100, Err(()), &stats));
        assert!(!cache.sample(5000, Err(()), &stats));
        assert!(cache.sample(5001, Ok::<_, ()>(1), &stats));
        assert!(!cache.sample(5002, Ok::<_, ()>(0), &stats));
        assert_eq!(
            &stats.snapshot()[Counter::MdioErr as usize..=Counter::LinkExpired as usize],
            &[2, 1, 1]
        );
    }
}
