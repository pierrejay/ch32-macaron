from __future__ import annotations

import unittest

from spenet.protocol import (
    CommandTimeout,
    CommandValidationError,
    ConsoleSession,
    ProtocolError,
    error_reason,
)
from tests.support import ScriptedTransport, TimedTransport, virtual_clock


def session(responses: dict[bytes, list[bytes]]) -> ConsoleSession:
    return ConsoleSession(ScriptedTransport("fake", responses))


class FramingTest(unittest.TestCase):
    def test_a_reply_split_across_reads_is_reassembled(self) -> None:
        reply = b"stat usb.initialized 1\r\nstat usb.session.active 1\r\nusb status end\r\n"
        lines = session({b"!usb status\n": [reply[:9], reply[9:40], reply[40:]]}).table(
            "usb status", timeout=0.1)
        self.assertEqual(["stat usb.initialized 1", "stat usb.session.active 1", "usb status end"],
                         lines)

    def test_replies_must_be_ascii(self) -> None:
        with self.assertRaisesRegex(ProtocolError, "non-ASCII"):
            session({b"!system mac\n": [b"system mac \xff\r\n"]}).single(
                "system mac", "system mac ", timeout=0.1)

    def test_the_line_limit_counts_the_prefix(self) -> None:
        transport = ScriptedTransport("fake")
        with self.assertRaisesRegex(CommandValidationError, "firmware limit is 96"):
            ConsoleSession(transport).raw("x" * 96, timeout=0.01)
        self.assertEqual([], transport.writes)

    def test_a_command_is_one_line_without_control_characters(self) -> None:
        for command in ("system health\nsystem reboot", "system health\rsystem reboot",
                        "system\x00health", "system\thealth", "system health\x7f",
                        "!system mac", ""):
            with self.subTest(command=command):
                transport = ScriptedTransport("fake")
                with self.assertRaises(CommandValidationError):
                    ConsoleSession(transport).raw(command, timeout=0.01)
                self.assertEqual([], transport.writes)


class EndOfReplyTest(unittest.TestCase):
    def test_a_table_ends_on_its_own_end_line_only(self) -> None:
        lines = session({b"!switch fdb\n": [
            b"stat traffic end\r\nfdb 00:11:22:33:44:55 1 rmii-t1l 3\r\n"
            b"switch fdb end age-ms=300000\r\n"]}).raw("switch fdb", timeout=0.1)
        self.assertEqual(3, len(lines))
        self.assertEqual("switch fdb end age-ms=300000", lines[-1])

    def test_the_end_line_may_name_a_shorter_block(self) -> None:
        lines = session({b"!config mac set 02:00:00:00:00:01\n": [
            b"config mac effective 02:00:00:00:00:01\r\nconfig mac end\r\n"]}).raw(
            "config mac set 02:00:00:00:00:01", timeout=0.1)
        self.assertEqual("config mac end", lines[-1])

    def test_a_refusal_ends_a_table(self) -> None:
        for reply in (b"config mac err arg\r\n", b"config err unknown\r\n", b"console err arg\r\n"):
            with self.subTest(reply=reply):
                lines = session({b"!config mac set x\n": [reply]}).table(
                    "config mac set x", timeout=0.1, identity="config mac")
                self.assertEqual([reply.decode().strip()], lines)

    def test_error_reason_names_only_refusals_of_this_command(self) -> None:
        self.assertEqual("arg", error_reason("t1s plca set en=1 id=9 nodes=3", "t1s err arg"))
        self.assertEqual("busy", error_reason(
            "t1s plca set en=0", "t1s plca set err busy partial=0 register=0x0000"))
        self.assertEqual("arg", error_reason("anything", "console err arg"))
        self.assertIsNone(error_reason("switch status", "stat switch.mode isolated"))
        self.assertIsNone(error_reason("switch status", "config err unknown"))


class TimingTest(unittest.TestCase):
    def test_a_table_cut_by_the_deadline_is_a_timeout_not_a_short_reply(self) -> None:
        script = [(0.010, f"stat usb.line {n}\r\n".encode()) for n in range(30)]
        transport = TimedTransport("fake", {b"!usb status\n": script + [(0.010, b"usb status end\r\n")]})
        with virtual_clock(transport):
            with self.assertRaisesRegex(CommandTimeout, "partial response, 24 line"):
                ConsoleSession(transport).table("usb status", timeout=0.25)

    def test_raw_returns_a_single_line_after_a_short_silence(self) -> None:
        transport = TimedTransport(
            "fake", {b"!system version extra\n": [(0.010, b"system err arg\r\n")]})
        with virtual_clock(transport):
            lines = ConsoleSession(transport).raw("system version extra", timeout=2.0)
        self.assertEqual(["system err arg"], lines)
        self.assertLess(transport.now, 0.2)

    def test_raw_never_takes_several_lines_without_their_end_line(self) -> None:
        transport = TimedTransport("fake", {b"!future table\n": [
            (0.005, b"future item 1\r\n"), (0.005, b"future item 2\r\n")]})
        with virtual_clock(transport):
            with self.assertRaisesRegex(CommandTimeout, "partial response, 2 line"):
                ConsoleSession(transport).raw("future table", timeout=2.0)

    def test_drain_discards_what_a_previous_session_left(self) -> None:
        residue = [(0.001, b"stat switch.port0.rx 1\r\n")] * 5
        transport = TimedTransport("fake", {b"!system mac\n": [(0.005, b"system mac 02:00:00:00:00:01\r\n")]},
                                   residue=residue)
        session = ConsoleSession(transport)
        with virtual_clock(transport):
            self.assertEqual(5 * len(residue[0][1]), session.drain())
            self.assertEqual("system mac 02:00:00:00:00:01",
                             session.single("system mac", "system mac ", timeout=1.0))

    def test_drain_is_bounded_on_a_console_that_never_goes_quiet(self) -> None:
        transport = TimedTransport("fake", residue=[(0.001, b"x\r\n")] * 10000)
        with virtual_clock(transport):
            ConsoleSession(transport).drain()
        self.assertLessEqual(transport.now, ConsoleSession.DRAIN_SECONDS)


if __name__ == "__main__":
    unittest.main()
