"""Read-only commands against the console replies of each composition."""

from __future__ import annotations

import unittest

from spenet.reports import decode_snr_db, parse_plca, parse_stats, parse_system_clock
from spenet.protocol import ProtocolError
from tests import transcripts
from tests.support import device, run, run_json, sent


def replaced(replies: dict[str, list[str]], command: str, old: str, new: str) -> dict[str, list[str]]:
    return {**replies, command: [line.replace(old, new) for line in replies[command]]}


class StatusTest(unittest.TestCase):
    def test_status_of_the_switch_with_the_internal_phy(self) -> None:
        status, out, err = run(["status"])
        self.assertEqual((0, ""), (status, err))
        for text in ("Device:   102030A228E7  switch_internal_t1s  2641c9259ebb (clean, 2026-11-08 20:06:56)",
                     "Health:   healthy",
                     "Clock:    OK  144 MHz (target 144)  hse=crystal src=pll-hse",
                     "System:   reset=software total=2 watchdog=0 (armed)",
                     "USB:      active; bus resets 1, suspends 0",
                     "Switch:   mode isolated",
                     "    0 (usb) <-> 1 (internal-10): allowed",
                     "    1 (internal-10) <-> 2 (t1s): blocked",
                     "  port 1  internal-10  up    rx=12 tx=2 drop=0 errors=0",
                     "  fdb     learned 2, aged 0, purges 0; flooded 0",
                     "T1S:      running  phy=0xbc0189a1",
                     "  PLCA    configured: on id=1 nodes=3 to-timer=24 burst=0/128",
                     "          PHY:        on id=1 nodes=3 beacon=seen",
                     "  Wire    0 bad FCS, 0 collisions, 0 jabbers; 0 lost by this board",
                     "ETHERNET: up  10M full",
                     "Config:   loaded, saved (slot 0, generation 5)",
                     "Error counters: none"):
            self.assertIn(text, out)
        # This board has no termination relay.
        self.assertNotIn("Term ", out)

    def test_t1s_wire_counters_are_shown_and_an_older_firmware_only_warns(self) -> None:
        replies = replaced(transcripts.SWITCH_INTERNAL_T1S, "t1s counters", "collisions 0",
                           "collisions 12")
        replies = replaced(replies, "t1s counters", "fcs-errors 0", "fcs-errors 1023")
        replies = replaced(replies, "t1s counters", "at-least none", "at-least fcs-errors")
        status, out, _err = run(["status"], device(replies))
        self.assertEqual(0, status)
        self.assertIn("  Wire    1023+ bad FCS, 12 collisions, 0 jabbers; 0 lost by this board", out)
        _status, payload, _err = run_json(["t1s", "status"], device(replies))
        self.assertEqual({"fcs_errors": 1023, "collisions": 12, "jabbers": 0, "rx_overflows": 0,
                          "at_least": ["fcs_errors"]}, payload["result"]["wire"])
        older = {**transcripts.SWITCH_INTERNAL_T1S, "t1s counters": ["t1s err unknown"]}
        status, out, err = run(["status"], device(older))
        self.assertEqual(0, status)
        self.assertNotIn("Wire", out)
        self.assertIn("t1s counters: command unknown to the firmware", out + err)

    def test_every_composition_reads_only_its_own_families(self) -> None:
        expected = {
            "switch_t1l_t1s": ["T1L:      up  10M full", "PHY DP83TD510E @0 id=0x20000181", "T1S:"],
            "bridge_rmii_t1l": ["Bridge:", "port 1  rmii-t1l", "T1L:      up"],
            "bridge_internal": ["Bridge:", "port 1  internal-10", "ETHERNET: up  10M full"],
            "bridge_spi_t1s": ["Bridge:", "port 1  t1s", "T1S:      running"],
        }
        for name, texts in expected.items():
            with self.subTest(name=name):
                transport = device(transcripts.COMPOSITIONS[name])
                status, out, err = run(["status"], transport)
                self.assertEqual((0, ""), (status, err))
                for text in texts:
                    self.assertIn(text, out)
                # Every command sent was scripted: nothing from another composition.
                replies = transcripts.COMPOSITIONS[name]
                self.assertTrue(set(sent(transport)) <= set(replies), set(sent(transport)) - set(replies))

    def test_json_status_is_one_document(self) -> None:
        status, payload, _err = run_json(["status"])
        result = payload["result"]
        self.assertEqual(0, status)
        self.assertEqual("healthy", result["health"]["overall"])
        self.assertEqual(["allowed", "allowed", "blocked"],
                         [pair["state"] for pair in result["switch"]["forwarding_pairs"]])
        self.assertEqual([0], result["switch"]["ports"][2]["forwards_to"])
        self.assertEqual({}, result["errors"])

    def test_problems_become_warnings_and_error_counters(self) -> None:
        replies = transcripts.SWITCH_T1L_T1S
        replies = replaced(replies, "system stats", "stale-owners 0", "stale-owners 2")
        replies = replaced(replies, "system stats", "stat system.fault.present 0",
                           "stat system.fault.present 1\nstat system.fault.count 1\n"
                           "stat system.fault.kind panic\nstat system.fault.mcause 0x00000003\n"
                           "stat system.fault.mepc 0x00001234\nstat system.fault.code 0")
        replies = replaced(replies, "switch status", "port2.errors 0", "port2.errors 4")
        replies = replaced(replies, "t1s status", "state running", "state recovery")
        replies = replaced(replies, "t1s plca", "PLCASTATUS 0x00008000", "PLCASTATUS 0x00000000")
        replies = replaced(replies, "t1l status", "phy.id 0x20000181", "phy.id 0x0007C0F1")
        replies = replaced(replies, "config status", "state loaded", "state schema-mismatch")
        replies = replaced(replies, "config status", "reason saved",
                           "reason saved settings from another firmware version were discarded")
        status, out, err = run(["status"], device(replies))
        self.assertEqual(0, status)
        self.assertIn("retained fault: panic x1 mepc=0x00001234", out)
        self.assertIn("switch.port2.errors = 4", out)
        self.assertIn("system.watchdog.stale-owners = 2", out)
        for warning in ("a crash record is retained", "T1S port is recovery",
                        "no coordinator beacon", "is not a DP83TD510E",
                        "saved settings from another firmware version were discarded"):
            self.assertIn(warning, err)

    def test_a_refused_part_is_a_warning_and_the_rest_is_read(self) -> None:
        transport = device({**transcripts.SWITCH_INTERNAL_T1S, "t1s plca": ["t1s plca err busy partial=0 "
                                                                             "register=0x0000 last-set=never"]})
        status, out, err = run(["status"], transport)
        self.assertEqual(0, status)
        self.assertIn("warning: t1s plca: busy", err)
        self.assertIn("Config:   loaded", out)

    def test_a_malformed_reply_ends_the_report(self) -> None:
        transport = device(replaced(transcripts.SWITCH_INTERNAL_T1S, "usb status",
                                    "stat usb.initialized 1", "usb initialized"))
        status, out, err = run(["status"], transport)
        self.assertEqual(6, status)
        self.assertIn("malformed stat line", err)
        self.assertNotIn("Error counters", out)
        self.assertNotIn("config status", sent(transport))


