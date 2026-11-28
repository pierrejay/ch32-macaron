//! STATUS0 handling, once per returned batch: RXBOE and other benign bits are cleared (W1C);
//! only LOFE/TXPE/TXBOE/TXBUE are fatal. HDRB is handled by the data path.
use crate::{
    ncn_init::Port,
    tc6_frames::{Engine, Error as FrameError},
};
/// Published T1S fault words. State/detail values are part of the console protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub state: u32,
    pub detail: u32,
}
impl Diagnostic {
    pub const INITIALIZING: u32 = 1;
    pub const RUNNING: u32 = 2;
    pub const INIT_FAILED: u32 = 0x10;
    pub const PROFILE_INVALID: u32 = 0x12;
    pub const STATUS_IO: u32 = 0x40;
    pub const FATAL_STATUS: u32 = 0x41;
    pub const PREPARE_FAILED: u32 = 0x42;
    pub const COMPLETE_FAILED: u32 = 0x43;
    pub const TRANSFER_FAILED: u32 = 0x44;
    pub const PLCA_FAILED: u32 = 0x48;
    pub const RECOVERING: u32 = 0x50;
    pub const STATUS_READ: Self = Self::new(Self::STATUS_IO, 1);
    pub const STATUS_ACK: Self = Self::new(Self::STATUS_IO, 2);
    pub const STATUS_ACCESS: Self = Self::new(Self::PREPARE_FAILED, 2);

    pub const fn new(state: u32, detail: u32) -> Self {
        Self { state, detail }
    }
}

const ST0_LOFE: u32 = 1 << 4;
const ST0_RXBOE: u32 = 1 << 3;
const ST0_TXBUE: u32 = 1 << 2;
const ST0_TXBOE: u32 = 1 << 1;
const ST0_TXPE: u32 = 1;
const FATAL: u32 = ST0_LOFE | ST0_TXPE | ST0_TXBOE | ST0_TXBUE;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Read,
    Ack,
    Status(u32),
    State(FrameError),
}
impl Error {
    pub(crate) fn diagnostic(&self) -> Diagnostic {
        match *self {
            Self::Read => Diagnostic::STATUS_READ,
            Self::Ack => Diagnostic::STATUS_ACK,
            Self::Status(word) => Diagnostic::new(Diagnostic::FATAL_STATUS, word),
            Self::State(_) => Diagnostic::STATUS_ACCESS,
        }
    }
}

pub(crate) fn service<P: Port>(device: &mut P, engine: &mut Engine) -> Result<(), Error> {
    engine.status_access().map_err(Error::State)?;
    // All footers in a returned batch predate this status read. Coalesce their
    // EXST hints rather than rereading the same latch for each footer.
    // The Flight borrow enforces this boundary.
    if !engine.extended_status() {
        return Ok(());
    }
    let status = match device.read(0, 8) {
        Ok(word) => word,
        Err(_) => {
            engine.transport_failed();
            return Err(Error::Read);
        }
    };
    if status & ST0_RXBOE != 0 {
        // Count the observed latch, not frames lost. In this store-and-forward
        // profile it does not invalidate older RX already transferred over SPI.
        engine.observe_rxboe().map_err(Error::State)?;
    }
    if status & FATAL != 0 {
        engine.transport_failed();
        return Err(Error::Status(status));
    }
    if device.write(0, 8, status).is_err() {
        engine.transport_failed();
        return Err(Error::Ack);
    }
    engine.clear_extended_status();
    Ok(())
}
