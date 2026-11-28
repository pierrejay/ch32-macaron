"""Text output.

What the device observed, what it was asked for and what is inferred never share a label.
"""

from __future__ import annotations

import json
from typing import Any


def print_json(value: Any) -> None:
    print(json.dumps(value, indent=2, sort_keys=True))


def show(value: Any) -> str:
    return "-" if value is None else str(value)


def show_hex(value: int | None, digits: int = 8) -> str:
    return "-" if value is None else f"0x{value:0{digits}x}"


def show_bool(value: bool | None, when_true: str, when_false: str) -> str:
    """An absent measurement is unknown, not false."""

    return "unknown" if value is None else when_true if value else when_false


def on_off(value: bool) -> str:
    return "on" if value else "off"


# A firmware built outside a git clone reports an all-zeros revision.
UNKNOWN_REVISION = "0" * 40


def firmware_line(device: dict[str, Any]) -> str:
    firmware = device["firmware"]
    if firmware["revision"] == UNKNOWN_REVISION:
        return f"{firmware['name']}  unknown revision (built without git)"
    state = "modified" if firmware["dirty"] else "clean"
    return (f"{firmware['name']}  {firmware['revision'][:12]} ({state}, "
            f"{firmware['date']} {firmware['time']})")


def print_list(devices: list[dict[str, Any]]) -> None:
    for device in devices:
        links = ",".join(link["type"] for link in device["links"])
        print(f"{device['port']}  {device['id']}  {device['firmware']['name']}  "
              f"links={links or '-'}  nic={','.join(device['host_interfaces']) or '-'}")


def print_info(device: dict[str, Any]) -> None:
    firmware = device["firmware"]
    print(f"Device:   {device['id']}")
    print(f"MAC:      {device['mac']} ({device['mac_source']})")
    print(f"Serial:   {show(device['usb_serial'])}")
    print(f"Port:     {device['port']}")
    if device["host_interfaces"]:
        print(f"Host NIC: {', '.join(device['host_interfaces'])}")
    print(f"Firmware: {firmware['name']}")
    if firmware["revision"] == UNKNOWN_REVISION:
        print("Revision: unknown (built without git)")
    else:
        print(f"Revision: {firmware['revision']} ({'modified' if firmware['dirty'] else 'clean'}), "
              f"committed {firmware['date']} {firmware['time']}")
    print("Links:    " + (", ".join(
        f"{link['type']} ({link['name']}" + (f", switch port {link['port']})" if device["switch"]
                                              else ")")
        for link in device["links"]) or "none"))


def print_status(device: dict[str, Any], value: dict[str, Any]) -> None:
    print(f"Device:   {device['id']}  {firmware_line(device)}")
    if device["host_interfaces"]:
        print(f"Host NIC: {', '.join(device['host_interfaces'])}")

    health = value.get("health")
    if health:
        print(f"Health:   {health['overall']}")
        for name, state in health["modules"].items():
            if state["level"] != "healthy":
                print(f"  {name:<8} {state['level']} ({state['state']})")

    clock = value.get("clock")
    if clock:
        print(f"Clock:    {clock['result']}  {show(clock['hclk_mhz'])} MHz "
              f"(target {show(clock['target_mhz'])})  hse={show(clock['hse'])} "
              f"src={show(clock['source'])}")

    system = value.get("system")
    if system:
        print(f"System:   reset={show(system['reset_cause'])} total={show(system['resets'])} "
              f"watchdog={show(system['watchdog_resets'])} "
              f"({show_bool(system['watchdog_armed'], 'armed', 'NOT armed')})")
        fault = system.get("fault")
        if fault:
            print(f"          retained fault: {show(fault['kind'])} x{show(fault['count'])} "
                  f"mepc={show_hex(fault['mepc'])} mcause={show_hex(fault['mcause'])}")

    usb = value.get("usb")
    if usb:
        state = ("active" if usb["session_active"] else
                 "idle" if usb["initialized"] else "not initialized")
        print(f"USB:      {state}; bus resets {show(usb['bus_resets'])}, "
              f"suspends {show(usb['suspends'])}")

    bridge = value.get("bridge")
    if bridge:
        print("Bridge:")
        _print_ports(bridge["ports"])

    switch = value.get("switch")
    if switch:
        print(f"Switch:   mode {switch['mode']}")
        _print_forwarding_pairs(switch["forwarding_pairs"], indent="  ")
        _print_ports(switch["ports"])
        fdb = switch["fdb"]
        print(f"  fdb     learned {show(fdb['learned'])}, aged {show(fdb['aged'])}, "
              f"purges {show(fdb['purges'])}; flooded {show(switch['flooded'])}")

    if value.get("t1s"):
        print_t1s_status(value["t1s"])

    for link in value.get("links", []):
        print_link(link)

    config = value.get("config")
    if config:
        print(f"Config:   {show(config['load'])}, {config['persistence']} "
              f"(slot {show(config['slot'])}, generation {show(config['generation'])})")

    errors = value.get("errors") or {}
    if errors:
        print("Error counters:")
        for key, count in sorted(errors.items()):
            print(f"  {key} = {count}")
    else:
        print("Error counters: none")


