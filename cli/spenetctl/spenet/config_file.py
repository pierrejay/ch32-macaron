"""The portable JSON configuration file.

It holds user settings only, never the stored image. An invalid value refuses the whole file
before the device is touched; a block this device cannot take is skipped and reported.
"""

from __future__ import annotations

import json
from typing import Any

from .commands import T1L_LEVELS, T1L_ROLES, check_mac, format_mac, parse_mac
from .protocol import CommandValidationError


FORMAT = "spenetctl-config"
VERSION = 2
# Without autonegotiation the role must be fixed.
FORCED_ROLES = ("forced-master", "forced-slave")


def device_ports(firmware) -> dict[int, str]:
    """Switch port number to its name in the file. Empty on a bridge, which has no switch."""

    if not firmware.switch:
        return {}
    return {0: "usb", **{link.port: f"{link.type}[0]" for link in firmware.links}}


def has_exportable_settings(config: dict[str, Any]) -> bool:
    return bool(config.get("ports") or "plca" in config or "t1l" in config or
                config.get("termination") in ("on", "off") or "mac" in config)


def export_document(firmware, config: dict[str, Any]) -> dict[str, Any]:
    """Build the file from `semantic_config()`, plus a `mac` entry when an override is stored."""

    names = device_ports(firmware)
    ports = []
    for source in config.get("ports", []):
        port_id = source["port"]
        # A mask the device did not report forwards to nothing rather than inventing a topology.
        egress, mirror = source.get("egress_mask") or 0, source.get("mirror_mask") or 0
        ports.append({
            "name": names[port_id],
            "forwards_to": [names[t] for t in sorted(names) if t != port_id and egress & (1 << t)],
            "mirrors_to": [names[t] for t in sorted(names) if t != port_id and mirror & (1 << t)],
        })

    settings: dict[str, Any] = {}
    if ports:
        settings["switch"] = {"ports": ports}
    if "plca" in config:
        plca = config["plca"]
        # Off keeps its values: the firmware applies them again when PLCA is turned back on.
        settings.setdefault("t1s", {})["plca"] = dict(plca)
    # A relay never commanded has no known position; leaving it out keeps it as it is on import.
    if config.get("termination") in ("on", "off"):
        settings.setdefault("t1s", {})["termination"] = config["termination"]
    if "t1l" in config:
        settings["t1l"] = dict(config["t1l"])
    if "mac" in config:
        settings["mac"] = dict(config["mac"])

    document = {"format": FORMAT, "version": VERSION, "settings": settings}
    validate_document(document)
    _normalize(document)
    return document


def load_document(path: str, *, strict: bool = False, report: list | None = None) -> dict[str, Any]:
    try:
        with open(path, "r", encoding="utf-8") as handle:
            document = json.load(handle)
    except OSError as exc:
        raise CommandValidationError(f"cannot read {path!r}: {exc.strerror or exc}") from exc
    except UnicodeDecodeError as exc:
        raise CommandValidationError(f"{path!r} is not valid UTF-8 text: {exc.reason}") from exc
    except json.JSONDecodeError as exc:
        raise CommandValidationError(
            f"invalid JSON in {path!r} at line {exc.lineno}, column {exc.colno}: {exc.msg}"
        ) from exc
    validate_document(document, strict=strict, report=report)
    _normalize(document)
    return document


def write_document(path: str, document: dict[str, Any], force: bool) -> None:
    try:
        with open(path, "w" if force else "x", encoding="utf-8", newline="\n") as handle:
            json.dump(document, handle, indent=2, sort_keys=True)
            handle.write("\n")
    except FileExistsError as exc:
        raise CommandValidationError(f"{path!r} already exists; pass --force to replace it") from exc
    except OSError as exc:
        raise CommandValidationError(f"cannot write {path!r}: {exc.strerror or exc}") from exc


def _object(value: Any, where: str, allowed: set[str]) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise CommandValidationError(f"{where} must be an object")
    unknown = sorted(set(value) - allowed)
    if unknown:
        raise CommandValidationError(f"{where} contains unknown field {unknown[0]!r}")
    return value


