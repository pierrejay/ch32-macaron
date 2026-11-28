# `spenetctl`

`spenetctl` configures and inspects Macaron devices through their USB serial console. It finds the
device, checks that it has the requested feature, applies the change and reads it back.

A Macaron is either a switch between USB and two links (T1L or 10BASE-T Ethernet, and T1S) or a
bridge between USB and one link. `spenetctl info` tells which.

## Install

`spenetctl` needs Python 3.10 or newer and no other package. Run it from a checkout of this
repository:

```bash
./cli/spenetctl/spenetctl --help
```

or build a single file that can be copied to another computer:

```bash
python3 cli/spenetctl/build_pyz.py      # creates target/spenetctl.pyz
python3 target/spenetctl.pyz --help     # on Windows: py target\spenetctl.pyz --help
```

The examples below write `spenetctl`: replace it with `./cli/spenetctl/spenetctl` in a checkout, or
with `python3 spenetctl.pyz` where you copied the single file.

## Selecting a device

| Host | How the device is found |
|---|---|
| Linux | automatically. Your user must be allowed to open serial ports (the `dialout` group on most distributions, `uucp` on Arch). |
| Windows | automatically. |
| macOS | give the port: `--port /dev/cu.usbmodem...` (list candidates with `ls /dev/cu.usbmodem*`), or set `SPENETCTL_PORT`. |

