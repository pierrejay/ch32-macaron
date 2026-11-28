from __future__ import annotations

from collections import deque
import ctypes
import unittest

from spenet.protocol import ConsoleSession
from spenet.transport import (
    DTR_LOW_SECONDS,
    PortBusyError,
    TransportError,
    WindowsSerialTransport,
    WindowsUsbRecord,
    _CommTimeouts,
    _Dcb,
    _comm_timeouts,
    default_serial_transport,
    windows_candidate_ports,
)


USB_STATUS = (
    b"stat usb.initialized 1\r\n"
    b"stat usb.session.active 1\r\n"
    b"stat usb.bus-resets 1\r\n"
    b"usb status end\r\n"
)


class FakeWin32Api:
    def __init__(self):
        self.events: list[object] = []
        self.responses: dict[bytes, list[bytes]] = {}
        self.pending: deque[bytes] = deque()
        self.handle = 123

    def create_file(self, path: str) -> int:
        self.events.append(("create", path))
        return self.handle

    def close_handle(self, handle: int) -> None:
        self.events.append(("close", handle))

    def configure(self, handle: int) -> None:
        self.events.append(("configure", handle))

    def clear_dtr(self, handle: int) -> None:
        self.events.append(("clear-dtr", handle))

    def set_dtr(self, handle: int) -> None:
        self.events.append(("set-dtr", handle))

    def purge(self, handle: int) -> None:
        self.events.append(("purge", handle))
        self.pending.clear()

    def read(self, handle: int, size: int, timeout_ms: int) -> bytes:
        self.events.append(("read", handle, size, timeout_ms))
        if not self.pending:
            return b""
        value = self.pending.popleft()
        if len(value) > size:
            self.pending.appendleft(value[size:])
            return value[:size]
        return value

    def write(self, handle: int, data: bytes, timeout_ms: int) -> int:
        self.events.append(("write", handle, data, timeout_ms))
        self.pending.extend(self.responses.get(data, ()))
        return len(data)


class WindowsCandidateTest(unittest.TestCase):
    def test_only_ports_with_an_ncm_sibling_are_selected_in_numeric_order(self) -> None:
        records = [
            WindowsUsbRecord("macaron-a", (), "COM10"),
            WindowsUsbRecord("macaron-a", (r"USB\Class_02&SubClass_0D&Prot_00",), None),
            WindowsUsbRecord("serial-only", (), "COM1"),
            WindowsUsbRecord("macaron-b", (r"USB\Class_02&SubClass_0D",), None),
            WindowsUsbRecord("macaron-b", (), "com2"),
            WindowsUsbRecord(None, (r"USB\Class_02&SubClass_0D",), "COM99"),
        ]
        self.assertEqual(["COM2", "COM10"], windows_candidate_ports(records))

    def test_the_platform_selects_the_win32_backend_without_importing_posix_modules(self) -> None:
        self.assertIs(WindowsSerialTransport, default_serial_transport("win32"))

    def test_win32_first_byte_timeout_uses_the_documented_sentinels(self) -> None:
        self.assertEqual(28, ctypes.sizeof(_Dcb))
        self.assertEqual(20, ctypes.sizeof(_CommTimeouts))
        bounded = _comm_timeouts(125, 40)
        self.assertEqual(0xFFFFFFFF, bounded.ReadIntervalTimeout)
        self.assertEqual(0xFFFFFFFF, bounded.ReadTotalTimeoutMultiplier)
        self.assertEqual(125, bounded.ReadTotalTimeoutConstant)
        self.assertEqual(40, bounded.WriteTotalTimeoutConstant)
        immediate = _comm_timeouts(0, 0)
        self.assertEqual(0, immediate.ReadTotalTimeoutMultiplier)


