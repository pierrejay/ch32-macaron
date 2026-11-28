"""Read-only console commands and the reports built from them.

The parsers are pure (console lines in, plain data out) and keep every `stat` key, including
keys this tool does not know.
"""

from __future__ import annotations

import math
import re
from typing import Any

from .commands import T1L_LEVELS, T1L_ROLES
from .model import Firmware, UnsupportedError, read_config_mac
from .protocol import ConsoleSession, FirmwareCommandError, ProtocolError, error_reason

_STAT = re.compile(r"^stat ([^ ]+) (.+)$")
_TERM_STATE = re.compile(r"^term state (on|off|unknown)( pulsing)?$")
_FDB_ENTRY = re.compile(r"^fdb ([0-9A-Fa-f]{2}(?::[0-9A-Fa-f]{2}){5}) ([0-9]+) ([^ ]+) ([0-9]+)$")
_FDB_END = re.compile(r"^switch fdb end age-ms=([0-9]+)$")
_PLCA_CONFIG = re.compile(r"^t1s plca cfg ([a-z]+) ([0-9]+)$")
_PLCA_REGISTER = re.compile(r"^t1s plca ([0-9]+)/0x([0-9A-Fa-f]{4}) ([A-Z0-9]+) 0x([0-9A-Fa-f]{8})$")


def parse_stats(lines: list[str]) -> dict[str, str]:
    """`stat <key> <value>` lines; any other line is a reply this tool does not understand."""

    stats: dict[str, str] = {}
    for line in lines:
        match = _STAT.match(line)
        if not match:
            raise ProtocolError(f"malformed stat line: {line}")
        stats[match.group(1)] = match.group(2)
    return stats


def stat_int(stats: dict[str, str], key: str) -> int | None:
    try:
        return int(stats[key], 0)
    except (KeyError, ValueError):
        return None


def stat_flag(stats: dict[str, str], key: str) -> bool | None:
    value = stat_int(stats, key)
    return None if value is None else value != 0


def _required_flag(stats: dict[str, str], key: str) -> bool:
    if stats.get(key) not in ("0", "1"):
        raise ProtocolError(f"response is missing or invalid {key!r}")
    return stats[key] == "1"


def _required_choice(stats: dict[str, str], key: str, choices: tuple[str, ...]) -> str:
    if stats.get(key) not in choices:
        raise ProtocolError(f"response is missing or invalid {key!r}")
    return stats[key]


def parse_system_clock(line: str) -> dict[str, Any]:
    words = line.split()
    if words[:2] != ["system", "clock"]:
        raise ProtocolError(f"malformed system clock response: {line}")
    # The result may hold spaces ("HSE missing/silent"): it is every word before the first key=value.
    rest = words[2:]
    split = next((index for index, word in enumerate(rest) if "=" in word), len(rest))
    fields = dict(word.split("=", 1) for word in rest[split:] if "=" in word)
    result = " ".join(rest[:split])

    def number(key: str) -> int | None:
        try:
            return int(fields[key], 10)
        except (KeyError, ValueError):
            return None

    return {
        "result": result,
        "ok": result == "OK",
        "hse": fields.get("hse"),
        "source": fields.get("src"),
        "hclk_mhz": number("hclk-mhz"),
        "target_mhz": number("target-mhz"),
    }


def parse_health(stats: dict[str, str]) -> dict[str, Any]:
    levels = ("healthy", "degraded", "fault")
    overall = stats.get("health.overall")
    if overall not in levels:
        raise ProtocolError("system health response has no valid overall state")
    modules: dict[str, dict[str, str]] = {}
    for key, raw in stats.items():
        if not key.startswith("health.") or key == "health.overall":
            continue
        level, separator, state = raw.partition("/")
        if not separator or level not in levels or not state:
            raise ProtocolError(f"malformed health state {key!r}: {raw}")
        modules[key.removeprefix("health.")] = {"level": level, "state": state}
    return {"overall": overall, "modules": modules}


