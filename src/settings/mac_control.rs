//! The MAC address chosen at boot; a later settings write does not change it.
use crate::mac_config::Active;
#[cfg(not(test))]
static ACTIVE: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::Cell<Option<Active>>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new(None));
#[cfg(test)]
std::thread_local! {static ACTIVE:core::cell::Cell<Option<Active>>=const {core::cell::Cell::new(None)};}
pub fn boot(factory: [u8; 6], stored: [u8; 8]) -> [u8; 6] {
    let active = Active::resolve(factory, stored);
    #[cfg(not(test))]
    ACTIVE.lock(|c| c.set(Some(active)));
    #[cfg(test)]
    ACTIVE.with(|c| c.set(Some(active)));
    active.effective
}
pub fn active(fallback: [u8; 6]) -> Active {
    #[cfg(not(test))]
    let current = ACTIVE.lock(|c| c.get());
    #[cfg(test)]
    let current = ACTIVE.with(|c| c.get());
    current.unwrap_or_else(|| Active::resolve(fallback, [0; 8]))
}
