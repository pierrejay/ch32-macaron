"""Dependency-free POSIX and Windows CDC transports and candidate enumeration.

This module owns the serial handle, raw configuration, DTR and exclusive session ownership. It
deliberately knows nothing about Macaron commands or responses.
"""

from __future__ import annotations

import errno
import ctypes
import glob
import math
import os
import re
import sys
import time
from typing import Iterable, NamedTuple

try:  # These modules do not exist on Windows; importing the pyz must still succeed there.
    import fcntl
    import select
    import struct
    import termios
except ImportError:  # pragma: no cover - exercised by the Windows import gate
    fcntl = None
    select = None
    struct = None
    termios = None


# A DTR low ends the firmware's console connection: a half-received command or a reply left by a
# previous session is dropped. Held briefly so the low is a distinct event, not a glitch.
DTR_LOW_SECONDS = 0.020


class TransportError(Exception):
    """Base error for failures below the console protocol."""


class PortBusyError(TransportError):
    """Another cooperating process owns the CDC device."""


class PosixSerialTransport:
    """Raw, non-blocking CDC byte stream with exclusive advisory ownership."""

    def __init__(self, path: str):
        self.path = path
        self._fd: int | None = None

    def open(self) -> None:
        if self._fd is not None:
            return
        if fcntl is None or termios is None:
            raise TransportError("POSIX serial transport is unavailable on this platform")
        try:
            fd = os.open(self.path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        except OSError as exc:
            raise TransportError(f"cannot open {self.path}: {exc.strerror}") from exc

        try:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                if exc.errno in (errno.EACCES, errno.EAGAIN):
                    raise PortBusyError(f"console already in use: {self.path}") from exc
                raise TransportError(f"cannot lock {self.path}: {exc}") from exc

            attrs = termios.tcgetattr(fd)
            attrs[0] = 0
            attrs[1] = 0
            # HUPCL makes the kernel drop DTR on close, so the next session starts from a real
            # disconnect even if this process is killed.
            attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL | termios.HUPCL
            attrs[3] = 0
            try:
                attrs[4] = attrs[5] = termios.B115200
            except AttributeError:
                pass
            attrs[6][termios.VMIN] = 0
            attrs[6][termios.VTIME] = 0
            termios.tcsetattr(fd, termios.TCSANOW, attrs)

            try:
                # Disconnect, discard whatever the previous session left in flight, reconnect.
                dtr = struct.pack("I", termios.TIOCM_DTR)
                fcntl.ioctl(fd, termios.TIOCMBIC, dtr)
                time.sleep(DTR_LOW_SECONDS)
                termios.tcflush(fd, termios.TCIFLUSH)
                fcntl.ioctl(fd, termios.TIOCMBIS, dtr)
            except (AttributeError, OSError) as exc:
                raise TransportError(f"cannot assert DTR on {self.path}: {exc}") from exc
        except termios.error as exc:
            # Not an OSError: without this, a node that is not a working tty, or a console that
            # vanished between the glob and the open, escapes every TransportError handler.
            os.close(fd)
            raise TransportError(f"cannot configure {self.path}: {exc}") from exc
        except Exception:
            os.close(fd)
            raise

        self._fd = fd

    def close(self) -> None:
        if self._fd is None:
            return
        fd, self._fd = self._fd, None
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)

    def __enter__(self) -> "PosixSerialTransport":
        self.open()
        return self

    def __exit__(self, _type, _value, _traceback) -> None:
        self.close()

    def write(self, data: bytes, timeout: float) -> None:
        fd = self._require_open()
        assert select is not None
        view = memoryview(data)
        while view:
            _, writable, _ = select.select([], [fd], [], timeout)
            if not writable:
                raise TransportError(f"write timeout on {self.path}")
            try:
                count = os.write(fd, view)
            except BlockingIOError:
                continue
            except OSError as exc:
                # The console vanished mid-command: as for read() and the Windows transport, a
                # transport failure, never an "internal error in spenetctl itself".
                raise TransportError(f"write failed on {self.path}: {exc.strerror}") from exc
            if count <= 0:
                raise TransportError(f"short write on {self.path}")
            view = view[count:]

    def read(self, timeout: float, size: int = 4096) -> bytes:
        fd = self._require_open()
        assert select is not None
        readable, _, _ = select.select([fd], [], [], max(0.0, timeout))
        if not readable:
            return b""
        try:
            data = os.read(fd, size)
            if not data:
                raise TransportError(f"console disconnected: {self.path}")
            return data
        except BlockingIOError:
            return b""
        except OSError as exc:
            raise TransportError(f"read failed on {self.path}: {exc.strerror}") from exc

    def _require_open(self) -> int:
        if self._fd is None:
            raise TransportError(f"transport is not open: {self.path}")
        return self._fd