def parse_term_state(line: str) -> dict[str, Any]:
    match = _TERM_STATE.match(line)
    if not match:
        raise ProtocolError(f"malformed term status response: {line}")
    return {"commanded": match.group(1), "pulsing": match.group(2) is not None}


def parse_fdb(lines: list[str]) -> dict[str, Any]:
    end = _FDB_END.match(lines[-1]) if lines else None
    if end is None:
        raise ProtocolError(f"malformed FDB end line: {lines[-1] if lines else '<empty>'}")
    entries = []
    for line in lines[:-1]:
        match = _FDB_ENTRY.match(line)
        if not match:
            raise ProtocolError(f"malformed FDB entry: {line}")
        entries.append({
            "mac": match.group(1).upper(),
            "port": int(match.group(2), 10),
            "port_name": match.group(3),
            "age_s": int(match.group(4), 10),
        })
    return {"entries": entries, "age_ms": int(end.group(1), 10)}


def parse_plca(lines: list[str]) -> dict[str, Any]:
    """`t1s plca`: the configuration the firmware holds, then the PHY registers."""

    desired: dict[str, int] = {}
    registers = []
    for line in lines:
        if match := _PLCA_CONFIG.match(line):
            desired[match.group(1)] = int(match.group(2), 10)
        elif match := _PLCA_REGISTER.match(line):
            registers.append({"mms": int(match.group(1), 10), "address": int(match.group(2), 16),
                              "name": match.group(3), "value": int(match.group(4), 16)})
        else:
            raise ProtocolError(f"malformed t1s plca line: {line}")
    if set(desired) != {"en", "id", "nodes", "totmr", "bcount", "btimer"}:
        raise ProtocolError("t1s plca response is missing configuration values")
    values = {row["name"]: row["value"] for row in registers}
    control0, control1 = values.get("PLCACTRL0"), values.get("PLCACTRL1")
    status, burst = values.get("PLCASTATUS"), values.get("PLCABURST")

    def node_id(value: int | None) -> int | None:
        # 255 means no node ID.
        return None if value is None or value & 0xFF == 255 else value & 0xFF

    return {
        "desired": {
            "enabled": desired["en"] != 0,
            "node_id": node_id(desired["id"]),
            "node_count": desired["nodes"],
            "to_timer": desired["totmr"],
            "burst_count": desired["bcount"],
            "burst_timer": desired["btimer"],
        },
        "observed": {
            "enabled": None if control0 is None else bool(control0 & 0x8000),
            "node_id": node_id(control1),
            "node_count": None if control1 is None else (control1 >> 8) & 0xFF,
            "beacon_seen": None if status is None else bool(status & 0x8000),
            "to_timer": values.get("PLCATOTMR"),
            "burst_count": None if burst is None else (burst >> 8) & 0xFF,
            "burst_timer": None if burst is None else burst & 0xFF,
            "registers": registers,
        },
    }


def parse_mac_status(stats: dict[str, str]) -> dict[str, Any]:
    speed, duplex = stats.get("mac.link.speed"), stats.get("mac.link.duplex")
    return {
        "initialized": stat_flag(stats, "mac.initialized"),
        "up": stat_flag(stats, "mac.link.up"),
        "speed": None if speed == "unknown" else speed,
        "duplex": None if duplex == "unknown" else duplex,
    }


# The only T1L PHY the firmware drives. The low bits of its identifier are the silicon revision.
DP83TD510E_ID, DP83TD510E_MASK = 0x20000180, 0xFFFFFFE0


def _t1l_policy(stats: dict[str, str], prefix: str) -> dict[str, Any]:
    return {
        "autoneg": _required_flag(stats, f"t1l.{prefix}.autoneg"),
        "role": _required_choice(stats, f"t1l.{prefix}.role", T1L_ROLES),
        "level_vpp": _required_choice(stats, f"t1l.{prefix}.level-vpp", T1L_LEVELS),
    }


