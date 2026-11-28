from __future__ import annotations

import os
import sys
import threading
import unittest
from unittest.mock import mock_open, patch

from spenet.model import (
    COMPOSITIONS,
    Discovery,
    DiscoveryError,
    UnsupportedError,
    host_interfaces_for_mac,
    parse_config_mac,
    parse_version,
)
from spenet.protocol import ProtocolError
from spenet.transport import PortBusyError, PosixSerialTransport, TransportError
from tests import transcripts
from tests.support import ScriptedTransport


class Factory:
    """Opens scripted devices; the MAC of each path can be chosen."""

    def __init__(self, macs: dict[str, str] | None = None):
        self.macs = macs or {}
        self.instances: list[ScriptedTransport] = []

    def __call__(self, path: str) -> ScriptedTransport:
        replies = dict(transcripts.SWITCH_INTERNAL_T1S)
        mac = self.macs.get(path)
        if mac:
            replies["config mac"] = [line.replace(transcripts.FACTORY, mac)
                                     for line in replies["config mac"]]
        instance = ScriptedTransport(path, transcripts.wire(replies))
        self.instances.append(instance)
        return instance


def discovery(factory: Factory, paths: list[str], timeout: float = 2.0) -> Discovery:
    result = Discovery(timeout=timeout, transport_type=factory)
    result.paths = lambda: paths
    return result


class FirmwareTest(unittest.TestCase):
    def test_each_composition_has_its_families_and_links(self) -> None:
        expected = {
            "switch_t1l_t1s": ({"switch", "mac", "t1s", "term", "t1l"}, ["t1l", "t1s"]),
            "switch_internal_t1s": ({"switch", "mac", "t1s", "term"}, ["ethernet", "t1s"]),
            "bridge_rmii_t1l": ({"bridge", "mac", "t1l"}, ["t1l"]),
            "bridge_internal": ({"bridge", "mac"}, ["ethernet"]),
            "bridge_spi_t1s": ({"bridge", "t1s", "term"}, ["t1s"]),
        }
        self.assertEqual(set(expected), set(COMPOSITIONS))
        everything = {"system", "usb", "config", "switch", "bridge", "mac", "t1s", "term", "t1l"}
        for name, (families, links) in expected.items():
            firmware = parse_version(transcripts.COMPOSITIONS[name]["system version"][0])
            self.assertEqual(name, firmware.name)
            self.assertEqual({"system", "usb", "config"} | families,
                             {family for family in everything if firmware.has(family)}, name)
            self.assertEqual(links, [link.type for link in firmware.links], name)

    def test_the_version_line_gives_the_source_revision(self) -> None:
        firmware = parse_version(transcripts.SWITCH_INTERNAL_T1S["system version"][0])
        self.assertEqual((transcripts.REVISION, False, "2026-11-08", "20:06:56"),
                         (firmware.revision, firmware.dirty, firmware.date, firmware.time))

    def test_an_unknown_composition_or_another_line_is_refused(self) -> None:
        line = transcripts.SWITCH_INTERNAL_T1S["system version"][0]
        for wrong in (line.replace("switch_internal_t1s", "switch_t1l_t2s"),
                      line.replace("dirty=0", "dirty=unknown"),
                      "system version Aug 18 2026 22:55:02"):
            with self.subTest(line=wrong), self.assertRaises(ProtocolError):
                parse_version(wrong)

    def test_later_version_fields_are_ignored_and_a_newer_console_asks_for_an_update(self) -> None:
        line = transcripts.SWITCH_INTERNAL_T1S["system version"][0]
        self.assertEqual("switch_internal_t1s", parse_version(line + " build=7").name)
        self.assertEqual("switch_internal_t1s", parse_version(line.replace(" api=1", "")).name)
        with self.assertRaisesRegex(ProtocolError, "update spenetctl"):
            parse_version(line.replace("api=1", "api=2"))

    def test_a_missing_family_is_unsupported(self) -> None:
        firmware = parse_version(transcripts.BRIDGE_RMII_T1L["system version"][0])
        with self.assertRaisesRegex(UnsupportedError, "bridge_rmii_t1l has no switch"):
            firmware.require("switch")
        with self.assertRaisesRegex(UnsupportedError, "no T1S link"):
            firmware.require_link("t1s")
        self.assertEqual(1, firmware.require_link("t1l").port)


