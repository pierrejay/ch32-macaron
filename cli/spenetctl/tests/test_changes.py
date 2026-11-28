"""Commands that change the device: what is sent, what is checked, what is reported."""

from __future__ import annotations

import unittest

from tests import transcripts
from tests.simulated import SimulatedDevice
from tests.support import ScriptedTransport, device, run, run_json, sent


def silent(command: str) -> ScriptedTransport:
    """A device that does not answer `command`."""

    replies = transcripts.wire(transcripts.SWITCH_INTERNAL_T1S)
    replies.pop(f"!{command}\n".encode(), None)
    return ScriptedTransport("/dev/fake0", replies)


class SwitchChangeTest(unittest.TestCase):
    def test_mode_reports_what_the_firmware_applied(self) -> None:
        transport = SimulatedDevice()
        status, out, err = run(["switch", "mode", "transparent"], transport)
        self.assertEqual(0, status)
        self.assertEqual("Mode:     transparent\n", out)
        self.assertIn("note: saved automatically", err)
        self.assertEqual("switch mode transparent", sent(transport)[-1])
        self.assertEqual([7, 7, 7], transport.masks)

    def test_isolate_sends_the_flag_and_may_leave_a_custom_mode(self) -> None:
        transport = SimulatedDevice()
        status, payload, _err = run_json(["switch", "isolate", "0", "2", "on"], transport)
        self.assertEqual(0, status)
        self.assertEqual({"port_a": 0, "port_b": 2, "isolated": True}, payload["result"])
        self.assertEqual("switch isolate 0 2 1", sent(transport)[-1])
        self.assertEqual("custom", transport.mode())

    def test_a_refusal_or_an_odd_reply_is_reported(self) -> None:
        refused = SimulatedDevice(refuse={"switch isolate": "switch isolate err arg"})
        status, payload, _err = run_json(["switch", "isolate", "0", "1", "off"], refused)
        self.assertEqual((2, "arg"), (status, payload["error"]["reason"]))
        odd = SimulatedDevice(refuse={"switch isolate": "switch isolate 0 2 1 ok"})
        status, _out, err = run(["switch", "isolate", "0", "1", "off"], odd)
        self.assertEqual(6, status)
        self.assertIn("unexpected response", err)

    def test_a_change_is_never_sent_twice_after_a_timeout(self) -> None:
        transport = silent("switch mode monitor")
        status, _out, err = run(["--timeout", "0.05", "switch", "mode", "monitor"], transport)
        self.assertEqual(5, status)
        self.assertIn("timeout", err)
        self.assertEqual(1, sent(transport).count("switch mode monitor"))


class PlcaChangeTest(unittest.TestCase):
    def test_enable_sends_the_given_values_and_verifies_the_read_back(self) -> None:
        transport = SimulatedDevice()
        status, out, err = run(["t1s", "plca", "enable", "--node-id", "2", "--node-count", "4",
                                "--burst-count", "1", "--burst-timer", "200"], transport)
        self.assertEqual(0, status, err)
        # The to-timer not given keeps its current value.
        self.assertIn("t1s plca set en=1 id=2 nodes=4 totmr=24 bcount=1 btimer=200", sent(transport))
        self.assertEqual("t1s plca", sent(transport)[-1])
        self.assertIn("PLCA:       enabled, read back and verified", out)
        self.assertIn("Configured: on id=2 nodes=4 to-timer=24 burst=1/200", out)
        self.assertIn("note: every node of the segment needs a different node ID", err)

    def test_a_follower_needs_no_node_count(self) -> None:
        transport = SimulatedDevice()
        status, _out, err = run(["t1s", "plca", "enable", "--node-id", "9"], transport)
        self.assertEqual(0, status, err)
        self.assertIn("t1s plca set en=1 id=9 nodes=3 totmr=24 bcount=0 btimer=128", sent(transport))

    def test_a_follower_becoming_coordinator_needs_a_count_a_coordinator_keeps_its_own(self) -> None:
        transport = SimulatedDevice()
        status, _out, err = run(["t1s", "plca", "enable", "--node-id", "0"], transport)
        self.assertEqual(2, status)
        self.assertIn("needs --node-count", err)
        self.assertFalse(any(c.startswith("t1s plca set") for c in sent(transport)))
        transport.plca = {"en": 1, "id": 0, "nodes": 12, "totmr": 24, "bcount": 0, "btimer": 128}
        status, _out, err = run(["t1s", "plca", "enable", "--node-id", "0", "--to-timer", "32"],
                                transport)
        self.assertEqual(0, status, err)
        self.assertIn("t1s plca set en=1 id=0 nodes=12 totmr=32 bcount=0 btimer=128", sent(transport))

    def test_disable_keeps_the_other_values_for_the_next_enable(self) -> None:
        transport = SimulatedDevice()
        status, payload, _err = run_json(["t1s", "plca", "disable"], transport)
        self.assertEqual(0, status)
        self.assertIn("t1s plca set en=0 id=1 nodes=3 totmr=24 bcount=0 btimer=128", sent(transport))
        self.assertFalse(payload["result"]["desired"]["enabled"])
        self.assertEqual(24, payload["result"]["desired"]["to_timer"])

    def test_refusals_keep_their_reason(self) -> None:
        busy = SimulatedDevice(refuse={"t1s plca set": "t1s plca set err busy partial=0 register=0x0000"})
        status, payload, _err = run_json(["t1s", "plca", "disable"], busy)
        self.assertEqual((6, "busy"), (status, payload["error"]["reason"]))
        # Only the read before the change: no verification after a refusal.
        self.assertEqual(1, sent(busy).count("t1s plca"))
        self.assertTrue(sent(busy)[-1].startswith("t1s plca set"))
        invalid = SimulatedDevice(refuse={"t1s plca set": "t1s err arg"})
        self.assertEqual(2, run(["t1s", "plca", "disable"], invalid)[0])

    def test_a_value_the_firmware_did_not_keep_fails_verification(self) -> None:
        class Forgetful(SimulatedDevice):
            def answer(self, command):
                lines = super().answer(command)
                if command.startswith("t1s plca set"):
                    self.plca["btimer"] = 128
                return lines

        status, _out, err = run(["t1s", "plca", "enable", "--node-id", "0", "--node-count", "2",
                                 "--burst-timer", "150"], Forgetful())
        self.assertEqual(7, status)
        self.assertIn("did not keep the requested PLCA configuration", err)

    def test_registers_that_differ_fail_verification(self) -> None:
        replies = {**transcripts.SWITCH_INTERNAL_T1S,
                   "t1s plca set en=0 id=1 nodes=3 totmr=24 bcount=0 btimer=128": ["t1s plca set applied id=3"]}
        status, _out, err = run(["t1s", "plca", "disable"], device(replies))
        # The scripted read-back still shows PLCA on.
        self.assertEqual(7, status)
        self.assertIn("did not keep", err)


