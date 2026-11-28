"""A console that changes state as the firmware does, answering in the format of src/admin."""

from __future__ import annotations

import re

from tests import transcripts
from tests.support import ScriptedTransport

MODES = {"isolated": ([7, 3, 5], [0, 0, 0]), "transparent": ([7, 7, 7], [0, 0, 0]),
         "monitor": ([7, 7, 7], [0, 1, 1]), "monitor-passive": ([1, 7, 7], [0, 1, 1])}
ROLES = ("auto", "preferred-master", "preferred-slave", "forced-master", "forced-slave")
PLCA_DEFAULT = {"en": 0, "id": 255, "nodes": 8, "totmr": 32, "bcount": 0, "btimer": 128}


class SimulatedDevice(ScriptedTransport):
    """`refuse` maps a command prefix to the error reply it gets instead of its effect."""

    def __init__(self, name: str = "switch_t1l_t1s", refuse: dict[str, str] | None = None):
        super().__init__("/dev/fake0", transcripts.wire(transcripts.COMPOSITIONS[name]))
        self.name = name
        self.refuse = refuse or {}
        self.masks, self.mirrors = [7, 3, 5], [0, 0, 0]
        self.plca = {"en": 1, "id": 1, "nodes": 3, "totmr": 24, "bcount": 0, "btimer": 128}
        self.term = 0
        self.t1l = {"an": 1, "role": "auto", "level": "1.0"}
        self.override: tuple[str, str] | None = None
        self.unsaved = False
        self.saves = 0

    def write(self, data: bytes, timeout: float) -> None:
        command = data.decode().strip().lstrip("!")
        refusal = next((reply for prefix, reply in self.refuse.items() if command.startswith(prefix)), None)
        if refusal is not None:
            self.writes.append(data)
            self.pending.append(f"{refusal}\r\n".encode())
            return
        lines = self.answer(command)
        if lines is None:
            return super().write(data, timeout)
        self.writes.append(data)
        self.pending.append(("\r\n".join(lines) + "\r\n").encode())

    def changed(self) -> None:
        self.unsaved = True

    def mode(self) -> str:
        return next((name for name, masks in MODES.items() if masks == (self.masks, self.mirrors)),
                    "custom")

    def answer(self, command: str) -> list[str] | None:
        words = command.split()
        if command == "switch status":
            lines = transcripts.COMPOSITIONS[self.name][command]
            lines = [f"stat switch.mode {self.mode()}"] + lines[1:]
            for port in range(3):
                lines = [re.sub(rf"(port{port}\.egress-allowed) 0x..", rf"\1 0x{self.masks[port]:02x}", line)
                         for line in lines]
                lines = [re.sub(rf"(port{port}\.mirror-to) 0x..", rf"\1 0x{self.mirrors[port]:02x}", line)
                         for line in lines]
            return lines
        if words[:2] == ["switch", "mode"] and len(words) == 3:
            self.masks, self.mirrors = [list(m) for m in MODES[words[2]]]
            self.changed()
            return [f"switch mode {self.mode()}"]
        if words[:1] == ["switch"] and words[1] in ("isolate", "forward", "mirror"):
            a, b, on = int(words[2]), int(words[3]), words[4] == "1"
            edges = ([(a, b, not on), (b, a, not on)] if words[1] == "isolate" else [(a, b, on)])
            table = self.mirrors if words[1] == "mirror" else self.masks
            for source, target, value in edges:
                table[source] = table[source] | (1 << target) if value else table[source] & ~(1 << target)
            self.changed()
            return [f"{command} ok"]
        if command == "t1s plca":
            p = self.plca
            return ([f"t1s plca cfg {key} {p[key]}" for key in ("en", "id", "nodes", "totmr", "bcount", "btimer")]
                    + ["t1s plca 4/0xCA00 PLCIDVER 0x00000A10",
                       f"t1s plca 4/0xCA01 PLCACTRL0 0x{p['en'] << 15:08X}",
                       f"t1s plca 4/0xCA02 PLCACTRL1 0x{p['nodes'] << 8 | p['id']:08X}",
                       "t1s plca 4/0xCA03 PLCASTATUS 0x00008000",
                       f"t1s plca 4/0xCA04 PLCATOTMR 0x{p['totmr']:08X}",
                       f"t1s plca 4/0xCA05 PLCABURST 0x{p['bcount'] << 8 | p['btimer']:08X}",
                       "t1s plca end"])
        if words[:3] == ["t1s", "plca", "set"]:
            config = dict(PLCA_DEFAULT)
            config.update({key: int(value) for key, value in (word.split("=") for word in words[3:])})
            if config["en"] and config["id"] == 255:
                return ["t1s err arg"]
            self.plca = config
            self.changed()
            return ["t1s plca set applied id=1"]
        if command in ("term on", "term off"):
            self.term = 2 if command == "term on" else 1
            self.changed()
            return [f"{command} pulsing 20"]
        if command == "t1l config":
            return [*self._t1l_config(), "t1l config end"]
        if words[:3] == ["t1l", "config", "set"]:
            values = dict(word.split("=") for word in words[3:])
            self.t1l = {"an": int(values["an"]), "role": values["role"], "level": values["level"]}
            self.changed()
            return ["t1l config set ok"]
        if command == "config show":
            return self._config_show()
        if command == "config status":
            lines = transcripts.COMMON["config status"]
            return [line.replace("unsaved 0", f"unsaved {int(self.unsaved)}") for line in lines]
        if command == "config save":
            self.saves += 1
            written, self.unsaved = self.unsaved, False
            return ["config save ok" if written else "config save unchanged"]
        if words[:2] == ["config", "mac"]:
            if words[2:3] == ["set"]:
                self.override = (words[3].upper(), "global" if words[4:] == ["global"] else "local")
                self.changed()
            elif words[2:] == ["clear"]:
                self.override = None
                self.changed()
            return self._config_mac()
        return None

    def _t1l_config(self) -> list[str]:
        t = self.t1l
        return [f"stat t1l.{prefix}.{key} {value}" for prefix in ("config", "applied")
                for key, value in (("autoneg", t["an"]), ("role", t["role"]), ("level-vpp", t["level"]))
                ] + ["stat t1l.config.pending 0", "stat t1l.config.failed 0"]

    def _config_show(self) -> list[str]:
        ports = {"usb": 0, "internal-10" if "internal" in self.name else "rmii-t1l": 1, "spi-t1s": 2}
        values = {
            **{f"plca.{name}": self.plca[key] for name, key in (
                ("enabled", "en"), ("id", "id"), ("nodes", "nodes"), ("to-timer", "totmr"),
                ("burst-count", "bcount"), ("burst-timer", "btimer"))},
            "term": self.term, "t1l.autoneg": self.t1l["an"], "t1l.role": self.t1l["role"],
            "t1l.level-vpp": self.t1l["level"], "unsaved": int(self.unsaved),
        }
        for kind, port in ports.items():
            values[f"{kind}.egress-mask"] = f"0x{self.masks[port]:02x}"
            values[f"{kind}.mirror-mask"] = f"0x{self.mirrors[port]:02x}"
        lines = []
        for line in transcripts.COMPOSITIONS[self.name]["config show"]:
            key = line.split()[1].removeprefix("config.") if line.startswith("stat ") else None
            lines.append(f"stat config.{key} {values[key]}" if key in values else line)
        return lines

    def _config_mac(self) -> list[str]:
        factory = transcripts.FACTORY
        if self.override:
            address, scope = self.override
            return [f"config mac factory {factory}", f"config mac effective {factory}",
                    "config mac source factory", f"config mac override address={address} scope={scope}",
                    f"config mac next-boot address={address} source=settings", "config mac end"]
        return transcripts.COMMON["config mac"]
