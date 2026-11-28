//! Startup shared by every application, in the order the hardware needs it:
//! Flash handoff check, clocks, factory identity, HAL, then settings before
//! any network owner exists. Each entry point wires its own ports after.
use core::ptr::addr_of_mut;

// External debugger observation only; the Embassy main task is the sole writer.
#[repr(C)]
pub struct BringupState {
    magic: u32,
    version: u32,
    phase: u32,
    hclk_hz: u32,
    pclk1_hz: u32,
    pclk2_hz: u32,
    timer_wakeups: u32,
    uptime_ms: u32,
}

#[unsafe(no_mangle)]
pub static mut BRINGUP_STATE: BringupState = BringupState {
    magic: 0x4d_41_43_52,
    version: 2,
    phase: 0,
    hclk_hz: 0,
    pclk1_hz: 0,
    pclk2_hz: 0,
    timer_wakeups: 0,
    uptime_ms: 0,
};

/// Factory identity of this chip.
pub struct Identity {
    pub mac: [u8; 6],
    pub serial: &'static str,
}

/// How the board's 8 MHz clock reaches HSE: a CMOS oscillator (bypass) or a crystal.
pub use ch32_hal::rcc::HseMode as Hse;

/// Clocks for this board, its identity, then its parts.
pub fn board() -> (crate::board::Board, Identity) {
    let (p, id) = hardware(crate::board::HSE);
    (crate::board::Board::take(p), id)
}

/// Clocks and identity, then the HAL. Nothing reads the settings Flash yet.
pub fn hardware(hse: Hse) -> (ch32_hal::Peripherals, Identity) {
    crate::settings_boot::guard_hardware();
    crate::system::boot();
    if let Err(fault) = crate::clock_boot::prepare_hardware() {
        // SAFETY: single startup writer, before any timer/peripheral task exists.
        unsafe { addr_of_mut!(BRINGUP_STATE.phase).write_volatile(0x100 + fault as u32) };
        crate::system::clock_error(fault);
    }
    let identity = match crate::identity::read_factory_hsi() {
        Ok(identity) => identity,
        Err(error) => {
            // SAFETY: the startup task is still the sole mailbox writer.
            unsafe { addr_of_mut!(BRINGUP_STATE.phase).write_volatile(0x110 + error as u32) };
            loop {
                core::hint::spin_loop();
            }
        }
    };
    static SERIAL: crate::static_cell::StaticCell<[u8; 12]> = crate::static_cell::StaticCell::new();
    let serial = core::str::from_utf8(SERIAL.init_with(|| identity.serial_ascii())).unwrap();
    let mut config = ch32_hal::Config {
        rcc: ch32_hal::rcc::Config::SYSCLK_FREQ_144MHZ_HSE,
        ..Default::default()
    };
    config.rcc.apb1_pre = ch32_hal::rcc::APBPrescaler::DIV2;
    config.rcc.on_clock_error = crate::system::clock_error;
    config.rcc.hse.as_mut().unwrap().mode = hse;
    let peripherals = ch32_hal::init(config);
    (
        peripherals,
        Identity {
            mac: identity.mac,
            serial,
        },
    )
}

pub struct Product {
    pub heartbeat: ch32_hal::gpio::Output<'static>,
    pub settings: crate::settings_boot::Loaded,
}

/// Settings are read before any network owner, pin or transport exists.
pub fn product(
    flash: ch32_hal::Peri<'static, ch32_hal::peripherals::FLASH>,
    led: ch32_hal::Peri<'static, ch32_hal::gpio::AnyPin>,
) -> Product {
    let heartbeat =
        ch32_hal::gpio::Output::new(led, ch32_hal::gpio::Level::Low, ch32_hal::gpio::Speed::Low);
    let settings = unsafe {
        // SAFETY: sole FLASH singleton, HAL and timebase ready, Flash handoff checked in
        // `hardware()`.
        crate::settings_boot::read_before_network(flash)
    };
    let clocks = ch32_hal::rcc::clocks();
    // SAFETY: this task is the only firmware writer; no Rust reference is made
    // to the debugger mailbox. Volatile stores retain observable progress.
    unsafe {
        addr_of_mut!(BRINGUP_STATE.hclk_hz).write_volatile(clocks.hclk.0);
        addr_of_mut!(BRINGUP_STATE.pclk1_hz).write_volatile(clocks.pclk1.0);
        addr_of_mut!(BRINGUP_STATE.pclk2_hz).write_volatile(clocks.pclk2.0);
        addr_of_mut!(BRINGUP_STATE.phase).write_volatile(1);
    }
    Product {
        heartbeat,
        settings,
    }
}

pub(crate) async fn maintenance_with(
    mut tick: impl FnMut(u32),
    mut heartbeat: ch32_hal::gpio::Output<'static>,
) -> ! {
    let mut led = crate::system::Led::default();
    crate::system::start();
    let mut wakeups = 0u32;
    loop {
        // Service the timer and observer independently of the USB transfer future.
        crate::system::after_ms(10).await;
        wakeups = wakeups.wrapping_add(1);
        let uptime = crate::system::now_ms() as u32;
        tick(uptime);
        let fed = crate::system::maintain(uptime);
        heartbeat.set_level(led.poll(uptime, fed).into());
        // SAFETY: same single-writer mailbox contract as at initialization.
        unsafe {
            addr_of_mut!(BRINGUP_STATE.timer_wakeups).write_volatile(wakeups);
            addr_of_mut!(BRINGUP_STATE.uptime_ms).write_volatile(uptime);
            addr_of_mut!(BRINGUP_STATE.phase).write_volatile(2);
        }
    }
}