class ConfigMacTest(unittest.TestCase):
    def test_the_three_addresses_stay_apart(self) -> None:
        block = parse_config_mac([
            "config mac factory 10:20:30:a2:28:e7",
            "config mac effective 10:20:30:A2:28:E7",
            "config mac source factory",
            "config mac override address=02:00:00:00:00:cd scope=global",
            "config mac next-boot address=02:00:00:00:00:CD source=settings",
        ])
        self.assertEqual("10:20:30:A2:28:E7", block["factory"])
        self.assertEqual({"configured": True, "address": "02:00:00:00:00:CD", "scope": "global"},
                         block["override"])
        self.assertEqual({"address": "02:00:00:00:00:CD", "source": "settings"}, block["next_boot"])

    def test_a_malformed_block_is_refused(self) -> None:
        good = transcripts.COMMON["config mac"][:-1]
        for index, line in ((3, "config mac override 02:00:00:00:00:01 local"),
                            (4, "config mac next-boot 10:20:30:A2:28:E7 factory"),
                            (0, "config factory 10:20:30:A2:28:E7")):
            reply = list(good)
            reply[index] = line
            with self.subTest(line=line), self.assertRaises(ProtocolError):
                parse_config_mac(reply)
        with self.assertRaisesRegex(ProtocolError, "missing 'next-boot'"):
            parse_config_mac(good[:-1])


