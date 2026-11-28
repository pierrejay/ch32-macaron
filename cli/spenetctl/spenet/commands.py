"""Commands that change the device.

Each is sent once and never retried: after a timeout its outcome is unknown, and repeating a
Flash write or a relay pulse on a guess is worse than saying so.
"""

from __future__ import annotations

import re
from typing import Any

from .model import read_config_mac
from .protocol import ConsoleSession, FirmwareCommandError, ProtocolError, error_reason


class VerificationError(Exception):
    """A change was acknowledged but its read-back does not match."""


SWITCH_MODES = ("isolated", "transparent", "monitor", "monitor-passive")
T1L_ROLES = ("auto", "preferred-master", "preferred-slave", "forced-master", "forced-slave")
# 1.0-only: the 2.4 Vpp ability is not advertised, so the other end cannot raise the level.
T1L_LEVELS = ("1.0", "2.4", "1.0-only")
# CLI option name and console key of each `t1s plca set` value.
PLCA_KEYS = (("node_id", "id"), ("node_count", "nodes"), ("to_timer", "totmr"),
             ("burst_count", "bcount"), ("burst_timer", "btimer"))

_REASON = re.compile(r"^[a-z][a-z-]*$")


def _expect(session: ConsoleSession, command: str, timeout: float, reply: str,
            prefix: str | None = None) -> str:
    """Send `command` and return its reply after `prefix` (by default the command itself).

    That tail must match the regular expression `reply`: anything else is a reply this tool does
    not understand, and guessing the outcome of a change from it is what must not happen.
    """

    prefix = (prefix or command) + " "
    # Wait for any reply of this command family, so a reply to other arguments is caught below.
    line = session.single(command, " ".join(prefix.split()[:2]) + " ", timeout)
    reason = error_reason(command, line)
    if reason is not None:
        if not _REASON.fullmatch(reason):
            raise ProtocolError(f"malformed error response to {command!r}: {line}")
        raise FirmwareCommandError(command, reason, line)
    tail = line[len(prefix):]
    if not line.startswith(prefix) or not re.fullmatch(reply, tail):
        raise ProtocolError(f"unexpected response to {command!r}: {line}")
    return tail


def clear_fault(session: ConsoleSession, timeout: float) -> None:
    """Forget the retained crash record. The MCU is not reset."""

    _expect(session, "system fault-clear", timeout, "ok")


def request_reboot(session: ConsoleSession, timeout: float) -> None:
    """The firmware restarts once this acknowledgement has been sent."""

    _expect(session, "system reboot", timeout, "queued")


def reset_counters(session: ConsoleSession, timeout: float) -> None:
    """Clear the diagnostic counters; settings and the MCU are untouched."""

    _expect(session, "reset", timeout, "ok")


def config_save(session: ConsoleSession, timeout: float) -> str:
    """Save now instead of waiting for the automatic save. Returns `ok` or `unchanged`."""

    return _expect(session, "config save", timeout, "ok|unchanged")


def config_erase(session: ConsoleSession, timeout: float) -> None:
    """Erase the saved settings; the running ones stay until the next start."""

    _expect(session, "config erase", timeout, "ok")


def set_switch_mode(session: ConsoleSession, mode: str, timeout: float) -> str:
    """Apply a named mode and return the mode the firmware reports after it."""

    return _expect(session, f"switch mode {mode}", timeout, "|".join(SWITCH_MODES + ("custom",)),
                   "switch mode")


def set_switch_edge(session: ConsoleSession, verb: str, port_a: int, port_b: int, on: bool,
                    timeout: float) -> None:
    """`switch isolate|forward|mirror <a> <b> <0|1>`; the reply repeats the request."""

    _expect(session, f"switch {verb} {port_a} {port_b} {int(on)}", timeout, "ok")


def set_plca(session: ConsoleSession, enabled: bool, values: dict[str, int | None],
             timeout: float) -> None:
    """Apply one complete PLCA configuration.

    The firmware builds it from scratch: a value not sent takes its default, not its previous
    value.
    """

    words = [f"en={int(enabled)}"] + [f"{key}={values[name]}" for name, key in PLCA_KEYS
                                       if values.get(name) is not None]
    _expect(session, "t1s plca set " + " ".join(words), timeout, "applied id=[0-9]+",
            "t1s plca set")


def set_t1l_config(session: ConsoleSession, autoneg: bool, role: str, level: str,
                   timeout: float) -> None:
    _expect(session, f"t1l config set an={int(autoneg)} role={role} level={level}", timeout,
            "ok", "t1l config set")


def set_termination(session: ConsoleSession, on: bool, timeout: float) -> int:
    """Pulse the bistable relay; returns the pulse length in milliseconds."""

    tail = _expect(session, f"term {'on' if on else 'off'}", timeout, "pulsing [0-9]+")
    return int(tail.split()[1])


_MAC_TEXT = re.compile(r"^[0-9A-Fa-f]{2}([:-])(?:[0-9A-Fa-f]{2}\1){4}[0-9A-Fa-f]{2}$")


def parse_mac(text: str) -> list[int]:
    """Accept `XX:XX:XX:XX:XX:XX` or `XX-XX-XX-XX-XX-XX`."""

    if not isinstance(text, str) or not _MAC_TEXT.match(text):
        raise ValueError(f"{text!r} is not a MAC address of the form XX:XX:XX:XX:XX:XX")
    return [int(part, 16) for part in re.split(r"[:-]", text)]


def format_mac(octets: list[int]) -> str:
    return ":".join(f"{value:02X}" for value in octets)


def check_mac(octets: list[int], allow_global: bool = False) -> str | None:
    """Why an address cannot be the device address, or None. The firmware checks the same."""

    if all(value == 0x00 for value in octets):
        return "the all-zero address is not a valid source address"
    if all(value == 0xFF for value in octets):
        return "the broadcast address is not a valid source address"
    if octets[0] & 0x01:
        return "the group bit is set: a multicast address cannot be a source address"
    if not allow_global and not (octets[0] & 0x02):
        return ("this address is globally administered; use a locally administered one "
                "(second bit of the first octet) or pass --allow-global if you own the OUI")
    return None


def set_device_mac(session: ConsoleSession, address: str, allow_global: bool,
                   timeout: float) -> dict[str, Any]:
    """Store an address for the next start. Returns the `config mac` block."""

    command = f"config mac set {address}" + (" global" if allow_global else "")
    return read_config_mac(session, timeout, command)


def clear_device_mac(session: ConsoleSession, timeout: float) -> dict[str, Any]:
    """Drop the stored address: the factory one applies at the next start."""

    return read_config_mac(session, timeout, "config mac clear")


def verify_mac_set(block: dict[str, Any], wanted: str, allow_global: bool) -> None:
    """Check that the device stored exactly what was asked, not merely that it answered."""

    override = block["override"]
    scope = "global" if allow_global else "local"
    if (override["configured"], override["address"], override["scope"]) != (True, wanted, scope):
        raise VerificationError(
            f"config mac set {wanted}: the device stored {override['address'] or 'nothing'}"
            f" ({override['scope'] or 'no'} scope)"
        )
    next_boot = block["next_boot"]
    if (next_boot["address"], next_boot["source"]) != (wanted, "settings"):
        raise VerificationError(
            f"config mac set {wanted}: the next start would use {next_boot['address']} "
            f"from {next_boot['source']}"
        )


def verify_mac_clear(block: dict[str, Any]) -> None:
    if block["override"]["configured"] or block["next_boot"]["source"] == "settings":
        raise VerificationError(
            f"config mac clear: the device still stores {block['override']['address']}"
        )