def candidate_ports(patterns: Iterable[str] | None = None) -> list[str]:
    """Return de-duplicated POSIX CDC candidates in deterministic order."""

    globs = tuple(patterns or (
        "/dev/cu.usbmodem*",
        "/dev/tty.usbmodem*",
        "/dev/ttyACM*",
    ))
    selected: dict[str, str] = {}
    for pattern in globs:
        for path in sorted(glob.glob(pattern)):
            ncm_sibling = has_ncm_sibling(path)
            if ncm_sibling is False:
                continue
            basename = os.path.basename(path)
            if basename.startswith("cu."):
                key = basename[3:]
            elif basename.startswith("tty."):
                key = basename[4:]
            else:
                key = os.path.realpath(path)
            selected.setdefault(key, path)
    return list(selected.values())


def has_ncm_sibling(path: str) -> bool | None:
    """Identify a Linux CDC console by the NCM function on the same composite device.

    This uses USB class/subclass metadata rather than a product string, VID/PID or fixed interface
    number. Missing sysfs metadata returns ``None`` and keeps the candidate for probing.
    """

    tty_node = f"/sys/class/tty/{os.path.basename(path)}/device"
    interface_path = os.path.realpath(tty_node)
    if interface_path == tty_node or not os.path.exists(interface_path):
        return None
    device_path = os.path.dirname(interface_path)
    stem = os.path.basename(device_path)
    metadata_seen = False
    for interface in glob.glob(os.path.join(device_path, f"{stem}:*")):
        try:
            with open(os.path.join(interface, "bInterfaceClass"), "r", encoding="ascii") as handle:
                class_code = int(handle.read().strip(), 16)
            with open(os.path.join(interface, "bInterfaceSubClass"), "r", encoding="ascii") as handle:
                subclass = int(handle.read().strip(), 16)
        except (OSError, ValueError):
            continue
        metadata_seen = True
        if class_code == 0x02 and subclass == 0x0D:  # CDC Network Control Model
            return True
    return False if metadata_seen else None


class WindowsUsbRecord(NamedTuple):
    """One USB interface record read from the Windows device registry."""

    container: str | None
    compatible_ids: tuple[str, ...]
    port: str | None


_WINDOWS_NCM_COMPATIBLE_ID = "class_02&subclass_0d"
_WINDOWS_PORT = re.compile(r"^COM([1-9][0-9]*)$", re.IGNORECASE)


def _registry_value(registry, key, name: str):
    try:
        return registry.QueryValueEx(key, name)[0]
    except OSError:
        return None


def _registry_subkeys(registry, key):
    index = 0
    while True:
        try:
            yield registry.EnumKey(key, index)
        except OSError:
            return
        index += 1


