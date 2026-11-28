//! Software MDIO on two GPIOs for the T1L PHY, timed by NOP delays rather than a timer.
use crate::{
    board::MdioParts,
    mdio_c22::{self, Io},
};
use ch32_hal::gpio::{Level, Output, OutputOpenDrain, Speed};

// At least 500 ns per half bit at 144 MHz (one cycle or more per NOP), so MDC
// stays at or below 1 MHz. It also bounds one cooperative MDIO slice.
pub const HALF_NOPS: u32 = 72;
pub struct Bus {
    mdc: Output<'static>,
    mdio: OutputOpenDrain<'static>,
    pulses: u32,
}
impl Bus {
    pub(crate) fn new(p: MdioParts) -> Self {
        // Each output level is set before the pin's mode: MDC starts low, MDIO released
        // (always open drain).
        Self {
            mdc: Output::new(p.mdc, Level::Low, Speed::High),
            mdio: OutputOpenDrain::new(p.mdio, Level::High, Speed::High),
            pulses: 0,
        }
    }
    pub fn read(&mut self, phy: u8, reg: u8) -> Result<u16, mdio_c22::Error> {
        mdio_c22::read(self, phy, reg)
    }
    pub fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), mdio_c22::Error> {
        mdio_c22::write(self, phy, reg, value)
    }
    pub fn idle(&self) -> (bool, bool, bool) {
        (
            self.mdc.is_set_low(),
            self.mdio.is_set_high(),
            self.mdio.is_high(),
        )
    }
    pub fn pulses(&self) -> u32 {
        self.pulses
    }
}
impl Io for Bus {
    fn data(&mut self, released: bool) {
        if released {
            self.mdio.set_high();
        } else {
            self.mdio.set_low();
        }
    }
    fn clock(&mut self, high: bool) {
        if high {
            self.mdc.set_high();
            self.pulses = self.pulses.wrapping_add(1);
        } else {
            self.mdc.set_low();
        }
    }
    fn sense(&mut self) -> bool {
        self.mdio.is_high()
    }
    #[inline(never)]
    fn half_bit(&mut self) {
        // A busy wait that does not depend on SysTick; GPIO, call and interrupt
        // overhead only lengthen it.
        unsafe {
            core::arch::asm!(
                ".rept {n}",
                "nop",
                ".endr",
                n = const HALF_NOPS,
                options(nomem, nostack)
            );
        }
    }
}
impl Drop for Bus {
    fn drop(&mut self) {
        self.mdc.set_low();
        self.mdio.set_high();
    }
}

impl crate::dp83::Port for Bus {
    type Error = mdio_c22::Error;
    fn read22(&mut self, reg: u8) -> Result<u16, Self::Error> {
        self.read(0, reg)
    }
    fn write22(&mut self, reg: u8, value: u16) -> Result<(), Self::Error> {
        self.write(0, reg, value)
    }
    fn read22_async(
        &mut self,
        reg: u8,
    ) -> impl core::future::Future<Output = Result<u16, Self::Error>> {
        mdio_c22::read_cooperative(self, 0, reg)
    }
    fn write22_async(
        &mut self,
        reg: u8,
        value: u16,
    ) -> impl core::future::Future<Output = Result<(), Self::Error>> {
        mdio_c22::write_cooperative(self, 0, reg, value)
    }
    fn no_response(error: &Self::Error) -> bool {
        matches!(error, mdio_c22::Error::NoTurnaround(_))
    }
    async fn delay_ms(&mut self, ms: u64) {
        crate::system::after_ms(ms).await;
    }
}
