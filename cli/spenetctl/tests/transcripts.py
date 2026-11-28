"""Console replies of each firmware composition, in the format of src/admin.

The switch_internal_t1s values were read from a board; the other compositions reuse them with
their own command families.
"""

from __future__ import annotations

REVISION = "2641c9259ebbdd0db73e034a68502ea3c87ad8e3"
FACTORY = "10:20:30:A2:28:E7"


def _version(name: str) -> list[str]:
    return [f"system version 2026-11-08 20:06:56 {REVISION} dirty=0 firmware={name} api=1"]


def _health(modules: list[str]) -> list[str]:
    states = {"system": "ready", "usb": "session-active", "mac": "link-up", "t1s": "running",
              "t1l": "link-up", "term": "never-configured", "config": "saved"}
    return (["stat health.overall healthy"]
            + [f"stat health.{name} healthy/{states[name]}" for name in modules]
            + ["system health end"])


COMMON = {
    "system mac": [f"system mac {FACTORY}"],
    "system clock": ["system clock OK hse=crystal hclk-mhz=144 target-mhz=144 src=pll-hse "
                     "hse-iters=0 pll-iters=292"],
    "system stats": [
        "stat system.reset.cause software",
        "stat system.reset.total 2",
        "stat system.reset.watchdog 0",
        "stat system.watchdog.armed 1",
        "stat system.watchdog.timeout-ms 4000",
        "stat system.watchdog.init-failed 0",
        "stat system.watchdog.fault none",
        "stat system.watchdog.stale-owners 0",
        "stat system.reboot.cancelled 0",
        "stat system.fault.present 0",
        "system stats end",
    ],
    "usb status": [
        "stat usb.initialized 1",
        "stat usb.session.active 1",
        "stat usb.bus-resets 1",
        "stat usb.bus-reset-ms 812",
        "stat usb.suspends 0",
        "stat usb.suspend-ms 0",
        "stat usb.now-ms 254000",
        "usb status end",
    ],
    "config status": [
        "stat config.state loaded",
        "stat config.reason saved",
        "stat config.pending 0",
        "stat config.unsaved 0",
        "stat config.slot 0",
        "stat config.generation 5",
        "config status end",
    ],
    "config mac": [
        f"config mac factory {FACTORY}",
        f"config mac effective {FACTORY}",
        "config mac source factory",
        "config mac override none",
        f"config mac next-boot address={FACTORY} source=factory",
        "config mac end",
    ],
    "config save": ["config save unchanged"],
    "config erase": ["config erase ok"],
    "system reboot": ["system reboot queued"],
    "system fault-clear": ["system fault-clear ok"],
    "caps": ["caps err unknown"],
}

MAC_STATUS = [
    "stat mac.initialized 1",
    "stat mac.chip-id 0x30700568",
    "stat mac.link.up 1",
    "stat mac.link.speed 10M",
    "stat mac.link.duplex full",
    "mac status end",
]

T1S = {
    "t1s status": ["stat t1s.state running", "stat t1s.fault none", "stat t1s.phyid 0xBC0189A1",
                   "t1s status end"],
    "t1s plca": [
        "t1s plca cfg en 1",
        "t1s plca cfg id 1",
        "t1s plca cfg nodes 3",
        "t1s plca cfg totmr 24",
        "t1s plca cfg bcount 0",
        "t1s plca cfg btimer 128",
        "t1s plca 4/0xCA00 PLCIDVER 0x00000A10",
        "t1s plca 4/0xCA01 PLCACTRL0 0x00008000",
        "t1s plca 4/0xCA02 PLCACTRL1 0x00000301",
        "t1s plca 4/0xCA03 PLCASTATUS 0x00008000",
        "t1s plca 4/0xCA04 PLCATOTMR 0x00000018",
        "t1s plca 4/0xCA05 PLCABURST 0x00000080",
        "t1s plca end",
    ],
    "t1s counters": ["stat t1s.wire.fcs-errors 0", "stat t1s.wire.collisions 0",
                     "stat t1s.wire.jabbers 0", "stat t1s.wire.rx-overflows 0",
                     "stat t1s.wire.at-least none", "t1s counters end"],
    "term status": ["term state unknown"],
    "term stats": ["stat term.state unknown", "stat term.pulsing 0", "stat term.pulse-ms 20",
                   "stat term.pulses 0", "stat term.refused 0", "term stats end"],
    "reset": ["reset ok"],
}

_T1L_CONFIG = [
    "stat t1l.config.autoneg 1",
    "stat t1l.config.role auto",
    "stat t1l.config.level-vpp 1.0",
    "stat t1l.applied.autoneg 1",
    "stat t1l.applied.role auto",
    "stat t1l.applied.level-vpp 1.0",
    "stat t1l.config.pending 0",
    "stat t1l.config.failed 0",
]

T1L = {
    "t1l status": [
        "stat t1l.phy.address 0",
        "stat t1l.phy.id 0x20000181",
        "stat t1l.status.valid 1",
        "stat t1l.link.up 1",
        "stat t1l.autoneg.enabled 1",
        "stat t1l.autoneg.complete 1",
        "stat t1l.role.resolved unknown",
        "stat t1l.level.effective-vpp 1.0",
        *_T1L_CONFIG,
        "t1l status end",
    ],
    "t1l config": [*_T1L_CONFIG, "t1l config end"],
    "t1l diagnostics": [
        "stat t1l.diagnostics.valid 1",
        "stat t1l.diagnostics.receiver-lock 1",
        "stat t1l.diagnostics.an-state 7",
        "stat t1l.diagnostics.mse-valid 1",
        "stat t1l.diagnostics.mse-raw 1300",
        "t1l diagnostics end",
    ],
}