def _windows_usb_records(registry=None) -> list[WindowsUsbRecord]:
    """Read present and retained USB-interface metadata using only the standard library.

    Stale COM names are harmless: opening a disconnected one fails inside the normal bounded
    discovery probe. Filtering by the NCM sibling below is what prevents probing unrelated serial
    adapters.
    """

    if registry is None:  # Import lazily: winreg does not exist on POSIX.
        import winreg as registry  # type: ignore[import-not-found]

    path = r"SYSTEM\CurrentControlSet\Enum\USB"
    records: list[WindowsUsbRecord] = []
    try:
        root = registry.OpenKey(registry.HKEY_LOCAL_MACHINE, path)
    except OSError:
        return records
    with root:
        for hardware_name in _registry_subkeys(registry, root):
            try:
                hardware = registry.OpenKey(root, hardware_name)
            except OSError:
                continue
            with hardware:
                for instance_name in _registry_subkeys(registry, hardware):
                    try:
                        instance = registry.OpenKey(hardware, instance_name)
                    except OSError:
                        continue
                    with instance:
                        container = _registry_value(registry, instance, "ContainerID")
                        compatible = _registry_value(registry, instance, "CompatibleIDs") or ()
                        if isinstance(compatible, str):
                            compatible = (compatible,)
                        port = None
                        try:
                            parameters = registry.OpenKey(instance, "Device Parameters")
                        except OSError:
                            parameters = None
                        if parameters is not None:
                            with parameters:
                                port = _registry_value(registry, parameters, "PortName")
                        records.append(WindowsUsbRecord(
                            str(container).casefold() if container else None,
                            tuple(str(value) for value in compatible),
                            str(port).upper() if port else None,
                        ))
    return records


def windows_candidate_ports(records: Iterable[WindowsUsbRecord] | None = None) -> list[str]:
    """Return only COM ports whose USB composite container also exposes CDC-NCM."""

    found = list(_windows_usb_records() if records is None else records)
    ncm_containers = {
        record.container
        for record in found
        if record.container is not None and any(
            _WINDOWS_NCM_COMPATIBLE_ID in compatible.casefold()
            for compatible in record.compatible_ids
        )
    }
    ports = {
        match.group(0).upper()
        for record in found
        if record.container in ncm_containers and record.port
        if (match := _WINDOWS_PORT.fullmatch(record.port))
    }
    return sorted(ports, key=lambda port: int(port[3:]))


class _Dcb(ctypes.Structure):
    _fields_ = [
        ("DCBlength", ctypes.c_uint32),
        ("BaudRate", ctypes.c_uint32),
        ("flags", ctypes.c_uint32),
        ("wReserved", ctypes.c_uint16),
        ("XonLim", ctypes.c_uint16),
        ("XoffLim", ctypes.c_uint16),
        ("ByteSize", ctypes.c_ubyte),
        ("Parity", ctypes.c_ubyte),
        ("StopBits", ctypes.c_ubyte),
        ("XonChar", ctypes.c_char),
        ("XoffChar", ctypes.c_char),
        ("ErrorChar", ctypes.c_char),
        ("EofChar", ctypes.c_char),
        ("EvtChar", ctypes.c_char),
        ("wReserved1", ctypes.c_uint16),
    ]


class _CommTimeouts(ctypes.Structure):
    _fields_ = [
        ("ReadIntervalTimeout", ctypes.c_uint32),
        ("ReadTotalTimeoutMultiplier", ctypes.c_uint32),
        ("ReadTotalTimeoutConstant", ctypes.c_uint32),
        ("WriteTotalTimeoutMultiplier", ctypes.c_uint32),
        ("WriteTotalTimeoutConstant", ctypes.c_uint32),
    ]


_MAXDWORD = 0xFFFFFFFF


def _comm_timeouts(read_ms: int, write_ms: int) -> _CommTimeouts:
    read_multiplier = _MAXDWORD if read_ms else 0
    return _CommTimeouts(_MAXDWORD, read_multiplier, read_ms, 0, write_ms)


def _milliseconds(seconds: float) -> int:
    if not math.isfinite(seconds) or seconds < 0.0:
        raise TransportError("serial timeout must be finite and non-negative")
    return min(math.ceil(seconds * 1000.0), _MAXDWORD - 1)


