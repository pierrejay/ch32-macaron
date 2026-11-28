"""Command line, output and exit statuses of spenetctl."""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
from typing import Any, Sequence

from . import __version__
from .commands import (
    PLCA_KEYS,
    SWITCH_MODES,
    T1L_LEVELS,
    T1L_ROLES,
    VerificationError,
    check_mac,
    clear_device_mac,
    clear_fault,
    config_erase,
    config_save,
    format_mac,
    parse_mac,
    request_reboot,
    reset_counters,
    set_device_mac,
    set_plca,
    set_switch_edge,
    set_switch_mode,
    set_t1l_config,
    set_termination,
    verify_mac_clear,
    verify_mac_set,
)
from .config_file import (
    FORCED_ROLES,
    export_document,
    has_exportable_settings,
    import_plan,
    plca_differs,
    load_document,
    plca_refusal,
    validate_for_device,
    write_document,
)
from .model import Discovery, DiscoveryError, UnsupportedError
from .protocol import (
    CommandTimeout,
    CommandValidationError,
    FirmwareCommandError,
    ProtocolError,
    error_reason,
)
from .render import (
    print_config_erase,
    print_config_import,
    print_config_mac,
    print_config_save,
    print_config_show,
    print_config_status,
    print_fdb,
    print_info,
    print_json,
    print_list,
    print_message,
    print_plca,
    print_plca_set,
    print_stats,
    print_status,
    print_switch_isolate,
    print_switch_mode,
    print_switch_status,
    print_t1l_config,
    print_t1l_diagnostics,
    print_t1l_status,
    print_t1s_status,
    print_termination,
    print_termination_set,
)
from .reports import (
    STATS_TABLES,
    DeviceReader,
    StatusCollector,
    config_status,
    semantic_config,
    stat_flag,
    stats_report,
    status_report,
    switch_report,
    t1s_report,
)
from .transport import TransportError


EXIT_USAGE = 2
EXIT_NOT_FOUND = 3
EXIT_UNSUPPORTED = 4
EXIT_TRANSPORT = 5
EXIT_FIRMWARE = 6
EXIT_VERIFICATION = 7
# A failure inside spenetctl itself, never a device outcome.
EXIT_INTERNAL = 70


class UsageError(Exception):
    """A command line argparse refused; main() reports it like any other error."""


class Note(str):
    """An informational message: printed as a note, still a warning string in JSON."""


class _Parser(argparse.ArgumentParser):
    """Reports usage errors through main() instead of exiting; --help and --version still exit 0."""

    def __init__(self, *args, **kwargs):
        kwargs.setdefault("allow_abbrev", False)
        super().__init__(*args, **kwargs)

    def error(self, message: str):
        raise UsageError(message)

    def format_help(self) -> str:
        rendered = super().format_help()
        if self.prog == "spenetctl":
            return rendered
        # `list` finds every device: it takes no device selection.
        options = ("--timeout SECONDS, --json" if self.prog == "spenetctl list"
                   else "--port PATH | --device ID, --timeout SECONDS, --json")
        return (rendered.rstrip() + "\n\ncommon options (accepted after the command):\n"
                f"  {options}\n")


def _number(minimum: int, maximum: int, label: str):
    def parse(text: str) -> int:
        if not text.isdigit() or not minimum <= int(text) <= maximum:
            raise argparse.ArgumentTypeError(f"{label} must be a number in {minimum}..{maximum}")
        return int(text)

    return parse