class StatsTest(unittest.TestCase):
    def test_all_shows_every_table_of_the_device(self) -> None:
        status, payload, _err = run_json(["stats"])
        self.assertEqual(0, status)
        self.assertEqual({"system", "usb", "mac", "switch", "t1s", "config"}, set(payload["result"]))
        status, payload, _err = run_json(["stats"], device(transcripts.SWITCH_T1L_T1S))
        self.assertEqual(0, status)
        self.assertEqual("20", payload["result"]["term"]["term.pulse-ms"])

    def test_one_namespace_and_its_text(self) -> None:
        status, out, _err = run(["stats", "t1l"], device(transcripts.SWITCH_T1L_T1S))
        self.assertEqual(0, status)
        self.assertTrue(out.startswith("[t1l]\n  t1l.phy.address 0\n"))
        self.assertIn("  t1l.diagnostics.mse-raw 1300\n", out)

    def test_t1s_shows_the_wire_counters_and_a_refused_table_only_warns(self) -> None:
        status, out, _err = run(["stats", "t1s"])
        self.assertEqual(0, status)
        self.assertIn("  t1s.state running\n", out)
        self.assertIn("  t1s.wire.collisions 0\n  t1s.wire.jabbers 0\n", out)
        failed = {**transcripts.SWITCH_INTERNAL_T1S,
                  "t1s counters": ["t1s counters err io register=0x08f6"]}
        for replies, reason in ((failed, "I/O error"),
                                ({**failed, "t1s counters": ["t1s err unknown"]},
                                 "command unknown to the firmware")):
            status, payload, _err = run_json(["stats", "t1s"], device(replies))
            self.assertEqual(0, status)
            self.assertEqual("running", payload["result"]["t1s"]["t1s.state"])
            self.assertNotIn("t1s.wire.collisions", payload["result"]["t1s"])
            self.assertEqual([f"t1s counters: {reason}"], payload["warnings"])

    def test_a_namespace_the_device_lacks_is_unsupported(self) -> None:
        status, _out, err = run(["stats", "switch"], device(transcripts.BRIDGE_INTERNAL))
        self.assertEqual(4, status)
        self.assertIn("bridge_internal has no switch commands", err)


