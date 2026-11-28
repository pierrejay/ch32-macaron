//! The chip side of the system module: watchdog (IWDG), reset flags, fault record and reset.
use super::*;
struct Hardware;
impl Io for Hardware {
    fn read(&self, r: Register) -> u32 {
        unsafe { (address(r) as *const u32).read_volatile() }
    }
    fn write(&mut self, r: Register, value: u32) {
        unsafe { (address(r) as *mut u32).write_volatile(value) }
    }
}
fn address(r: Register) -> usize {
    match r {
        Register::Reset => 0x40021024,
        Register::Key => 0x40003000,
        Register::Prescaler => 0x40003004,
        Register::Reload => 0x40003008,
        Register::Status => 0x4000300c,
    }
}
pub fn boot() -> u32 {
    // The IWDG may already run here (hardware watchdog option byte, or a start without a
    // reset). Reloading does not start it.
    Hardware.write(Register::Key, 0xaaaa);
    let raw = Hardware.read(Register::Reset);
    let cause = reset_cause(raw);
    RESET_CAUSE.store(cause, Relaxed);
    unsafe {
        let dst = core::ptr::addr_of_mut!(HEALTH_RETAINED.journal);
        publish_words(dst, dst.read_volatile().next(cause));
    }
    // Capture before clearing sticky flags; leave the LSI control bits unchanged.
    Hardware.write(Register::Reset, raw | (1 << 24));
    raw
}
pub fn start() {
    let fault = configure(&mut Hardware, 1_000_000);
    INIT_FAULT.store(fault, Relaxed);
    ARMED.store(u32::from(fault == 0), Relaxed);
}
// Set while the stall in progress is recorded; cleared at boot and when every owner is back.
static STALL_RECORDED: AtomicU32 = AtomicU32::new(0);
pub fn maintain(now: u32) -> bool {
    let missing = stale(OWNERS.each_ref().map(Heartbeat::snapshot), now);
    if missing == 0 {
        STALL_RECORDED.store(0, Relaxed);
        if ARMED.load(Relaxed) != 0 {
            Hardware.write(Register::Key, 0xaaaa);
            return true;
        }
        false
    } else {
        // Record each stall once while maintenance can still run. A synchronous CPU hang
        // is instead identified by the next boot's hardware watchdog cause.
        if STALL_RECORDED.load(Relaxed) == 0 {
            STALL_RECORDED.store(1, Relaxed);
            record(4, missing);
        }
        false
    }
}
pub fn record(kind: u32, code: u32) {
    // Only a CPU trap (hard fault, NMI, unexpected interrupt) sets mcause and mepc; for a
    // fault the firmware finds itself they would describe an older trap or interrupt.
    let (mut cause, mut pc) = (0u32, 0u32);
    if matches!(kind, 0 | 1 | 3) {
        unsafe {
            core::arch::asm!("csrr {0}, mcause","csrr {1}, mepc",out(reg)cause,out(reg)pc,options(nomem,nostack));
        }
    }
    unsafe {
        let dst = core::ptr::addr_of_mut!(HEALTH_RETAINED.fault);
        publish_words(dst, dst.read_volatile().next(kind, cause, pc, code));
    }
}
pub fn trap(kind: u32, code: u32) -> ! {
    unsafe {
        core::arch::asm!("csrc 0x800, {0}",in(reg)0x88u32,options(nostack));
    }
    record(kind, code);
    reboot()
}
pub fn reboot() -> ! {
    unsafe {
        core::arch::asm!("csrc 0x800, {0}",in(reg)0x88u32,options(nostack));
        core::arch::asm!("fence iorw, iorw", options(nostack));
        // WCH PFIC system reset request.
        (0xe000e048 as *mut u32).write_volatile(0xbeef0080);
    }
    loop {
        core::hint::spin_loop();
    }
}
