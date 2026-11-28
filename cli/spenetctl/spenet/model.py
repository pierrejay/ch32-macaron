"""Device discovery, identity, and the firmware composition each device reports."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import os
import re
import sys
from typing import Any

from .protocol import ConsoleSession, FirmwareCommandError, ProtocolError, error_reason
from .transport import (
    PortBusyError,
    TransportError,
    candidate_ports,
    default_serial_transport,
    windows_candidate_ports,
)


class DiscoveryError(Exception):
    """No unambiguous Macaron device can satisfy a selection."""


class UnsupportedError(Exception):
    """The connected composition has no such link or command family."""


@dataclass(frozen=True)
class Link:
    type: str  # "t1l", "t1s" or "ethernet"
    port: int  # firmware port number, also its switch port
    name: str  # firmware port name


T1L = Link("t1l", 1, "rmii-t1l")
ETHERNET = Link("ethernet", 1, "internal-10")
T1S = Link("t1s", 2, "t1s")

# The compositions `system version` names: whether the device switches between its ports or
# bridges USB to its single link, and its links.
COMPOSITIONS: dict[str, tuple[bool, tuple[Link, ...]]] = {
    "switch_t1l_t1s": (True, (T1L, T1S)),
    "switch_internal_t1s": (True, (ETHERNET, T1S)),
    "bridge_rmii_t1l": (False, (T1L,)),
    "bridge_internal": (False, (ETHERNET,)),
    "bridge_spi_t1s": (False, (T1S,)),
}

VERSION = re.compile(
    r"^system version ([0-9]{4}-[0-9]{2}-[0-9]{2}) ([0-9]{2}:[0-9]{2}:[0-9]{2}) "
    r"([0-9a-f]{40}) dirty=([01]) firmware=([a-z0-9_]+)((?: [a-z][a-z0-9-]*=[^ ]+)*)$"
)
# The console version this spenetctl reads. A newer firmware console says so instead of failing
# on a reply it cannot parse; other later fields of the version line are ignored.
CONSOLE_API = 1


@dataclass(frozen=True)
class Firmware:
    name: str
    revision: str
    dirty: bool
    # Date and time of the source commit, not of the build.
    date: str
    time: str
    switch: bool
    links: tuple[Link, ...]

    def link(self, link_type: str) -> Link | None:
        return next((link for link in self.links if link.type == link_type), None)

    def has(self, family: str) -> bool:
        """Whether the console has this command family."""

        families = {"system", "usb", "config", "switch" if self.switch else "bridge"}
        for link in self.links:
            families |= {"t1s": {"t1s", "term"}, "t1l": {"t1l", "mac"}, "ethernet": {"mac"}}[link.type]
        return family in families

    def require(self, family: str) -> None:
        if not self.has(family):
            raise UnsupportedError(f"{self.name} has no {family} commands")

    def require_link(self, link_type: str) -> Link:
        link = self.link(link_type)
        if link is None:
            raise UnsupportedError(f"{self.name} has no {link_type.upper()} link")
        return link


def parse_version(line: str) -> Firmware:
    match = VERSION.match(line)
    if not match:
        raise ProtocolError(f"not a Macaron version line: {line}")
    date, time, revision, dirty, name, extra = match.groups()
    api = dict(field.split("=", 1) for field in extra.split()).get("api", "0")
    if not api.isdigit():
        raise ProtocolError(f"not a Macaron version line: {line}")
    if int(api) > CONSOLE_API:
        raise ProtocolError(f"the firmware console is newer (api {api}) than this spenetctl "
                            f"(api {CONSOLE_API}): update spenetctl")
    if name not in COMPOSITIONS:
        raise ProtocolError(f"unknown firmware composition {name!r}")
    switch, links = COMPOSITIONS[name]
    return Firmware(name, revision, dirty == "1", date, time, switch, links)


_CONFIG_MAC = re.compile(r"^config mac ([a-z-]+) (.+)$")


def parse_config_mac(lines: list[str]) -> dict[str, Any]:
    """Parse the `config mac` block (without its end line).

    `factory` identifies the chip, `effective_now` is the running address, `next_boot` what the
    stored override will give after a restart. A change only ever affects the last one.
    """

    fields: dict[str, str] = {}
    for line in lines:
        match = _CONFIG_MAC.match(line)
        if not match:
            raise ProtocolError(f"malformed config mac line: {line}")
        fields[match.group(1)] = match.group(2)
    for required in ("factory", "effective", "source", "override", "next-boot"):
        if required not in fields:
            raise ProtocolError(f"config mac response is missing {required!r}")

    override = {"configured": False, "address": None, "scope": None}
    if fields["override"] != "none":
        match = re.fullmatch(r"address=([^ ]+) scope=(local|global)", fields["override"])
        if not match:
            raise ProtocolError(f"malformed config mac override: {fields['override']}")
        override = {"configured": True, "address": match.group(1).upper(), "scope": match.group(2)}
    match = re.fullmatch(r"address=([^ ]+) source=([^ ]+)", fields["next-boot"])
    if not match:
        raise ProtocolError(f"malformed config mac next-boot: {fields['next-boot']}")
    return {
        "factory": fields["factory"].upper(),
        "effective_now": fields["effective"].upper(),
        "source": fields["source"],
        "override": override,
        "next_boot": {"address": match.group(1).upper(), "source": match.group(2)},
    }


def read_config_mac(session: ConsoleSession, timeout: float, command: str = "config mac") -> dict[str, Any]:
    """Run `config mac` (or a `config mac set|clear`), all answered by the same block."""

    lines = session.table(command, timeout, identity="config mac")
    reason = error_reason(command, lines[-1])
    if reason:
        raise FirmwareCommandError(command, reason, lines[-1])
    return parse_config_mac(lines[:-1])


@dataclass(frozen=True)
class DeviceInfo:
    port: str
    firmware: Firmware
    factory_mac: str
    mac: str
    mac_source: str
    usb_serial: str | None = None
    # Linux only: the host network interfaces carrying the device address.
    host_interfaces: tuple[str, ...] = field(default_factory=tuple)

    @property
    def id(self) -> str:
        """The factory address, which a MAC override never changes."""

        return self.factory_mac.replace(":", "")

    @property
    def identities(self) -> tuple[str, ...]:
        found = []
        for value in (self.factory_mac, self.mac):
            normalized = value.lower().replace(":", "")
            if normalized not in found:
                found.append(normalized)
        return tuple(found)


class DeviceConnection:
    def __init__(self, info: DeviceInfo, session: ConsoleSession):
        self.info = info
        self.session = session

    def close(self) -> None:
        self.session.close()

    def __enter__(self) -> "DeviceConnection":
        return self

    def __exit__(self, _type, _value, _traceback) -> None:
        self.close()


# Auto-discovery probes every candidate in parallel with this short window, so a silent serial
# port does not slow the scan. A port named with --port gets the full --timeout.
_PROBE_TIMEOUT_SECONDS = 0.35


def normalize_identity(value: str) -> str:
    normalized = "".join(character for character in value.lower() if character not in ":-")
    if not normalized or any(character not in "0123456789abcdef" for character in normalized):
        raise DiscoveryError(f"invalid device identity {value!r}")
    return normalized


def identity_matches(device: DeviceInfo, value: str) -> bool:
    """Match the exact USB serial, or the end of the factory or running MAC address."""

    wanted = value.strip()
    if not wanted:
        raise DiscoveryError("device identity cannot be empty")
    if device.usb_serial and device.usb_serial.casefold() == wanted.casefold():
        return True
    try:
        normalized = normalize_identity(wanted)
    except DiscoveryError:
        return False
    return any(candidate.endswith(normalized) for candidate in device.identities)


def host_interfaces_for_mac(mac: str, root: str = "/sys/class/net") -> tuple[str, ...]:
    """Linux network interfaces carrying `mac`; empty elsewhere."""

    wanted = mac.casefold()
    try:
        names = sorted(os.listdir(root))
    except OSError:
        return ()
    matches = []
    for name in names:
        try:
            with open(os.path.join(root, name, "address"), "r", encoding="ascii") as handle:
                address = handle.read().strip().casefold()
        except OSError:
            continue
        if address == wanted:
            matches.append(name)
    return tuple(matches)


def usb_serial_hint(path: str) -> str | None:
    """The USB serial number of a Linux serial port, read from sysfs; None elsewhere."""

    node = f"/sys/class/tty/{os.path.basename(path)}/device/../serial"
    try:
        with open(node, "r", encoding="ascii", errors="replace") as handle:
            return handle.read().strip() or None
    except OSError:
        return None


class Discovery:
    """Open, identify and unambiguously select Macaron consoles."""

    def __init__(self, timeout: float = 2.0, transport_type=None):
        self.timeout = timeout
        self.transport_type = transport_type or default_serial_transport(sys.platform)

    def paths(self) -> list[str]:
        if sys.platform == "darwin":
            raise DiscoveryError(
                "automatic discovery is unavailable on macOS; give the serial port with --port "
                "or SPENETCTL_PORT, e.g. 'spenetctl --port /dev/cu.usbmodem... info'"
            )
        if sys.platform == "win32":
            return windows_candidate_ports()
        return candidate_ports()

    def connect(self, path: str, *, timeout: float | None = None) -> DeviceConnection:
        timeout = self.timeout if timeout is None else timeout
        transport = self.transport_type(path)
        try:
            transport.open()
            session = ConsoleSession(transport)
            session.drain()
            firmware = parse_version(session.single("system version", "system version ", timeout))
            identity = read_config_mac(session, timeout)
            info = DeviceInfo(
                path,
                firmware,
                identity["factory"],
                identity["effective_now"],
                identity["source"],
                usb_serial_hint(path),
                host_interfaces_for_mac(identity["effective_now"]),
            )
            return DeviceConnection(info, session)
        except Exception:
            transport.close()
            raise

    def list(self, paths: list[str] | None = None) -> tuple[list[DeviceInfo], dict[str, str]]:
        connections, failures, _busy = self._scan(paths)
        for connection in connections:
            connection.close()
        return [connection.info for connection in connections], failures

    def _scan(
        self, paths: list[str] | None = None
    ) -> tuple[list[DeviceConnection], dict[str, str], set[str]]:
        """Probe every candidate concurrently; keep the sessions open for selection."""

        candidates = list(paths if paths is not None else self.paths())
        connections: list[DeviceConnection] = []
        failures: dict[str, str] = {}
        busy: set[str] = set()
        if not candidates:
            return connections, failures, busy
        probe_timeout = min(self.timeout, _PROBE_TIMEOUT_SECONDS)
        with ThreadPoolExecutor(max_workers=min(len(candidates), 8)) as executor:
            futures = [executor.submit(self.connect, path, timeout=probe_timeout)
                       for path in candidates]
            # Candidate order, for a stable listing.
            for path, future in zip(candidates, futures):
                try:
                    connections.append(future.result())
                except (TransportError, ProtocolError, FirmwareCommandError) as exc:
                    failures[path] = str(exc)
                    if isinstance(exc, PortBusyError):
                        busy.add(path)
        return connections, failures, busy

    def _select_by_usb_serial(self, wanted: str) -> str | None:
        """Find the port whose whole USB serial is `wanted`, without opening every console.

        The USB serial is the factory address in hexadecimal. Only the whole serial is taken
        here: an end of it can also be the end of another device's running address, which only
        opening every console shows.
        """

        matches = [path for path in self.paths()
                   if (hint := usb_serial_hint(path)) is not None
                   and hint.casefold() == wanted.strip().casefold()]
        return matches[0] if len(matches) == 1 else None

    def select(
        self,
        *,
        explicit_port: str | None,
        identity: str | None,
        env_port: str | None,
        require_complete_scan: bool = False,
    ) -> DeviceConnection:
        # An explicit but empty selector (`--device "$ID"` with an unset variable) must never fall
        # through to auto-discovery and act on whichever device is plugged in.
        if explicit_port is not None:
            if not explicit_port.strip():
                raise DiscoveryError("port cannot be empty")
            return self.connect(explicit_port)
        if identity is not None:
            if not identity.strip():
                raise DiscoveryError("device identity cannot be empty")
            hinted_path = self._select_by_usb_serial(identity)
            if hinted_path is not None:
                return self.connect(hinted_path)
            connections, _failures, busy = self._scan()
            if busy:
                self._close(connections)
                raise DiscoveryError(
                    f"cannot safely select by identity while another console is busy "
                    f"({', '.join(sorted(busy))}); use --port"
                )
            matches = [c for c in connections if identity_matches(c.info, identity)]
            if len(matches) != 1:
                self._close(connections)
                if not matches:
                    raise DiscoveryError(f"no Macaron matches device identity {identity!r}")
                raise DiscoveryError(f"device identity {identity!r} is ambiguous")
            self._close([c for c in connections if c is not matches[0]])
            return matches[0]
        if env_port:
            return self.connect(env_port)

        connections, failures, busy = self._scan()
        if require_complete_scan and failures:
            self._close(connections)
            detail = "; ".join(f"{path}: {reason}" for path, reason in failures.items())
            raise DiscoveryError(
                f"cannot safely auto-select with failed candidate probes ({detail}); "
                "use --port or --device"
            )
        if busy:
            self._close(connections)
            raise DiscoveryError(
                f"cannot safely auto-select while another console is busy "
                f"({', '.join(sorted(busy))}); use --port"
            )
        if len(connections) == 1:
            return connections[0]
        self._close(connections)
        if not connections:
            detail = "; ".join(f"{path}: {reason}" for path, reason in failures.items())
            raise DiscoveryError("no Macaron console found" + (f" ({detail})" if detail else ""))
        choices = ", ".join(f"{c.info.port} [{c.info.id}]" for c in connections)
        raise DiscoveryError(f"several Macaron devices found: {choices}; use --port or --device")

    @staticmethod
    def _close(connections: list[DeviceConnection]) -> None:
        for connection in connections:
            connection.close()