class SwitchReadTest(unittest.TestCase):
    def test_switch_status(self) -> None:
        status, out, _err = run(["switch", "status"])
        self.assertEqual(0, status)
        self.assertIn("Mode:     isolated", out)
        self.assertIn("  port 0  usb          up    rx=13 tx=12 drop=0 errors=0", out)

    def test_mirroring_and_one_way_forwarding_are_shown(self) -> None:
        replies = replaced(transcripts.SWITCH_INTERNAL_T1S, "switch status",
                           "port0.egress-allowed 0x07", "port0.egress-allowed 0x01")
        replies = replaced(replies, "switch status", "port1.mirror-to 0x00", "port1.mirror-to 0x01")
        replies = replaced(replies, "switch status", "mode isolated", "mode monitor-passive")
        status, out, _err = run(["switch", "status"], device(replies))
        self.assertEqual(0, status)
        self.assertIn("0 (usb) <-> 1 (internal-10): receive-only (1 (internal-10) -> 0 (usb))", out)
        self.assertIn("port 1 mirrors to 0 (usb) (best effort)", out)

    def test_fdb(self) -> None:
        status, payload, _err = run_json(["switch", "fdb"])
        self.assertEqual(0, status)
        self.assertEqual(300000, payload["result"]["age_ms"])
        self.assertEqual({"mac": "00:10:20:30:40:50", "port": 1, "port_name": "internal-10", "age_s": 9},
                         payload["result"]["entries"][1])
        transport = device(replaced(transcripts.SWITCH_INTERNAL_T1S, "switch fdb",
                                    "switch fdb end age-ms=300000", "switch fdb end"))
        self.assertEqual(6, run(["switch", "fdb"], transport)[0])

    def test_a_bridge_has_no_switch(self) -> None:
        transport = device(transcripts.BRIDGE_SPI_T1S)
        status, _out, err = run(["switch", "status"], transport)
        self.assertEqual(4, status)
        self.assertIn("bridge_spi_t1s has no switch commands", err)
        self.assertNotIn("switch status", sent(transport))


class T1sReadTest(unittest.TestCase):
    def test_plca_show(self) -> None:
        status, out, _err = run(["t1s", "plca", "show"])
        self.assertEqual(0, status)
        self.assertIn("  4/0xCA02  PLCACTRL1    0x00000301", out)
        result = parse_plca(transcripts.T1S["t1s plca"][:-1])
        self.assertEqual(result["desired"], {k: v for k, v in result["observed"].items()
                                             if k not in ("beacon_seen", "registers")})

    def test_unset_node_id_reads_as_none(self) -> None:
        lines = [line.replace("cfg id 1", "cfg id 255").replace("PLCACTRL1 0x00000301", "PLCACTRL1 0x000008FF")
                 for line in transcripts.T1S["t1s plca"][:-1]]
        result = parse_plca(lines)
        self.assertEqual((None, None), (result["desired"]["node_id"], result["observed"]["node_id"]))
        with self.assertRaises(ProtocolError):
            parse_plca(lines[1:])

    def test_status_and_termination(self) -> None:
        status, out, _err = run(["t1s", "status"])
        self.assertEqual(0, status)
        self.assertIn("T1S:      running  phy=0xbc0189a1", out)
        relay = transcripts.SWITCH_T1L_T1S
        self.assertEqual("Termination: never configured\n",
                         run(["t1s", "termination", "status"], device(relay))[1])
        transport = device({**relay, "term status": ["term state on pulsing"]})
        self.assertEqual("Termination: on (pulsing)\n", run(["t1s", "termination", "status"], transport)[1])

    def test_a_board_without_termination_relay(self) -> None:
        status, _out, err = run(["t1s", "termination", "on"])
        self.assertEqual(4, status)
        self.assertIn("no T1S termination relay", err)

    def test_a_device_without_t1s(self) -> None:
        status, _out, err = run(["t1s", "status"], device(transcripts.BRIDGE_RMII_T1L))
        self.assertEqual(4, status)
        self.assertIn("no T1S link", err)