class TerminationChangeTest(unittest.TestCase):
    def test_on_and_off(self) -> None:
        transport = SimulatedDevice()
        status, out, err = run(["t1s", "termination", "on"], transport)
        self.assertEqual(0, status)
        self.assertEqual("Termination: on (relay pulsed for 20 ms)\n", out)
        self.assertIn("only the two ends of the cable", err)
        status, payload, _err = run_json(["t1s", "termination", "off"], transport)
        self.assertEqual({"commanded": "off", "pulse_ms": 20}, payload["result"]["termination"])
        self.assertEqual(1, transport.term)

    def test_a_relay_still_pulsing_refuses(self) -> None:
        transport = SimulatedDevice(refuse={"term on": "term on err busy"})
        self.assertEqual(6, run(["t1s", "termination", "on"], transport)[0])

    def test_a_device_without_relay(self) -> None:
        transport = device(transcripts.BRIDGE_RMII_T1L)
        self.assertEqual(4, run(["t1s", "termination", "on"], transport)[0])
        self.assertNotIn("term on", sent(transport))


class T1lChangeTest(unittest.TestCase):
    def test_set_is_applied_and_read_back(self) -> None:
        transport = SimulatedDevice("bridge_rmii_t1l")
        status, out, _err = run(["t1l", "config", "set", "--autoneg", "off", "--role", "forced-slave",
                                 "--level", "2.4"], transport)
        self.assertEqual(0, status)
        self.assertIn("t1l config set an=0 role=forced-slave level=2.4", sent(transport))
        self.assertIn("Applied   autoneg off, role forced-slave, level 2.4 Vpp", out)
        self.assertIn("local transmit level", out)

    def test_one_volt_only_is_sent_and_shown(self) -> None:
        transport = SimulatedDevice("bridge_rmii_t1l")
        status, out, err = run(["t1l", "config", "set", "--autoneg", "on", "--role", "auto",
                                "--level", "1.0-only"], transport)
        self.assertEqual(0, status, err)
        self.assertIn("t1l config set an=1 role=auto level=1.0-only", sent(transport))
        self.assertIn("level 1.0 Vpp only", out)

    def test_a_read_back_that_differs_fails(self) -> None:
        replies = {**transcripts.BRIDGE_RMII_T1L,
                   "t1l config set an=1 role=preferred-master level=2.4": ["t1l config set ok"]}
        status, _out, err = run(["t1l", "config", "set", "--autoneg", "on", "--role", "preferred-master",
                                 "--level", "2.4"], device(replies))
        self.assertEqual(7, status)
        self.assertIn("differs", err)

    def test_an_invalid_combination_is_the_firmware_refusal(self) -> None:
        transport = SimulatedDevice("bridge_rmii_t1l", refuse={"t1l config set": "t1l config set err invalid"})
        status, payload, _err = run_json(["t1l", "config", "set", "--autoneg", "on", "--role", "auto",
                                          "--level", "1.0"], transport)
        self.assertEqual((6, "invalid"), (status, payload["error"]["reason"]))