class WindowsTransportTest(unittest.TestCase):
    def transport(self, api: FakeWin32Api, **kwargs) -> WindowsSerialTransport:
        return WindowsSerialTransport("com12", api=api, sleeper=lambda seconds: api.events.append(
            ("sleep", seconds)
        ), **kwargs)

    def test_open_pulses_dtr_and_close_drops_it(self) -> None:
        api = FakeWin32Api()
        transport = self.transport(api)
        transport.open()
        self.assertEqual([
            ("create", r"\\.\COM12"),
            ("configure", 123),
            ("clear-dtr", 123),
            ("sleep", DTR_LOW_SECONDS),
            ("purge", 123),
            ("set-dtr", 123),
        ], api.events)
        transport.close()
        self.assertEqual(("clear-dtr", 123), api.events[-2])
        self.assertEqual(("close", 123), api.events[-1])

    def test_exclusive_open_reports_a_busy_console(self) -> None:
        class Busy(FakeWin32Api):
            def create_file(self, path: str) -> int:
                raise OSError(32, f"sharing violation on {path}")

        with self.assertRaisesRegex(PortBusyError, "already in use"):
            self.transport(Busy()).open()

    def test_read_timeout_is_bounded_in_milliseconds(self) -> None:
        api = FakeWin32Api()
        transport = self.transport(api)
        transport.open()
        self.assertEqual(b"", transport.read(0.125))
        self.assertEqual(("read", 123, 4096, 125), api.events[-1])

    def test_disconnect_is_a_transport_error_not_an_empty_timeout(self) -> None:
        class Disconnected(FakeWin32Api):
            def read(self, handle: int, size: int, timeout_ms: int) -> bytes:
                raise OSError(1167, "device not connected")

        transport = self.transport(Disconnected())
        transport.open()
        with self.assertRaisesRegex(TransportError, "read failed.*device not connected"):
            transport.read(0.1)

    def test_partial_writes_keep_one_overall_deadline(self) -> None:
        class Partial(FakeWin32Api):
            def write(self, handle: int, data: bytes, timeout_ms: int) -> int:
                super().write(handle, data, timeout_ms)
                return min(2, len(data))

        times = iter((1.0, 1.0, 1.01, 1.02))
        api = Partial()
        transport = self.transport(api, monotonic=lambda: next(times))
        transport.open()
        transport.write(b"abcdef", 0.050)
        writes = [event for event in api.events if event[0] == "write"]
        self.assertEqual([b"abcdef", b"cdef", b"ef"], [event[2] for event in writes])
        timeouts = [event[3] for event in writes]
        self.assertTrue(all(left >= right for left, right in zip(timeouts, timeouts[1:])))
        self.assertGreaterEqual(timeouts[0], 50)
        self.assertLessEqual(timeouts[0], 51)  # ceil() may expose binary-float rounding by 1 ms.

    def test_a_zero_length_write_at_the_deadline_is_a_timeout(self) -> None:
        class Stalled(FakeWin32Api):
            def write(self, handle: int, data: bytes, timeout_ms: int) -> int:
                self.events.append(("write", handle, data, timeout_ms))
                return 0

        times = iter((1.0, 1.0, 1.1))
        transport = self.transport(Stalled(), monotonic=lambda: next(times))
        transport.open()
        with self.assertRaisesRegex(TransportError, "write timeout"):
            transport.write(b"x", 0.050)

    def test_a_zero_progress_write_does_not_busy_wait(self) -> None:
        class Stalled(FakeWin32Api):
            def write(self, handle: int, data: bytes, timeout_ms: int) -> int:
                self.events.append(("write", handle, data, timeout_ms))
                return 0

        times = iter((1.0, 1.0, 1.01))
        api = Stalled()
        transport = self.transport(api, monotonic=lambda: next(times))
        transport.open()
        with self.assertRaisesRegex(TransportError, "short write"):
            transport.write(b"x", 0.050)
        self.assertEqual(1, sum(event[0] == "write" for event in api.events))

    def test_multiline_console_transactions_cross_the_real_transport_boundary(self) -> None:
        api = FakeWin32Api()
        api.responses[b"!usb status\n"] = [USB_STATUS[:20], USB_STATUS[20:61], USB_STATUS[61:]]
        transport = self.transport(api)
        transport.open()
        lines = ConsoleSession(transport).table("usb status", 0.2)
        self.assertEqual(["stat usb.initialized 1", "stat usb.session.active 1",
                          "stat usb.bus-resets 1", "usb status end"], lines)


if __name__ == "__main__":
    unittest.main()