With several devices, select one with `--device`, followed by its MAC address, USB serial number,
or any unambiguous end of either (Linux and Windows; on macOS, give each one's `--port`):

```bash
spenetctl list
spenetctl status --device 28:E7
```

## Everyday commands

```bash
spenetctl status          # health, links, switch mode, saved state
spenetctl info            # firmware, revision and links
spenetctl config show     # current settings
```

Every command accepts `--json` (one JSON object on stdout) and `--timeout SECONDS`.

Changes are saved automatically a few seconds after the last one. `spenetctl config save` saves
at once.

## Common tasks

### Use the device as a USB network adapter

Nothing to configure: plug it in and configure the new network interface on the computer. On a
switch, the default `isolated` mode lets the computer reach both links without connecting them to
each other.

### Join two networks without a computer

```bash
spenetctl switch mode transparent
spenetctl config save
```

Unplug the computer and power the device from any USB supply: it keeps switching between the two
links.

### Capture the traffic of the links

```bash
spenetctl switch mode monitor           # or monitor-passive to forbid sending from the computer
```

Then capture on the Macaron interface with Wireshark or tcpdump, in promiscuous mode (their default). Copies that cannot be delivered to
USB are dropped and never slow down the real traffic. Return to normal with
`spenetctl switch mode transparent` or `isolated`.

### Connect to a T1S segment

A T1S segment is a shared cable. It runs in one of two ways:

- **CSMA/CD** (like early Ethernet): every node transmits when the cable is free. This is the
  default.
- **PLCA**: one node, the *coordinator* (node ID `0`), sends a beacon that starts a cycle, and every
  node transmits in its own turn. Traffic stays fair and predictable under load.

**The segment does not use PLCA**: nothing to configure on a new device; one that was set up for
PLCA before needs `spenetctl t1s plca disable`.

**The segment uses PLCA and has a coordinator**: enable PLCA with a free node ID, given by whoever
manages the segment.

```bash
spenetctl t1s plca enable --node-id 3
spenetctl t1s plca show        # the coordinator's beacon must be seen
```

- Never use node ID `0`: it belongs to the coordinator.
- The coordinator alone uses the node count: its transmit opportunities go to IDs `0` to `N-1`, so
  your node ID must be below the coordinator's count.
- The transmit opportunity timer must be the same on every node of the segment. The default is 32
  bit times, the IEEE value most devices use; some onsemi-based devices use 24. If the segment
  differs, add `--to-timer N`.

**You build the segment yourself**: one node is the coordinator, with `--node-count N` (a free ID
costs only a short silence, so a margin is fine); the others take IDs `1` to `N-1`:

```bash
spenetctl t1s plca enable --node-id 0 --node-count 8    # coordinator
spenetctl t1s plca enable --node-id 1                   # next node, and so on
```

`spenetctl t1s plca disable` returns to CSMA/CD.

**Termination**, on boards with the termination relay: only the two devices at the **ends** of the
cable enable it.

```bash
spenetctl t1s termination on        # or off
spenetctl t1s termination status
```

The status shows the last position commanded; a new device reports `never configured`.

**Is the segment healthy?** The `Wire` line of `spenetctl t1s status` (and of `spenetctl status`)
counts what the T1S chip saw since start-up or the last `spenetctl counters reset`:

- **bad FCS**: frames that arrived damaged. Check the cable, its connectors, and that the two ends,
  and only them, are terminated.
- **collisions**: two nodes transmitting at once. Expected now and then without PLCA. With PLCA
  there should be none: two nodes share an ID, a node does not use PLCA, or the transmit
  opportunity timers differ.
- **jabbers**: another node transmitted for too long: that node is faulty.
- **lost by this board**: frames the device received but did not read in time.

A count followed by `+` may have missed some: the chip stopped that counter at its maximum
between two readings, a reading failed, or the T1S port restarted. There were at least that many.

### Configure a T1L link

The defaults (autonegotiation on, automatic role, 1.0 Vpp) suit most links. To change them, give all
three values:

```bash
spenetctl t1l config set --autoneg on --role preferred-master --level 2.4
spenetctl t1l status
```

- Roles: `auto`, `preferred-master`, `preferred-slave`, `forced-master`, `forced-slave`. With
  `--autoneg off`, a `forced-*` role is required.
- With autonegotiation, `--level 2.4` asks for 2.4 Vpp: both ends use it when both can and either
  asks for it. `--level 1.0` asks for 1.0 Vpp but follows a partner that asks for 2.4;
  `--level 1.0-only` never uses 2.4 Vpp once the firmware has configured the PHY, a moment after
  power-on; until then the PHY advertises what its hardware strap sets, so a limit needed from
  power-on belongs in that strap.
  `spenetctl t1l status` shows the level in use.
- `spenetctl t1l diagnostics` shows the receive quality (SNR).

### Back up, restore or copy a configuration

Export the configuration before a firmware update, with an up-to-date `spenetctl`: a firmware whose
settings format or application changed starts from the defaults (`spenetctl status` says so), and
`config import` brings them back.

```bash
spenetctl config export my-setup.json        # `-` prints it instead
spenetctl config import my-setup.json --dry-run    # check only
spenetctl config import my-setup.json
```

The file holds the switch forwarding and mirroring, PLCA, termination and T1L settings, and the
MAC address if one is set. It can be loaded on another device: the MAC address is restored only on
the device it came from, and takes effect at the next start. Parts missing from the file are left
unchanged. Inside a part, a missing value takes its default and the report says so: a switch port
without `mirrors_to` mirrors nothing, an enabled PLCA block without timers gets the factory ones.

- A part that does not apply to the device (no such link, other switch ports) is skipped and
  reported; the others are applied. `--strict` refuses the whole file instead.
- An invalid value, or a file that is not a `spenetctl` configuration, is refused before anything
  changes.
- Each part is applied and read back; a part the device refuses is put back as it was, and the
  report says if that failed too. Exit code `7` means some parts failed; the others are kept and
  saved.

If the connection is lost during an import, reconnect and run `spenetctl config show` and
`spenetctl config mac show`.

### Change the device MAC address

```bash
spenetctl config mac show
spenetctl config mac set 02:12:34:56:78:9A
spenetctl reboot --yes            # the new address is used from the next start
spenetctl config mac clear        # back to the factory address (after a restart)
```

The address must be a locally administered unicast address (second-lowest bit of the first byte
set, as in `02:...`). Use `--allow-global` only with an address from an OUI you own. The USB serial
number never changes, so the computer still recognizes the same device.

### Return to factory settings

```bash
spenetctl config erase --yes
spenetctl reboot --yes
```

`erase` deletes the saved settings; the device keeps its current behavior until it restarts.

## When something is wrong

1. Run `spenetctl status`. A link that is down because nothing is plugged in is normal.
2. `degraded` or `fault`: the output names the affected part. `spenetctl stats <part>` shows its
   raw state and counters (`system`, `usb`, `mac`, `switch` or `bridge`, `t1s`, `t1l`, `term`,
   `config`).
3. Before restarting a device with a problem, save the evidence:
   `spenetctl status --json > status.json` and `spenetctl stats --json > stats.json`.
4. `spenetctl counters reset` clears the counters, for example before a test.

## Exit codes

| Code | Meaning |
|---:|---|
| `0` | success |
| `2` | invalid command line, or an argument the device refused |
| `3` | no device, or several and none selected |
| `4` | the device does not have this feature or link |
| `5` | communication error or timeout |
| `6` | the device refused the command, or answered something unexpected |
| `7` | the change could not be fully verified or saved |
| `70` | internal error in `spenetctl` |
| `130` | interrupted (Ctrl-C) |

A command that timed out is never repeated: check the result with a read command.

## Other commands

```text
spenetctl switch status | fdb                           # ports, counters, learned addresses
spenetctl switch isolate <PORT_A> <PORT_B> <on|off>     # ports: 0 USB, 1 T1L or Ethernet, 2 T1S
spenetctl fault clear                                   # forget a retained crash record
spenetctl raw <words...>                                # one console command, as is
```

Use `--help` on each command for its exact syntax.

## Development

```bash
cd cli/spenetctl && python3 -B -m unittest discover -s tests -t .
```

The tests run against console replies in the format of the firmware's `src/admin`; no device is
needed.