class ConfigChangeTest(unittest.TestCase):
    def test_save_checks_that_nothing_is_left_unsaved(self) -> None:
        transport = SimulatedDevice()
        run(["switch", "mode", "monitor"], transport)
        status, out, _err = run(["config", "save"], transport)
        self.assertEqual(0, status)
        self.assertIn("Save:        ok", out)
        self.assertIn("Flash:       written", out)
        status, payload, _err = run_json(["config", "save"], transport)
        self.assertEqual(("unchanged", False), (payload["result"]["result"],
                                                payload["result"]["write_performed"]))

    def test_save_fails_when_settings_stay_unsaved(self) -> None:
        replies = {**transcripts.SWITCH_INTERNAL_T1S, "config save": ["config save ok"],
                   "config status": [line.replace("unsaved 0", "unsaved 1")
                                     for line in transcripts.COMMON["config status"]]}
        status, _out, err = run(["config", "save"], device(replies))
        self.assertEqual(7, status)
        self.assertIn("still unsaved", err)

    def test_save_refusals(self) -> None:
        for reply, status in (("config save err flash", 7), ("config save err rescan-required", 6),
                              ("config save err", 6), ("config save done", 6)):
            with self.subTest(reply=reply):
                transport = device({**transcripts.SWITCH_INTERNAL_T1S, "config save": [reply]})
                self.assertEqual(status, run(["config", "save"], transport)[0])

    def test_erase(self) -> None:
        transport = device()
        status, out, _err = run(["config", "erase", "--yes"], transport)
        self.assertEqual(0, status)
        self.assertIn("stay until the next start", out)
        self.assertEqual("config erase", sent(transport)[-1])


class MacChangeTest(unittest.TestCase):
    def test_set_stores_the_address_for_the_next_start(self) -> None:
        transport = SimulatedDevice()
        status, out, err = run(["config", "mac", "set", "02-12-34-56-78-9a"], transport)
        self.assertEqual(0, status)
        self.assertEqual("config mac set 02:12:34:56:78:9A", sent(transport)[-1])
        self.assertIn("Running:   10:20:30:A2:28:E7", out)
        self.assertIn("Next start: 02:12:34:56:78:9A", out)
        self.assertIn("unchanged until the next start", err)

    def test_a_global_address_needs_the_flag(self) -> None:
        transport = SimulatedDevice()
        status, _out, err = run(["config", "mac", "set", "10:20:30:00:00:01", "--allow-global"], transport)
        self.assertEqual(0, status)
        self.assertEqual("config mac set 10:20:30:00:00:01 global", sent(transport)[-1])
        self.assertIn("globally administered address accepted", err)

    def test_clear_and_its_verification(self) -> None:
        transport = SimulatedDevice()
        transport.override = ("02:00:00:00:00:01", "local")
        self.assertEqual(0, run(["config", "mac", "clear"], transport)[0])
        self.assertIsNone(transport.override)

        class Stubborn(SimulatedDevice):
            def answer(self, command):
                self.override = ("02:00:00:00:00:01", "local")
                return super().answer(command) if command != "config mac clear" else self._config_mac()

        status, _out, err = run(["config", "mac", "clear"], Stubborn())
        self.assertEqual(7, status)
        self.assertIn("still stores 02:00:00:00:00:01", err)

    def test_a_stored_address_that_differs_fails(self) -> None:
        class Wrong(SimulatedDevice):
            def answer(self, command):
                lines = super().answer(command)
                if command.startswith("config mac set"):
                    self.override = ("02:00:00:00:00:99", "local")
                    lines = self._config_mac()
                return lines

        status, _out, err = run(["config", "mac", "set", "02:00:00:00:00:01"], Wrong())
        self.assertEqual(7, status)
        self.assertIn("stored 02:00:00:00:00:99", err)

    def test_a_refusal(self) -> None:
        transport = SimulatedDevice(refuse={"config mac set": "config mac err invalid"})
        status, payload, _err = run_json(["config", "mac", "set", "02:00:00:00:00:01"], transport)
        self.assertEqual((6, "invalid"), (status, payload["error"]["reason"]))


class MaintenanceTest(unittest.TestCase):
    def test_reboot_fault_clear_and_counters_reset(self) -> None:
        for argv, command, text in ((["reboot", "--yes"], "system reboot", "Device restarting"),
                                    (["fault", "clear"], "system fault-clear", "was not restarted"),
                                    (["counters", "reset"], "reset", "Settings are unchanged")):
            with self.subTest(argv=argv):
                transport = device()
                status, out, _err = run(argv, transport)
                self.assertEqual(0, status)
                self.assertIn(text, out)
                self.assertEqual([command], sent(transport)[2:])

    def test_counters_reset_on_a_bridge_without_t1s(self) -> None:
        status, _out, _err = run(["counters", "reset"], device(transcripts.BRIDGE_INTERNAL))
        self.assertEqual(0, status)

    def test_a_refused_reboot(self) -> None:
        transport = device({**transcripts.SWITCH_INTERNAL_T1S, "system reboot": ["system reboot err busy"]})
        status, _out, err = run(["reboot", "--yes"], transport)
        self.assertEqual(6, status)
        self.assertIn("system reboot: busy", err)


if __name__ == "__main__":
    unittest.main()