def parse_t1l_config(stats: dict[str, str]) -> dict[str, Any]:
    return {
        "desired": _t1l_policy(stats, "config"),
        "applied": _t1l_policy(stats, "applied"),
        "pending": _required_flag(stats, "t1l.config.pending"),
        "failed": _required_flag(stats, "t1l.config.failed"),
    }


def parse_t1l_status(stats: dict[str, str]) -> dict[str, Any]:
    phy_id = stat_int(stats, "t1l.phy.id")
    if phy_id is None:
        raise ProtocolError("response is missing or invalid 't1l.phy.id'")
    up = _required_flag(stats, "t1l.link.up")
    level = _required_choice(stats, "t1l.level.effective-vpp", ("unknown",) + T1L_LEVELS)
    return {
        "phy": {
            "address": stat_int(stats, "t1l.phy.address"),
            "id": phy_id,
            "part": "DP83TD510E" if phy_id & DP83TD510E_MASK == DP83TD510E_ID else None,
        },
        "observed": {
            "valid": _required_flag(stats, "t1l.status.valid"),
            "up": up,
            # A T1L link is always 10 Mb/s full duplex, but only say so once it is up.
            "speed": "10M" if up else None,
            "duplex": "full" if up else None,
        },
        "autoneg": {
            "enabled": _required_flag(stats, "t1l.autoneg.enabled"),
            "complete": _required_flag(stats, "t1l.autoneg.complete"),
        },
        "role": _required_choice(stats, "t1l.role.resolved",
                                 ("unknown", "master", "slave", "resolution-failed")),
        "level_vpp": None if level == "unknown" else level,
        "configuration": parse_t1l_config(stats),
    }


_AN_STATES = {0: "disabled", 6: "autoneg-done-pma-unlocked", 7: "link-locked"}


def decode_snr_db(mse: int) -> float:
    """DP83TD510E MSE to SNR, per its datasheet: -10*log10(mse / 2^17) - 1.76."""

    return round(-10.0 * math.log10(mse / float(1 << 17)) - 1.76, 2)


def parse_t1l_diagnostics(stats: dict[str, str]) -> dict[str, Any]:
    valid = _required_flag(stats, "t1l.diagnostics.valid")
    locked = _required_flag(stats, "t1l.diagnostics.receiver-lock")
    mse_valid = _required_flag(stats, "t1l.diagnostics.mse-valid")
    mse = stat_int(stats, "t1l.diagnostics.mse-raw")
    an_state = stat_int(stats, "t1l.diagnostics.an-state")
    if mse is None or an_state is None:
        raise ProtocolError("t1l diagnostics response is incomplete")
    if not valid:
        unavailable = "no valid sample yet"
    elif not locked:
        unavailable = "the receiver is not locked"
    elif not mse_valid or not mse:
        unavailable = "the PHY gave no MSE sample"
    else:
        unavailable = None
    return {
        "valid": valid,
        "receiver_locked": locked,
        "an_state": {"value": an_state, "name": _AN_STATES.get(an_state, "reserved")},
        "mse_raw": None if unavailable else mse,
        "snr_db": None if unavailable else decode_snr_db(mse),
        "snr_unavailable": unavailable,
    }


