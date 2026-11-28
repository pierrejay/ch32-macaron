# Macaron

*A USB, Ethernet and Single Pair Ethernet bridge for the CH32V307, in Rust with Embassy*

Macaron turns a CH32V307 into a multi-protocol USB network adapter. It forwards complete Ethernet
frames at layer 2: the MCU has no IP address, and the host computer keeps full control of DHCP, IP
and every protocol above.

It aims to need no driver at all: frames go through standard **USB CDC-NCM**, which current operating
systems support out of the box, and administration through a USB CDC-ACM console wrapped by 
[`spenetctl`](cli/spenetctl/README.md), a small Python CLI.

The CH32V307 is one of the few cost-effective microcontrollers whose Ethernet MAC can drive an external
PHY over RMII, next to its built-in 10BASE-T PHY and its SPI ports. Macaron uses that: besides USB, it
drives up to two network links:
- With one link it is a USB network adapter (**bridge**);
- With two it is a three-port switch between USB and the links (**switch**): it can join two
  different networks, with or without a computer attached, or copy their traffic to the computer
  for capture.

It was built for 10BASE-T1L and 10BASE-T1S, and is meant to take other RMII PHYs and SPI MAC-PHYs. Currently supported network chips:
- WCH internal 10 Mbit/s PHY (10BASE-T)
- Texas Instruments DP83TD510E (RMII, 10BASE-T1L)
- Onsemi NCN26010 (SPI, 10BASE-T1S)

## Switch modes

With two links, Macaron turns the board either into a simple dual-link network adapter, or into a 
multi-mode switch, handy for bridging and troubleshooting Ethernet & SPE networks:

| | |
|---|---|
| ![isolated](docs/assets/switch-modes/isolated.svg) | ![transparent](docs/assets/switch-modes/transparent.svg) |
| ![monitor](docs/assets/switch-modes/monitor.svg) | ![monitor-passive](docs/assets/switch-modes/monitor-passive.svg) |

Solid arrows: forwarded traffic. Blue dashed arrows: copies of the traffic between the two links,
sent to the computer. Red cross: no forwarding.

- **`isolated`** (default): the computer reaches both links, which stay separate.
- **`transparent`**: one switch between all three ports. It keeps working when USB only powers the
  device: Macaron is then a standalone bridge between the two networks.
- **`monitor`**: `transparent`, plus a copy of the links' traffic for capture on the computer
  (Wireshark or tcpdump in promiscuous mode). Under heavy load the capture can miss frames.
- **`monitor-passive`**: `monitor`, but the computer cannot send anything to the links.

```bash
spenetctl switch mode transparent
```

Both links share the computer's single network interface: each link cannot get its own DHCP or IP
configuration.

## Board, ports, application

The firmware keeps three things apart:

- **the board** (`src/board/`, one Cargo feature): the chip, its pinout, its clock source, its LED,
  and the hardware fitted on it;
- **the ports** (Cargo features `t1l`, `t1s`, `10base-t`): the links a build drives;
- **the application** (`src/bin/`, one entry point each): a bridge with one port, a switch with two.
  An entry point names no pin; a port the board does not have fails to compile.

| Port | Device | Interface |
|---|---|---|
| `t1l` | DP83TD510E 10BASE-T1L PHY | MAC over RMII, software MDIO |
| `t1s` | NCN26010 10BASE-T1S MAC-PHY (CSMA/CD or PLCA) | SPI3 with DMA |
| `10base-t` | CH32V307 built-in 10BASE-T PHY | MAC |

Besides the network chips, a board carries a heartbeat LED and, if fitted, a latching relay that
switches the T1S termination resistor on or off (`term-relay`).

Three boards are described; the first two are tested. They share one pinout and differ by their
chip package, clock source, LED and the hardware fitted:

| Board feature | Chip | Clock | LED | Ports | T1S relay |
|---|---|---|---|---|---|
| `board-t1s-t1l-wcu6` | CH32V307WCU6 | 8 MHz CMOS oscillator | PA3 | `t1l`, `t1s` | yes |
| `board-devkit-vct6` | CH32V307VCT6 | 8 MHz crystal | PB5 | `10base-t`, `t1s` | no |
| `board-t1s-10base-t-wcu6` | CH32V307WCU6 | 8 MHz CMOS oscillator | PA3 | `10base-t`, `t1s` | yes |

