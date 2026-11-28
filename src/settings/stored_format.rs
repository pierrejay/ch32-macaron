//! The settings page format. Every config byte is kept, including those this firmware
//! does not use. Field offsets are explicit so host and MCU layouts cannot add padding.

pub(crate) const PAGE_SIZE: usize = 256;
pub(crate) const CONFIG_SIZE: usize = 52;
pub(crate) const SCHEMA: u32 = 9;
// The composition the settings belong to: a page loads only under the name it was saved
// with, so these names are part of the stored format. `system version` also reports it, for
// the client. Then the stored kind of each switch port: USB, the MAC port (T1L, or the
// internal 10BASE-T PHY), T1S.
pub(crate) const FIRMWARE: &str = if cfg!(switching) {
    if cfg!(feature = "10base-t") {
        "switch_internal_t1s"
    } else {
        "switch_t1l_t1s"
    }
} else if cfg!(feature = "t1s") {
    "bridge_spi_t1s"
} else if cfg!(feature = "10base-t") {
    "bridge_internal"
} else {
    "bridge_rmii_t1l"
};
pub(crate) const FW_NAME: &[u8] = FIRMWARE.as_bytes();
pub(crate) const KIND_BY_PORT: [usize; 3] = if cfg!(feature = "10base-t") {
    [0, 6, 4]
} else {
    [0, 2, 4]
};
pub(crate) const ADDRESSES: [u32; 2] = [0x0802_f000, 0x0802_f100];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config(pub [u8; CONFIG_SIZE]);
impl Config {
    // Defaults of each composition: a switch starts isolated with a MAC-move threshold
    // of 20; T1L autonegotiates at 1 V; PLCA is off, with `plca::Config::DEFAULT`.
    // A bridge stores no switch masks.
    pub const DEFAULT: Self = {
        let mut b = [0; CONFIG_SIZE];
        if cfg!(switching) {
            b[KIND_BY_PORT[0] * 4] = 7;
            b[KIND_BY_PORT[1] * 4] = 3;
            b[KIND_BY_PORT[2] * 4] = 5;
            b[36] = 20;
        }
        if cfg!(feature = "t1l") {
            b[11] = 1;
        }
        if cfg!(feature = "t1s") {
            b[29] = 255;
            b[30] = 8;
            b[31] = 32;
            b[33] = 128;
        }
        Self(b)
    };
    pub fn switch(self) -> ([u8; 3], [u8; 3]) {
        (
            KIND_BY_PORT.map(|kind| self.0[kind * 4]),
            KIND_BY_PORT.map(|kind| self.0[kind * 4 + 1]),
        )
    }
    pub fn with_switch(mut self, masks: [u8; 3], mirrors: [u8; 3]) -> Self {
        for (port, kind) in KIND_BY_PORT.into_iter().enumerate() {
            self.0[kind * 4] = masks[port];
            self.0[kind * 4 + 1] = mirrors[port];
        }
        self
    }
    pub fn term(self) -> u8 {
        self.0[40]
    }
    pub fn mac(self) -> [u8; 8] {
        self.0[44..52].try_into().unwrap()
    }
    pub fn with_mac(mut self, value: [u8; 8]) -> Self {
        self.0[44..52].copy_from_slice(&value);
        self
    }
    #[cfg(any(test, term_relay))]
    pub fn with_term(mut self, value: u8) -> Self {
        self.0[40] = value;
        self
    }
    #[cfg(any(test, feature = "t1s"))]
    pub fn plca(self) -> [u8; 6] {
        self.0[28..34].try_into().unwrap()
    }
    #[cfg(any(test, feature = "t1l"))]
    pub fn t1l(self) -> [u8; 2] {
        self.0[10..12].try_into().unwrap()
    }
    #[cfg(any(test, feature = "t1l"))]
    pub fn with_t1l(mut self, value: [u8; 2]) -> Self {
        self.0[10..12].copy_from_slice(&value);
        self
    }
    #[cfg(feature = "t1s")]
    pub fn with_plca(mut self, plca: [u8; 6]) -> Self {
        self.0[28..34].copy_from_slice(&plca);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Load {
    Blank,
    Loaded,
    Rejected,
    SchemaMismatch,
    CompositionMismatch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Image {
    pub generation: u32,
    pub config: Config,
}

fn feed(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc
}
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    !feed(u32::MAX, bytes)
}
fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn image_crc(page: &[u8; PAGE_SIZE]) -> u32 {
    let crc = feed(u32::MAX, &(52u32 | SCHEMA << 16).to_le_bytes());
    let crc = feed(crc, FW_NAME);
    !feed(crc, &page[..68])
}
pub(crate) fn encode(image: Image, page: &mut [u8; PAGE_SIZE]) {
    page.fill(0xff);
    page[..4].copy_from_slice(b"2CFG");
    page[4..8].copy_from_slice(&SCHEMA.to_le_bytes());
    page[8..12].copy_from_slice(&crc32(FW_NAME).to_le_bytes());
    page[12..16].copy_from_slice(&image.generation.to_le_bytes());
    page[16..68].copy_from_slice(&image.config.0);
    let crc = image_crc(page);
    page[68..72].copy_from_slice(&crc.to_le_bytes());
}
pub(crate) fn decode(page: &[u8; PAGE_SIZE]) -> (Load, Option<Image>) {
    // Blank includes the repeated-word pattern WCH fast erase leaves, not only 0xff.
    let state = if (4..PAGE_SIZE).all(|i| page[i] == page[i & 3]) {
        Load::Blank
    } else if page[..4] == *b"1CFG" {
        Load::SchemaMismatch
    } else if page[..4] != *b"2CFG" {
        Load::Rejected
    } else if word(page, 4) != SCHEMA {
        Load::SchemaMismatch
    } else if word(page, 8) != crc32(FW_NAME) {
        Load::CompositionMismatch
    } else if word(page, 68) != image_crc(page) {
        Load::Rejected
    } else {
        Load::Loaded
    };
    let image = (state == Load::Loaded).then(|| Image {
        generation: word(page, 12),
        config: Config(page[16..68].try_into().unwrap()),
    });
    (state, image)
}
/// The generation of another composition's settings. Its CRC covers that composition's
/// name, which this firmware does not know, so it is read unchecked: it only chooses which
/// of two pages a first save overwrites.
pub(crate) fn other_generation(page: &[u8; PAGE_SIZE]) -> Option<u32> {
    (decode(page).0 == Load::CompositionMismatch).then(|| word(page, 12))
}