class DeviceReader:
    """One method per read-only console command."""

    def __init__(self, session: ConsoleSession, firmware: Firmware, timeout: float):
        self.session = session
        self.firmware = firmware
        self.timeout = timeout
        self._relay: bool | None = None

    def relay(self) -> bool:
        """Whether the board has a T1S termination relay: it reports one in its health."""

        if self._relay is None:
            self._relay = self.firmware.has("t1s") and "term" in self.system_health()["modules"]
        return self._relay

    def table(self, command: str, keep_end: bool = False) -> list[str]:
        """A command answered by lines up to its `end` line, which is dropped unless `keep_end`."""

        lines = self.session.table(command, self.timeout)
        reason = error_reason(command, lines[-1])
        if reason:
            raise FirmwareCommandError(command, reason, lines[-1])
        return lines if keep_end else lines[:-1]

    def stats(self, command: str) -> dict[str, str]:
        return parse_stats(self.table(command))

    def system_clock(self) -> dict[str, Any]:
        line = self.session.single("system clock", "system clock ", self.timeout)
        reason = error_reason("system clock", line)
        if reason:
            raise FirmwareCommandError("system clock", reason, line)
        return parse_system_clock(line)

    def system_health(self) -> dict[str, Any]:
        return parse_health(self.stats("system health"))

    def mac_status(self) -> dict[str, Any]:
        return parse_mac_status(self.stats("mac status"))

    def switch_fdb(self) -> dict[str, Any]:
        return parse_fdb(self.table("switch fdb", keep_end=True))

    def t1s_plca(self) -> dict[str, Any]:
        return parse_plca(self.table("t1s plca"))

    def t1l_status(self) -> dict[str, Any]:
        return parse_t1l_status(self.stats("t1l status"))

    def t1l_config(self) -> dict[str, Any]:
        return parse_t1l_config(self.stats("t1l config"))

    def t1l_diagnostics(self) -> dict[str, Any]:
        return parse_t1l_diagnostics(self.stats("t1l diagnostics"))

    def term_status(self) -> dict[str, Any]:
        line = self.session.single("term status", "term state ", self.timeout)
        reason = error_reason("term status", line)
        if reason:
            raise FirmwareCommandError("term status", reason, line)
        return parse_term_state(line)

    def config_mac(self) -> dict[str, Any]:
        return read_config_mac(self.session, self.timeout)


# The stat tables of each family, as `stats` shows them.
STATS_TABLES = {
    "system": ("system stats",),
    "usb": ("usb status",),
    "mac": ("mac status",),
    "switch": ("switch status",),
    "bridge": ("bridge status",),
    "t1s": ("t1s status", "t1s counters"),
    "t1l": ("t1l status", "t1l diagnostics"),
    "term": ("term stats",),
    "config": ("config status",),
}


def stats_report(reader: DeviceReader,
                 namespace: str) -> tuple[dict[str, dict[str, str]], list[str]]:
    """The tables of each family. A table the firmware refuses (an older firmware without
    `t1s counters`, a failed read) is a warning; the others are still shown."""

    names = [name for name in STATS_TABLES
             if reader.firmware.has(name) and (name != "term" or reader.relay())]
    if namespace != "all":
        reader.firmware.require(namespace)
        if namespace == "term" and not reader.relay():
            raise UnsupportedError("this board has no T1S termination relay")
        names = [namespace]
    collector = StatusCollector()
    result = {}
    for name in names:
        values: dict[str, str] = {}
        for command in STATS_TABLES[name]:
            values.update(collector.collect(command, lambda: reader.stats(command)) or {})
        result[name] = values
    return result, collector.warnings


class StatusCollector:
    """Runs the parts of a report, turning a firmware refusal into a warning.

    A refusal leaves the session in step, so the other parts can still be read. A timeout or a
    malformed reply does not: output may still be in flight, so those end the report.
    """

    def __init__(self) -> None:
        self.warnings: list[str] = []

    def collect(self, label: str, action):
        try:
            return action()
        except FirmwareCommandError as exc:
            self.warnings.append(f"{label}: {describe_reason(exc.reason)}")
            return None


def describe_reason(reason: str) -> str:
    return {
        "io": "I/O error",
        "busy": "busy",
        "arg": "argument refused by the firmware",
        "unknown": "command unknown to the firmware",
    }.get(reason, reason)


def persistence_state(stats: dict[str, str]) -> str:
    unsaved = stat_flag(stats, "config.unsaved")
    if unsaved is None:
        return "unknown"
    if not unsaved:
        return "saved"
    return "autosave-pending" if stat_flag(stats, "config.pending") else "unsaved"


