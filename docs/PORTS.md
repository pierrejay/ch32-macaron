# Another PHY or MAC-PHY

Each port has one driver for one chip, and no abstraction layer yet. The common interface will be
drawn when a second chip of the same kind arrives, from two real cases. This page outlines what
such a chip has to provide; the rest of its port is generic and stays as it is.

## 10BASE-T1L PHY on RMII

Today: DP83TD510E, in `src/t1l/dp83.rs`.

Generic, kept:

- the MAC on RMII and its recovery (`src/t1l/rmii_*`);
- MDIO, clause 22 and indirect MMD access (`mdio_c22`, `mdio_gpio`);
- the T1L settings (`t1l_config`: auto-negotiation, role, transmit level), written to the
  IEEE 802.3cg registers (auto-negotiation in MMD 7, PMA control in MMD 1).

A new PHY provides:

1. **Bring-up** with a given T1L configuration, every write read back: identity check with
   bounded retries after power-up, reset, then the RMII mode and reference clock (vendor registers;
   DP83TD510E: 0x17 and 0x18), then the standard auto-negotiation, role and level registers.
   It returns an identity report.
2. **Carrier:** the current link state, not the latched BMSR bit (DP83TD510E: register 0x10).
3. **Profile audit:** the (register, mask, value) entries the driver owns, read back one per
   second; a value read wrong twice is written back and read back, only where it drifted, a
   bounded number of times.
4. **Configuration change** at run time: the same writes, auto-negotiation restarted last.
5. **Status for the console:** auto-negotiation state, resolved role and effective level
   (standard registers; DP83TD510E: its auto-negotiation state and role fault from vendor register
   MMD 31 0x60C), and a signal quality if the PHY has one (DP83TD510E: MSE, MMD 31 0xA85).

## 10BASE-T1S MAC-PHY on SPI

Today: NCN26010, in `src/t1s/ncn_init.rs` and `src/t1s/ncn_device.rs`.

Generic, kept:

- the OPEN Alliance TC6 serial protocol (`src/t1s/tc6_*`: chunks, control transactions, frames,
  recovery);
- PLCA (`plca`), through the OPEN Alliance PLCA registers (MMS 4, 0xCA00 to 0xCA05).

A new MAC-PHY provides:

1. **Transport**, from the board: full-duplex SPI exchange, interrupt line and reset line
   (`ncn_device::Device`, implementing `ncn_init::Port`, and `tc6_owner::Hardware` in `tc6_runtime`).
2. **Bring-up:** reset pulse and wait, identity check with bounded retries (`ncn_init`),
   vendor configuration written and read back, then the TC6 configuration. It returns an identity
   report, and runs again after a fault.
3. **Optional vendor status** for the console (`wire_counters`, `tc6_status`).