class T1lReadTest(unittest.TestCase):
    def test_status_explains_the_level_and_the_unreported_role(self) -> None:
        status, out, err = run(["t1l", "status"], device(transcripts.SWITCH_T1L_T1S))
        self.assertEqual((0, ""), (status, err))
        self.assertIn("T1L:      up  10M full", out)
        self.assertIn("autoneg on, complete; role unknown; local level 1.0 Vpp", out)
        self.assertIn("the level is a request: both ends use 2.4 Vpp", out)
        self.assertIn("does not report the negotiated role", out)

    def test_a_down_link_claims_no_speed(self) -> None:
        replies = replaced(transcripts.SWITCH_T1L_T1S, "t1l status", "link.up 1", "link.up 0")
        status, payload, _err = run_json(["t1l", "status"], device(replies))
        self.assertEqual((None, None), (payload["result"]["observed"]["speed"],
                                        payload["result"]["observed"]["duplex"]))

    def test_diagnostics_give_the_snr_only_with_a_locked_receiver(self) -> None:
        status, payload, _err = run_json(["t1l", "diagnostics"], device(transcripts.SWITCH_T1L_T1S))
        self.assertEqual(0, status)
        diagnostics = payload["result"]["diagnostics"]
        self.assertEqual(decode_snr_db(1300), diagnostics["snr_db"])
        self.assertEqual("link-locked", diagnostics["an_state"]["name"])
        self.assertAlmostEqual(18.28, decode_snr_db(1300), places=2)
        replies = replaced(transcripts.SWITCH_T1L_T1S, "t1l diagnostics", "receiver-lock 1", "receiver-lock 0")
        status, out, _err = run(["t1l", "diagnostics"], device(replies))
        self.assertIn("SNR:      unavailable: the receiver is not locked", out)

    def test_config_show(self) -> None:
        status, out, _err = run(["t1l", "config", "show"], device(transcripts.BRIDGE_RMII_T1L))
        self.assertEqual(0, status)
        self.assertIn("Desired   autoneg on, role auto, level 1.0 Vpp", out)
        self.assertIn("State:    stable", out)

    def test_a_device_without_t1l(self) -> None:
        self.assertEqual(4, run(["t1l", "status"])[0])


class ConfigReadTest(unittest.TestCase):
    def test_show_decodes_this_composition_only(self) -> None:
        status, payload, _err = run_json(["config", "show"], device(transcripts.SWITCH_T1L_T1S))
        result = payload["result"]
        self.assertEqual(0, status)
        self.assertEqual([("usb", ["rmii-t1l", "t1s"]), ("rmii-t1l", ["usb"]), ("t1s", ["usb"])],
                         [(port["name"], port["forwards_to"]) for port in result["ports"]])
        self.assertEqual({"enabled": True, "node_id": 1, "node_count": 3, "to_timer": 24,
                          "burst_count": 0, "burst_timer": 128}, result["plca"])
        self.assertEqual("never configured", result["termination"])
        self.assertEqual({"autoneg": True, "role": "auto", "level_vpp": "1.0"}, result["t1l"])
        self.assertEqual(("saved", 0), (result["storage"]["persistence"],
                                        result["storage"]["slot"]))

    def test_show_of_a_bridge_has_no_ports(self) -> None:
        status, out, _err = run(["config", "show"], device(transcripts.BRIDGE_RMII_T1L))
        self.assertEqual(0, status)
        self.assertNotIn("Ports:", out)
        self.assertIn("T1L:         autoneg on, role auto, level 1.0 Vpp", out)

    def test_status_and_mac(self) -> None:
        status, out, _err = run(["config", "status"])
        self.assertEqual(0, status)
        self.assertIn("Load:        loaded\nReason:      saved\nPersistence: saved", out)
        status, out, _err = run(["config", "mac", "show"])
        self.assertIn("Factory:   10:20:30:A2:28:E7", out)
        self.assertIn("Override:  none", out)


class HealthAdviceTest(unittest.TestCase):
    def test_a_t1l_phy_that_loses_its_settings_says_what_to_do(self) -> None:
        transport = device(replaced(transcripts.SWITCH_T1L_T1S, "system health",
                                    "stat health.t1l healthy/link-up", "stat health.t1l degraded/phy-settings-lost"))
        status, out, err = run(["status"], transport)
        self.assertIn("t1l      degraded (phy-settings-lost)", out)
        self.assertIn("t1l degraded: a T1L PHY setting still reads wrong after three repair", err)
        self.assertIn("spenetctl t1l config show", err)
        self.assertIn("spenetctl reboot --yes", err)


class ParserTest(unittest.TestCase):
    def test_stat_lines_keep_unknown_keys_and_refuse_other_lines(self) -> None:
        self.assertEqual({"future.key": "7"}, parse_stats(["stat future.key 7"]))
        with self.assertRaisesRegex(ProtocolError, "malformed stat line"):
            parse_stats(["future key 7"])

    def test_a_clock_result_may_hold_spaces(self) -> None:
        clock = parse_system_clock("system clock HSE missing/silent hse=crystal hclk-mhz=8 "
                                   "target-mhz=144 src=hsi-fallback hse-iters=0 pll-iters=0")
        self.assertEqual(("HSE missing/silent", False, 8), (clock["result"], clock["ok"], clock["hclk_mhz"]))
        transport = device(replaced(transcripts.SWITCH_INTERNAL_T1S, "system clock",
                                    "OK hse=crystal hclk-mhz=144", "HSE missing/silent hse=crystal hclk-mhz=8"))
        self.assertIn("clock degraded: HSE missing/silent", run(["status"], transport)[2])


if __name__ == "__main__":
    unittest.main()
