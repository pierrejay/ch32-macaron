//! The T1S-T1L board: CH32V307WCU6 clocked by an 8 MHz CMOS oscillator, a DP83TD510E
//! 10BASE-T1L PHY on RMII, an NCN26010 10BASE-T1S MAC-PHY on SPI3, the T1S termination relay,
//! and the LED on PA3.
use super::*;
use ch32_hal::{Peripherals, gpio::AnyPin};

/// The oscillator drives OSC_IN directly: HSE in bypass mode.
pub const HSE: crate::boot::Hse = crate::boot::Hse::Bypass;

pub struct Board {
    pub flash: Peri<'static, peripherals::FLASH>,
    pub led: Peri<'static, AnyPin>,
    pub usb: UsbParts,
    pub relay: RelayPins,
    pub spi: SpiParts,
    pub ncn: NcnPins,
    pub rmii: RmiiParts,
}

impl Board {
    pub fn take(p: Peripherals) -> Self {
        Self {
            flash: p.FLASH,
            led: p.PA3.into(),
            usb: UsbParts {
                usb: p.USBHS,
                dp: p.PB7,
                dm: p.PB6,
            },
            relay: RelayPins {
                set: p.PB8,
                reset: p.PB9,
            },
            spi: SpiParts {
                spi: p.SPI3,
                sck: p.PC10,
                miso: p.PC11,
                mosi: p.PC12,
                cs: p.PD2,
                tx_dma: p.DMA2_CH2,
                rx_dma: p.DMA2_CH1,
            },
            ncn: NcnPins {
                reset: p.PB4,
                irq: p.PB3,
                irq_exti: p.EXTI3,
            },
            rmii: RmiiParts {
                eth: p.ETH,
                pins: ch32_hal::eth::RmiiDataPins {
                    ref_clk: p.PA1,
                    crs_dv: p.PA7,
                    rxd0: p.PC4,
                    rxd1: p.PC5,
                    tx_en: p.PB11,
                    txd0: p.PB12,
                    txd1: p.PB13,
                },
                mdio: MdioParts {
                    mdc: p.PC1,
                    mdio: p.PA2,
                },
            },
        }
    }
}
