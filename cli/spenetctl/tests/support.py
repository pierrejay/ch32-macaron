"""Scripted consoles, and running the CLI against them."""

from __future__ import annotations

from contextlib import contextmanager, redirect_stderr, redirect_stdout
import io
import json
from types import SimpleNamespace
from unittest import mock

from spenet import protocol
from spenet.cli import main
from spenet.model import Discovery
from tests import transcripts


class ScriptedTransport:
    def __init__(self, path: str, responses: dict[bytes, list[bytes]] | None = None):
        self.path = path
        self.responses = responses or {}
        self.pending: list[bytes] = []
        self.writes: list[bytes] = []
        self.opened = False
        self.closed = False

    def open(self) -> None:
        self.opened = True

    def close(self) -> None:
        self.closed = True

    def write(self, data: bytes, _timeout: float) -> None:
        self.writes.append(data)
        self.pending.extend(self.responses.get(data, []))

    def read(self, _timeout: float, size: int = 4096) -> bytes:
        if not self.pending:
            return b""
        chunk = self.pending.pop(0)
        if len(chunk) <= size:
            return chunk
        self.pending.insert(0, chunk[size:])
        return chunk[:size]


class TimedTransport:
    """Scripted byte transport with a virtual clock, able to stay silent between lines.

    `responses` maps one written command to `[(delay, payload), ...]`, each delay counted from the
    previous payload of that command. `residue` queues payloads from time zero, which is how output
    left behind by a previous session is modelled. `read()` either delivers the next payload that
    falls inside the requested window, or burns the whole window and returns `b""` -- the silence
    `ConsoleSession.exchange()` has to tell apart from an expired deadline.
    """

    def __init__(
        self,
        path: str,
        responses: dict[bytes, list[tuple[float, bytes]]] | None = None,
        residue: list[tuple[float, bytes]] | None = None,
    ):
        self.path = path
        self.responses = responses or {}
        self.writes: list[bytes] = []
        self.opened = False
        self.closed = False
        self.now = 0.0
        self._queue: list[tuple[float, bytes]] = []
        due = 0.0
        for delay, payload in residue or []:
            due += delay
            self._queue.append((due, payload))

    def monotonic(self) -> float:
        return self.now

    def open(self) -> None:
        self.opened = True

    def close(self) -> None:
        self.closed = True

    def write(self, data: bytes, _timeout: float) -> None:
        self.writes.append(data)
        due = self.now
        for delay, payload in self.responses.get(data, []):
            due += delay
            self._queue.append((due, payload))
        self._queue.sort(key=lambda item: item[0])

    def read(self, timeout: float, size: int = 4096) -> bytes:
        horizon = self.now + max(0.0, timeout)
        if self._queue and self._queue[0][0] <= horizon:
            due, payload = self._queue.pop(0)
            self.now = max(self.now, due)
            if len(payload) > size:
                self._queue.insert(0, (self.now, payload[size:]))
                payload = payload[:size]
            return payload
        self.now = horizon
        return b""


@contextmanager
def virtual_clock(transport: TimedTransport):
    """Run the protocol layer on the transport's virtual clock instead of the wall clock."""

    real = protocol.time
    protocol.time = SimpleNamespace(monotonic=transport.monotonic)
    try:
        yield
    finally:
        protocol.time = real


def one_device(transport) -> type[Discovery]:
    """A discovery whose only serial port is `transport`."""

    class OneDevice(Discovery):
        def __init__(self, timeout: float):
            super().__init__(timeout=timeout, transport_type=lambda _path: transport)

        def paths(self) -> list[str]:
            return [transport.path]

    return OneDevice


def device(replies=None) -> ScriptedTransport:
    """A device answering `replies` (by default the switch with the internal PHY)."""

    return ScriptedTransport("/dev/fake0", transcripts.wire(replies or transcripts.SWITCH_INTERNAL_T1S))


def run(argv: list[str], transport=None) -> tuple[int, str, str]:
    """Run spenetctl on `transport`, selected with --port; returns status, stdout and stderr."""

    transport = transport or device()
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err), \
            mock.patch("spenet.model.host_interfaces_for_mac", return_value=()):
        status = main(["--port", transport.path, *argv], discovery_type=one_device(transport))
    return status, out.getvalue(), err.getvalue()


def run_json(argv: list[str], transport=None) -> tuple[int, dict, str]:
    status, out, err = run(["--json", *argv], transport)
    return status, json.loads(out), err


def sent(transport) -> list[str]:
    """The command lines written to `transport`, without `!` and line end."""

    return [line.decode().strip().lstrip("!") for line in transport.writes]
