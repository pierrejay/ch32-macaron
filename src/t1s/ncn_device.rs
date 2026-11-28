//! The NCN26010 MAC-PHY with its SPI bus, reset line and interrupt pin.
use crate::{
    board::{NcnPins, SpiParts},
    ncn_init::{self, Port, Report},
    tc6_bus::{self, Bus},
};
use ch32_hal::exti::ExtiInput;
use ch32_hal::gpio::{Level, OutputOpenDrain, Pull, Speed};

#[derive(Debug)]
pub(crate) enum Error {
    Init(ncn_init::Error<tc6_bus::Error>),
}

pub struct Device {
    bus: Bus,
    reset: OutputOpenDrain<'static>,
    irq: ExtiInput<'static>,
}

impl Device {
    pub fn new(spi: SpiParts, pins: NcnPins) -> Self {
        Self {
            bus: Bus::new(spi),
            reset: OutputOpenDrain::new(pins.reset, Level::High, Speed::Low),
            irq: ExtiInput::new(pins.irq, pins.irq_exti, Pull::Up),
        }
    }

    pub(crate) async fn initialize_in_place(
        &mut self,
        previous: Option<&Report>,
        plca: &[u32; 5],
    ) -> Result<Report, Error> {
        struct ReleaseReset<'a>(&'a mut Device);
        impl Drop for ReleaseReset<'_> {
            fn drop(&mut self) {
                self.0.reset.set_high();
            }
        }
        // This guard outlives the inner future: DMA cleanup finishes before a
        // cancelled reset pulse is released. Each bootstrap step has its own bound.
        let owner = ReleaseReset(self);
        let result = match previous {
            Some(report) => ncn_init::reinitialize(&mut *owner.0, report, plca).await,
            None => ncn_init::initialize_with(&mut *owner.0, plca).await,
        };
        result.map_err(Error::Init)
    }

    pub(crate) fn frequency(&self) -> u32 {
        self.bus.frequency()
    }
    pub(crate) fn irq_asserted(&self) -> bool {
        self.irq.is_low()
    }
    pub(crate) fn wait_irq_low(&mut self) -> impl core::future::Future<Output = ()> {
        self.irq.wait_for_low()
    }

    pub(crate) fn data_batch(
        &mut self,
        request: &[u8],
        response: &mut [u8],
    ) -> impl core::future::Future<Output = Result<(), tc6_bus::Error>> {
        self.bus.data_batch(request, response)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Never leave the PHY in reset when initialization or its caller is cancelled.
        // Dropping the open-drain GPIO then returns the pin to input.
        self.reset.set_high();
    }
}

impl Port for Device {
    type Error = tc6_bus::Error;
    fn read(&mut self, map: u8, address: u16) -> Result<u32, Self::Error> {
        self.bus.read(map, address)
    }
    fn write(&mut self, map: u8, address: u16, value: u32) -> Result<(), Self::Error> {
        self.bus.write(map, address, value)
    }
    fn transient_reply(error: &Self::Error) -> bool {
        matches!(error, tc6_bus::Error::Control(_))
    }
    async fn delay(&mut self, ms: u64) {
        crate::system::after_ms(ms).await;
    }
    fn now_ms(&self) -> u64 {
        crate::system::now_ms()
    }
    fn reset(&mut self, asserted: bool) {
        if asserted {
            self.reset.set_low();
        } else {
            self.reset.set_high();
        }
    }
    fn reset_low(&self) -> bool {
        self.reset.is_low()
    }
}
