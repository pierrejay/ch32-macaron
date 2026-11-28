//! Put SYSCLK back on HSI with the PLL stopped before the HAL configures the PLL.
//! After a reset this is already the state; code started without a reset (a debugger
//! restarting at the entry point) can find the PLL still supplying SYSCLK.
//!
//! WCH RCC_PLLCmd: PLL cannot be disabled while it supplies SYSCLK.
#[cfg(test)]
use crate::clock_wait;
#[cfg(not(test))]
use ch32_hal::rcc::clock_wait;
pub use clock_wait::Fault;
pub fn healthy() -> bool {
    clock_wait::diagnostics()[2] == 0
}

trait ClockIo {
    fn enable_hsi(&mut self);
    fn hsi_ready(&mut self) -> bool;
    fn select_hsi(&mut self);
    fn hsi_selected(&mut self) -> bool;
    fn disable_pll(&mut self);
    fn pll_stopped(&mut self) -> bool;
}

fn wait(mut ready: impl FnMut() -> bool, fault: Fault) -> Result<(), Fault> {
    clock_wait::wait(fault, &mut ready)
}

fn prepare(io: &mut impl ClockIo) -> Result<(), Fault> {
    io.enable_hsi();
    wait(|| io.hsi_ready(), Fault::HsiNotReady)?;
    io.select_hsi();
    wait(|| io.hsi_selected(), Fault::HsiNotSelected)?;
    io.disable_pll();
    wait(|| io.pll_stopped(), Fault::PllDidNotStop)
}

#[cfg(not(test))]
pub fn prepare_hardware() -> Result<(), Fault> {
    struct Hardware;
    impl ClockIo for Hardware {
        fn enable_hsi(&mut self) {
            ch32_hal::pac::RCC.ctlr().modify(|r| r.set_hsion(true));
        }
        fn hsi_ready(&mut self) -> bool {
            ch32_hal::pac::RCC.ctlr().read().hsirdy()
        }
        fn select_hsi(&mut self) {
            ch32_hal::pac::RCC
                .cfgr0()
                .modify(|r| r.set_sw(ch32_hal::rcc::Sysclk::HSI));
        }
        fn hsi_selected(&mut self) -> bool {
            ch32_hal::pac::RCC.cfgr0().read().sws() == ch32_hal::rcc::Sysclk::HSI
        }
        fn disable_pll(&mut self) {
            ch32_hal::pac::RCC.ctlr().modify(|r| r.set_pllon(false));
        }
        fn pll_stopped(&mut self) -> bool {
            !ch32_hal::pac::RCC.ctlr().read().pllrdy()
        }
    }
    // Only the startup task owns RCC here. No Embassy timer is initialized yet.
    // Mask interrupts across the temporary source transition; restore prior state.
    critical_section::with(|_| prepare(&mut Hardware))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Model {
        hsi_available: bool,
        switch_works: bool,
        pll_sticks: bool,
        on_hsi: bool,
        pll_on: bool,
        enabled: bool,
        reads: usize,
    }
    impl Model {
        fn warm() -> Self {
            Self {
                hsi_available: true,
                switch_works: true,
                pll_sticks: false,
                on_hsi: false,
                pll_on: true,
                enabled: false,
                reads: 0,
            }
        }
    }
    impl ClockIo for Model {
        fn enable_hsi(&mut self) {
            self.enabled = true;
        }
        fn hsi_ready(&mut self) -> bool {
            self.reads += 1;
            self.enabled && self.hsi_available
        }
        fn select_hsi(&mut self) {
            assert!(
                self.enabled && self.hsi_available,
                "switch before source ready"
            );
            if self.switch_works {
                self.on_hsi = true;
            }
        }
        fn hsi_selected(&mut self) -> bool {
            self.reads += 1;
            self.on_hsi
        }
        fn disable_pll(&mut self) {
            assert!(self.on_hsi, "cannot disable a PLL supplying SYSCLK");
            if !self.pll_sticks {
                self.pll_on = false;
            }
        }
        fn pll_stopped(&mut self) -> bool {
            self.reads += 1;
            !self.pll_on
        }
    }

    #[test]
    fn warm_hsi_wait_is_bounded() {
        let mut io = Model::warm();
        io.hsi_available = false;
        assert_eq!(prepare(&mut io), Err(Fault::HsiNotReady));
        assert_eq!(io.reads, 50_000);
    }
    #[test]
    fn leaves_inherited_pll_before_disabling_it() {
        let mut io = Model::warm();
        assert_eq!(prepare(&mut io), Ok(()));
        assert!(io.on_hsi && !io.pll_on);
    }

    #[test]
    fn absent_hsi_keeps_original_clock_and_pll() {
        let mut io = Model::warm();
        io.hsi_available = false;
        assert_eq!(prepare(&mut io), Err(Fault::HsiNotReady));
        assert!(!io.on_hsi && io.pll_on);
        assert_eq!(io.reads, Fault::HsiNotReady.limit());
    }

    #[test]
    fn failed_source_switch_does_not_disable_active_pll() {
        let mut io = Model::warm();
        io.switch_works = false;
        assert_eq!(prepare(&mut io), Err(Fault::HsiNotSelected));
        assert!(io.pll_on);
        assert_eq!(io.reads, Fault::HsiNotSelected.limit() + 1);
    }

    #[test]
    fn a_pll_that_will_not_stop_is_bounded() {
        let mut io = Model::warm();
        io.pll_sticks = true;
        assert_eq!(prepare(&mut io), Err(Fault::PllDidNotStop));
        assert!(io.on_hsi && io.pll_on);
        assert_eq!(io.reads, Fault::PllDidNotStop.limit() + 2);
    }
}

