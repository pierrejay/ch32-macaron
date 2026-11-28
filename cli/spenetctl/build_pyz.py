#!/usr/bin/env python3
"""Build the dependency-free spenetctl Python zip application."""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parent
PACKAGE = ROOT / "spenet"
# The repository keeps every build output under its target/ directory.
DEFAULT_OUTPUT = ROOT.parent.parent / "target" / "spenetctl.pyz"
SHEBANG = b"#!/usr/bin/env python3\n"
MAIN = b"from spenet.cli import main\n\nraise SystemExit(main())\n"
ZIP_TIMESTAMP = (1980, 1, 1, 0, 0, 0)


def _entry(name: str) -> zipfile.ZipInfo:
    info = zipfile.ZipInfo(name, ZIP_TIMESTAMP)
    info.compress_type = zipfile.ZIP_DEFLATED
    info.create_system = 3
    info.external_attr = 0o644 << 16
    return info


def _sources() -> list[tuple[str, bytes]]:
    sources = [("__main__.py", MAIN)]
    for source in sorted(PACKAGE.rglob("*.py")):
        archive_name = source.relative_to(ROOT).as_posix()
        sources.append((archive_name, source.read_bytes()))
    return sorted(sources)


def build(output: Path) -> str:
    """Atomically write a deterministic, directly executable Python zip application."""

    output = output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w+b", prefix=f".{output.name}.", dir=output.parent, delete=False
        ) as stream:
            temporary = Path(stream.name)
            stream.write(SHEBANG)
            with zipfile.ZipFile(
                stream, mode="a", compression=zipfile.ZIP_DEFLATED, compresslevel=9
            ) as archive:
                for name, contents in _sources():
                    archive.writestr(_entry(name), contents, compresslevel=9)
        temporary.chmod(0o755)
        os.replace(temporary, output)
        temporary = None
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)

    return hashlib.sha256(output.read_bytes()).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", nargs="?", type=Path, default=DEFAULT_OUTPUT)
    args = parser.parse_args()
    digest = build(args.output)
    output = args.output.resolve()
    print(f"built {output} ({output.stat().st_size} bytes, sha256 {digest})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