def _print_ports(ports: list[dict[str, Any]]) -> None:
    for port in ports:
        print(f"  port {port['port']}  {port['name']:<12} {show_bool(port['up'], 'up', 'down'):<5} "
              f"rx={show(port['rx'])} tx={show(port['tx'])} drop={show(port['drop'])} "
              f"errors={show(port['errors'])}")


def _print_forwarding_pairs(pairs: list[dict[str, Any]], indent: str = "") -> None:
    if not pairs:
        return
    print(f"{indent}Forwarding:")
    for pair in pairs:
        left = f"{pair['port_a']} ({pair['name_a']})"
        right = f"{pair['port_b']} ({pair['name_b']})"
        state = pair["state"]
        if state == "one-way":
            direction = f"{left} -> {right}" if pair["a_to_b"] else f"{right} -> {left}"
            usb = "usb" in (pair["name_a"], pair["name_b"])
            state = f"receive-only ({direction})" if usb else f"one-way {direction}"
        print(f"{indent}  {left} <-> {right}: {state}")


def print_t1s_status(value: dict[str, Any]) -> None:
    observed = value.get("observed")
    if observed:
        print(f"T1S:      {show(observed['state'])}  phy={show_hex(observed['phy_id'])}")
        if observed.get("fault") not in (None, "none"):
            print(f"          fault: {observed['fault']}")
    plca = value.get("plca")
    if plca:
        configured, phy = _plca_lines(plca)
        print(f"  PLCA    configured: {configured}")
        print(f"          PHY:        {phy}")
    wire = value.get("wire")
    if wire:
        def count(name: str) -> str:
            # A counter that stopped at its maximum between two reads: at least that many.
            return show(wire[name]) + ("+" if name in wire.get("at_least", ()) else "")
        print(f"  Wire    {count('fcs_errors')} bad FCS, {count('collisions')} collisions, "
              f"{count('jabbers')} jabbers; {count('rx_overflows')} lost by this board")
    termination = value.get("termination")
    if termination:
        print(f"  Term    {_termination_text(termination)}")


def _plca_lines(plca: dict[str, Any]) -> tuple[str, str]:
    """What the firmware holds, and what the PHY registers say."""

    desired, seen = plca["desired"], plca["observed"]
    beacon = seen["beacon_seen"]
    beacon_text = ("n/a" if not seen["enabled"] else
                   "-" if beacon is None else "seen" if beacon else "absent")
    return (f"{on_off(desired['enabled'])} id={show(desired['node_id'])} "
            f"nodes={show(desired['node_count'])} to-timer={show(desired['to_timer'])} "
            f"burst={show(desired['burst_count'])}/{show(desired['burst_timer'])}",
            f"{show_bool(seen['enabled'], 'on', 'off')} id={show(seen['node_id'])} "
            f"nodes={show(seen['node_count'])} beacon={beacon_text}")


def _termination_text(termination: dict[str, Any]) -> str:
    if termination["commanded"] == "unknown":
        return "never configured"
    return termination["commanded"] + (" (pulsing)" if termination["pulsing"] else "")


def print_link(link: dict[str, Any]) -> None:
    observed = link.get("observed") or {}
    state = show_bool(observed.get("up"), "up", "down")
    if observed.get("up"):
        state += f"  {show(observed.get('speed'))} {show(observed.get('duplex'))}"
    print(f"{link['type'].upper() + ':':<10}{state}")
    phy = link.get("phy")
    if phy:
        print(f"          PHY {phy['part'] or 'unidentified'} @{show(phy['address'])} "
              f"id={show_hex(phy['id'])}")