def config_status(stats: dict[str, str]) -> dict[str, Any]:
    return {
        "load": stats.get("config.state"),
        "reason": stats.get("config.reason"),
        "persistence": persistence_state(stats),
        "pending": stat_flag(stats, "config.pending"),
        "unsaved": stat_flag(stats, "config.unsaved"),
        "slot": stat_int(stats, "config.slot"),
        "generation": stat_int(stats, "config.generation"),
    }


def semantic_config(stats: dict[str, str], firmware: Firmware) -> dict[str, Any]:
    """`config show` decoded for the ports and links this composition has.

    The stored settings keep a slot for every port kind; only this composition's are shown.
    """

    ports = []
    if firmware.switch:
        # The stored layout names the T1S port after its SPI bus.
        kinds = [(0, "usb", "usb")] + [
            (link.port, link.name, "spi-t1s" if link.type == "t1s" else link.name)
            for link in firmware.links
        ]
        ids = [port for port, _name, _kind in kinds]
        names = {port: name for port, name, _kind in kinds}
        for port, name, kind in kinds:
            egress = stat_int(stats, f"config.{kind}.egress-mask")
            mirror = stat_int(stats, f"config.{kind}.mirror-mask")
            ports.append({
                "port": port,
                "name": name,
                "egress_mask": egress,
                "mirror_mask": mirror,
                "forwards_to": None if egress is None else
                [names[t] for t in ids if t != port and egress & (1 << t)],
                "mirrors_to": None if mirror is None else
                [names[t] for t in ids if t != port and mirror & (1 << t)],
            })
    result: dict[str, Any] = {"ports": ports, "storage": config_status(stats)}

    if firmware.has("t1s"):
        keys = ("enabled", "id", "nodes", "to-timer", "burst-count", "burst-timer")
        fields = {key: stat_int(stats, f"config.plca.{key}") for key in keys}
        if any(value is None or not 0 <= value <= 255 for value in fields.values()):
            raise ProtocolError("config show has missing or invalid PLCA values")
        result["plca"] = {
            "enabled": fields["enabled"] != 0,
            "node_id": None if fields["id"] == 255 else fields["id"],
            "node_count": fields["nodes"],
            "to_timer": fields["to-timer"],
            "burst_count": fields["burst-count"],
            "burst_timer": fields["burst-timer"],
        }
        term = stat_int(stats, "config.term")
        result["termination"] = {0: "never configured", 1: "off", 2: "on"}.get(term, f"unknown ({term})")
    if firmware.has("t1l"):
        if not _required_flag(stats, "config.t1l.valid"):
            raise ProtocolError("the firmware reports an invalid stored T1L configuration")
        result["t1l"] = {
            "autoneg": _required_flag(stats, "config.t1l.autoneg"),
            "role": _required_choice(stats, "config.t1l.role", T1L_ROLES),
            "level_vpp": _required_choice(stats, "config.t1l.level-vpp", T1L_LEVELS),
        }
    return result


def switch_ports(stats: dict[str, str], prefix: str = "switch") -> list[dict[str, Any]]:
    """The per-port lines of `switch status` or `bridge status`."""

    ports = []
    for index in range(3):
        name = stats.get(f"{prefix}.port{index}.name")
        if name is None:
            break
        key = f"{prefix}.port{index}."
        egress, mirror = stat_int(stats, key + "egress-allowed"), stat_int(stats, key + "mirror-to")
        port = {
            "port": index,
            "name": name,
            "up": stat_flag(stats, key + "up"),
            "rx": stat_int(stats, key + "rx"),
            "tx": stat_int(stats, key + "tx"),
            "drop": stat_int(stats, key + "drop"),
            "errors": stat_int(stats, key + "errors"),
        }
        if prefix == "switch":
            port["forwards_to"] = None if egress is None else [
                t for t in range(3) if t != index and egress & (1 << t)]
            port["mirrors_to"] = None if mirror is None else [
                t for t in range(3) if t != index and mirror & (1 << t)]
        ports.append(port)
    return ports


