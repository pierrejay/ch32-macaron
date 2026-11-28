#![no_std]
#![feature(optimize_attribute)]

// build.rs checks the features: one board, one port (a bridge) or two (a switch).

pub mod board;
pub mod boot;
mod clock_boot;

mod system;
use ch32_hal::dma::diagnostics as dma_irq;
use ch32_hal::usbhs::diagnostics as usb_irq;
#[cfg(feature = "t1l")]
#[path = "t1l/dp83.rs"]
pub mod dp83;
#[cfg(feature = "t1l")]
#[path = "t1l/t1l_config.rs"]
mod t1l_config;
#[cfg(feature = "t1l")]
#[path = "t1l/t1l_control.rs"]
mod t1l_control;

#[path = "admin/admin_usb.rs"]
mod admin_usb;
#[cfg(not(switching))]
#[path = "switch/bridge.rs"]
mod bridge;
#[cfg(switching)]
#[path = "switch/fdb.rs"]
mod fdb;
#[path = "switch/forward.rs"]
mod forward;
#[path = "switch/frame.rs"]
pub mod frame;
#[path = "switch/frame_pool.rs"]
mod frame_pool;
#[path = "admin/health.rs"]
mod health;
mod identity;
#[cfg(feature = "10base-t")]
#[path = "internal/internal_port.rs"]
pub mod internal_port;
#[path = "settings/mac_config.rs"]
mod mac_config;
#[path = "settings/mac_control.rs"]
mod mac_control;
#[path = "t1l/mac_diag.rs"]
mod mac_diag;
#[path = "admin/management.rs"]
mod management;
#[path = "usb/ntb_egress.rs"]
mod ntb_egress;
#[cfg(feature = "t1s")]
#[path = "t1s/plca.rs"]
mod plca;
#[path = "switch/port.rs"]
mod port;
#[path = "admin/reboot.rs"]
mod reboot;
#[path = "switch/routing.rs"]
mod routing;
#[cfg(switching)]
#[path = "switch/switch.rs"]
mod switch;
#[cfg(feature = "t1l")]
#[path = "t1l/t1l_port.rs"]
pub mod t1l_port;
#[cfg(feature = "t1s")]
#[path = "t1s/t1s_port.rs"]
pub mod t1s_port;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_stats.rs"]
mod tc6_stats;
#[cfg(term_relay)]
#[path = "t1s/term.rs"]
mod term;
#[cfg(term_relay)]
#[path = "t1s/term_control.rs"]
pub mod term_control;
#[cfg(feature = "t1s")]
#[path = "t1s/wire_counters.rs"]
mod wire_counters;

#[path = "settings/settings.rs"]
mod settings;
#[path = "settings/settings_boot.rs"]
pub mod settings_boot;
#[path = "settings/settings_flash.rs"]
mod settings_flash;

#[path = "settings/settings_runtime.rs"]
mod settings_runtime;

#[cfg(feature = "t1l")]
#[path = "t1l/mdio_c22.rs"]
pub mod mdio_c22;
#[cfg(feature = "t1l")]
#[path = "t1l/mdio_gpio.rs"]
pub mod mdio_gpio;
#[path = "usb/ncm_tasks.rs"]
mod ncm_tasks;
#[cfg(feature = "t1s")]
#[path = "t1s/ncn_device.rs"]
pub mod ncn_device;
#[cfg(feature = "t1s")]
#[path = "t1s/ncn_init.rs"]
mod ncn_init;

#[cfg(feature = "mac-port")]
#[path = "t1l/rmii_device.rs"]
mod rmii_device;
#[cfg(feature = "mac-port")]
#[path = "t1l/rmii_owner.rs"]
mod rmii_owner;
#[cfg(feature = "mac-port")]
#[path = "t1l/rmii_recovery.rs"]
mod rmii_recovery;
#[cfg(feature = "mac-port")]
#[path = "t1l/rmii_runtime.rs"]
mod rmii_runtime;
#[cfg(any(feature = "t1l", feature = "t1s"))]
mod slot;
mod static_cell;

#[cfg(feature = "t1s")]
#[path = "t1s/tc6_bus.rs"]
pub mod tc6_bus;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_control.rs"]
pub mod tc6_control;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_frames.rs"]
pub mod tc6_frames;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_recovery.rs"]
mod tc6_recovery;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_runtime.rs"]
mod tc6_runtime;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_status.rs"]
mod tc6_status;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_wire.rs"]
pub mod tc6_wire;
#[path = "usb/usb_ncm.rs"]
pub mod usb_ncm;
#[path = "usb/usb_session.rs"]
mod usb_session;

use core::panic::PanicInfo;

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    // Keep the panic path independent of formatting and caller-location tables.
    system::trap(2, 0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ExceptionHandler() -> ! {
    system::trap(0, 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn DefaultHandler() -> ! {
    system::trap(3, 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn NonMaskableInt() -> ! {
    system::trap(1, 0)
}

#[path = "switch/slot_port.rs"]
mod slot_port;
#[cfg(feature = "t1s")]
#[path = "t1s/tc6_owner.rs"]
mod tc6_owner;

#[path = "switch/usb_ingress.rs"]
mod usb_ingress;

pub mod executor;

#[path = "usb/msos.rs"]
mod usb_msos;