class _CtypesWin32Api:
    """Small typed kernel32 surface, injectable so tests can replace it."""

    GENERIC_READ = 0x80000000
    GENERIC_WRITE = 0x40000000
    OPEN_EXISTING = 3
    FILE_ATTRIBUTE_NORMAL = 0x80
    PURGE_ALL = 0x000F
    CLRDTR = 6
    SETDTR = 5

    def __init__(self):
        import ctypes

        if not hasattr(ctypes, "WinDLL"):
            raise TransportError("Windows serial transport is unavailable on this platform")
        self.ctypes = ctypes
        self.kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        void_p = ctypes.c_void_p
        uint32 = ctypes.c_uint32
        self.kernel32.CreateFileW.argtypes = [
            ctypes.c_wchar_p, uint32, uint32, void_p, uint32, uint32, void_p
        ]
        self.kernel32.CreateFileW.restype = void_p
        self.kernel32.CloseHandle.argtypes = [void_p]
        self.kernel32.CloseHandle.restype = ctypes.c_int
        self.kernel32.GetCommState.argtypes = [void_p, ctypes.POINTER(_Dcb)]
        self.kernel32.GetCommState.restype = ctypes.c_int
        self.kernel32.SetCommState.argtypes = [void_p, ctypes.POINTER(_Dcb)]
        self.kernel32.SetCommState.restype = ctypes.c_int
        self.kernel32.SetCommTimeouts.argtypes = [void_p, ctypes.POINTER(_CommTimeouts)]
        self.kernel32.SetCommTimeouts.restype = ctypes.c_int
        self.kernel32.EscapeCommFunction.argtypes = [void_p, uint32]
        self.kernel32.EscapeCommFunction.restype = ctypes.c_int
        self.kernel32.PurgeComm.argtypes = [void_p, uint32]
        self.kernel32.PurgeComm.restype = ctypes.c_int
        self.kernel32.ReadFile.argtypes = [void_p, void_p, uint32, ctypes.POINTER(uint32), void_p]
        self.kernel32.ReadFile.restype = ctypes.c_int
        self.kernel32.WriteFile.argtypes = [void_p, void_p, uint32, ctypes.POINTER(uint32), void_p]
        self.kernel32.WriteFile.restype = ctypes.c_int

    def _error(self, operation: str) -> OSError:
        code = self.ctypes.get_last_error()
        return OSError(code, f"{operation}: {self.ctypes.FormatError(code).strip()}")

    def create_file(self, path: str) -> int:
        handle = self.kernel32.CreateFileW(
            path, self.GENERIC_READ | self.GENERIC_WRITE, 0, None,
            self.OPEN_EXISTING, self.FILE_ATTRIBUTE_NORMAL, None,
        )
        if handle == self.ctypes.c_void_p(-1).value:
            raise self._error("CreateFileW")
        return int(handle)

    def close_handle(self, handle: int) -> None:
        self.kernel32.CloseHandle(handle)

    def configure(self, handle: int) -> None:
        dcb = _Dcb()
        dcb.DCBlength = self.ctypes.sizeof(_Dcb)
        if not self.kernel32.GetCommState(handle, self.ctypes.byref(dcb)):
            raise self._error("GetCommState")
        dcb.BaudRate = 115200
        dcb.flags = 1  # 8N1 binary, no hardware/software flow control; DTR is explicit below.
        dcb.ByteSize = 8
        dcb.Parity = 0
        dcb.StopBits = 0
        if not self.kernel32.SetCommState(handle, self.ctypes.byref(dcb)):
            raise self._error("SetCommState")

    def clear_dtr(self, handle: int) -> None:
        if not self.kernel32.EscapeCommFunction(handle, self.CLRDTR):
            raise self._error("clear DTR")

    def set_dtr(self, handle: int) -> None:
        if not self.kernel32.EscapeCommFunction(handle, self.SETDTR):
            raise self._error("set DTR")

    def purge(self, handle: int) -> None:
        if not self.kernel32.PurgeComm(handle, self.PURGE_ALL):
            raise self._error("PurgeComm")

    def _timeouts(self, handle: int, read_ms: int, write_ms: int) -> None:
        # Microsoft's first-byte mode returns buffered input immediately, otherwise waits at most
        # read_ms for one byte. The documented sentinel requires MAXDWORD in BOTH read fields.
        values = _comm_timeouts(read_ms, write_ms)
        if not self.kernel32.SetCommTimeouts(handle, self.ctypes.byref(values)):
            raise self._error("SetCommTimeouts")

    def read(self, handle: int, size: int, timeout_ms: int) -> bytes:
        self._timeouts(handle, timeout_ms, 0)
        buffer = self.ctypes.create_string_buffer(size)
        count = self.ctypes.c_uint32()
        if not self.kernel32.ReadFile(handle, buffer, size, self.ctypes.byref(count), None):
            raise self._error("ReadFile")
        return buffer.raw[:count.value]

    def write(self, handle: int, data: bytes, timeout_ms: int) -> int:
        self._timeouts(handle, 0, timeout_ms)
        buffer = self.ctypes.create_string_buffer(data)
        count = self.ctypes.c_uint32()
        if not self.kernel32.WriteFile(
            handle, buffer, len(data), self.ctypes.byref(count), None
        ):
            raise self._error("WriteFile")
        return count.value


