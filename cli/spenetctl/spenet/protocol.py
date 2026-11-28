"""Console framing and one serialized command session."""

from __future__ import annotations

import time
from typing import Callable, Protocol


class ByteTransport(Protocol):
    path: str

    def write(self, data: bytes, timeout: float) -> None: ...
    def read(self, timeout: float, size: int = 4096) -> bytes: ...
    def close(self) -> None: ...


class ProtocolError(Exception):
    """Malformed or incomplete console exchange."""


class CommandTimeout(ProtocolError):
    """A command did not produce its complete response in time."""


class CommandValidationError(ProtocolError):
    """A locally invalid command was rejected before touching the device."""


class FirmwareCommandError(Exception):
    """The firmware answered, refusing the command with a reason."""

    def __init__(self, command: str, reason: str, line: str):
        super().__init__(f"{command}: {reason}")
        self.command = command
        self.reason = reason
        self.line = line


def standalone_token(line: str, token: str) -> bool:
    return token in line.split()


def error_reason(command: str, line: str) -> str | None:
    """The reason when `line` refuses `command` itself, else None.

    The console echoes the head of a refused command (`config mac err arg`, `t1s err arg` for a
    bad `t1s plca set`), or answers `console err ...` for a line it could not read.
    """

    words = line.split()
    if "err" not in words:
        return None
    index = words.index("err")
    head = words[:index]
    if head != ["console"] and (not head or head != command.split()[:index]):
        return None
    return words[index + 1] if index + 1 < len(words) else None


class ConsoleSession:
    """One serialized console session over an opened transport."""

    # The firmware drops longer lines, `!` included.
    MAX_COMMAND_BYTES = 96

    # Output left by a session cut short may still arrive just after opening: discard it until the
    # console has been quiet for DRAIN_IDLE_SECONDS, and never for longer than DRAIN_SECONDS.
    DRAIN_IDLE_SECONDS = 0.050
    DRAIN_SECONDS = 0.500

    def __init__(self, transport: ByteTransport):
        self.transport = transport
        self._buffer = bytearray()

    def close(self) -> None:
        self.transport.close()

    def drain(self) -> int:
        """Discard pending console output and return the number of bytes discarded."""

        deadline = time.monotonic() + self.DRAIN_SECONDS
        discarded = 0
        while True:
            wait = min(self.DRAIN_IDLE_SECONDS, deadline - time.monotonic())
            if wait <= 0:
                break
            chunk = self.transport.read(wait)
            if not chunk:
                break
            discarded += len(chunk)
        self._buffer.clear()
        return discarded

    def single(self, command: str, prefix: str, timeout: float = 2.0) -> str:
        """Run a command answered by one line starting with `prefix`, or by an error line."""

        lines = self.exchange(
            command,
            timeout=timeout,
            complete=lambda line: line.startswith(prefix) or standalone_token(line, "err"),
        )
        if len(lines) != 1:
            raise ProtocolError(f"expected one response to {command!r}, got {len(lines)}")
        return lines[0]

    def table(self, command: str, timeout: float = 2.0, identity: str | None = None) -> list[str]:
        """Run a command whose response ends with its own `... end` line, or an error line.

        `identity` names the block when it differs from the command: `config mac set` answers
        with the `config mac` block.
        """

        key = identity or command
        return self.exchange(
            command,
            timeout=timeout,
            complete=lambda line: self._matches_end(key, line) or error_reason(command, line) is not None,
        )

    def raw(self, command: str, timeout: float = 2.0, idle: float = 0.12) -> list[str]:
        """Run any command: up to its `end` line, or one line followed by a short silence."""

        return self.exchange(
            command,
            timeout=timeout,
            complete=lambda line: self._matches_end(command, line),
            idle_after_response=idle,
        )

    def exchange(
        self,
        command: str,
        *,
        timeout: float,
        complete: Callable[[str], bool],
        idle_after_response: float | None = None,
    ) -> list[str]:
        encoded = self._encode_command(command)
        deadline = time.monotonic() + timeout
        self.transport.write(encoded, timeout)

        lines: list[str] = []
        last_response: float | None = None
        while True:
            now = time.monotonic()
            # Only an idle window ends a single-line response early. Running out of time is a
            # timeout, never a short success: a partial table must not pass for a complete one.
            idle_left = None
            if last_response is not None and idle_after_response is not None:
                idle_left = idle_after_response - (now - last_response)
                if idle_left <= 0:
                    if len(lines) > 1:
                        raise CommandTimeout(self._timeout_message(command, lines))
                    return lines
            if now >= deadline:
                raise CommandTimeout(self._timeout_message(command, lines))

            wait = deadline - now
            if idle_left is not None:
                wait = min(wait, idle_left)

            chunk = self.transport.read(wait)
            if not chunk:
                continue
            self._buffer.extend(chunk)
            for raw_line in self._take_lines():
                if not raw_line:
                    continue
                try:
                    line = raw_line.decode("ascii")
                except UnicodeDecodeError as exc:
                    raise ProtocolError("non-ASCII console response") from exc
                lines.append(line)
                last_response = time.monotonic()
                if complete(line):
                    return lines

    @staticmethod
    def _timeout_message(command: str, lines: list[str]) -> str:
        if lines:
            return f"timeout waiting for {command!r}: partial response, {len(lines)} line(s)"
        return f"timeout waiting for {command!r}"

    @classmethod
    def _encode_command(cls, command: str) -> bytes:
        if not command or command.startswith("!"):
            raise CommandValidationError("command must be non-empty and must not include the ! prefix")
        try:
            body = ("!" + command).encode("ascii")
        except UnicodeEncodeError as exc:
            raise CommandValidationError("console commands must be ASCII") from exc
        # The firmware ends a line at CR or LF: an embedded one would send a second command.
        if any(byte < 0x20 or byte == 0x7F for byte in body):
            raise CommandValidationError("console commands must not contain control characters")
        if len(body) > cls.MAX_COMMAND_BYTES:
            raise CommandValidationError(
                f"command is {len(body)} bytes; firmware limit is {cls.MAX_COMMAND_BYTES}"
            )
        return body + b"\n"

    @staticmethod
    def _matches_end(command: str, line: str) -> bool:
        """Does `line` end the response to `command`?

        The end line repeats the head of the command, possibly shorter (`switch fdb end
        age-ms=300000`, `config mac end` after `config mac set ...`).
        """

        words = line.split()
        if "end" not in words:
            return False
        identity = words[:words.index("end")]
        return bool(identity) and identity == command.split()[:len(identity)]

    def _take_lines(self) -> list[bytes]:
        lines: list[bytes] = []
        while b"\n" in self._buffer:
            raw, _, remainder = self._buffer.partition(b"\n")
            self._buffer = bytearray(remainder)
            lines.append(bytes(raw.rstrip(b"\r")))
        return lines
