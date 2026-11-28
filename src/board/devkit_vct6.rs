//! The development board: CH32V307VCT6 with an 8 MHz crystal, the built-in 10BASE-T PHY on an
//! RJ45, an NCN26010 10BASE-T1S MAC-PHY on SPI3 without a termination relay, and the LED on PB5.
//! The RJ45's LINK and ACT LEDs reach PC0 and PC1 once their two solder jumpers are closed.
//! The SPI and USB pins are the same as on the T1S-T1L board.
use super::*;
use ch32_hal::{Peripherals, gpio::AnyPin};

/// A crystal between OSC_IN and OSC_OUT: HSE in oscillator mode.
pub const HSE: crate::boot::Hse = crate::boot::Hse::Oscillator;

pub struct Board {
    pub flash: Peri<'static, peripherals::FLASH>,
    pub led: Peri<'static, AnyPin>,
    pub usb: UsbParts,
    pub spi: SpiParts,
    pub ncn: NcnPins,
    /// The MAC, with the built-in 10BASE-T PHY.
    pub eth: Peri<'static, peripherals::ETH>,
    pub eth_leds: EthLeds,
}

impl Board {
    pub fn take(p: Peripherals) -> Self {
        Self {
            flash: p.FLASH,
            led: p.PB5.into(),
            usb: UsbParts {
                usb: p.USBHS,
                dp: p.PB7,
                dm: p.PB6,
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
            eth: p.ETH,
            eth_leds: EthLeds {
                link: p.PC0,
                act: p.PC1,
            },
        }
    }
}