class WindowsSerialTransport:
    """Exclusive, bounded Win32 COM transport using no third-party package."""

    _BUSY_ERRORS = {5, 32}  # access denied, sharing violation

    def __init__(self, path: str, *, api=None, sleeper=time.sleep, monotonic=time.monotonic):
        normalized = path.upper()
        self.path = normalized[4:] if normalized.startswith("\\\\.\\") else normalized
        self._device_path = f"\\\\.\\{self.path}"
        self._api = api if api is not None else _CtypesWin32Api()
        self._sleep = sleeper
        self._monotonic = monotonic
        self._handle: int | None = None

    def open(self) -> None:
        if self._handle is not None:
            return
        try:
            handle = self._api.create_file(self._device_path)
        except OSError as exc:
            if exc.errno in self._BUSY_ERRORS:
                raise PortBusyError(f"console already in use: {self.path}") from exc
            raise TransportError(f"cannot open {self.path}: {exc}") from exc
        try:
            self._api.configure(handle)
            self._api.clear_dtr(handle)
            self._sleep(DTR_LOW_SECONDS)
            self._api.purge(handle)
            self._api.set_dtr(handle)
        except OSError as exc:
            self._api.close_handle(handle)
            raise TransportError(f"cannot configure {self.path}: {exc}") from exc
        self._handle = handle

    def close(self) -> None:
        if self._handle is None:
            return
        handle, self._handle = self._handle, None
        try:
            self._api.clear_dtr(handle)
        except OSError:
            pass
        self._api.close_handle(handle)

    def __enter__(self) -> "WindowsSerialTransport":
        self.open()
        return self

    def __exit__(self, _type, _value, _traceback) -> None:
        self.close()

    def write(self, data: bytes, timeout: float) -> None:
        handle = self._require_open()
        deadline = self._monotonic() + max(0.0, timeout)
        view = memoryview(data)
        while view:
            remaining = deadline - self._monotonic()
            if remaining <= 0.0:
                raise TransportError(f"write timeout on {self.path}")
            try:
                count = self._api.write(handle, bytes(view), _milliseconds(remaining))
            except OSError as exc:
                raise TransportError(f"write failed on {self.path}: {exc}") from exc
            if count <= 0:
                if self._monotonic() >= deadline:
                    raise TransportError(f"write timeout on {self.path}")
                raise TransportError(f"short write on {self.path}")
            if count > len(view):
                raise TransportError(f"invalid write count on {self.path}")
            view = view[count:]

    def read(self, timeout: float, size: int = 4096) -> bytes:
        handle = self._require_open()
        try:
            return self._api.read(handle, size, _milliseconds(timeout))
        except OSError as exc:
            raise TransportError(f"read failed on {self.path}: {exc}") from exc

    def _require_open(self) -> int:
        if self._handle is None:
            raise TransportError(f"transport is not open: {self.path}")
        return self._handle


def default_serial_transport(platform: str | None = None):
    selected = platform or sys.platform
    return WindowsSerialTransport if selected == "win32" else PosixSerialTransport
