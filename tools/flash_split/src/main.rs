//! Sets the CH32V307 option bytes to the 192 KiB Flash / 128 KiB RAM split the firmware needs:
//! erase the eight option halfwords, then write them with the new USER byte, the data and write
//! protection bytes the chip loaded at reset, and no read protection. The split takes effect at the
//! next reset.
//!
//! It waits two seconds before touching anything: a probe that has just written it resets the chip
//! again to read the Flash back, and a reset between the erase and the rewrite would leave the
//! option bytes erased.
//!
//! The sequence is the reference manual's (CH32FV2x_V3xRM §32.6.2-3): after the erase and after
//! each halfword, wait for the end-of-operation flag, then clear it. Each step also pauses before
//! going on: without that pause, halfwords were lost at the next reset, although every one read
//! back right before it.
//!
//! The result, for the probe (`FLASH_SPLIT_RESULT`) and on the LED:
//! 1 already set, nothing written (slow blink); 2 written, reset the board (fast blink);
//! 3 read back wrong, or 4 an operation did not end (LED on).
#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};

use ch32_metapac as _;

const FLASH: usize = 0x4002_2000;
const KEYR: *mut u32 = (FLASH + 0x04) as _;
const OBKEYR: *mut u32 = (FLASH + 0x08) as _;
const STATR: *mut u32 = (FLASH + 0x0C) as _;
const EOP: u32 = 1 << 5;
const CTLR: *mut u32 = (FLASH + 0x10) as _;
/// The option bytes as loaded at reset: error flag, then USER, DATA0 and DATA1 from bit 2.
const OBR: *const u32 = (FLASH + 0x1C) as _;
const OBERR: u32 = 1 << 0;
/// WRPR0..3 as loaded at reset.
const WPR: *const u32 = (FLASH + 0x20) as _;
const KEYS: [u32; 2] = [0x4567_0123, 0xCDEF_89AB];
const BSY: u32 = 1 << 0;
const OPTPG: u32 = 1 << 4;
const OPTER: u32 = 1 << 5;
const STRT: u32 = 1 << 6;
const LOCK: u32 = 1 << 7;
/// RDPR, USER, DATA0, DATA1, WRPR0..3: each a byte and its complement.
const OPTION_BYTES: *mut u16 = 0x1FFF_F800 as _;
/// No read protection.
const RDPR: u8 = 0xA5;
/// SRAM_CODE_MODE 00 (192 KiB Flash, 128 KiB RAM) in bits 7:6; software watchdog, no reset
/// on stop or standby in the low bits.
const USER: u8 = 0x3F;

const RCC_APB2PCENR: *mut u32 = 0x4002_1018 as _;
#[cfg(any(feature = "board-t1s-t1l-wcu6", feature = "board-t1s-10base-t-wcu6"))]
const LED: (usize, u32, u32) = (0x4001_0800, 2, 3); // GPIOA, IOPAEN, PA3
#[cfg(feature = "board-devkit-vct6")]
const LED: (usize, u32, u32) = (0x4001_0C00, 3, 5); // GPIOB, IOPBEN, PB5

#[unsafe(no_mangle)]
static mut FLASH_SPLIT_RESULT: u32 = 0;

/// Several seconds at the 8 MHz clock the chip starts on. Lifting read protection first erases
/// the whole Flash, which takes about a second.
const TIMEOUT: u32 = 10_000_000;
/// The gap the probe left between operations, with margin.
const PAUSE_MS: u32 = 150;

/// For the probe: status polls until each operation ended (erase, then the eight halfwords), and
/// the status register after the pause.
#[unsafe(no_mangle)]
static mut FLASH_SPLIT_WAITS: [u32; 9] = [0; 9];
#[unsafe(no_mangle)]
static mut FLASH_SPLIT_STATUS: [u32; 9] = [0; 9];

