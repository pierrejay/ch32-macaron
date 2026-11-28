//! Health levels and tokens for `system health`, from cached state only.
use core::fmt::{self, Write};
// One list for every variant; a variant without a port never reports that port's states.
#[cfg_attr(not(all(feature = "t1l", feature = "t1s")), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    WatchdogNotArmed,
    ClockFallback,
    RetainedFault,
    Ready,
    InitFailed,
    SessionActive,
    HostIdle,
    LinkUp,
    LinkDown,
    Running,
    RuntimeFault,
    Stopped,
    Starting,
    ConfigFailed,
    PhySettingsLost,
    ConfigApplying,
    StatusPending,
    Pulsing,
    Off,
    On,
    NeverConfigured,
    SettingsReadError,
    StorageUnconfirmed,
    SettingsUnsaved,
    VersionMismatch,
    CompositionMismatch,
    StoredRejected,
    AutosavePending,
    Defaults,
    Saved,
    RestartRequired,
}
impl Health {
    pub fn token(self) -> &'static str {
        match self {
            Self::WatchdogNotArmed => "watchdog-not-armed",
            Self::ClockFallback => "clock-fallback",
            Self::RetainedFault => "retained-fault",
            Self::Ready => "ready",
            Self::InitFailed => "init-failed",
            Self::SessionActive => "session-active",
            Self::HostIdle => "host-idle",
            Self::LinkUp => "link-up",
            Self::LinkDown => "link-down",
            Self::Running => "running",
            Self::RuntimeFault => "runtime-fault",
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::ConfigFailed => "config-failed",
            Self::PhySettingsLost => "phy-settings-lost",
            Self::ConfigApplying => "config-applying",
            Self::StatusPending => "status-pending",
            Self::Pulsing => "pulsing",
            Self::Off => "off",
            Self::On => "on",
            Self::NeverConfigured => "never-configured",
            Self::SettingsReadError => "settings-read-error",
            Self::StorageUnconfirmed => "settings-storage-unconfirmed",
            Self::SettingsUnsaved => "settings-unsaved",
            Self::VersionMismatch => "settings-version-mismatch",
            Self::CompositionMismatch => "settings-composition-mismatch",
            Self::StoredRejected => "stored-settings-rejected",
            Self::AutosavePending => "autosave-pending",
            Self::Defaults => "defaults",
            Self::Saved => "saved",
            Self::RestartRequired => "restart-required",
        }
    }
    pub fn level(self) -> u8 {
        match self {
            Self::WatchdogNotArmed | Self::InitFailed | Self::RuntimeFault | Self::Stopped => 3,
            Self::ClockFallback
            | Self::RetainedFault
            | Self::Starting
            | Self::ConfigFailed
            | Self::PhySettingsLost
            | Self::StatusPending
            | Self::SettingsReadError
            | Self::StorageUnconfirmed
            | Self::SettingsUnsaved
            | Self::VersionMismatch
            | Self::CompositionMismatch
            | Self::StoredRejected
            | Self::RestartRequired => 2,
            _ => 1,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::SettingsReadError => {
                "stored settings could not be read; live settings unchanged; retry save or reboot"
            }
            Self::StorageUnconfirmed => {
                "Flash operation failed; stored settings unconfirmed; retry save or erase"
            }
            Self::RestartRequired => "restart to apply defaults; or save current settings",
            Self::SettingsUnsaved => "settings not saved; automatic retries exhausted",
            Self::VersionMismatch => {
                "saved settings from another firmware version were discarded; re-import your configuration, or config save to keep the defaults"
            }
            Self::CompositionMismatch => {
                "saved settings from another firmware composition were discarded; re-import compatible configuration, or config save to keep the defaults"
            }
            Self::StoredRejected => "stored settings rejected; defaults active",
            Self::AutosavePending => "autosave pending",
            Self::Defaults => "defaults active",
            _ => "saved",
        }
    }
    pub fn system(armed: bool, clock_ok: bool, fault: bool) -> Self {
        if !armed {
            Self::WatchdogNotArmed
        } else if !clock_ok {
            Self::ClockFallback
        } else if fault {
            Self::RetainedFault
        } else {
            Self::Ready
        }
    }
    pub fn usb(initialized: bool, active: bool) -> Self {
        if !initialized {
            Self::InitFailed
        } else if active {
            Self::SessionActive
        } else {
            Self::HostIdle
        }
    }
    #[cfg(any(test, feature = "mac-port"))]
    pub fn mac(initialized: bool, up: bool) -> Self {
        if !initialized {
            Self::InitFailed
        } else if up {
            Self::LinkUp
        } else {
            Self::LinkDown
        }
    }
    #[cfg(any(test, feature = "t1s"))]
    pub fn t1s(running: bool, fault: bool, stopped: bool) -> Self {
        if running {
            Self::Running
        } else if fault {
            Self::RuntimeFault
        } else if stopped {
            Self::Stopped
        } else {
            Self::Starting
        }
    }
    #[cfg(any(test, feature = "t1l"))]
    /// `drift`: a PHY setting reads wrong after three repairs in a row, and the audit no longer
    /// rewrites it.
    pub fn t1l(
        initialized: bool,
        failed: bool,
        drift: bool,
        pending: bool,
        valid: bool,
        up: bool,
    ) -> Self {
        if !initialized {
            Self::InitFailed
        } else if failed {
            Self::ConfigFailed
        } else if drift {
            Self::PhySettingsLost
        } else if pending {
            Self::ConfigApplying
        } else if !valid {
            Self::StatusPending
        } else if up {
            Self::LinkUp
        } else {
            Self::LinkDown
        }
    }
    #[cfg(any(test, term_relay))]
    pub fn term(busy: bool, state: u8) -> Self {
        if busy {
            Self::Pulsing
        } else {
            match state {
                1 => Self::Off,
                2 => Self::On,
                _ => Self::NeverConfigured,
            }
        }
    }
    pub fn name(self) -> &'static str {
        level_name(self.level())
    }
}
fn level_name(level: u8) -> &'static str {
    match level {
        3 => "fault",
        2 => "degraded",
        _ => "healthy",
    }
}
pub fn write(out: &mut impl Write, modules: &[(&str, Health)]) -> fmt::Result {
    let worst = modules.iter().map(|(_, h)| h.level()).max().unwrap_or(1);
    write!(out, "stat health.overall {}\r\n", level_name(worst))?;
    for (name, health) in modules {
        write!(
            out,
            "stat health.{name} {}/{}\r\n",
            health.name(),
            health.token()
        )?;
    }
    out.write_str("system health end\r\n")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_t1l_phy_that_keeps_drifting_is_degraded() {
        let drift = Health::t1l(true, false, true, false, true, true);
        assert_eq!((drift, drift.level()), (Health::PhySettingsLost, 2));
        assert_eq!(
            Health::t1l(true, false, false, false, true, true),
            Health::LinkUp
        );
    }
    #[test]
    fn aggregate_keeps_port_order_and_inactive_ports_are_not_faults() {
        let rows = [
            ("system", Health::system(true, true, false)),
            ("usb", Health::usb(true, false)),
            ("mac", Health::mac(true, false)),
            ("t1s", Health::t1s(false, false, false)),
            ("t1l", Health::t1l(true, false, false, false, true, false)),
            ("term", Health::term(false, 0)),
        ];
        let mut out = String::new();
        write(&mut out, &rows).unwrap();
        assert!(out.starts_with("stat health.overall degraded\r\n"));
        assert!(out.contains("stat health.usb healthy/host-idle\r\n"));
        assert!(out.contains("stat health.term healthy/never-configured\r\n"));
        assert!(out.find("health.mac ").unwrap() < out.find("health.t1s ").unwrap());
        assert_eq!(Health::t1s(true, true, false), Health::Running);
    }
}