def _integer(value: Any, where: str, minimum: int, maximum: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or not minimum <= value <= maximum:
        raise CommandValidationError(f"{where} must be an integer in {minimum}..{maximum}")
    return value


class Compatibility:
    """What an import ignores, skips or leaves to a default; refused outright with --strict."""

    def __init__(self, strict: bool, report: list | None):
        self.strict = strict
        self.report = report if report is not None else []

    def note(self, path: str, result: str, reason: str) -> None:
        if self.strict and result in ("ignored", "skipped"):
            raise CommandValidationError(f"{path}: {reason}")
        self.report.append({"path": path, "result": result, "reason": reason})

    def object(self, value: Any, where: str, allowed: set[str]) -> dict[str, Any]:
        if not isinstance(value, dict):
            raise CommandValidationError(f"{where} must be an object")
        for key in sorted(set(value) - allowed):
            self.note(f"{where}.{key}", "ignored", f"unknown field {key!r}")
            del value[key]
        return value


def validate_document(document: Any, *, strict: bool = True, report: list | None = None) -> None:
    compatibility = Compatibility(strict, report)
    root = compatibility.object(document, "configuration", {"format", "version", "settings"})
    if root.get("format") != FORMAT:
        raise CommandValidationError(f"configuration format must be {FORMAT!r}")
    version = _integer(root.get("version"), "configuration.version", 1, 2**32 - 1)
    if version > VERSION:
        compatibility.note("configuration.version", "ignored",
                           f"newer configuration version {version}; known fields accepted")
    settings = compatibility.object(root.get("settings"), "settings", {"switch", "t1s", "t1l", "mac"})
    if "switch" in settings:
        switch = settings["switch"]
        if isinstance(switch, dict) and "mac_move_threshold_per_second" in switch:
            compatibility.note("settings.switch.mac_move_threshold_per_second", "ignored",
                               "this firmware has no MAC-move monitor")
            del switch["mac_move_threshold_per_second"]
        switch = compatibility.object(switch, "settings.switch", {"ports"})
        if isinstance(switch.get("ports"), list):
            for index, raw in enumerate(switch["ports"]):
                port = compatibility.object(raw, f"settings.switch.ports[{index}]",
                                            {"name", "forwards_to", "mirrors_to"})
                if "mirrors_to" not in port:
                    compatibility.note(f"settings.switch.ports[{index}].mirrors_to", "default",
                                       "no mirroring")
        _validate_switch(switch)
    if "t1s" in settings:
        t1s = compatibility.object(settings["t1s"], "settings.t1s", {"plca", "termination"})
        if "plca" in t1s:
            compatibility.object(t1s["plca"], "settings.t1s.plca", {
                "enabled", "node_id", "node_count", "to_timer", "burst_count", "burst_timer"})
        _validate_t1s(t1s)
        if "plca" in t1s:
            plca = t1s["plca"]
            missing = plca.get("node_id") is None \
                or (plca.get("node_id") == 0 and plca.get("node_count") is None)
            if "enabled" not in plca or (plca["enabled"] and missing):
                compatibility.note("settings.t1s.plca", "skipped",
                                   "incomplete block: enabled and node_id required when on, "
                                   "node_count too for the coordinator")
                del t1s["plca"]
            elif plca["enabled"]:
                for key in ("to_timer", "burst_count", "burst_timer"):
                    if plca.get(key) is None:
                        compatibility.note(f"settings.t1s.plca.{key}", "default",
                                           "the firmware default applies")
        if not t1s:
            del settings["t1s"]
    if "t1l" in settings:
        t1l = compatibility.object(settings["t1l"], "settings.t1l", {"autoneg", "role", "level_vpp"})
        _validate_t1l(t1l)
        if set(t1l) != {"autoneg", "role", "level_vpp"}:
            compatibility.note("settings.t1l", "skipped",
                               "incomplete block: autoneg, role and level_vpp required")
            del settings["t1l"]
    if "mac" in settings:
        mac = compatibility.object(settings["mac"], "settings.mac",
                                   {"factory_address", "address", "allow_global"})
        allow_global = mac.get("allow_global", False)
        if not isinstance(allow_global, bool):
            raise CommandValidationError("settings.mac.allow_global must be boolean")
        for key in ("factory_address", "address"):
            if key not in mac:
                continue
            try:
                octets = parse_mac(mac[key])
            except ValueError as exc:
                raise CommandValidationError(f"settings.mac.{key} must be a MAC address") from exc
            refusal = check_mac(octets, True if key == "factory_address" else allow_global)
            if refusal:
                raise CommandValidationError(f"settings.mac.{key}: {refusal}")
            mac[key] = format_mac(octets)
        if not all(key in mac for key in ("factory_address", "address")):
            compatibility.note("settings.mac", "skipped",
                               "incomplete block: factory_address and address required")
            del settings["mac"]
        else:
            if "allow_global" not in mac:
                compatibility.note("settings.mac.allow_global", "default", "local addresses only")
            mac["allow_global"] = allow_global


def _normalize(document: dict[str, Any]) -> None:
    """Give equal settings one form, so that comparing them is meaningful."""

    t1s = document["settings"].get("t1s")
    plca = None if t1s is None else t1s.get("plca")
    if plca is not None:
        # A null value means the firmware's default, written out so that a file without it
        # matches what the device reads back. With PLCA on, a missing value means the default
        # too (the firmware builds an enabled configuration from scratch); with PLCA off it
        # keeps the device's value. A follower ignores the node count.
        for key, default in (("node_count", 8), ("to_timer", 32), ("burst_count", 0),
                             ("burst_timer", 128)):
            if plca.get(key) is None and (plca["enabled"] or key in plca):
                plca[key] = default

    switch = document["settings"].get("switch")
    if switch is None:
        return

    def order(name: str):
        return name != "usb", name

    switch["ports"].sort(key=lambda port: order(port["name"]))
    for port in switch["ports"]:
        port["forwards_to"].sort(key=order)
        port["mirrors_to"].sort(key=order)


def _validate_switch(switch: dict[str, Any]) -> None:
    ports = switch.get("ports")
    if not isinstance(ports, list) or not ports:
        raise CommandValidationError("settings.switch.ports must be a non-empty array")
    names: set[str] = set()
    for index, raw in enumerate(ports):
        where = f"settings.switch.ports[{index}]"
        port = _object(raw, where, {"name", "forwards_to", "mirrors_to"})
        name = port.get("name")
        if not isinstance(name, str) or not name:
            raise CommandValidationError(f"{where}.name must be a non-empty string")
        if name in names:
            raise CommandValidationError(f"duplicate switch port {name!r}")
        names.add(name)
        port.setdefault("mirrors_to", [])
        for key in ("forwards_to", "mirrors_to"):
            targets = port.get(key)
            if not isinstance(targets, list) or any(not isinstance(item, str) for item in targets):
                raise CommandValidationError(f"{where}.{key} must be an array of strings")
            if len(set(targets)) != len(targets) or name in targets:
                raise CommandValidationError(f"{where}.{key} contains a duplicate or itself")
    for index, port in enumerate(ports):
        for target in port["forwards_to"] + port["mirrors_to"]:
            if target not in names:
                raise CommandValidationError(
                    f"settings.switch.ports[{index}] names unknown target {target!r}"
                )


def _validate_t1s(t1s: dict[str, Any]) -> None:
    """The firmware's own PLCA rules, checked before anything is sent."""

    if "termination" in t1s and t1s["termination"] not in ("on", "off"):
        raise CommandValidationError("settings.t1s.termination must be 'on' or 'off'")
    if "plca" not in t1s:
        return
    plca = t1s["plca"]
    if "enabled" in plca and not isinstance(plca["enabled"], bool):
        raise CommandValidationError("settings.t1s.plca.enabled must be boolean")
    for key, (minimum, maximum) in (("node_id", (0, 254)), ("node_count", (1, 255)),
                                    ("to_timer", (1, 255)), ("burst_count", (0, 255)),
                                    ("burst_timer", (0, 255))):
        if plca.get(key) is not None:
            _integer(plca[key], f"settings.t1s.plca.{key}", minimum, maximum)
    # The firmware checks the values whether PLCA is on or off.
    refusal = plca_refusal(plca.get("node_id"), plca.get("node_count"), plca.get("burst_count"),
                           plca.get("burst_timer"))
    if refusal:
        raise CommandValidationError(f"settings.t1s.plca: {refusal}")


def plca_differs(wanted: dict[str, Any], live: dict[str, Any] | None) -> bool:
    """Whether a file's PLCA block asks for something the device does not have; values the
    block leaves out keep the device's."""

    return any((live or {}).get(key) != value for key, value in wanted.items())


def plca_refusal(node_id: int | None, node_count: int | None, burst_count: int | None,
                 burst_timer: int | None) -> str | None:
    """Why the firmware would refuse these PLCA values, or None. Missing values take defaults.
    The node count is the coordinator's alone: a follower's ID is not checked against it."""

    if burst_count and burst_timer is not None and burst_timer < 128:
        return "the burst timer must be at least 128 when the burst count is not zero"
    return None


def _validate_t1l(t1l: dict[str, Any]) -> None:
    if "autoneg" in t1l and not isinstance(t1l["autoneg"], bool):
        raise CommandValidationError("settings.t1l.autoneg must be boolean")
    if "role" in t1l and t1l["role"] not in T1L_ROLES:
        raise CommandValidationError("settings.t1l.role must be one of " + ", ".join(T1L_ROLES))
    if "level_vpp" in t1l and t1l["level_vpp"] not in T1L_LEVELS:
        raise CommandValidationError("settings.t1l.level_vpp must be '1.0', '2.4' or '1.0-only'")
    if t1l.get("autoneg") is False and "role" in t1l and t1l["role"] not in FORCED_ROLES:
        raise CommandValidationError(
            "settings.t1l with autoneg disabled requires a forced master or slave role"
        )


def validate_for_device(document: dict[str, Any], device, *, strict: bool = False,
                        report: list | None = None, relay: bool = True) -> dict[str, int]:
    """Skip the blocks this device cannot take. Returns switch port numbers by name."""

    compatibility = Compatibility(strict, report)
    firmware = device.firmware
    settings = document["settings"]
    available = {name: port for port, name in device_ports(firmware).items()}

    def skip(container, key, path, reason):
        compatibility.note(path, "skipped", reason)
        del container[key]

    if "switch" in settings:
        requested = {port["name"] for port in settings["switch"]["ports"]}
        if not firmware.switch:
            skip(settings, "switch", "settings.switch", "this device has no switch")
        elif requested != set(available):
            skip(settings, "switch", "settings.switch",
                 "the switch ports differ from this device's; forwarding cannot be restored safely")
    t1s = settings.get("t1s", {})
    for key in list(t1s):
        if not firmware.has("t1s"):
            skip(t1s, key, f"settings.t1s.{key}", "this device has no T1S link")
        elif key == "termination" and not relay:
            skip(t1s, key, "settings.t1s.termination", "this board has no T1S termination relay")
    if "t1s" in settings and not t1s:
        del settings["t1s"]
    if "t1l" in settings and not firmware.has("t1l"):
        skip(settings, "t1l", "settings.t1l", "this device has no T1L link")
    if "mac" in settings and settings["mac"]["factory_address"] != device.factory_mac:
        skip(settings, "mac", "settings.mac",
             "the address belongs to another device (factory address differs)")
    return available


def import_plan(document: dict[str, Any], current: dict[str, Any]) -> list[str]:
    settings = document["settings"]
    plan: list[str] = []
    switch = settings.get("switch")
    if switch:
        live = {port["name"]: port for port in current.get("switch", {}).get("ports", [])}
        for key, text in (("forwards_to", "forwarding"), ("mirrors_to", "mirroring")):
            if any(port[key] != live.get(port["name"], {}).get(key) for port in switch["ports"]):
                plan.append(f"update switch {text}")
    t1s, live_t1s = settings.get("t1s", {}), current.get("t1s", {})
    if "plca" in t1s and plca_differs(t1s["plca"], live_t1s.get("plca")):
        # A partial block is merged with the device's values: check the result before any
        # block is written, so that the firmware does not refuse it halfway through.
        merged = {**(live_t1s.get("plca") or {}), **t1s["plca"]}
        refusal = plca_refusal(merged.get("node_id"), merged.get("node_count"),
                               merged.get("burst_count"), merged.get("burst_timer"))
        if refusal:
            raise CommandValidationError(f"settings.t1s.plca with the device's values: {refusal}")
        plan.append("restore PLCA configuration")
    if "termination" in t1s and t1s["termination"] != live_t1s.get("termination"):
        plan.append(f"set T1S termination {t1s['termination']}")
    if "t1l" in settings and settings["t1l"] != current.get("t1l"):
        plan.append("restore T1L configuration")
    if "mac" in settings and settings["mac"] != current.get("mac"):
        plan.append("store the MAC address for the next start")
    plan.append("save and verify the resulting configuration" if plan else
                "verify the already matching configuration")
    return plan