/// Waits until the hardware reports the operation ended, then clears that flag (written as 1).
fn finish(step: usize) -> bool {
    for n in 0..TIMEOUT {
        let status = unsafe { read_volatile(STATR) };
        if status & EOP != 0 && status & BSY == 0 {
            wait_ms(PAUSE_MS);
            unsafe {
                (*core::ptr::addr_of_mut!(FLASH_SPLIT_WAITS))[step] = n;
                (*core::ptr::addr_of_mut!(FLASH_SPLIT_STATUS))[step] = read_volatile(STATR);
                write_volatile(STATR, EOP);
            }
            return true;
        }
    }
    false
}

fn set(bits: u32) {
    unsafe { write_volatile(CTLR, read_volatile(CTLR) | bits) };
}

fn clear(bits: u32) {
    unsafe { write_volatile(CTLR, read_volatile(CTLR) & !bits) };
}

fn halfword(byte: u8) -> u16 {
    (!byte as u16) << 8 | byte as u16
}

fn program() -> u32 {
    // What the chip loaded, not the option area: after an erase cut short, that area reads
    // erased, and writing it back would turn read and write protection on. A protected chip
    // cannot be written by a probe, so read protection here can only come from such a cut.
    let (obr, wpr) = unsafe { (read_volatile(OBR), read_volatile(WPR)) };
    if obr & OBERR == 0 && (obr >> 2) as u8 == USER {
        return 1;
    }
    let bytes = [RDPR, USER, (obr >> 10) as u8, (obr >> 18) as u8, wpr as u8, (wpr >> 8) as u8,
        (wpr >> 16) as u8, (wpr >> 24) as u8].map(halfword);
    while unsafe { read_volatile(STATR) } & BSY != 0 {}
    // A flag left by an earlier operation would end the first wait at once.
    unsafe { write_volatile(STATR, EOP) };
    unsafe {
        for key in KEYS {
            write_volatile(KEYR, key);
        }
        for key in KEYS {
            write_volatile(OBKEYR, key);
        }
    }
    set(OPTER);
    set(STRT);
    // Erased option bytes load as read protection: write every halfword even after a wait that
    // ran out.
    let mut ended = finish(0);
    clear(OPTER);
    set(OPTPG);
    for (i, b) in bytes.iter().enumerate() {
        unsafe { write_volatile(OPTION_BYTES.add(i), *b) };
        ended &= finish(i + 1);
    }
    clear(OPTPG);
    set(LOCK);
    let back = (0..8).all(|i| unsafe { read_volatile(OPTION_BYTES.add(i)) } == bytes[i]);
    match (ended, back) {
        (false, _) => 4,
        (true, true) => 2,
        (true, false) => 3,
    }
}

/// At least `ms` at 8 MHz: the loop takes three cycles or more.
fn wait_ms(ms: u32) {
    for _ in 0..ms * 2_700 {
        // A loop with no side effect would be optimised away.
        unsafe { core::arch::asm!("nop") };
    }
}

#[qingke_rt::entry]
fn main() -> ! {
    wait_ms(2_000);
    let result = program();
    unsafe { write_volatile(core::ptr::addr_of_mut!(FLASH_SPLIT_RESULT), result) };
    let (port, clock, pin) = LED;
    let (cfglr, outdr) = (port as *mut u32, (port + 0x0C) as *mut u32);
    unsafe {
        write_volatile(RCC_APB2PCENR, read_volatile(RCC_APB2PCENR) | 1 << clock);
        // Push-pull output, 2 MHz.
        let shift = pin * 4;
        write_volatile(cfglr, read_volatile(cfglr) & !(0xF << shift) | 0x2 << shift);
    }
    let half_period_ms = match result {
        1 => 500,
        2 => 100,
        _ => 0,
    };
    loop {
        unsafe { write_volatile(outdr, read_volatile(outdr) | 1 << pin) };
        if half_period_ms == 0 {
            continue;
        }
        wait_ms(half_period_ms);
        unsafe { write_volatile(outdr, read_volatile(outdr) & !(1 << pin)) };
        wait_ms(half_period_ms);
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
