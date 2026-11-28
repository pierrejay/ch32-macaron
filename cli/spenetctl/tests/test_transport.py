from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from spenet.transport import PosixSerialTransport, TransportError, candidate_ports

try:  # Unix only; the tests that need a pseudo-terminal are skipped elsewhere.
    import pty
except ImportError:
    pty = None


class TransportTest(unittest.TestCase):
    def test_macos_callout_and_tty_names_are_one_candidate(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            callout = root / "cu.usbmodem101"
            tty = root / "tty.usbmodem101"
            callout.touch()
            tty.touch()

            ports = candidate_ports([str(root / "cu.*"), str(root / "tty.*")])

        self.assertEqual([str(callout)], ports)

    def test_linux_rejects_a_composite_without_an_ncm_function_before_opening_it(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            console = root / "ttyACM1"
            probe = root / "ttyACM0"
            console.touch()
            probe.touch()

            interfaces = {str(console): True, str(probe): False}
            with patch("spenet.transport.has_ncm_sibling",
                       side_effect=lambda path: interfaces[path]):
                ports = candidate_ports([str(root / "ttyACM*")])

        self.assertEqual([str(console)], ports)

    def test_missing_usb_metadata_is_never_a_compatibility_gate(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            candidate = Path(directory) / "ttyACM7"
            candidate.touch()
            with patch("spenet.transport.has_ncm_sibling", return_value=None):
                ports = candidate_ports([str(Path(directory) / "ttyACM*")])
        self.assertEqual([str(candidate)], ports)


@unittest.skipIf(sys.platform == "win32" or pty is None, "POSIX transport")
class PosixSerialTransportTest(unittest.TestCase):
    def test_writing_to_a_console_that_vanished_is_a_transport_error(self) -> None:
        # The pseudo-terminal peer stands for the USB device: once it is gone, write() fails with
        # EIO as it does after an unplug. read() already reported that as a TransportError, and so
        # does the Windows transport; an OSError here surfaced as "internal error in spenetctl".
        master, slave = pty.openpty()
        transport = PosixSerialTransport(os.ttyname(slave))
        transport._fd = slave
        os.close(master)
        try:
            with self.assertRaisesRegex(TransportError, "write failed"):
                transport.write(b"!system version\n", 0.5)
        finally:
            transport.close()

    def test_a_node_that_is_not_a_working_tty_is_a_transport_error_that_frees_the_port(self) -> None:
        # termios.error is not an OSError. A second failure that says "already in use" instead of
        # "cannot configure" would mean the first attempt leaked its descriptor and lock.
        for _ in range(2):
            transport = PosixSerialTransport(os.devnull)
            with self.assertRaisesRegex(TransportError, "cannot configure"):
                transport.open()


if __name__ == "__main__":
    unittest.main()