def print_stats(value: dict[str, dict[str, str]]) -> None:
    for namespace, stats in value.items():
        print(f"[{namespace}]")
        for key, raw in stats.items():
            print(f"  {key} {raw}")


def print_fdb(value: dict[str, Any]) -> None:
    for entry in value["entries"]:
        print(f"{entry['mac']}  port {entry['port']} ({entry['port_name']})  age {entry['age_s']}s")
    print(f"{len(value['entries'])} entries, ageing {value['age_ms']} ms")


def print_switch_status(value: dict[str, Any]) -> None:
    print(f"Mode:     {value['mode']}")
    _print_forwarding_pairs(value["forwarding_pairs"])
    names = {port["port"]: port["name"] for port in value["ports"]}
    _print_ports(value["ports"])
    for port in value["ports"]:
        mirrors = port.get("mirrors_to")
        if mirrors:
            print(f"  port {port['port']} mirrors to "
                  + ", ".join(f"{t} ({names.get(t, '?')})" for t in mirrors) + " (best effort)")
    fdb = value["fdb"]
    print(f"FDB:      learned {show(fdb['learned'])}, aged {show(fdb['aged'])}, "
          f"purges {show(fdb['purges'])}; flooded {show(value['flooded'])}")


def print_switch_mode(value: dict[str, Any]) -> None:
    print(f"Mode:     {value['observed']}")
    if value["observed"] != value["requested"]:
        print(f"The firmware reports {value['observed']!r} after {value['requested']!r}.")


def print_switch_isolate(value: dict[str, Any]) -> None:
    state = "isolated" if value["isolated"] else "not isolated"
    print(f"Ports {value['port_a']} and {value['port_b']}: {state} (both directions)")


def print_plca(value: dict[str, Any]) -> None:
    configured, phy = _plca_lines(value)
    print(f"Configured: {configured}")
    print(f"PHY:        {phy}")
    print("Registers:")
    for row in value["observed"]["registers"]:
        print(f"  {row['mms']}/0x{row['address']:04X}  {row['name']:<12} 0x{row['value']:08X}")


def print_plca_set(value: dict[str, Any]) -> None:
    configured, phy = _plca_lines(value)
    print(f"PLCA:       {'enabled' if value['desired']['enabled'] else 'disabled'}, "
          "read back and verified")
    print(f"Configured: {configured}")
    print(f"PHY:        {phy}")


def print_termination(value: dict[str, Any]) -> None:
    print(f"Termination: {_termination_text(value['termination'])}")


def print_termination_set(value: dict[str, Any]) -> None:
    term = value["termination"]
    print(f"Termination: {term['commanded']} (relay pulsed for {term['pulse_ms']} ms)")


def level_text(level: str) -> str:
    """A configured T1L level: 1.0, 2.4 or 1.0-only."""

    return "1.0 Vpp only" if level == "1.0-only" else f"{level} Vpp"


def _print_t1l_level_meaning(policy: dict[str, Any]) -> None:
    if policy["autoneg"]:
        print("          With autonegotiation, the level is a request: both ends use 2.4 Vpp "
              "when both can and either asks for it.")
    else:
        print("          Without autonegotiation, the level is the local transmit level.")


def print_t1l_status(value: dict[str, Any]) -> None:
    print_link({**value, "type": "t1l"})
    autoneg = value["autoneg"]
    print(f"          autoneg {on_off(autoneg['enabled'])}, "
          f"{'complete' if autoneg['complete'] else 'incomplete'}; role {value['role']}; "
          f"local level {show(value['level_vpp'])} Vpp")
    desired = value["configuration"]["desired"]
    print(f"          configured: autoneg {on_off(desired['autoneg'])}, {desired['role']}, "
          f"{level_text(desired['level_vpp'])}")
    _print_t1l_level_meaning(desired)
    if autoneg["enabled"] and value["observed"]["up"] and value["role"] == "unknown":
        print("          The PHY does not report the negotiated role; the link is fine.")