Board designs will be published in this repository later. 

Common pinout:

| Signal | Pins |
|---|---|
| USB high speed | PB6 (D−), PB7 (D+) |
| 10BASE-T1S, SPI3 | PC10 (SCK), PC11 (MISO), PC12 (MOSI), PD2 (CS), PB4 (reset), PB3 (IRQ) |
| 10BASE-T1L, RMII | PA1 (REF_CLK, 50 MHz), PA7 (CRS_DV), PC4 (RXD0), PC5 (RXD1), PB11 (TX_EN), PB12 (TXD0), PB13 (TXD1) |
| 10BASE-T1L, MDIO | PC1 (MDC), PA2 (MDIO) |
| 10BASE-T, built-in PHY | PC8 (TX+), PC9 (TX−), PC6 (RX+), PC7 (RX−) |
| 10BASE-T, RJ45 LEDs | PC0 (LINK), PC1 (ACT), active low; on the development board, once its two LED solder jumpers are closed |
| T1S termination relay | PB8 (set), PB9 (reset) |

Every link runs at 10 Mbit/s; USB runs at high speed. A new board is a new file in `src/board/`; a new PHY or MAC-PHY is a new port driver
(see [what it has to provide](docs/PORTS.md)).

## Build

[rustup](https://rustup.rs) installs the pinned toolchain (`rust-toolchain.toml`) on first use.
Build from a git clone: the firmware records the commit it was built from. Built from a source
archive, which has no commit, it reports an unknown revision (`spenetctl info`).

Each tested application and board has a one-word build (aliases in `.cargo/config.toml`):

| Build | Application | Board |
|---|---|---|
| `cargo switch-t1l-t1s` | USB + 10BASE-T1L + 10BASE-T1S | `board-t1s-t1l-wcu6` |
| `cargo bridge-t1l` | USB ↔ 10BASE-T1L | `board-t1s-t1l-wcu6` |
| `cargo bridge-t1s` | USB ↔ 10BASE-T1S | `board-t1s-t1l-wcu6` |
| `cargo switch-10base-t-t1s` | USB + 10BASE-T + 10BASE-T1S | `board-devkit-vct6` |
| `cargo bridge-10base-t` | USB ↔ 10BASE-T | `board-devkit-vct6` |

The ELF is `target/riscv32imfc-ch32v307/release/<application>`. Other combinations build the same
way, for example `cargo build --release --features board-devkit-vct6,t1s --bin bridge-t1s`, or
`cargo build --release --features board-t1s-10base-t-wcu6,10base-t,t1s --bin switch-10base-t-t1s`.

Host tests, no board needed (Python 3.11 or newer): `python3 tools/native/run_tests.py`.

## Flash

The firmware starts at Flash address 0, without a bootloader. Settings live in the last 4 KiB page
(`0x0802F000`); writing a new image leaves them in place. Update `spenetctl` first (an older one
may not read a newer firmware's console), then export the settings
(`spenetctl config export settings.json`): a firmware whose settings format or application
changed starts from the defaults, which `spenetctl status` reports, and `spenetctl config import settings.json` brings
them back. Going back to an
older firmware can drop a setting it does not know: a T1L link set to `1.0-only`, for example,
returns to its defaults (autonegotiation, automatic role, 2.4 Vpp allowed).

Flash with a WCH-LinkE probe and [probe-rs](https://probe.rs), naming the chip with the 192 KiB
Flash / 128 KiB RAM split (`CH32V307WCU6_c192_r128` for the WCU6 boards, `CH32V307VCT6_c192_r128`
for the development board).

Once per chip, write the option bytes that select that split: the firmware needs the 128 KiB of
RAM. [`tools/option-bytes.bin`](tools/option-bytes.bin) holds them, each byte followed by its
complement: no read protection (`a5`), the split (`3f`), the data bytes and write protection left
blank (`ff`).

```bash
probe-rs download --chip CH32V307WCU6_c192_r128 --binary-format bin --base-address 0x1ffff800 tools/option-bytes.bin
```

Then the firmware. The split takes effect at the reset:

```bash
probe-rs download --chip CH32V307WCU6_c192_r128 target/riscv32imfc-ch32v307/release/switch-t1l-t1s
probe-rs reset --chip CH32V307WCU6_c192_r128
```

[`tools/flash_split`](tools/flash_split/src/main.rs) sets the same split from firmware, for a probe
tool that cannot write option bytes. Build it for the board, flash
`tools/flash_split/target/riscv32imfc-ch32v307/release/flash-split` like the firmware, and reset:

```bash
(cd tools/flash_split && cargo build --release --features board-t1s-t1l-wcu6)   # or another board
```

Then leave the board powered for a few seconds: it waits two seconds, then rewrites the option
bytes, and a reset in the middle of the rewrite leaves them erased, which turns read protection on.
The LED gives the result: slow blink, the split was already set; fast blink, it is written: reset the
board, then flash the firmware; steady, it failed.

Without a probe, the chip's own USB bootloader takes the firmware: plug the USB in while holding
BOOT0, then write a binary image with [wchisp](https://github.com/ch32-rs/wchisp) (its README gives
the Windows driver and the Linux udev rule it needs). The split must
already be set (`wchisp config info` shows `SRAM_CODE_MODE` `0b00`); the settings page stays in place.

```bash
rust-objcopy -O binary target/riscv32imfc-ch32v307/release/switch-t1l-t1s switch-t1l-t1s.bin
wchisp flash switch-t1l-t1s.bin
```

`rust-objcopy` comes with [cargo-binutils](https://github.com/rust-embedded/cargo-binutils), which also
needs `rustup component add llvm-tools`; any objcopy that reads RISC-V ELF files does the same.

## First use

1. Plug the device in. On Linux, a network interface appears together with a `/dev/ttyACM*` port
   (Debian and Ubuntu name the interface `enx` followed by its MAC address; other distributions
   name it after the USB port). On macOS, the network settings list a new "CH32V307 USB-Eth Bridge"
   interface, and the console is a `/dev/cu.usbmodem*` port, to give to `spenetctl` with `--port`.
2. Configure the interface like any Ethernet adapter: DHCP client, static address, and so on.
3. Check the device with `spenetctl status`. Its `Health:` line gives the overall state: `healthy`,
   `degraded` (usable, needs attention) or `fault`.

On a switch, choose how the links are connected ([switch modes](#switch-modes)). Settings are saved
automatically shortly after each change. See the [`spenetctl` guide](cli/spenetctl/README.md) for the
common tasks.

## Performance

Each link runs at 10 Mbit/s. Measured from a Linux computer, on T1L and T1S, in bridge and switch
modes, with 64- to 1518-byte frames, one direction or both at once, over hours of runs:

- the device lost no frame;
- 1518-byte frames use about 99 % of the link, both ways;
- with 64-byte frames, a link reaches the computer at 99.5 % (about 14,800 frames/s); the computer
  reaches a link at 80 to 86 %, the rest waiting in its own queue;
- throughput does not drift with uptime: small-frame throughput stays within 0.1 point from the
  first minutes to more than two hours of running.

From a Mac (macOS 15), one TCP connection carries 9.3 to 9.4 Mbit/s each way over T1L, and pings of
18 to 1472 bytes lose nothing, both ways.

Buffer counts and sizes, frames per USB transfer and the 144 MHz clock come from long bench sweeps
on both boards, in every mode and on every link. These measurements also found a clock read in
ch32-hal whose cost grew with uptime and cut small-frame throughput by up to 10 % (fixed upstream,
#269).

## Limits

- **No flow control.** Macaron sends no PAUSE frames: a faster sender can overrun a slower link, and
  the excess frames are dropped and counted.
- **On a switch, broadcast and multicast from the computer can be dropped on a saturated link.**
  When the computer sends faster than a link carries, frames for a known address wait for room in its
  queue; the others (multicast, broadcast, unknown destinations) are dropped when it is full, and
  counted in `drop`. A bridge makes every frame from the computer wait.
- **A frame waiting for a saturated link holds the computer's others.** A frame from the computer
  for a known address on a full link waits up to 100 ms, and the computer's frames behind it, for
  the other link too, wait with it.
- **Addresses are learned without their VLAN.** A MAC address seen on both links (in two VLANs) is
  known on the last one only, until it is seen again.
- **Windows sets the interface MTU to 1504.** A peer that drops 1518-byte frames without a VLAN tag
  loses full-size UDP and ICMP from Windows; set the MTU to 1500
  (`netsh interface ipv4 set subinterface "<interface>" mtu=1500 store=persistent`, same for ipv6).
- **No STP.** A loop through two Macaron links is not blocked.
- **T1S PLCA is off by default.** To join a PLCA segment, give the device a free node ID
  (see [connecting to a T1S segment](cli/spenetctl/README.md#connect-to-a-t1s-segment)).
- **Saving settings pauses the device briefly** (Flash erase and write). Change settings while the
  network is idle when losing a frame matters.
- **A bridge drops what its computer stops reading.** If the computer stops reading without
  unplugging (interface down), the bridge keeps one frame for at least 100 ms, then drops what the
  cable sends until the computer reads again. `spenetctl stats bridge` counts it (`holds`,
  `hold-expired`).

## Dependencies

Embassy comes from crates.io, pinned by `Cargo.lock`: `embassy-executor` 0.10.0, `embassy-time`
0.5.1, `embassy-sync` 0.8.0, `embassy-futures` 0.1.2, `embassy-net-driver` 0.2.0,
`embassy-usb-driver` 0.2.2. The toolchain is a pinned nightly: the target is a custom JSON spec
built with `build-std`.

Two crates are patched copies in `vendor/`, each with its origin in `UPSTREAM.md`. They go back to
plain dependencies once upstream has the fixes.

**`ch32-hal`**, commit `bbcabaac`:

- **USBHS device:** endpoints are re-armed one register bit at a time, which avoids a STALL the chip
  can send when a re-arm meets a host PING; bulk OUT uses NYET at high speed; FIFO overflows, unexpected tokens and
  wake-up no longer panic; full-speed fallback. The address is set after the SET_ADDRESS status
  stage: merged upstream (#260). A rewrite of the driver is open upstream (#266).
- **Ethernet MAC:** ch32-hal's driver as rewritten upstream (#256, `e02fd620`), with fixes and
  additions proposed upstream, one commit each in this repository's history: bounded PHY reset
  and PLL3 waits, the FCS of frames with a length field kept in RMII, a MAC reset when the TX DMA
  leaves its ring; RMII without MDIO and MDC, promiscuous mode kept across resets, receiving
  without a free TX descriptor, missed-frame and reset counts, a reset on request, and 1518-byte
  frames. Not yet proposed upstream: the built-in PHY links half duplex to a partner that does not
  auto-negotiate, and a PHY that does not answer reads as no link.
- **Clocks and time:** bounded HSE and PLL start-up waits; a SysTick `now()` without 64-bit
  division: merged upstream (#269).
- **DMA, SPI and Flash:** a DMA transfer error no longer panics, SPI word waits are bounded, and the
  settings are written with the Flash in standard read mode.

**`embassy-usb`** 0.6.0, CDC-NCM class:

- several datagrams per NTB in both directions, IN NTBs sent from the transfer-complete interrupt;
- 1518-byte frames, host NTB input sizes from 2048 bytes, the network capabilities announced;
- carrier and speed notifications independent of the receive path, valid high-speed interrupt
  intervals, full-speed fallback descriptors;
- NTB16 parsing bounded before any copy. Three fixes are merged upstream (#7499 oversized datagram,
  #7500 little-endian NTB parameters, #7501 notification `wIndex`).
- outside the class, `SET_CONFIGURATION` returns every interface to alternate setting 0, taken
  from upstream (#7595).

## License

MIT or Apache-2.0, at your option ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)).
The crates in `vendor/` keep their own MIT / Apache-2.0 notices.