class DiscoveryTest(unittest.TestCase):
    def test_connect_reads_the_version_and_the_addresses(self) -> None:
        factory = Factory()
        with discovery(factory, []).connect("/dev/fake0") as connection:
            info = connection.info
            self.assertEqual("102030A228E7", info.id)
            self.assertEqual(("factory", "switch_internal_t1s"), (info.mac_source, info.firmware.name))
        self.assertTrue(factory.instances[0].closed)
        self.assertEqual([b"!system version\n", b"!config mac\n"], factory.instances[0].writes)

    def test_macos_needs_an_explicit_port(self) -> None:
        with patch("spenet.model.sys.platform", "darwin"):
            with self.assertRaisesRegex(DiscoveryError, "--port"):
                Discovery().paths()

    def test_host_interfaces_are_found_by_address(self) -> None:
        with patch("spenet.model.os.listdir", return_value=["lo", "enx102030a228e7"]), \
                patch("builtins.open", mock_open(read_data="10:20:30:a2:28:e7\n")):
            self.assertEqual(("enx102030a228e7", "lo"), host_interfaces_for_mac("10:20:30:A2:28:E7"))

    def test_an_empty_selector_never_falls_through_to_another_device(self) -> None:
        factory = Factory()
        for selector in ({"explicit_port": ""}, {"identity": ""}, {"identity": "  "}):
            arguments = {"explicit_port": None, "identity": None, "env_port": "/dev/env0", **selector}
            with self.subTest(selector=selector), self.assertRaisesRegex(DiscoveryError, "cannot be empty"):
                discovery(factory, ["/dev/fake0"]).select(**arguments)
        self.assertEqual([], factory.instances)

    def test_an_unknown_identity_is_not_found(self) -> None:
        with self.assertRaisesRegex(DiscoveryError, "no Macaron matches"):
            discovery(Factory(), ["/dev/fake0"]).select(explicit_port=None, identity="not-a-mac",
                                                        env_port=None)

    def test_the_usb_serial_selects_a_port_without_opening_the_others(self) -> None:
        factory = Factory()
        hints = {"/dev/fake0": "102030FA3B32", "/dev/fake1": "102030A228E7"}
        with patch("spenet.model.usb_serial_hint", side_effect=lambda path: hints[path]):
            with discovery(factory, list(hints)).select(
                    explicit_port=None, identity="102030a228e7", env_port=None) as connection:
                self.assertEqual("/dev/fake1", connection.info.port)
        self.assertEqual(["/dev/fake1"], [item.path for item in factory.instances])

    def test_an_address_end_shared_by_a_usb_serial_and_a_running_address_is_ambiguous(self) -> None:
        # Board A's factory address and board B's running address end alike.
        class Running(Factory):
            def __call__(self, path: str) -> ScriptedTransport:
                replies = dict(transcripts.SWITCH_INTERNAL_T1S)
                if path == "/dev/fake1":
                    replies["config mac"] = [
                        line.replace(f"effective {transcripts.FACTORY}", "effective 02:00:00:00:28:E7")
                        .replace(transcripts.FACTORY, "10:20:30:FA:3B:32")
                        for line in replies["config mac"]]
                instance = ScriptedTransport(path, transcripts.wire(replies))
                self.instances.append(instance)
                return instance

        factory = Running()
        hints = {"/dev/fake0": "102030A228E7", "/dev/fake1": "102030FA3B32"}
        with patch("spenet.model.usb_serial_hint", side_effect=lambda path: hints[path]):
            with self.assertRaisesRegex(DiscoveryError, "ambiguous"):
                discovery(factory, list(hints)).select(
                    explicit_port=None, identity="28:E7", env_port=None)
        self.assertTrue(all(instance.closed for instance in factory.instances))

    def test_an_address_suffix_selects_among_probed_devices(self) -> None:
        factory = Factory({"/dev/fake0": "10:20:30:FA:3B:32"})
        with discovery(factory, ["/dev/fake0", "/dev/fake1"]).select(
                explicit_port=None, identity="FA3B32", env_port=None) as connection:
            self.assertEqual("/dev/fake0", connection.info.port)
        # Each candidate was opened once; the one selected was not reopened.
        self.assertEqual(2, len(factory.instances))
        self.assertTrue(all(instance.closed for instance in factory.instances))

    def test_several_devices_need_a_selector(self) -> None:
        factory = Factory({"/dev/fake1": "10:20:30:FA:3B:32"})
        with self.assertRaisesRegex(DiscoveryError, "several Macaron devices"):
            discovery(factory, ["/dev/fake0", "/dev/fake1"]).select(
                explicit_port=None, identity=None, env_port=None)
        self.assertTrue(all(instance.closed for instance in factory.instances))

    def test_auto_selection_refuses_while_another_console_is_busy(self) -> None:
        factory = Factory()

        class Busy(Discovery):
            def connect(self, path, *, timeout=None):
                if path == "/dev/fake1":
                    raise PortBusyError("console already in use: /dev/fake1")
                return super().connect(path, timeout=timeout)

        busy = Busy(timeout=2.0, transport_type=factory)
        busy.paths = lambda: ["/dev/fake0", "/dev/fake1"]
        with self.assertRaisesRegex(DiscoveryError, "cannot safely auto-select"):
            busy.select(explicit_port=None, identity=None, env_port=None)
        self.assertTrue(factory.instances[0].closed)

    def test_list_probes_ports_concurrently_and_keeps_their_order(self) -> None:
        barrier = threading.Barrier(2, timeout=1.0)

        class Waiting(ScriptedTransport):
            def open(self) -> None:
                barrier.wait()

        def factory(path: str) -> ScriptedTransport:
            return Waiting(path, transcripts.wire(transcripts.SWITCH_INTERNAL_T1S))

        devices, failures = Discovery(timeout=2.0, transport_type=factory).list(
            ["/dev/fake0", "/dev/fake1"])
        self.assertEqual({}, failures)
        self.assertEqual(["/dev/fake0", "/dev/fake1"], [device.port for device in devices])

    def test_a_console_that_refuses_the_identity_is_a_failed_candidate(self) -> None:
        def factory(path: str) -> ScriptedTransport:
            replies = dict(transcripts.SWITCH_INTERNAL_T1S)
            if path == "/dev/fake1":
                replies["config mac"] = ["config err unknown"]
            return ScriptedTransport(path, transcripts.wire(replies))

        devices, failures = Discovery(timeout=2.0, transport_type=factory).list(
            ["/dev/fake0", "/dev/fake1"])
        self.assertEqual(["/dev/fake0"], [device.port for device in devices])
        self.assertEqual("config mac: unknown", failures["/dev/fake1"])

    @unittest.skipIf(sys.platform == "win32", "POSIX transport")
    def test_a_port_that_is_not_a_tty_costs_only_itself(self) -> None:
        good = Factory()

        def factory(path: str):
            return PosixSerialTransport(path) if path == os.devnull else good(path)

        devices, failures = Discovery(timeout=2.0, transport_type=factory).list(
            [os.devnull, "/dev/fake0"])
        self.assertEqual(["/dev/fake0"], [device.port for device in devices])
        self.assertIn("cannot configure", failures[os.devnull])

    def test_auto_discovery_probes_briefly_but_a_named_port_gets_the_full_timeout(self) -> None:
        seen: list[float | None] = []

        class Recording(Discovery):
            def paths(self):
                return ["/dev/ttyACM0", "/dev/ttyACM1"]

            def connect(self, path, *, timeout=None):
                seen.append(timeout)
                raise TransportError(f"{path}: nothing there")

        Recording(timeout=30.0).list()
        self.assertEqual([0.35, 0.35], seen)
        seen.clear()
        Recording(timeout=0.05).list()
        self.assertEqual([0.05, 0.05], seen)
        seen.clear()
        with self.assertRaises(TransportError):
            Recording(timeout=30.0).select(explicit_port="/dev/ttyACM7", identity=None, env_port=None)
        self.assertEqual([None], seen)


if __name__ == "__main__":
    unittest.main()
