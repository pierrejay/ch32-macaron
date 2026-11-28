//! SPI3 with DMA2 to the NCN26010: control transactions and 64-byte data chunks, with timeouts.
use crate::{board::SpiParts, tc6_control, tc6_wire::CHUNK};
use ch32_hal::gpio::{Level, Output, Speed};
use ch32_hal::mode::Async;
use ch32_hal::peripherals::SPI3;
use ch32_hal::spi::{self, Config, Spi};
use ch32_hal::time::Hertz;
use embassy_time::{Duration, with_timeout};

#[derive(Debug)]
pub enum Error {
    Timeout,
    Spi(spi::Error),
    Control(tc6_control::Error),
}

#[repr(align(4))]
struct Aligned<const N: usize>([u8; N]);

// Chip select guard. Created before the DMA future, so the DMA cleanup completes before
// CS is released, on success, timeout, error or cancellation of the caller.
struct Selected<'a, 'd>(&'a mut Output<'d>);
impl<'a, 'd> Selected<'a, 'd> {
    fn new(cs: &'a mut Output<'d>) -> Self {
        cs.set_low();
        Self(cs)
    }
}
impl Drop for Selected<'_, '_> {
    fn drop(&mut self) {
        self.0.set_high();
    }
}

pub struct Bus {
    spi: Spi<'static, SPI3, Async>,
    cs: Output<'static>,
}

impl Bus {
    pub(crate) fn new(p: SpiParts) -> Self {
        // Preload high before output mode: never select the externally powered MAC-PHY,
        // even briefly, during MCU peripheral initialization.
        let cs = Output::new(p.cs, Level::High, Speed::High);
        let mut config = Config::default();
        config.frequency = Hertz(18_000_000);
        let spi = Spi::new::<1>(p.spi, p.sck, p.mosi, p.miso, p.tx_dma, p.rx_dma, config);
        Self { spi, cs }
    }

    pub fn frequency(&self) -> u32 {
        self.spi.get_current_config().frequency.0
    }

    async fn exchange<const N: usize>(
        &mut self,
        request: &[u8; N],
        response: &mut [u8; N],
    ) -> Result<(), Error> {
        let tx = Aligned(*request);
        let mut rx = Aligned([0; N]);
        // A settings save waits for this transfer rather than refusing (spi_quiet).
        let _bus = crate::settings_flash::spi_bus_for_t1s().await;
        let _selected = Selected::new(&mut self.cs);
        let result = with_timeout(
            Duration::from_millis(50),
            self.spi.transfer(&mut rx.0, &tx.0),
        )
        .await;
        response.copy_from_slice(&rx.0);
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Error::Spi(error)),
            Err(_) => Err(Error::Timeout),
        }
    }

    /// One raw control exchange, without decoding or retry.
    pub fn exchange_control(
        &mut self,
        request: &[u8; 12],
        response: &mut [u8; 12],
    ) -> impl core::future::Future<Output = Result<(), Error>> {
        self.exchange(request, response)
    }

    /// One 12-byte control exchange lasts about 10 µs at 18 MHz: too short to gain
    /// anything by yielding to DMA, so it polls the data register in the owner's turn.
    /// A stuck peripheral fails each wait after a finite poll budget (a few ms); the
    /// caller handles it as any SPI error.
    fn exchange_blocking(
        &mut self,
        request: &[u8; 12],
        response: &mut [u8; 12],
    ) -> Result<(), Error> {
        // The DMA path clears its request enables when it stops; clear them here too, so
        // this exchange can never raise a DMA request whatever ran before.
        ch32_hal::pac::SPI3.ctlr2().modify(|w| {
            w.set_rxdmaen(false);
            w.set_txdmaen(false);
        });
        let _selected = Selected::new(&mut self.cs);
        self.spi
            .blocking_transfer(response, request)
            .map_err(Error::Spi)
    }

    pub fn read(&mut self, memory_map: u8, address: u16) -> Result<u32, Error> {
        let request = tc6_control::read_one(memory_map, address).map_err(Error::Control)?;
        let mut response = [0; 12];
        self.exchange_blocking(&request, &mut response)?;
        tc6_control::reply_one(&request, &response).map_err(Error::Control)
    }

    pub fn write(&mut self, memory_map: u8, address: u16, value: u32) -> Result<(), Error> {
        let request = tc6_control::write_one(memory_map, address, value).map_err(Error::Control)?;
        let mut response = [0; 12];
        self.exchange_blocking(&request, &mut response)?;
        tc6_control::write_reply(&request, &response).map_err(Error::Control)
    }

    /// On failure the MAC-PHY may or may not have taken the chunk: reinitialize, never
    /// replay this transaction or continue a partially sent frame.
    pub async fn data(&mut self, request: &[u8; CHUNK]) -> Result<[u8; CHUNK], Error> {
        let tx = Aligned(*request);
        let mut rx = Aligned([0; CHUNK]);
        // A settings save waits for this transfer rather than refusing (spi_quiet).
        let _bus = crate::settings_flash::spi_bus_for_t1s().await;
        let _selected = Selected::new(&mut self.cs);
        let result = with_timeout(
            Duration::from_millis(50),
            self.spi.transfer(&mut rx.0, &tx.0),
        )
        .await;
        match result {
            Ok(Ok(())) => Ok(rx.0),
            Ok(Err(error)) => Err(Error::Spi(error)),
            Err(_) => Err(Error::Timeout),
        }
    }

    /// Several chunks in one CS assertion and one DMA transfer, straight from the owner's
    /// aligned buffers, without copying them.
    pub(crate) async fn data_batch(
        &mut self,
        request: &[u8],
        response: &mut [u8],
    ) -> Result<(), Error> {
        use crate::tc6_frames::BATCH_BYTES;
        assert!(!request.is_empty() && request.len() <= BATCH_BYTES && request.len() % CHUNK == 0);
        assert_eq!(request.len(), response.len());
        // A settings save waits for this transfer rather than refusing (spi_quiet).
        let _bus = crate::settings_flash::spi_bus_for_t1s().await;
        let _selected = Selected::new(&mut self.cs);
        match with_timeout(
            Duration::from_millis(50),
            self.spi.transfer(response, request),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Error::Spi(error)),
            Err(_) => Err(Error::Timeout),
        }
    }
}