def parser() -> argparse.ArgumentParser:
    result = _Parser(prog="spenetctl", description="Control Macaron devices")
    selectors = result.add_mutually_exclusive_group()
    selectors.add_argument("--port", help="serial port of the device console")
    selectors.add_argument("--device", help="device MAC address, USB serial, or a unique end of either")
    result.add_argument("--timeout", type=float, default=2.0,
                        help="seconds to wait for each console reply (default: 2)")
    result.add_argument("--json", action="store_true", help="print one JSON object")
    result.add_argument("--version", action="version", version=f"%(prog)s {__version__}")
    sub = result.add_subparsers(dest="command", required=True)

    sub.add_parser("list", help="list the connected devices")
    sub.add_parser("info", help="firmware, identity and links")
    sub.add_parser("status", help="health, links, switch and saved state")
    stats = sub.add_parser("stats", help="raw state and counter tables")
    stats.add_argument("namespace", nargs="?", default="all", choices=list(STATS_TABLES) + ["all"])

    switch = sub.add_parser("switch", help="switch between USB and the links")
    switch_sub = switch.add_subparsers(dest="action", required=True)
    switch_sub.add_parser("status", help="mode, forwarding and port counters")
    switch_sub.add_parser("fdb", help="learned addresses")
    mode = switch_sub.add_parser(
        "mode", help="apply a named mode",
        epilog=("modes:\n"
                "  isolated         USB reaches both links; the links do not reach each other\n"
                "  transparent      USB and both links form one switch\n"
                "  monitor          transparent, and USB also receives a copy of link traffic\n"
                "  monitor-passive  monitor, and nothing is sent from USB to the links"),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    mode.add_argument("mode", choices=SWITCH_MODES)
    isolate = switch_sub.add_parser(
        "isolate", help="stop or restore forwarding both ways between two ports (mirrors stay)")
    isolate.add_argument("port_a", type=_number(0, 2, "port"), help="0 USB, 1 T1L or Ethernet, 2 T1S")
    isolate.add_argument("port_b", type=_number(0, 2, "port"))
    isolate.add_argument("state", choices=["on", "off"])

    t1s = sub.add_parser("t1s", help="10BASE-T1S link")
    t1s_sub = t1s.add_subparsers(dest="action", required=True)
    t1s_sub.add_parser("status", help="port, PLCA and termination")
    plca = t1s_sub.add_parser("plca", help="PLCA configuration").add_subparsers(
        dest="plca_action", required=True)
    plca.add_parser("show", help="configuration and PHY registers")
    enable = plca.add_parser("enable", help="enable PLCA; omitted values keep their current setting",
                             description="Enable PLCA. Omitted values keep their current setting.")
    enable.add_argument("--node-id", required=True, type=_number(0, 254, "node ID"),
                        help="this node's ID, 0 for the coordinator")
    enable.add_argument("--node-count", type=_number(1, 255, "node count"),
                        help="transmit opportunities per cycle; the coordinator (node ID 0) "
                             "needs it, a follower ignores it")
    enable.add_argument("--to-timer", type=_number(1, 255, "to-timer"),
                        help="transmit opportunity timer, in bit times (factory default 32)")
    enable.add_argument("--burst-count", type=_number(0, 255, "burst count"),
                        help="extra frames per opportunity (factory default 0)")
    enable.add_argument("--burst-timer", type=_number(0, 255, "burst timer"),
                        help="wait between burst frames, in bit times (factory default 128)")
    plca.add_parser("disable", help="return to CSMA/CD")
    term = t1s_sub.add_parser("termination", help="termination relay").add_subparsers(
        dest="term_action", required=True)
    term.add_parser("status", help="last commanded position")
    term.add_parser("on", help="switch the relay on; only at the two ends of a cable")
    term.add_parser("off", help="switch the relay off")

    t1l = sub.add_parser("t1l", help="10BASE-T1L link")
    t1l_sub = t1l.add_subparsers(dest="action", required=True)
    t1l_sub.add_parser("status", help="link, role, level and PHY")
    t1l_sub.add_parser("diagnostics", help="receive quality")
    t1l_config = t1l_sub.add_parser("config", help="T1L configuration").add_subparsers(
        dest="config_action", required=True)
    t1l_config.add_parser("show", help="configured and applied values")
    t1l_set = t1l_config.add_parser("set", help="apply a complete configuration")
    t1l_set.add_argument("--autoneg", choices=("on", "off"), required=True)
    t1l_set.add_argument("--role", choices=T1L_ROLES, required=True)
    t1l_set.add_argument("--level", choices=T1L_LEVELS, required=True,
                         help="Vpp: requested with autoneg on (1.0-only: never 2.4), local without")

    config = sub.add_parser("config", help="saved settings")
    config_sub = config.add_subparsers(dest="action", required=True)
    config_sub.add_parser("show", help="settings and saved state")
    config_sub.add_parser("status", help="saved state only")
    config_sub.add_parser("save", help="save now instead of waiting for the automatic save")
    erase = config_sub.add_parser("erase", help="erase the saved settings; defaults at the next start")
    erase.add_argument("--yes", action="store_true", help="confirm the erase")
    export = config_sub.add_parser("export", help="write the settings to a JSON file")
    export.add_argument("file", help="- writes to standard output")
    export.add_argument("--force", action="store_true", help="replace an existing file")
    import_ = config_sub.add_parser("import", help="apply and save settings from a JSON file")
    import_.add_argument("file")
    import_.add_argument("--strict", action="store_true",
                         help="refuse the file if any part of it cannot apply")
    import_.add_argument("--dry-run", action="store_true", help="check and show the plan only")
    mac = config_sub.add_parser("mac", help="device MAC address").add_subparsers(
        dest="mac_action", required=True)
    mac.add_parser("show", help="factory, running and next-start addresses")
    mac_set = mac.add_parser("set", help="store an address for the next start")
    mac_set.add_argument("address", help="XX:XX:XX:XX:XX:XX")
    mac_set.add_argument("--allow-global", action="store_true",
                         help="accept a globally administered address; only with your own OUI")
    mac.add_parser("clear", help="return to the factory address at the next start")

    sub.add_parser("fault", help="retained crash record").add_subparsers(
        dest="action", required=True).add_parser("clear", help="forget it; the MCU is not reset")
    sub.add_parser("counters", help="diagnostic counters").add_subparsers(
        dest="action", required=True).add_parser("reset", help="clear them; not a device reset")
    reboot = sub.add_parser("reboot", help="restart the device")
    reboot.add_argument("--yes", action="store_true", help="confirm the restart")
    raw = sub.add_parser("raw", help="send one console command as is")
    raw.add_argument("words", nargs=argparse.REMAINDER, help="command words")
    return result


_COMMON_VALUE_OPTIONS = ("--port", "--device", "--timeout")
_COMMON_FLAG_OPTIONS = ("--json", "--version")


def _normalize_common_options(argv: Sequence[str]) -> list[str]:
    """Move the common options in front, so they may follow the command too."""

    common: list[str] = []
    command: list[str] = []
    index = 0
    while index < len(argv):
        token = argv[index]
        if token == "--":
            command.extend(argv[index:])
            break
        if token in _COMMON_VALUE_OPTIONS:
            if index + 1 >= len(argv) or argv[index + 1].startswith("--"):
                raise UsageError(f"argument {token}: expected one argument")
            common.extend((token, argv[index + 1]))
            index += 2
            continue
        if any(token.startswith(option + "=") for option in _COMMON_VALUE_OPTIONS) or \
                token in _COMMON_FLAG_OPTIONS:
            common.append(token)
        else:
            command.append(token)
        index += 1
    return common + command


def _command_hint(argv: Sequence[str]) -> str:
    """The command named on a command line that did not parse."""

    index = 0
    while index < len(argv):
        token = argv[index]
        if token in _COMMON_VALUE_OPTIONS:
            index += 2
            continue
        if not token.startswith("-"):
            return token
        index += 1
    return "cli"


def envelope(command: str, *, device: dict[str, Any] | None, result: Any,
             warnings: list[str] | None = None) -> dict[str, Any]:
    return {"schema": 1, "command": command, "device": device, "ok": True, "result": result,
            "warnings": list(warnings or [])}


def error_envelope(command: str, category: str, message: str,
                   device: dict[str, Any] | None = None) -> dict[str, Any]:
    return {"schema": 1, "command": command, "device": device, "ok": False,
            "error": {"category": category, "message": message}, "warnings": []}


def device_summary(device) -> dict[str, Any]:
    """The device object of every JSON reply."""

    firmware = device.firmware
    return {
        "port": device.port,
        "id": device.id,
        "factory_mac": device.factory_mac,
        "mac": device.mac,
        "mac_source": device.mac_source,
        "usb_serial": device.usb_serial,
        "host_interfaces": list(device.host_interfaces),
        "firmware": {"name": firmware.name, "revision": firmware.revision,
                     "dirty": firmware.dirty, "date": firmware.date, "time": firmware.time},
        "switch": firmware.switch,
        "links": [{"type": link.type, "port": link.port, "name": link.name}
                  for link in firmware.links],
    }


def _usage_problem(args) -> str | None:
    """What makes this command line unusable before any device is opened, if anything."""

    if not math.isfinite(args.timeout) or args.timeout <= 0:
        return "--timeout must be positive and finite"
    if args.command == "list" and (args.device is not None or args.port is not None):
        return f"{'--device' if args.device is not None else '--port'} does not apply to list"
    for option, value in (("--port", args.port), ("--device", args.device)):
        if value is not None and not value.strip():
            return f"{option} must not be empty"
    action = getattr(args, "action", None)
    if args.command == "reboot" and not args.yes:
        return "reboot disconnects the USB device; pass --yes"
    if (args.command, action) == ("config", "erase") and not args.yes:
        return "config erase removes the saved settings; pass --yes"
    if (args.command, action) == ("config", "mac") and args.mac_action == "set":
        try:
            return check_mac(parse_mac(args.address), args.allow_global)
        except ValueError as exc:
            return str(exc)
    if (args.command, action) == ("config", "import"):
        args.config_report = []
        try:
            args.config_document = load_document(args.file, strict=args.strict,
                                                 report=args.config_report)
        except CommandValidationError as exc:
            return str(exc)
    if (args.command, action) == ("config", "export") and not args.force \
            and args.file != "-" and os.path.exists(args.file):
        return f"{args.file!r} already exists; pass --force to replace it"
    if (args.command, action) == ("switch", "isolate") and args.port_a == args.port_b:
        return "switch isolate needs two different ports"
    if (args.command, action) == ("t1s", "plca") and args.plca_action == "enable":
        return plca_refusal(args.node_id, args.node_count, args.burst_count, args.burst_timer)
    if (args.command, action) == ("t1l", "config") and args.config_action == "set" \
            and args.autoneg == "off" and args.role not in FORCED_ROLES:
        return "--autoneg off requires --role forced-master or forced-slave"
    if args.command == "raw" and not args.words:
        return "raw needs a command"
    return None


def _main(argv: Sequence[str] | None, discovery_type) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    try:
        args = parser().parse_args(_normalize_common_options(raw))
    except UsageError as exc:
        return _report("--json" in raw, _command_hint(raw), EXIT_USAGE, "usage", str(exc))
    problem = _usage_problem(args)
    if problem:
        return _report(args.json, args.command, EXIT_USAGE, "usage", problem)

    discovery = discovery_type(timeout=args.timeout)
    device = None
    try:
        if args.command == "list":
            return _run_list(args, discovery)
        action = getattr(args, "action", None)
        destructive = args.command == "reboot" or (args.command, action) == ("config", "erase") \
            or ((args.command, action) == ("config", "import") and not args.dry_run)
        connection = discovery.select(
            explicit_port=args.port,
            identity=args.device,
            env_port=os.environ.get("SPENETCTL_PORT"),
            # Never guess the target of a destructive command past a port that did not answer.
            require_complete_scan=destructive,
        )
        with connection:
            info = connection.info
            device = device_summary(info)
            reader = DeviceReader(connection.session, info.firmware, args.timeout)
            return _COMMANDS[args.command](args, info, reader, device)
    except DiscoveryError as exc:
        return _report(args.json, args.command, EXIT_NOT_FOUND, "discovery", str(exc), device=device)
    except TransportError as exc:
        return _report(args.json, args.command, EXIT_TRANSPORT, "transport", str(exc), device=device)
    except CommandValidationError as exc:
        return _report(args.json, args.command, EXIT_USAGE, "usage", str(exc), device=device)
    except UnsupportedError as exc:
        return _report(args.json, args.command, EXIT_UNSUPPORTED, "unsupported", str(exc),
                       device=device)
    except FirmwareCommandError as exc:
        return _report(args.json, args.command, _firmware_status(exc.reason), "firmware", str(exc),
                       reason=exc.reason, device=device)
    except VerificationError as exc:
        return _report(args.json, args.command, EXIT_VERIFICATION, "verification", str(exc),
                       device=device)
    except CommandTimeout as exc:
        return _report(args.json, args.command, EXIT_TRANSPORT, "timeout", str(exc), device=device)
    except ProtocolError as exc:
        return _report(args.json, args.command, EXIT_FIRMWARE, "protocol", str(exc), device=device)


def main(argv: Sequence[str] | None = None, discovery_type=Discovery) -> int:
    """Entry point: no failure reaches the user as a traceback.

    With --json, even an unexpected failure gives one JSON reply, so a script can tell a
    spenetctl failure from no output at all.
    """

    raw = list(sys.argv[1:] if argv is None else argv)
    try:
        return _main(argv, discovery_type)
    except BrokenPipeError:
        # `spenetctl ... | head` closed the pipe: the reader's choice, not an error.
        return _exit_broken_pipe()
    except KeyboardInterrupt:
        print("spenetctl: interrupted", file=sys.stderr)
        return 130
    except Exception as exc:  # noqa: BLE001 - the last resort
        try:
            return _report("--json" in raw, _command_hint(raw), EXIT_INTERNAL, "internal",
                           f"{type(exc).__name__}: {exc}")
        except BrokenPipeError:
            return _exit_broken_pipe()


def _exit_broken_pipe() -> int:
    """Point stdout at /dev/null so that the final flush cannot fail again."""

    if sys.stdout is sys.__stdout__:
        try:
            devnull = os.open(os.devnull, os.O_WRONLY)
            try:
                os.dup2(devnull, sys.__stdout__.fileno())
            finally:
                os.close(devnull)
        except Exception:  # noqa: BLE001 - already exiting
            pass
    return 0


def _report(json_mode: bool, command: str, status: int, category: str, message: str, *,
            reason: str | None = None, device: dict[str, Any] | None = None) -> int:
    if json_mode:
        value = error_envelope(command, category, message, device)
        if reason is not None:
            value["error"]["reason"] = reason
        print_json(value)
    else:
        print(f"spenetctl: error: {message}", file=sys.stderr)
    return status


def _firmware_status(reason: str) -> int:
    if reason == "arg":
        return EXIT_USAGE
    if reason == "unknown":
        return EXIT_UNSUPPORTED
    if reason == "flash":
        return EXIT_VERIFICATION
    return EXIT_FIRMWARE


def print_warnings(warnings) -> None:
    for warning in warnings:
        print(f"spenetctl: {'note' if isinstance(warning, Note) else 'warning'}: {warning}",
              file=sys.stderr)


def _emit(args, name: str, device: dict[str, Any], result: Any, warnings: list[str],
          render) -> int:
    if args.json:
        print_json(envelope(name, device=device, result=result, warnings=warnings))
    else:
        render(result)
        sys.stdout.flush()
        print_warnings(warnings)
    return 0


# Changes are kept by the firmware's own automatic save.
SAVED_LATER = Note("saved automatically within a few seconds; `spenetctl config save` saves now")


def _run_list(args, discovery) -> int:
    devices, failures = discovery.list()
    # A port that could not be probed is reported, never silently left out.
    warnings = [f"ignored {path}: {reason}" for path, reason in failures.items()]
    if not devices:
        message = "no Macaron console found"
        if failures:
            message += f" ({len(failures)} candidate(s) could not be opened)"
        if args.json:
            value = error_envelope("list", "discovery", message)
            value["warnings"] = warnings
            print_json(value)
        else:
            print(f"spenetctl: error: {message}", file=sys.stderr)
            print_warnings(warnings)
        return EXIT_NOT_FOUND
    result = {"devices": [device_summary(device) for device in devices]}
    if args.json:
        print_json(envelope("list", device=None, result=result, warnings=warnings))
    else:
        print_list(result["devices"])
        sys.stdout.flush()
        print_warnings(warnings)
    return 0


def _run_info(args, _info, _reader, device) -> int:
    return _emit(args, "info", device, device, [], print_info)


def _run_status(args, info, reader, device) -> int:
    result, warnings = status_report(info, reader)
    return _emit(args, "status", device, result, warnings, lambda value: print_status(device, value))


def _run_stats(args, _info, reader, device) -> int:
    result, warnings = stats_report(reader, args.namespace)
    return _emit(args, f"stats.{args.namespace}", device, result, warnings, print_stats)


def _run_switch(args, info, reader, device) -> int:
    info.firmware.require("switch")
    name = f"switch.{args.action}"
    if args.action == "status":
        return _emit(args, name, device, switch_report(reader.stats("switch status")), [],
                     print_switch_status)
    if args.action == "fdb":
        return _emit(args, name, device, reader.switch_fdb(), [], print_fdb)
    if args.action == "mode":
        observed = set_switch_mode(reader.session, args.mode, args.timeout)
        warnings = [SAVED_LATER]
        if observed != args.mode:
            warnings.append(f"the firmware reports mode {observed!r} after {args.mode!r}")
        return _emit(args, name, device, {"requested": args.mode, "observed": observed},
                     warnings, print_switch_mode)
    on = args.state == "on"
    set_switch_edge(reader.session, "isolate", args.port_a, args.port_b, on, args.timeout)
    return _emit(args, name, device, {"port_a": args.port_a, "port_b": args.port_b, "isolated": on},
                 [Note("the switch mode may now read `custom`"), SAVED_LATER],
                 print_switch_isolate)


def _verify_plca(reader, enabled: bool, values: dict[str, int | None]) -> dict[str, Any]:
    """Read PLCA back: the firmware keeps what was asked, and the PHY holds it."""

    readback = reader.t1s_plca()
    desired, observed = readback["desired"], readback["observed"]
    asked = {name: value for name, value in values.items() if value is not None}
    if desired["enabled"] != enabled or any(desired[name] != value for name, value in asked.items()):
        raise VerificationError("the firmware did not keep the requested PLCA configuration")
    fields = ["enabled"] + [name for name, _key in PLCA_KEYS]
    wrong = [f"{name}: {desired[name]} configured, {observed[name]} read"
             for name in fields if desired[name] != observed[name]]
    if wrong:
        raise VerificationError("PLCA registers differ: " + "; ".join(wrong))
    return readback


def _run_t1s(args, info, reader, device) -> int:
    link = info.firmware.require_link("t1s")
    if args.action == "status":
        collector = StatusCollector()
        result = t1s_report(reader, collector)
        return _emit(args, "t1s.status", device, result, collector.warnings, print_t1s_status)
    if args.action == "termination":
        if not reader.relay():
            raise UnsupportedError("this board has no T1S termination relay")
        name = f"t1s.termination.{args.term_action}"
        if args.term_action == "status":
            return _emit(args, name, device, {"termination": reader.term_status()}, [],
                         print_termination)
        on = args.term_action == "on"
        pulse_ms = set_termination(reader.session, on, args.timeout)
        warnings = [Note("terminate only the two ends of the cable")] if on else []
        return _emit(args, name, device, {"termination": {"commanded": args.term_action,
                                                          "pulse_ms": pulse_ms}},
                     warnings + [SAVED_LATER], print_termination_set)
    name = f"t1s.plca.{args.plca_action}"
    if args.plca_action == "show":
        return _emit(args, name, device, reader.t1s_plca(), [], print_plca)
    enabled = args.plca_action == "enable"
    # The firmware builds the configuration from scratch: send the current values the user did
    # not give, so changing one value, or disabling then enabling, resets none of the others.
    current = reader.t1s_plca()["desired"]
    values = {key: current.get(key) for key, _word in PLCA_KEYS}
    # A coordinator keeps its node count; a node becoming one must give it.
    if enabled and args.node_id == 0 and args.node_count is None and current.get("node_id") != 0:
        raise CommandValidationError("the coordinator (node ID 0) needs --node-count")
    if enabled:
        values.update({key: getattr(args, key) for key, _word in PLCA_KEYS
                       if getattr(args, key) is not None})
    set_plca(reader.session, enabled, values, args.timeout)
    result = _verify_plca(reader, enabled, values)
    warnings = []
    if enabled:
        warnings.append(Note("every node of the segment needs a different node ID and the same "
                             "to-timer; ID 0 is the coordinator"))
    return _emit(args, name, device, {"link": link.name, **result}, warnings + [SAVED_LATER],
                 print_plca_set)


def _apply_t1l(reader, requested: dict[str, Any], timeout: float) -> dict[str, Any]:
    set_t1l_config(reader.session, requested["autoneg"], requested["role"],
                   requested["level_vpp"], timeout)
    readback = reader.t1l_config()
    if readback["desired"] != requested or readback["applied"] != requested \
            or readback["pending"] or readback["failed"]:
        raise VerificationError("the T1L configuration read back differs from the one requested")
    return readback


def _phy_warnings(status: dict[str, Any]) -> list[str]:
    phy = status["phy"]
    return [] if phy["part"] else [f"T1L PHY 0x{phy['id']:08x} is not a DP83TD510E"]


def _run_t1l(args, info, reader, device) -> int:
    info.firmware.require_link("t1l")
    if args.action == "config":
        name = f"t1l.config.{args.config_action}"
        if args.config_action == "show":
            return _emit(args, name, device, {"configuration": reader.t1l_config()}, [],
                         print_t1l_config)
        requested = {"autoneg": args.autoneg == "on", "role": args.role, "level_vpp": args.level}
        readback = _apply_t1l(reader, requested, args.timeout)
        return _emit(args, name, device, {"requested": requested, "configuration": readback},
                     [SAVED_LATER], print_t1l_config)
    status = reader.t1l_status()
    if args.action == "diagnostics":
        result = {"phy": status["phy"], "diagnostics": reader.t1l_diagnostics()}
        return _emit(args, "t1l.diagnostics", device, result, _phy_warnings(status),
                     print_t1l_diagnostics)
    return _emit(args, "t1l.status", device, status, _phy_warnings(status), print_t1l_status)


def _portable_config(reader, info) -> dict[str, Any]:
    """The live settings as `export_document()` takes them, MAC override included."""

    config = semantic_config(reader.stats("config show"), info.firmware)
    identity = reader.config_mac()
    override = identity["override"]
    if override["configured"]:
        config["mac"] = {"factory_address": identity["factory"], "address": override["address"],
                         "allow_global": override["scope"] == "global"}
    return config


def _run_config(args, info, reader, device) -> int:
    name = f"config.{args.action}"
    if args.action == "show":
        values = {**reader.stats("config show"), **reader.stats("config status")}
        return _emit(args, name, device, semantic_config(values, info.firmware), [],
                     print_config_show)
    if args.action == "status":
        return _emit(args, name, device, config_status(reader.stats("config status")), [],
                     print_config_status)
    if args.action == "save":
        outcome = config_save(reader.session, args.timeout)
        # Trust the saved state the device reports, not only its acknowledgement.
        status = reader.stats("config status")
        if stat_flag(status, "config.unsaved") is not False:
            raise VerificationError(f"config save answered {outcome!r} but settings are still unsaved")
        result = {"result": outcome, "write_performed": outcome == "ok", **config_status(status)}
        return _emit(args, name, device, result, [], print_config_save)
    if args.action == "erase":
        config_erase(reader.session, args.timeout)
        return _emit(args, name, device, {"erased": True}, [], print_config_erase)
    if args.action == "mac":
        return _run_config_mac(args, reader, device)
    if args.action == "export":
        config = _portable_config(reader, info)
        if not has_exportable_settings(config):
            raise UnsupportedError("this device has no settings to export")
        document = export_document(info.firmware, config)
        if args.file == "-":
            json.dump(document, sys.stdout, indent=2, sort_keys=True)
            print()
            return 0
        write_document(args.file, document, args.force)
        return _emit(args, name, device, {"file": args.file, "settings": document["settings"]}, [],
                     lambda value: print(f"Configuration exported to {value['file']}"))
    result, warnings, failure = _import_document(args, info, reader)
    if failure is None:
        return _emit(args, name, device, result, warnings, print_config_import)
    if args.json:
        value = error_envelope(name, "verification", failure, device)
        value.update(result=result, warnings=warnings)
        print_json(value)
    else:
        print_config_import(result)
        print_warnings(warnings)
        print(f"spenetctl: error: {failure}", file=sys.stderr)
    return EXIT_VERIFICATION


def _run_config_mac(args, reader, device) -> int:
    name = f"config.mac.{args.mac_action}"
    if args.mac_action == "show":
        return _emit(args, name, device, reader.config_mac(), [], print_config_mac)
    if args.mac_action == "set":
        wanted = format_mac(parse_mac(args.address))
        result = set_device_mac(reader.session, wanted, args.allow_global, args.timeout)
        verify_mac_set(result, wanted, args.allow_global)
    else:
        result = clear_device_mac(reader.session, args.timeout)
        verify_mac_clear(result)
    warnings = [Note("the running address is unchanged until the next start "
                     "(spenetctl reboot --yes)"), SAVED_LATER]
    if args.mac_action == "set" and args.allow_global:
        warnings.insert(0, "globally administered address accepted on request")
    return _emit(args, name, device, result, warnings, print_config_mac)


_BLOCK_PATHS = {"switch": "settings.switch", "plca": "settings.t1s.plca",
                "termination": "settings.t1s.termination", "t1l": "settings.t1l",
                "mac": "settings.mac"}


def _config_blocks(settings: dict[str, Any]):
    """The independent parts of a configuration, each applied and checked on its own."""

    if "switch" in settings:
        yield "switch", {"switch": settings["switch"]}
    for key in ("plca", "termination"):
        if key in settings.get("t1s", {}):
            yield key, {"t1s": {key: settings["t1s"][key]}}
    if "t1l" in settings:
        yield "t1l", {"t1l": settings["t1l"]}
    if "mac" in settings:
        yield "mac", {"mac": settings["mac"]}


def _apply_block(settings: dict[str, Any], current: dict[str, Any], ports: dict[str, int],
                 reader, timeout: float) -> None:
    """Send the commands that turn `current` into `settings`; nothing for what already matches."""

    switch = settings.get("switch")
    if switch:
        wanted = {port["name"]: port for port in switch["ports"]}
        live = {port["name"]: port for port in current.get("switch", {}).get("ports", [])}
        for source in wanted:
            for target in wanted:
                if source == target:
                    continue
                for verb, key in (("forward", "forwards_to"), ("mirror", "mirrors_to")):
                    on = target in wanted[source][key]
                    if on != (target in live.get(source, {}).get(key, [])):
                        set_switch_edge(reader.session, verb, ports[source], ports[target], on,
                                        timeout)
    t1s, live_t1s = settings.get("t1s", {}), current.get("t1s", {})
    plca = t1s.get("plca")
    if plca is not None and plca_differs(plca, live_t1s.get("plca")):
        # The firmware builds the configuration from scratch: values the file leaves out are
        # sent as the device has them.
        merged = {**(live_t1s.get("plca") or {}), **plca}
        values = {key: merged.get(key) for key, _word in PLCA_KEYS}
        set_plca(reader.session, merged["enabled"], values, timeout)
        _verify_plca(reader, merged["enabled"], values)
    if "termination" in t1s and t1s["termination"] != live_t1s.get("termination"):
        set_termination(reader.session, t1s["termination"] == "on", timeout)
    if "t1l" in settings and settings["t1l"] != current.get("t1l"):
        _apply_t1l(reader, settings["t1l"], timeout)
    mac = settings.get("mac")
    if mac and mac != current.get("mac"):
        verify_mac_set(set_device_mac(reader.session, mac["address"], mac["allow_global"], timeout),
                       mac["address"], mac["allow_global"])


def _verify_import(expected: Any, actual: Any, path: str = "settings") -> None:
    """Every value of the file must read back; settings the file does not name may differ."""

    if isinstance(expected, dict):
        if not isinstance(actual, dict):
            raise VerificationError(f"{path} was not readable after import")
        for key, value in expected.items():
            if key not in actual:
                raise VerificationError(f"{path}.{key} is missing after import")
            _verify_import(value, actual[key], f"{path}.{key}")
    elif expected != actual:
        raise VerificationError(f"{path}: requested {expected!r}, read back {actual!r}")


def _import_document(args, info, reader) -> tuple[dict[str, Any], list[str], str | None]:
    """Apply a configuration file block by block, then save.

    Each block is read back; a block refused or read back wrong is put back as it was. Returns
    the result, the warnings, and a failure message or None.
    """

    report = args.config_report
    settings = args.config_document["settings"]
    ports = validate_for_device(args.config_document, info, strict=args.strict, report=report,
                                relay=reader.relay())
    warnings: list[str] = [f"{r['path']}: {r['result']}: {r['reason']}" for r in report]
    result: dict[str, Any] = {"file": args.file, "dry_run": args.dry_run, "compatibility": report}
    if not settings:
        return {**result, "changes": [], "nothing_applicable": True}, warnings, None
    if "mac" in settings:
        warnings.append(Note("a MAC address takes effect at the next start"))

    def read_back() -> dict[str, Any]:
        return export_document(info.firmware, _portable_config(reader, info))["settings"]

    current = read_back()
    blocks = list(_config_blocks(settings))
    planned = [{"path": _BLOCK_PATHS[name], "result": "planned", "reason": "validated for this device"}
               for name, _block in blocks]
    report.extend(planned)
    result["changes"] = import_plan(args.config_document, current)
    if args.dry_run:
        return result, warnings, None

    previous = dict(_config_blocks(current))
    records = [{"block": name, "result": "not-attempted", "error": None} for name, _block in blocks]
    try:
        for record, (name, block) in zip(records, blocks):
            record["result"] = "unconfirmed"
            try:
                _apply_block(block, current, ports, reader, args.timeout)
                _verify_import(block, read_back())
                record["result"] = "applied"
            except (FirmwareCommandError, VerificationError) as exc:
                record["error"] = str(exc)
                if name not in previous:
                    continue
                try:
                    _apply_block(previous[name], read_back(), ports, reader, args.timeout)
                    _verify_import(previous[name], read_back())
                    record["result"] = "restored"
                except (FirmwareCommandError, VerificationError) as restore:
                    record["error"] += f"; previous value not restored: {restore}"
        outcome = config_save(reader.session, args.timeout)
        unsaved = stat_flag(reader.stats("config status"), "config.unsaved")
    except (TransportError, ProtocolError) as exc:
        # The session is no longer in step: stop, and say what is known.
        raise VerificationError(
            f"import interrupted ({exc}); blocks so far: {records}; reconnect and check "
            "`spenetctl config show`. The firmware saves the blocks it took on its own."
        ) from exc

    for item, record in zip(planned, records):
        item["result"] = record["result"]
        item["reason"] = record["error"] or "read back and verified"
    partial = any(record["result"] != "applied" for record in records)
    saved = None if unsaved is None else not unsaved
    result.update(blocks=records, save_result=outcome, saved=saved, partial=partial,
                  applied=any(record["result"] == "applied" for record in records)
                  and result["changes"] != ["verify the already matching configuration"])
    if partial:
        return result, warnings, "some blocks failed; the others are applied and saved"
    if saved is not True:
        return result, warnings, "the settings are applied but saving is not confirmed"
    return result, warnings, None


def _run_fault(args, _info, reader, device) -> int:
    clear_fault(reader.session, args.timeout)
    return _emit(args, "fault.clear", device, {"cleared": True}, [],
                 print_message(["Crash record cleared. The device was not restarted."]))


def _run_counters(args, _info, reader, device) -> int:
    reset_counters(reader.session, args.timeout)
    return _emit(args, "counters.reset", device, {"reset": True}, [],
                 print_message(["Diagnostic counters cleared. Settings are unchanged and the "
                                "device was not restarted."]))


def _run_reboot(args, _info, reader, device) -> int:
    request_reboot(reader.session, args.timeout)
    return _emit(args, "reboot", device, {"queued": True}, [],
                 print_message(["Device restarting. Its USB interfaces disconnect briefly."]))


def _run_raw(args, _info, reader, device) -> int:
    command = " ".join(args.words)
    lines = reader.session.raw(command, timeout=args.timeout)
    failed = next((line for line in lines if error_reason(command, line)), None)
    if args.json:
        value = envelope("raw", device=device, result={"lines": lines})
        if failed:
            value["ok"] = False
            value["error"] = {"category": "firmware", "reason": error_reason(command, failed),
                              "message": failed}
        print_json(value)
    else:
        for line in lines:
            if line != failed:
                print(line)
        if failed:
            print(f"spenetctl: error: {failed}", file=sys.stderr)
    # What was sent is the user's own: a refusal is the firmware's, not a missing feature.
    return EXIT_FIRMWARE if failed else 0


_COMMANDS = {
    "info": _run_info,
    "status": _run_status,
    "stats": _run_stats,
    "switch": _run_switch,
    "t1s": _run_t1s,
    "t1l": _run_t1l,
    "config": _run_config,
    "fault": _run_fault,
    "counters": _run_counters,
    "reboot": _run_reboot,
    "raw": _run_raw,
}
