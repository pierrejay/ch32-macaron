"""Command line, exit statuses and JSON replies."""

from __future__ import annotations

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
import unittest
from unittest import mock

import spenet.cli as cli
from spenet.cli import UsageError, main, parser
from spenet.model import Discovery, DiscoveryError
from spenet.protocol import CommandTimeout, ProtocolError
from spenet.transport import TransportError
from tests import transcripts
from tests.support import ScriptedTransport, device, run, run_json, sent


def run_with(argv: list[str], discovery_type) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err), \
            mock.patch.dict(os.environ, {"SPENETCTL_PORT": ""}):
        status = main(argv, discovery_type=discovery_type)
    return status, out.getvalue(), err.getvalue()


class MustNotDiscover:
    def __init__(self, **_kwargs):
        raise AssertionError("refused before any device is opened")


def raising(exception: Exception):
    class Raising(Discovery):
        def select(self, **_kwargs):
            raise exception

        def list(self, paths=None):
            raise exception

    return Raising


class UsageTest(unittest.TestCase):
    def test_usage_errors_are_found_before_any_device_is_opened(self) -> None:
        cases = [
            (["status", "--port", "/dev/x", "--device", "A228E7"], "not allowed with argument"),
            (["list", "--device", "A228E7"], "does not apply to list"),
            (["list", "--port", "/dev/x"], "does not apply to list"),
            (["--timeout", "0", "info"], "must be positive"),
            (["--device", "", "info"], "--device must not be empty"),
            (["--port=", "reboot", "--yes"], "--port must not be empty"),
            (["reboot"], "pass --yes"),
            (["reboot", "--y"], "unrecognized arguments"),
            (["config", "erase"], "pass --yes"),
            (["config", "mac", "set", "10:20:30:00:00:01"], "globally administered"),
            (["config", "mac", "set", "03:00:00:00:00:01"], "multicast"),
            (["config", "mac", "set", "02:00:00:00:00"], "not a MAC address"),
            (["switch", "isolate", "1", "1", "on"], "two different ports"),
            (["switch", "isolate", "1", "3", "on"], "port must be a number in 0..2"),
            (["t1s", "plca", "enable", "--node-id", "0", "--node-count", "3",
              "--burst-count", "1", "--burst-timer", "100"], "at least 128"),
            (["t1s", "plca", "enable", "--node-id", "0", "--node-count", "3", "--to-timer", "0"],
             "to-timer must be"),
            (["t1l", "config", "set", "--autoneg", "off", "--role", "auto", "--level", "1.0"],
             "forced-master"),
            (["raw"], "raw needs a command"),
            (["update", "macaron.uf2"], "invalid choice"),
            (["mdio", "read", "0/1"], "invalid choice"),
            (["config", "import", "/nonexistent/settings.json"], "cannot read"),
        ]
        for argv, message in cases:
            with self.subTest(argv=argv):
                status, _out, err = run_with(argv, MustNotDiscover)
                self.assertEqual(2, status)
                self.assertIn(message, err)

    def test_a_usage_error_with_json_is_one_document(self) -> None:
        for argv in (["--json", "reboot"], ["list", "--not-an-option", "--json"]):
            with self.subTest(argv=argv):
                status, out, _err = run_with(argv, MustNotDiscover)
                payload = json.loads(out)
                self.assertEqual((2, False, "usage"),
                                 (status, payload["ok"], payload["error"]["category"]))
                self.assertEqual(argv[1] if argv[0] == "--json" else argv[0], payload["command"])

    def test_options_must_be_spelled_in_full(self) -> None:
        parser().parse_args(["t1s", "plca", "enable", "--node-id", "0", "--node-count", "8",
                             "--to-timer", "10"])
        with self.assertRaisesRegex(UsageError, "unrecognized arguments"):
            parser().parse_args(["t1s", "plca", "enable", "--node-id", "0", "--node-count", "8",
                                 "--to-t", "10"])

    def test_common_options_may_follow_the_command(self) -> None:
        args = parser().parse_args(cli._normalize_common_options(
            ["status", "--device", "A228E7", "--json", "--timeout=3"]))
        self.assertEqual(("status", "A228E7", True, 3.0),
                         (args.command, args.device, args.json, args.timeout))

    def test_help_and_version_exit_zero(self) -> None:
        for argv in (["--help"], ["--version"], ["switch", "mode", "--help"]):
            with self.subTest(argv=argv), self.assertRaises(SystemExit) as raised, \
                    redirect_stdout(io.StringIO()):
                main(argv, discovery_type=MustNotDiscover)
            self.assertEqual(0, raised.exception.code)

    def test_switch_mode_help_explains_every_mode(self) -> None:
        out = io.StringIO()
        with redirect_stdout(out), self.assertRaises(SystemExit):
            main(["switch", "mode", "--help"], discovery_type=MustNotDiscover)
        for mode in ("isolated", "transparent", "monitor", "monitor-passive"):
            self.assertIn(f"  {mode} ", out.getvalue())
        self.assertIn("--port PATH | --device ID", out.getvalue())


