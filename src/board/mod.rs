//! The hardware, one file per board, chosen by its Cargo feature. A board gives its clock
//! source, its LED and the parts of every port wired on it; the entry points in `src/bin`
//! take the parts they use and name no pin.
use ch32_hal::{Peri, peripherals};

#[cfg(feature = "board-t1s-t1l-wcu6")]
#[path = "t1s_t1l_wcu6.rs"]
mod this;
#[cfg(feature = "board-devkit-vct6")]
#[path = "devkit_vct6.rs"]
mod this;
#[cfg(feature = "board-t1s-10base-t-wcu6")]
#[path = "t1s_10base_t_wcu6.rs"]
mod this;
pub use this::{Board, HSE};

pub struct UsbParts {
    pub usb: Peri<'static, peripherals::USBHS>,
    pub dp: Peri<'static, peripherals::PB7>,
    pub dm: Peri<'static, peripherals::PB6>,
}

/// SPI to the 10BASE-T1S MAC-PHY.
pub struct SpiParts {
    pub spi: Peri<'static, peripherals::SPI3>,
    pub sck: Peri<'static, peripherals::PC10>,
    pub miso: Peri<'static, peripherals::PC11>,
    pub mosi: Peri<'static, peripherals::PC12>,
    pub cs: Peri<'static, peripherals::PD2>,
    pub tx_dma: Peri<'static, peripherals::DMA2_CH2>,
    pub rx_dma: Peri<'static, peripherals::DMA2_CH1>,
}

/// Reset and interrupt lines of the 10BASE-T1S MAC-PHY.
pub struct NcnPins {
    pub reset: Peri<'static, peripherals::PB4>,
    pub irq: Peri<'static, peripherals::PB3>,
    pub irq_exti: Peri<'static, peripherals::EXTI3>,
}

/// MDIO of the 10BASE-T1L PHY, driven by software on plain GPIOs.
pub struct MdioParts {
    pub mdc: Peri<'static, peripherals::PC1>,
    pub mdio: Peri<'static, peripherals::PA2>,
}

/// The MAC on RMII to the 10BASE-T1L PHY.
pub struct RmiiParts {
    pub eth: Peri<'static, peripherals::ETH>,
    pub pins: ch32_hal::eth::RmiiDataPins<
        'static,
        peripherals::PA1,
        peripherals::PA7,
        peripherals::PC4,
        peripherals::PC5,
        peripherals::PB11,
        peripherals::PB12,
        peripherals::PB13,
    >,
    pub mdio: MdioParts,
}

/// The RJ45's LINK and ACT LEDs. The MAC has no LED outputs: software drives them. On every board
/// so far a LED goes from 3V3 through 1 kOhm to its pin, so it is lit when the pin is low.
pub struct EthLeds {
    pub link: Peri<'static, peripherals::PC0>,
    pub act: Peri<'static, peripherals::PC1>,
}

/// The T1S termination relay: a latching coil, pulsed on one pin to set and on the other to reset.
pub struct RelayPins {
    pub set: Peri<'static, peripherals::PB8>,
    pub reset: Peri<'static, peripherals::PB9>,
}