def _switch_status(link_name: str) -> list[str]:
    ports = [("usb", "0x07", 13, 12), (link_name, "0x03", 12, 2), ("t1s", "0x05", 0, 13)]
    lines = ["stat switch.mode isolated", "stat switch.fdb.learned 2", "stat switch.fdb.aged 0",
             "stat switch.fdb.purges 0", "stat switch.flooded 0"]
    for index, (name, mask, rx, tx) in enumerate(ports):
        lines += [f"stat switch.port{index}.name {name}", f"stat switch.port{index}.up 1",
                  f"stat switch.port{index}.egress-allowed {mask}",
                  f"stat switch.port{index}.mirror-to 0x00", f"stat switch.port{index}.rx {rx}",
                  f"stat switch.port{index}.tx {tx}", f"stat switch.port{index}.drop 0",
                  f"stat switch.port{index}.errors 0"]
    return lines + ["switch status end"]


def _bridge_status(link_name: str) -> list[str]:
    lines = []
    for index, name in enumerate(("usb", link_name)):
        lines += [f"stat bridge.port{index}.name {name}", f"stat bridge.port{index}.up 1",
                  f"stat bridge.port{index}.rx 10", f"stat bridge.port{index}.tx 9",
                  f"stat bridge.port{index}.drop 0", f"stat bridge.port{index}.errors 0"]
    return lines + ["bridge status end"]


def _config_show(masks: dict[str, str], t1s: bool, t1l: bool) -> list[str]:
    lines = []
    for kind in ("usb", "rmii-eth", "rmii-t1l", "rmii-t1s", "spi-t1s", "spi-t1l", "internal-10"):
        if masks:
            lines += [f"stat config.{kind}.egress-mask {masks.get(kind, '0x00')}",
                      f"stat config.{kind}.mirror-mask 0x00"]
    if t1s:
        lines += ["stat config.plca.enabled 1", "stat config.plca.id 1", "stat config.plca.nodes 3",
                  "stat config.plca.to-timer 24", "stat config.plca.burst-count 0",
                  "stat config.plca.burst-timer 128", "stat config.term 0"]
    if t1l:
        lines += ["stat config.t1l.valid 1", "stat config.t1l.autoneg 1",
                  "stat config.t1l.role auto", "stat config.t1l.level-vpp 1.0"]
    return lines + ["stat config.boot-state loaded", "stat config.state loaded",
                    "stat config.slot-a valid", "stat config.slot-b valid",
                    "stat config.generation 5", "stat config.slot A", "stat config.unsaved 0",
                    "stat config.needs-rescan 0", "config show end"]


def _composition(name: str, relay: bool = True) -> dict[str, list[str]]:
    switch = name.startswith("switch")
    t1s, t1l, internal = "t1s" in name, "t1l" in name, "internal" in name
    relay = relay and t1s
    link = "rmii-t1l" if t1l else "internal-10" if internal else "t1s"
    modules = (["system", "usb"] + (["mac"] if t1l or internal else []) + (["t1s"] if t1s else [])
               + (["t1l"] if t1l else []) + (["term"] if relay else []) + ["config"])
    replies = {**COMMON, "system version": _version(name), "system health": _health(modules)}
    if switch:
        replies["switch status"] = _switch_status(link)
        replies["switch mode"] = ["switch mode isolated"]
        replies["switch fdb"] = [f"fdb {FACTORY} 0 usb 44", f"fdb 00:10:20:30:40:50 1 {link} 9",
                                 "switch fdb end age-ms=300000"]
    else:
        replies["bridge status"] = _bridge_status(link)
    masks = {"usb": "0x07", link: "0x03", "spi-t1s": "0x05"} if switch else {}
    replies["config show"] = _config_show(masks, t1s, t1l)
    if t1l or internal:
        replies["mac status"] = MAC_STATUS
    if t1s:
        replies.update(T1S)
        if not relay:
            for command in ("term status", "term stats", "term on", "term off"):
                replies[command] = ["term err unknown"]
    else:
        replies["reset"] = ["reset ok"]
    if t1l:
        replies.update(T1L)
    return replies


# The development board this composition runs on has no termination relay.
SWITCH_INTERNAL_T1S = _composition("switch_internal_t1s", relay=False)
SWITCH_T1L_T1S = _composition("switch_t1l_t1s")
BRIDGE_RMII_T1L = _composition("bridge_rmii_t1l")
BRIDGE_INTERNAL = _composition("bridge_internal")
BRIDGE_SPI_T1S = _composition("bridge_spi_t1s")
COMPOSITIONS = {
    "switch_internal_t1s": SWITCH_INTERNAL_T1S,
    "switch_t1l_t1s": SWITCH_T1L_T1S,
    "bridge_rmii_t1l": BRIDGE_RMII_T1L,
    "bridge_internal": BRIDGE_INTERNAL,
    "bridge_spi_t1s": BRIDGE_SPI_T1S,
}


def wire(replies: dict[str, list[str]]) -> dict[bytes, list[bytes]]:
    """The scripted console: each command line and the bytes it answers."""

    return {f"!{command}\n".encode(): [("\r\n".join(lines) + "\r\n").encode()]
            for command, lines in replies.items()}