class ExitStatusTest(unittest.TestCase):
    def test_each_failure_keeps_its_status(self) -> None:
        for exception, status in ((DiscoveryError("no Macaron console found"), 3),
                                  (TransportError("device disappeared"), 5),
                                  (CommandTimeout("timeout waiting"), 5),
                                  (ProtocolError("unexpected response"), 6)):
            with self.subTest(exception=exception):
                self.assertEqual(status, run_with(["status"], raising(exception))[0])

    def test_firmware_reasons_map_to_statuses(self) -> None:
        for reason, status in (("arg", 2), ("unknown", 4), ("flash", 7), ("busy", 6), ("io", 6)):
            self.assertEqual(status, cli._firmware_status(reason))

    def test_an_unexpected_exception_is_one_line_or_one_json_document(self) -> None:
        status, out, _err = run_with(["status", "--json"], raising(KeyError("switch.mode")))
        payload = json.loads(out)
        self.assertEqual((70, "internal", "status"),
                         (status, payload["error"]["category"], payload["command"]))
        self.assertIn("KeyError", payload["error"]["message"])
        status, _out, err = run_with(["status"], raising(TypeError("bad format")))
        self.assertEqual(70, status)
        self.assertNotIn("Traceback", err)
        self.assertIn("TypeError", err)

    def test_a_closed_pipe_is_silent_and_successful(self) -> None:
        with mock.patch.object(cli, "_exit_broken_pipe", return_value=0):
            status, _out, err = run_with(["list"], raising(BrokenPipeError(32, "Broken pipe")))
        self.assertEqual((0, ""), (status, err))

    def test_a_closed_pipe_points_stdout_at_devnull(self) -> None:
        stream = mock.Mock()
        stream.fileno.return_value = 123
        with mock.patch.object(cli.sys, "stdout", stream), \
                mock.patch.object(cli.sys, "__stdout__", stream), \
                mock.patch.object(cli.os, "open", return_value=456) as opened, \
                mock.patch.object(cli.os, "dup2") as duplicated, \
                mock.patch.object(cli.os, "close"):
            self.assertEqual(0, cli._exit_broken_pipe())
        opened.assert_called_once_with(cli.os.devnull, cli.os.O_WRONLY)
        duplicated.assert_called_once_with(456, 123)


class ListTest(unittest.TestCase):
    def listing(self, failures: dict[str, str], *paths: str):
        class Listing(Discovery):
            def paths(self):
                return list(paths) + list(failures)

            def connect(self, path, *, timeout=None):
                if path in failures:
                    raise TransportError(failures[path])
                return super().connect(path, timeout=timeout)

        return lambda timeout: Listing(timeout=timeout, transport_type=lambda path: ScriptedTransport(
            path, transcripts.wire(transcripts.SWITCH_INTERNAL_T1S)))

    def test_a_port_that_could_not_be_opened_is_reported(self) -> None:
        failures = {"/dev/ttyACM3": "cannot open /dev/ttyACM3: Permission denied"}
        status, out, err = run_with(["list"], self.listing(failures, "/dev/fake0"))
        self.assertEqual(0, status)
        self.assertIn("/dev/fake0  102030A228E7  switch_internal_t1s  links=ethernet,t1s", out)
        self.assertIn("Permission denied", err)
        status, _out, err = run_with(["list"], self.listing(failures))
        self.assertEqual(3, status)
        self.assertIn("1 candidate(s) could not be opened", err)
        self.assertIn("Permission denied", err)
        status, out, _err = run_with(["list", "--json"], self.listing(failures))
        payload = json.loads(out)
        self.assertEqual((3, "discovery"), (status, payload["error"]["category"]))
        self.assertIn("Permission denied", payload["warnings"][0])

    def test_json_lists_each_device(self) -> None:
        status, out, _err = run_with(["--json", "list"], self.listing({}, "/dev/fake0", "/dev/fake1"))
        devices = json.loads(out)["result"]["devices"]
        self.assertEqual(0, status)
        self.assertEqual(["/dev/fake0", "/dev/fake1"], [d["port"] for d in devices])
        self.assertEqual("switch_internal_t1s", devices[0]["firmware"]["name"])

    def test_macos_needs_a_port(self) -> None:
        with mock.patch("spenet.model.sys.platform", "darwin"):
            status, _out, err = run_with(["list"], Discovery)
        self.assertEqual(3, status)
        self.assertIn("automatic discovery is unavailable on macOS", err)