#[derive(Clone, Copy)]
pub struct Snapshot {
    pub fault: u32,
    pub hclk_hz: u32,
    pub bypass: bool,
    pub using_pll: bool,
    pub hse_iters: u32,
    pub pll_iters: u32,
}
impl Snapshot {
    pub fn write(&self, out: &mut impl core::fmt::Write) -> core::fmt::Result {
        let result = match Fault::from_code(self.fault) {
            None => "OK",
            Some(Fault::HseNotReady) => "HSE missing/silent",
            Some(Fault::PllNotReady) => "PLL not locked",
            _ => "SYSCLK switch failed",
        };
        write!(
            out,
            "system clock {result} hse={} hclk-mhz={} target-mhz=144 src={} hse-iters={} pll-iters={}\r\n",
            if self.bypass {
                "cmos-bypass"
            } else {
                "crystal"
            },
            self.hclk_hz / 1_000_000,
            if self.using_pll && self.fault == 0 {
                "pll-hse"
            } else {
                "hsi-fallback"
            },
            self.hse_iters,
            self.pll_iters
        )
    }
}
#[cfg(not(test))]
pub fn snapshot() -> Snapshot {
    let [hse_iters, pll_iters, fault] = clock_wait::diagnostics();
    Snapshot {
        fault,
        hclk_hz: ch32_hal::rcc::clocks().hclk.0,
        bypass: ch32_hal::pac::RCC.ctlr().read().hsebyp(),
        using_pll: ch32_hal::pac::RCC.cfgr0().read().sws() == ch32_hal::rcc::Sysclk::PLL,
        hse_iters,
        pll_iters,
    }
}
#[cfg(test)]
pub fn snapshot() -> Snapshot {
    Snapshot {
        fault: 0,
        hclk_hz: 144_000_000,
        bypass: true,
        using_pll: true,
        hse_iters: 0,
        pll_iters: 0,
    }
}
#[cfg(test)]
mod report_tests {
    use super::*;
    #[test]
    fn clock_text_keeps_units_sources_and_failure_names() {
        let mut s = snapshot();
        s.hse_iters = 17;
        s.pll_iters = 23;
        let mut out = std::string::String::new();
        s.write(&mut out).unwrap();
        assert_eq!(
            out,
            "system clock OK hse=cmos-bypass hclk-mhz=144 target-mhz=144 src=pll-hse hse-iters=17 pll-iters=23\r\n"
        );
        for (fault, name) in [
            (4, "HSE missing/silent"),
            (5, "PLL not locked"),
            (6, "SYSCLK switch failed"),
        ] {
            s.fault = fault;
            s.hclk_hz = 8_000_000;
            s.bypass = false;
            out.clear();
            s.write(&mut out).unwrap();
            assert!(out.starts_with(&std::format!("system clock {name} hse=crystal hclk-mhz=8")));
            assert!(out.contains("src=hsi-fallback"));
        }
    }
}