def forwarding_pairs(ports: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Every pair of switch ports, without hiding a one-way policy."""

    pairs = []
    for position, port_a in enumerate(ports):
        for port_b in ports[position + 1:]:
            a_to_b = port_b["port"] in (port_a["forwards_to"] or [])
            b_to_a = port_a["port"] in (port_b["forwards_to"] or [])
            state = ("allowed" if a_to_b and b_to_a else "one-way" if a_to_b or b_to_a
                     else "blocked")
            pairs.append({"port_a": port_a["port"], "name_a": port_a["name"],
                          "port_b": port_b["port"], "name_b": port_b["name"],
                          "a_to_b": a_to_b, "b_to_a": b_to_a, "state": state})
    return pairs


def switch_report(stats: dict[str, str]) -> dict[str, Any]:
    if "switch.mode" not in stats:
        raise ProtocolError("switch status response is missing 'switch.mode'")
    ports = switch_ports(stats)
    return {
        "mode": stats["switch.mode"],
        "ports": ports,
        "forwarding_pairs": forwarding_pairs(ports),
        "fdb": {"learned": stat_int(stats, "switch.fdb.learned"),
                "aged": stat_int(stats, "switch.fdb.aged"),
                "purges": stat_int(stats, "switch.fdb.purges")},
        "flooded": stat_int(stats, "switch.flooded"),
    }


# `t1s counters`: totals since start-up or the console `reset`, as this report names them.
WIRE_COUNTERS = (("fcs-errors", "fcs_errors"), ("collisions", "collisions"),
                 ("jabbers", "jabbers"), ("rx-overflows", "rx_overflows"))


def t1s_report(reader: DeviceReader, collector: StatusCollector) -> dict[str, Any]:
    section: dict[str, Any] = {}
    status = collector.collect("t1s status", lambda: reader.stats("t1s status"))
    if status is not None:
        section["observed"] = {
            "state": status.get("t1s.state"),
            "fault": status.get("t1s.fault"),
            "phy_id": stat_int(status, "t1s.phyid"),
        }
        if status.get("t1s.state") != "running":
            collector.warnings.append(f"T1S port is {status.get('t1s.state')}")
    plca = collector.collect("t1s plca", reader.t1s_plca)
    if plca is not None:
        section["plca"] = plca
        desired, observed = plca["desired"], plca["observed"]
        if desired["enabled"] and observed["enabled"] and observed["beacon_seen"] is False:
            collector.warnings.append("PLCA is on but no coordinator beacon is seen")
        if observed["enabled"] is not None and desired["enabled"] != observed["enabled"]:
            collector.warnings.append("PLCA configuration and PHY registers disagree")
    wire = collector.collect("t1s counters", lambda: reader.stats("t1s counters"))
    if wire is not None:
        section["wire"] = {name: stat_int(wire, f"t1s.wire.{key}") for key, name in WIRE_COUNTERS}
        # Counters that stopped at their maximum between two reads: their totals are minimums.
        stopped = set(wire.get("t1s.wire.at-least", "none").split(","))
        section["wire"]["at_least"] = [name for key, name in WIRE_COUNTERS if key in stopped]
    if reader.relay():
        termination = collector.collect("term status", reader.term_status)
        if termination is not None:
            section["termination"] = termination
    return section


def link_report(reader: DeviceReader, collector: StatusCollector, link) -> dict[str, Any] | None:
    """A T1L link from `t1l status`, an Ethernet link from `mac status`."""

    report: dict[str, Any] = {"type": link.type, "port": link.port, "name": link.name}
    if link.type == "t1l":
        status = collector.collect("t1l status", reader.t1l_status)
        if status is None:
            return None
        if status["phy"]["part"] is None:
            collector.warnings.append(f"T1L PHY 0x{status['phy']['id']:08x} is not a DP83TD510E")
        return {**report, **status}
    observed = collector.collect("mac status", reader.mac_status)
    return None if observed is None else {**report, "observed": observed}


# Nonzero values worth showing in `status`: each means something went wrong.
ERROR_KEYS = ("system.reboot.cancelled", "system.watchdog.stale-owners")

# What to do about a health state whose name alone does not say it.
HEALTH_ADVICE = {
    "phy-settings-lost": "a T1L PHY setting still reads wrong after three repair attempts, and the "
                         "device no longer rewrites it: apply the same T1L settings again (values in "
                         "spenetctl t1l config show, then spenetctl t1l config set) or restart the "
                         "device (spenetctl reboot --yes); if it comes back, check the board's power "
                         "supply",
}


def status_report(device, reader: DeviceReader) -> tuple[dict[str, Any], list[str]]:
    """The read-only overview behind `spenetctl status`."""

    collector = StatusCollector()
    firmware = device.firmware
    result: dict[str, Any] = {}
    errors: dict[str, int] = {}

    health = collector.collect("system health", reader.system_health)
    if health is not None:
        result["health"] = health
        for name, state in health["modules"].items():
            if state["state"] in HEALTH_ADVICE:
                collector.warnings.append(f"{name} {state['level']}: {HEALTH_ADVICE[state['state']]}")

    clock = collector.collect("system clock", reader.system_clock)
    if clock is not None:
        result["clock"] = clock
        if not clock["ok"]:
            collector.warnings.append(f"clock degraded: {clock['result']}")

    system = collector.collect("system stats", lambda: reader.stats("system stats"))
    if system is not None:
        fault = None
        if stat_flag(system, "system.fault.present"):
            fault = {"count": stat_int(system, "system.fault.count"),
                     "kind": system.get("system.fault.kind"),
                     "mcause": stat_int(system, "system.fault.mcause"),
                     "mepc": stat_int(system, "system.fault.mepc"),
                     "code": stat_int(system, "system.fault.code")}
            collector.warnings.append("a crash record is retained (spenetctl fault clear)")
        result["system"] = {
            "reset_cause": system.get("system.reset.cause"),
            "resets": stat_int(system, "system.reset.total"),
            "watchdog_resets": stat_int(system, "system.reset.watchdog"),
            "watchdog_armed": stat_flag(system, "system.watchdog.armed"),
            "fault": fault,
        }
        if stat_flag(system, "system.watchdog.init-failed"):
            collector.warnings.append(f"watchdog failed to start: {system.get('system.watchdog.fault')}")
        errors.update({key: stat_int(system, key) for key in ERROR_KEYS if stat_int(system, key)})

    usb = collector.collect("usb status", lambda: reader.stats("usb status"))
    if usb is not None:
        result["usb"] = {
            "initialized": stat_flag(usb, "usb.initialized"),
            "session_active": stat_flag(usb, "usb.session.active"),
            "bus_resets": stat_int(usb, "usb.bus-resets"),
            "suspends": stat_int(usb, "usb.suspends"),
        }

    family = "switch" if firmware.switch else "bridge"
    ports = collector.collect(f"{family} status", lambda: reader.stats(f"{family} status"))
    if ports is not None:
        section = switch_report(ports) if firmware.switch else {"ports": switch_ports(ports, "bridge")}
        result[family] = section
        for port in section["ports"]:
            if port["errors"]:
                errors[f"{family}.port{port['port']}.errors"] = port["errors"]

    if firmware.has("t1s"):
        result["t1s"] = t1s_report(reader, collector)

    for link in firmware.links:
        if link.type != "t1s":
            report = link_report(reader, collector, link)
            if report is not None:
                result.setdefault("links", []).append(report)

    config = collector.collect("config status", lambda: reader.stats("config status"))
    if config is not None:
        result["config"] = config_status(config)
        state = config.get("config.state")
        if state in ("schema-mismatch", "composition-mismatch", "rejected", "read-error"):
            collector.warnings.append(config.get("config.reason") or f"settings: {state}")

    result["errors"] = errors
    return result, collector.warnings