class DestructiveSelectionTest(unittest.TestCase):
    """A destructive command never guesses its target past a port that did not answer."""

    def invoke(self, argv: list[str], failing: bool):
        transports: list[ScriptedTransport] = []

        class Probe(Discovery):
            def paths(self):
                return ["/dev/good", "/dev/failed"] if failing else ["/dev/good"]

            def connect(self, path, *, timeout=None):
                if path == "/dev/failed":
                    raise CommandTimeout("probe timed out")
                return super().connect(path, timeout=timeout)

        def factory(path: str) -> ScriptedTransport:
            transports.append(ScriptedTransport(path, transcripts.wire(transcripts.SWITCH_INTERNAL_T1S)))
            return transports[-1]

        status, _out, err = run_with(argv, lambda timeout: Probe(timeout=timeout, transport_type=factory))
        return status, err, transports

    def test_reboot_and_erase_refuse_an_incomplete_scan(self) -> None:
        for argv in (["reboot", "--yes"], ["config", "erase", "--yes"]):
            with self.subTest(argv=argv):
                status, err, transports = self.invoke(argv, failing=True)
                self.assertEqual(3, status)
                self.assertIn("/dev/failed", err)
                self.assertIn("--port or --device", err)
                self.assertTrue(all(t.closed for t in transports))
                self.assertNotIn(b"!system reboot\n", transports[0].writes)
                self.assertNotIn(b"!config erase\n", transports[0].writes)

    def test_reads_still_select_the_device_that_answered(self) -> None:
        status, _err, transports = self.invoke(["config", "status"], failing=True)
        self.assertEqual(0, status)
        self.assertIn(b"!config status\n", transports[0].writes)

    def test_a_complete_scan_or_a_named_port_is_enough(self) -> None:
        self.assertEqual(0, self.invoke(["reboot", "--yes"], failing=False)[0])
        self.assertEqual(0, self.invoke(["--port", "/dev/good", "reboot", "--yes"], failing=True)[0])


class RawTest(unittest.TestCase):
    def test_export_to_standard_output(self) -> None:
        status, out, _err = run(["config", "export", "-"])
        self.assertEqual(0, status)
        self.assertEqual("spenetctl-config", json.loads(out)["format"])
        self.assertFalse(os.path.exists("-"))

    def test_raw_prints_the_reply_as_is(self) -> None:
        status, out, _err = run(["raw", "term", "stats"], device(transcripts.SWITCH_T1L_T1S))
        self.assertEqual(0, status)
        self.assertEqual("\n".join(transcripts.T1S["term stats"]) + "\n", out)

    def test_a_refused_raw_command_is_a_firmware_error(self) -> None:
        transport = device({**transcripts.SWITCH_INTERNAL_T1S, "future verb": ["future err unknown"]})
        status, out, err = run(["raw", "future", "verb"], transport)
        self.assertEqual((6, ""), (status, out))
        self.assertIn("error: future err unknown", err)
        status, payload, _err = run_json(["raw", "future", "verb"], device(
            {**transcripts.SWITCH_INTERNAL_T1S, "future verb": ["future err unknown"]}))
        self.assertEqual((6, False, "unknown"), (status, payload["ok"], payload["error"]["reason"]))

    def test_a_command_with_a_line_end_is_never_sent(self) -> None:
        transport = device()
        status, _out, err = run(["raw", "system health\nsystem reboot"], transport)
        self.assertEqual(2, status)
        self.assertIn("control characters", err)
        self.assertNotIn("system health", " ".join(sent(transport)))


class InfoTest(unittest.TestCase):
    def test_info_names_the_firmware_and_its_links(self) -> None:
        status, out, _err = run(["info"])
        self.assertEqual(0, status)
        self.assertIn("Firmware: switch_internal_t1s", out)
        self.assertIn(f"Revision: {transcripts.REVISION} (clean)", out)
        self.assertIn("ethernet (internal-10, switch port 1), t1s (t1s, switch port 2)", out)
        status, out, _err = run(["info"], device(transcripts.BRIDGE_RMII_T1L))
        self.assertIn("Links:    t1l (rmii-t1l)\n", out)

    def test_a_firmware_built_without_git_has_an_unknown_revision(self) -> None:
        version = ("system version 0000-00-00 00:00:00 " + "0" * 40
                   + " dirty=1 firmware=switch_internal_t1s api=1")
        status, out, _err = run(["info"], device(
            {**transcripts.SWITCH_INTERNAL_T1S, "system version": [version]}))
        self.assertEqual(0, status)
        self.assertIn("Revision: unknown (built without git)\n", out)

    def test_every_json_reply_carries_the_device(self) -> None:
        status, payload, _err = run_json(["info"])
        self.assertEqual(0, status)
        self.assertEqual({"schema", "command", "device", "ok", "result", "warnings"}, set(payload))
        device_object = payload["device"]
        self.assertEqual("102030A228E7", device_object["id"])
        self.assertEqual({"name": "switch_internal_t1s", "revision": transcripts.REVISION,
                          "dirty": False, "date": "2026-11-08", "time": "20:06:56"},
                         device_object["firmware"])

    def test_a_console_that_is_not_a_macaron_is_refused(self) -> None:
        transport = ScriptedTransport("/dev/fake0", {b"!system version\n": [b"system err unknown\r\n"]})
        status, _out, err = run(["info"], transport)
        self.assertEqual(6, status)
        self.assertIn("not a Macaron version line", err)


if __name__ == "__main__":
    unittest.main()