def print_t1l_diagnostics(value: dict[str, Any]) -> None:
    diagnostics = value["diagnostics"]
    print(f"PHY:      {value['phy']['part'] or show_hex(value['phy']['id'])} "
          f"@{show(value['phy']['address'])}")
    print(f"Receiver: {'locked' if diagnostics['receiver_locked'] else 'not locked'}")
    print(f"AN state: {diagnostics['an_state']['name']} ({diagnostics['an_state']['value']})")
    if diagnostics["snr_db"] is None:
        print(f"SNR:      unavailable: {diagnostics['snr_unavailable']}")
    else:
        print(f"SNR:      {diagnostics['snr_db']} dB (MSE {diagnostics['mse_raw']})")


def print_t1l_config(value: dict[str, Any]) -> None:
    config = value["configuration"]
    for label in ("desired", "applied"):
        policy = config[label]
        print(f"{label.capitalize():<9} autoneg {on_off(policy['autoneg'])}, role {policy['role']}, "
              f"level {level_text(policy['level_vpp'])}")
    print(f"State:    {'pending' if config['pending'] else 'stable'}"
          f"{', FAILED' if config['failed'] else ''}")
    _print_t1l_level_meaning(config["desired"])


def print_config_show(value: dict[str, Any]) -> None:
    if value["ports"]:
        print("Ports:")
        for port in value["ports"]:
            targets = port["forwards_to"]
            forwarding = "-" if targets is None else ", ".join(targets) or "none"
            print(f"  {port['port']}: {port['name']:<12} forwards to {forwarding}")
            if port["mirrors_to"]:
                print(f"     {'':<12} mirrors to {', '.join(port['mirrors_to'])}")
    plca = value.get("plca")
    if plca:
        print(f"PLCA:        {on_off(plca['enabled'])}, id={show(plca['node_id'])}, "
              f"nodes={plca['node_count']}, to-timer={plca['to_timer']}, "
              f"burst={plca['burst_count']}/{plca['burst_timer']}")
    if "termination" in value:
        print(f"Termination: {value['termination']}")
    t1l = value.get("t1l")
    if t1l:
        print(f"T1L:         autoneg {on_off(t1l['autoneg'])}, role {t1l['role']}, "
              f"level {level_text(t1l['level_vpp'])}")
    storage = value["storage"]
    print(f"Persistence: {storage['persistence']} (slot {show(storage['slot'])}, "
          f"generation {show(storage['generation'])})")


def print_config_status(value: dict[str, Any]) -> None:
    print(f"Load:        {show(value['load'])}")
    if value.get("reason"):
        print(f"Reason:      {value['reason']}")
    print(f"Persistence: {value['persistence']}")
    print(f"Slot:        {show(value['slot'])}  generation {show(value['generation'])}")


def print_config_save(value: dict[str, Any]) -> None:
    print(f"Save:        {value['result']}")
    print(f"Persistence: {value['persistence']} (generation {show(value['generation'])})")
    if value["write_performed"]:
        print("Flash:       written")
    else:
        print("Flash:       not written; the saved settings already matched")


def print_config_erase(_value: dict[str, Any]) -> None:
    print("Saved settings erased. The running settings stay until the next start, which uses "
          "the defaults.")


def print_config_mac(value: dict[str, Any]) -> None:
    override = value["override"]
    print(f"Factory:   {value['factory']}   (chip identity, never changes)")
    print(f"Running:   {value['effective_now']}   (source: {value['source']})")
    if override["configured"]:
        print(f"Override:  {override['address']}   ({override['scope']}ly administered)")
    else:
        print("Override:  none")
    next_boot = value["next_boot"]
    print(f"Next start: {next_boot['address']}   (source: {next_boot['source']})")


def print_config_import(value: dict[str, Any]) -> None:
    print(f"Configuration file: {value['file']}")
    for change in value["changes"]:
        print(f"  - {change}")
    for item in value.get("compatibility", []):
        print(f"  {item['path']}: {item['result']} ({item['reason']})")
    if value.get("nothing_applicable"):
        print("Result: nothing applies to this device; unchanged")
        return
    if value["dry_run"]:
        print("Result: dry run; device unchanged")
        return
    for block in value["blocks"]:
        print(f"  {block['block']}: {block['result']}")
        if block["error"]:
            print(f"    {block['error']}")
    if value["partial"]:
        print("Result: partial import; the blocks that applied are kept")
    elif value["saved"]:
        print("Result: " + ("applied" if value["applied"] else "already matched") +
              ", saved and verified")
    else:
        print("Result: applied; saving not confirmed")


def print_message(lines: list[str]):
    """A renderer for results whose text output is fixed."""

    return lambda _value: print("\n".join(lines))
