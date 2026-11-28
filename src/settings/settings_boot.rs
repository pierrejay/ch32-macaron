//! Loads settings before the network owners can access Flash or DMA.
#[cfg(test)]
use crate::settings_flash_mode::standard_handoff_allowed;
#[cfg(not(test))]
use ch32_hal::rcc::standard_handoff_allowed;

pub(crate) fn admit_handoff(control: u32, status: u32) -> bool {
    standard_handoff_allowed(control, status)
}

/// A Flash fault the settings cannot work around: recorded in the fault record, which
/// survives the restart (`system health`), then the board restarts. The reset puts the Flash
/// controller back in its reset state, which may clear the fault; a board that keeps
/// restarting is no worse off than one that stays stuck. At start this check runs before any
/// Flash write, so restarting again wears nothing.
#[cfg(not(test))]
fn halt(cause: u32, status: u32) -> ! {
    crate::system::trap(6, cause << 16 | (status & 0xffff))
}

#[cfg(not(test))]
pub(crate) fn guard_hardware() {
    // Startup has already copied .data. Reject unsafe Flash state before
    // changing clocks; this check cannot protect that earlier copy.
    let control = ch32_hal::pac::FLASH.ctlr().read().0;
    let status = ch32_hal::pac::FLASH.statr().read().0;
    if !admit_handoff(control, status) {
        halt(1, status);
    }
}

#[cfg(not(test))]
pub(crate) fn halt_backend(info: crate::settings_flash::Info) -> ! {
    // No more peripheral reads once poisoned: status is the last sample, control is not
    // read, and the first error is kept.
    halt(2, info.status)
}

#[cfg(not(test))]
pub(crate) fn halt_runtime(info: crate::settings_flash::Info) -> ! {
    halt(3, info.status)
}

#[derive(Clone, Copy)]
pub(crate) struct Snapshot(pub(crate) crate::settings::Status);

/// The saved settings, read once before the network starts; the variant's main
/// hands them to the ports.
#[cfg(not(test))]
pub struct Loaded {
    snapshot: Snapshot,

    store: crate::settings::Store,
    // Held for the network future, which never returns; never handed out.
    _flash: crate::settings_flash::BootReader<crate::settings_flash::hardware::Mmio<'static>>,
}
#[cfg(not(test))]
impl Loaded {
    pub(crate) fn policy(&self) -> crate::settings::Policy {
        self.store.saved()
    }
    /// The saved termination relay state, which the relay applies at boot.
    pub fn term(&self) -> u8 {
        self.policy().config().term()
    }

    pub(crate) fn into_runtime(
        self,
    ) -> (
        Snapshot,
        crate::settings_runtime::RuntimeSettings<crate::settings_flash::hardware::Mmio<'static>>,
    ) {
        (
            self.snapshot,
            crate::settings_runtime::RuntimeSettings::from_loaded(
                self.store,
                self.snapshot,
                self._flash.into_runtime(),
            ),
        )
    }
}
#[cfg(not(test))]
pub(crate) unsafe fn read_before_network(
    flash: ch32_hal::Peri<'static, ch32_hal::peripherals::FLASH>,
) -> Loaded {
    // SAFETY: called once from main, after the HAL and timebase, before any USB, MAC or SPI
    // driver, future or logger exists; `flash` is the HAL's unique FLASH singleton.
    let mut reader = unsafe { crate::settings_flash::hardware::boot_reader(flash) };

    let (store, snapshot) = {
        let mut store = crate::settings::Store::new();
        let _ = store.load(&mut reader);
        let snapshot = Snapshot(store.status());
        (store, snapshot)
    };
    Loaded {
        snapshot,

        store,
        _flash: reader,
    }
}
