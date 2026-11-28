//! The T1S-10BASE-T board: the T1S-T1L board with the built-in 10BASE-T PHY on an RJ45 (PC6 to
//! PC9) in place of the 10BASE-T1L PHY. CH32V307WCU6 clocked by an 8 MHz CMOS oscillator, an
//! NCN26010 10BASE-T1S MAC-PHY on SPI3, the T1S termination relay, the LED on PA3, and the RJ45's
//! LINK and ACT LEDs on PC0 and PC1.
//! The RMII and MDIO pins of the T1S-T1L board are not configured as such: PC1 drives the ACT LED
//! and the others are unconnected.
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
    /// The MAC, with the built-in 10BASE-T PHY.
    pub eth: Peri<'static, peripherals::ETH>,
    pub eth_leds: EthLeds,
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
            eth: p.ETH,
            eth_leds: EthLeds {
                link: p.PC0,
                act: p.PC1,
            },
        }
    }
}
