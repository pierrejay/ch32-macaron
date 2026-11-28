"""Exporting and importing a configuration file."""

from __future__ import annotations

import json
import os
from pathlib import Path
import tempfile
import unittest

from spenet.config_file import load_document, validate_document
from spenet.protocol import CommandValidationError
from tests import transcripts
from tests.simulated import SimulatedDevice
from tests.support import device, run, run_json, sent

FIXTURES = Path(__file__).resolve().parent / "fixtures"


class FileTest(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"))
        self.addCleanup(self.directory.cleanup)

    def path(self, name: str = "settings.json") -> str:
        return os.path.join(self.directory.name, name)

    def write(self, settings: dict, name: str = "settings.json", version: int = 2) -> str:
        with open(self.path(name), "w", encoding="utf-8") as handle:
            json.dump({"format": "spenetctl-config", "version": version, "settings": settings}, handle)
        return self.path(name)

    def exported(self, transport) -> dict:
        status, _out, err = run(["config", "export", self.path("exported.json"), "--force"], transport)
        self.assertEqual(0, status, err)
        with open(self.path("exported.json"), encoding="utf-8") as handle:
            return json.load(handle)


class ExportTest(FileTest):
    def test_export_holds_the_settings_of_this_composition(self) -> None:
        document = self.exported(SimulatedDevice())
        self.assertEqual({"format": "spenetctl-config", "version": 2}, {k: document[k] for k in ("format", "version")})
        settings = document["settings"]
        self.assertEqual([{"name": "usb", "forwards_to": ["t1l[0]", "t1s[0]"], "mirrors_to": []},
                          {"name": "t1l[0]", "forwards_to": ["usb"], "mirrors_to": []},
                          {"name": "t1s[0]", "forwards_to": ["usb"], "mirrors_to": []}],
                         settings["switch"]["ports"])
        self.assertEqual({"enabled": True, "node_id": 1, "node_count": 3, "to_timer": 24,
                          "burst_count": 0, "burst_timer": 128}, settings["t1s"]["plca"])
        # A relay never commanded has no position to restore.
        self.assertNotIn("termination", settings["t1s"])
        self.assertEqual({"autoneg": True, "role": "auto", "level_vpp": "1.0"}, settings["t1l"])
        self.assertNotIn("mac", settings)

    def test_a_stored_address_is_exported_with_the_factory_one(self) -> None:
        transport = SimulatedDevice()
        transport.override = ("02:00:00:00:00:01", "local")
        self.assertEqual({"factory_address": transcripts.FACTORY, "address": "02:00:00:00:00:01",
                          "allow_global": False}, self.exported(transport)["settings"]["mac"])

    def test_a_bridge_exports_its_link_settings_only(self) -> None:
        settings = self.exported(SimulatedDevice("bridge_rmii_t1l"))["settings"]
        self.assertEqual({"t1l"}, set(settings))
        status, _out, err = run(["config", "export", self.path("none.json")], device(transcripts.BRIDGE_INTERNAL))
        self.assertEqual(4, status)
        self.assertIn("no settings to export", err)
        self.assertFalse(os.path.exists(self.path("none.json")))

    def test_an_existing_file_is_kept_without_force(self) -> None:
        Path(self.path()).write_text("keep", encoding="utf-8")
        status, _out, err = run(["config", "export", self.path()], device())
        self.assertEqual(2, status)
        self.assertIn("--force", err)
        self.assertEqual("keep", Path(self.path()).read_text(encoding="utf-8"))


class ImportTest(FileTest):
    def import_(self, transport, path: str, *options: str):
        return run_json(["config", "import", path, *options], transport)

    def test_a_changed_file_is_applied_read_back_and_saved(self) -> None:
        source = SimulatedDevice()
        source.masks, source.term = [7, 7, 7], 2
        source.plca.update(btimer=200, bcount=1)
        source.t1l = {"an": 0, "role": "forced-master", "level": "2.4"}
        path = self.path("source.json")
        run(["config", "export", path], source)

        target = SimulatedDevice()
        status, payload, err = self.import_(target, path)
        self.assertEqual(0, status, err)
        result = payload["result"]
        self.assertEqual(["applied"] * 4, [block["result"] for block in result["blocks"]])
        self.assertEqual((True, False, True, "ok"), (result["saved"], result["partial"], result["applied"],
                                                     result["save_result"]))
        self.assertEqual(([7, 7, 7], 2, 200), (target.masks, target.term, target.plca["btimer"]))
        self.assertEqual("forced-master", target.t1l["role"])
        self.assertIn("switch forward 1 2 1", sent(target))
        self.assertEqual(1, target.saves)

    def test_importing_the_current_settings_changes_nothing(self) -> None:
        transport = SimulatedDevice()
        path = self.path("same.json")
        run(["config", "export", path], transport)
        status, payload, _err = self.import_(transport, path)
        self.assertEqual(0, status)
        self.assertFalse(payload["result"]["applied"])
        self.assertEqual(["verify the already matching configuration"], payload["result"]["changes"])
        changes = [c for c in sent(transport) if c.split()[0] in ("switch", "term") or "set" in c]
        self.assertEqual([], changes)

    def test_a_follower_without_node_count_imports_once_and_then_matches(self) -> None:
        path = self.write({"t1s": {"plca": {"enabled": True, "node_id": 9, "node_count": None}}})
        transport = SimulatedDevice()
        status, _payload, err = self.import_(transport, path)
        self.assertEqual(0, status, err)
        sets = [c for c in sent(transport) if c.startswith("t1s plca set")]
        # Values left out of the file are the firmware defaults.
        self.assertEqual(["t1s plca set en=1 id=9 nodes=8 totmr=32 bcount=0 btimer=128"], sets)
        status, payload, err = self.import_(transport, path)
        self.assertEqual(0, status, err)
        self.assertFalse(payload["result"]["applied"])
        self.assertEqual(sets, [c for c in sent(transport) if c.startswith("t1s plca set")])

    def test_plca_off_keeps_its_values_on_export_and_an_old_off_block_keeps_the_device_values(self) -> None:
        transport = SimulatedDevice()
        transport.plca = {"en": 0, "id": 3, "nodes": 5, "totmr": 24, "bcount": 0, "btimer": 128}
        document = self.exported(transport)
        self.assertEqual({"enabled": False, "node_id": 3, "node_count": 5, "to_timer": 24,
                          "burst_count": 0, "burst_timer": 128}, document["settings"]["t1s"]["plca"])
        transport = SimulatedDevice()  # PLCA on: id 1, 3 nodes, to-timer 24
        status, _payload, err = self.import_(transport, self.write({"t1s": {"plca": {"enabled": False}}}))
        self.assertEqual(0, status, err)
        self.assertIn("t1s plca set en=0 id=1 nodes=3 totmr=24 bcount=0 btimer=128", sent(transport))

    def test_a_partial_off_block_keeps_the_device_values_it_does_not_name(self) -> None:
        transport = SimulatedDevice()  # PLCA on: id 1, 3 nodes, to-timer 24
        path = self.write({"t1s": {"plca": {"enabled": False, "to_timer": 40}}})
        status, _payload, err = self.import_(transport, path)
        self.assertEqual(0, status, err)
        self.assertIn("t1s plca set en=0 id=1 nodes=3 totmr=40 bcount=0 btimer=128", sent(transport))

    def test_a_partial_block_refused_with_the_device_values_writes_nothing(self) -> None:
        transport = SimulatedDevice()
        transport.plca = {"en": 0, "id": 3, "nodes": 5, "totmr": 32, "bcount": 0, "btimer": 100}
        # The switch block comes before PLCA: it must not be written either.
        ports = [{"name": "usb", "forwards_to": ["t1l[0]"], "mirrors_to": []},
                 {"name": "t1l[0]", "forwards_to": ["usb"], "mirrors_to": []},
                 {"name": "t1s[0]", "forwards_to": ["usb"], "mirrors_to": []}]
        path = self.write({"switch": {"ports": ports},
                           "t1s": {"plca": {"enabled": False, "burst_count": 2},
                                   "termination": "on"}})
        status, payload, _err = self.import_(transport, path)
        self.assertEqual(2, status)
        self.assertIn("burst timer", payload["error"]["message"])
        written = [c for c in sent(transport) if c.split()[0] in ("switch", "term") or "set" in c]
        self.assertEqual([], written)
        self.assertNotIn("config save", sent(transport))
        self.assertEqual((0, 0), (transport.term, transport.saves))

    def test_dry_run_changes_nothing(self) -> None:
        path = self.write({"t1s": {"termination": "on"}})
        transport = SimulatedDevice()
        status, payload, _err = self.import_(transport, path, "--dry-run")
        self.assertEqual(0, status)
        self.assertEqual(["set T1S termination on", "save and verify the resulting configuration"],
                         payload["result"]["changes"])
        self.assertEqual(0, transport.term)
        self.assertNotIn("config save", sent(transport))

    def test_a_refused_block_is_put_back_and_the_others_are_kept(self) -> None:
        path = self.write({"t1s": {"plca": {"enabled": False}, "termination": "on"}})
        transport = SimulatedDevice(refuse={"t1s plca set en=0": "t1s plca set err busy partial=0 register=0x0000"})
        status, payload, err = self.import_(transport, path)
        self.assertEqual(7, status)
        self.assertIn("some blocks failed", payload["error"]["message"])
        blocks = {block["block"]: block for block in payload["result"]["blocks"]}
        self.assertEqual("restored", blocks["plca"]["result"])
        self.assertIn("busy", blocks["plca"]["error"])
        self.assertEqual("applied", blocks["termination"]["result"])
        self.assertEqual((2, 1), (transport.term, transport.plca["en"]))
        self.assertEqual(1, transport.saves)

    def test_blocks_this_device_cannot_take_are_skipped(self) -> None:
        path = self.write({"switch": {"ports": [{"name": "usb", "forwards_to": ["t1s[0]"]},
                                                {"name": "t1s[0]", "forwards_to": ["usb"]}]},
                           "t1l": {"autoneg": True, "role": "auto", "level_vpp": "2.4"},
                           "t1s": {"termination": "off"},
                           "mac": {"factory_address": "10:20:30:00:00:01", "address": "02:00:00:00:00:02"}})
        transport = SimulatedDevice("bridge_spi_t1s")
        status, payload, err = self.import_(transport, path)
        self.assertEqual(0, status, err)
        compatibility = {item["path"]: item for item in payload["result"]["compatibility"]}
        self.assertEqual("skipped", compatibility["settings.switch"]["result"])
        self.assertIn("no T1L link", compatibility["settings.t1l"]["reason"])
        self.assertIn("belongs to another device", compatibility["settings.mac"]["reason"])
        self.assertEqual("read back and verified", compatibility["settings.t1s.termination"]["reason"])
        self.assertEqual(1, transport.term)
        status, _payload, err = self.import_(SimulatedDevice("bridge_spi_t1s"), path, "--strict")
        self.assertEqual(2, status)

    def test_nothing_applicable(self) -> None:
        path = self.write({"t1l": {"autoneg": True, "role": "auto", "level_vpp": "1.0"}})
        transport = device(transcripts.BRIDGE_INTERNAL)
        status, payload, _err = self.import_(transport, path)
        self.assertEqual(0, status)
        self.assertTrue(payload["result"]["nothing_applicable"])
        self.assertNotIn("config save", sent(transport))

    def test_a_mac_address_for_this_device_is_stored(self) -> None:
        path = self.write({"mac": {"factory_address": transcripts.FACTORY.lower(), "address": "02:00:00:00:00:02"}})
        transport = SimulatedDevice()
        status, payload, err = self.import_(transport, path)
        self.assertEqual(0, status, err)
        self.assertEqual(("02:00:00:00:00:02", "local"), transport.override)
        self.assertIn("takes effect at the next start", " ".join(payload["warnings"]))

    def test_older_files_stay_readable(self) -> None:
        for name, composition in (("config-v1-switch.json", "switch_t1l_t1s"),
                                  ("config-v1-bridge-t1l.json", "bridge_rmii_t1l"),
                                  ("config-v1-bridge-t1s.json", "bridge_spi_t1s")):
            with self.subTest(name=name):
                status, payload, err = self.import_(SimulatedDevice(composition), str(FIXTURES / name))
                self.assertEqual(0, status, err)
        status, payload, _err = self.import_(SimulatedDevice(), str(FIXTURES / "config-v1-switch.json"))
        notes = {item["path"]: item for item in payload["result"]["compatibility"]}
        self.assertEqual("ignored", notes["settings.switch.mac_move_threshold_per_second"]["result"])
        status, payload, _err = self.import_(SimulatedDevice(), str(FIXTURES / "config-v1-switch.json"),
                                             "--strict")
        self.assertEqual(2, status)
        self.assertIn("no MAC-move monitor", payload["error"]["message"])

    def test_an_interrupted_import_says_what_is_known(self) -> None:
        class Lost(SimulatedDevice):
            def answer(self, command):
                return None if command == "config save" else super().answer(command)

        path = self.write({"t1s": {"termination": "on"}})
        transport = Lost()
        # No reply to `config save`: the session is lost after the change.
        transport.responses.pop(b"!config save\n")
        status, payload, _err = self.import_(transport, path, "--timeout", "0.05")
        self.assertEqual(7, status)
        self.assertIn("import interrupted", payload["error"]["message"])


class ValidationTest(FileTest):
    def test_invalid_values_refuse_the_whole_file_before_the_device_is_opened(self) -> None:
        cases = [
            ({"t1s": {"plca": {"enabled": True, "node_id": 0, "node_count": 3, "burst_count": 1,
                               "burst_timer": 100}}}, "at least 128"),
            ({"t1s": {"plca": {"enabled": False, "burst_count": 1, "burst_timer": 64}}}, "at least 128"),
            ({"t1s": {"termination": "maybe"}}, "'on' or 'off'"),
            ({"t1l": {"autoneg": False, "role": "auto", "level_vpp": "1.0"}}, "forced"),
            ({"t1l": {"autoneg": True, "role": "auto", "level_vpp": "3.0"}}, "level_vpp"),
            ({"switch": {"ports": [{"name": "usb", "forwards_to": ["t1s[0]"]}]}}, "unknown target"),
            ({"mac": {"factory_address": transcripts.FACTORY, "address": "01:00:00:00:00:01"}}, "multicast"),
        ]
        for settings, message in cases:
            with self.subTest(settings=settings):
                status, out, err = run(["config", "import", self.write(settings)], device())
                self.assertEqual(2, status)
                self.assertIn(message, err)
                self.assertEqual("", out)

    def test_a_file_that_is_not_a_configuration(self) -> None:
        Path(self.path("bad.json")).write_bytes(b"\xff\xfe")
        for content, message in ((None, "not valid UTF-8"), ("{", "invalid JSON"),
                                 ('{"format": "other", "version": 1, "settings": {}}', "format must be")):
            if content is not None:
                Path(self.path("bad.json")).write_text(content, encoding="utf-8")
            with self.subTest(message=message), self.assertRaisesRegex(CommandValidationError, message):
                load_document(self.path("bad.json"))

    def test_unknown_and_incomplete_parts_are_reported_unless_strict(self) -> None:
        document = {"format": "spenetctl-config", "version": 3, "future": 1, "settings": {
            "t1l": {"autoneg": True}, "t1s": {"plca": {"enabled": True, "node_id": 0}}}}
        report: list = []
        validate_document(document, strict=False, report=report)
        self.assertEqual({}, document["settings"])
        self.assertEqual({"configuration.future", "configuration.version", "settings.t1l", "settings.t1s.plca"},
                         {item["path"] for item in report})
        with self.assertRaises(CommandValidationError):
            validate_document({"format": "spenetctl-config", "version": 3, "settings": {}}, strict=True)


if __name__ == "__main__":
    unittest.main()
