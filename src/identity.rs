//! Read factory bytes only in the verified HSI startup window; cache them afterward.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u32)]
pub enum Error {
    UnsafeClock = 1,
    InvalidMac = 2,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Identity {
    pub mac: [u8; 6],
}

impl Identity {
    pub fn serial_ascii(self) -> [u8; 12] {
        let mut serial = [0u8; 12];
        let hex = b"0123456789ABCDEF";
        for (i, byte) in self.mac.iter().copied().enumerate() {
            serial[i * 2] = hex[(byte >> 4) as usize];
            serial[i * 2 + 1] = hex[(byte & 15) as usize];
        }
        serial
    }
}

trait Source {
    fn safe_hsi(&mut self) -> bool;
    fn factory_byte(&mut self, offset: usize) -> u8;
}

fn read(source: &mut impl Source) -> Result<Identity, Error> {
    if !source.safe_hsi() {
        return Err(Error::UnsafeClock);
    }
    let mut mac = [0; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = source.factory_byte(5 - i);
    }
    if mac == [0; 6] || mac == [255; 6] || mac[0] & 1 != 0 {
        return Err(Error::InvalidMac);
    }
    Ok(Identity { mac })
}

#[cfg(not(test))]
pub fn read_factory_hsi() -> Result<Identity, Error> {
    struct Hardware;
    impl Source for Hardware {
        fn safe_hsi(&mut self) -> bool {
            ch32_hal::pac::RCC.ctlr().read().hsirdy()
                && ch32_hal::pac::RCC.cfgr0().read().sws() == ch32_hal::rcc::Sysclk::HSI
        }
        fn factory_byte(&mut self, offset: usize) -> u8 {
            // SAFETY: HSI-ready/SYSCLK-HSI was checked before any ROM access.
            // Startup is the sole RCC owner; offsets are exactly 0..=5.
            unsafe { (0x1fff_f7e8 as *const u8).add(offset).read_volatile() }
        }
    }
    read(&mut Hardware)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Model {
        safe: bool,
        bytes: [u8; 6],
        reads: usize,
    }
    impl Source for Model {
        fn safe_hsi(&mut self) -> bool {
            self.safe
        }
        fn factory_byte(&mut self, offset: usize) -> u8 {
            self.reads += 1;
            self.bytes[offset]
        }
    }

    #[test]
    fn unsafe_clock_never_accesses_factory_rom() {
        let mut source = Model {
            safe: false,
            bytes: [0; 6],
            reads: 0,
        };
        assert_eq!(read(&mut source), Err(Error::UnsafeClock));
        assert_eq!(source.reads, 0);
    }

    #[test]
    fn identity_matches_probe_order_and_later_uses_only_the_cache() {
        let mut source = Model {
            safe: true,
            bytes: [0x60, 0x50, 0x40, 0x30, 0x20, 0x10],
            reads: 0,
        };
        let identity = read(&mut source).unwrap();
        assert_eq!(identity.mac, [0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
        for _ in 0..10 {
            assert_eq!(identity.serial_ascii(), *b"102030405060");
        }
        assert_eq!(source.reads, 6);
    }

    #[test]
    fn missing_or_multicast_identity_has_no_silent_fallback() {
        for bytes in [[0; 6], [255; 6], [0, 1, 2, 3, 4, 5]] {
            let mut source = Model {
                safe: true,
                bytes,
                reads: 0,
            };
            assert_eq!(read(&mut source), Err(Error::InvalidMac));
        }
    }
}
