#!/usr/bin/env python3
"""Run the firmware's host tests: format check, library tests of every build variant, TC6 tests.

Needs only this repository and the toolchain pinned in rust-toolchain.toml; build outputs
stay in target/. Prints one PASS/FAIL line per step and stops at the first failure.
"""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "target/native-tests"
# The tested combinations of ports, as the firmware's applications use them.
VARIANTS = {"switch-t1l-t1s": "t1l,t1s,term-relay", "switch-10base-t-t1s": "10base-t,t1s",
            "bridge-t1l": "t1l", "bridge-t1s": "t1s,term-relay", "bridge-10base-t": "10base-t"}
# Run outside the repo so the firmware .cargo/config.toml (RISC-V target, build-std)
# does not apply; the toolchain is still the one pinned in rust-toolchain.toml.
TOOLCHAIN = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
# The tests build for and run on this computer, whatever it is.
HOST = next(line.split()[1] for line in subprocess.run(
    ["rustc", "-vV"], env=dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN), cwd="/",
    capture_output=True, text=True, check=True).stdout.splitlines() if line.startswith("host:"))


def run(label, command, env, *, cwd="/"):
    result = subprocess.run(command, env=env, cwd=cwd)
    print(f"{label}: {'PASS' if result.returncode == 0 else 'FAIL'}", flush=True)
    if result.returncode:
        sys.exit(result.returncode)


def environment():
    return dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, CARGO_TARGET_DIR=str(ROOT / "target/native"),
                TMPDIR=str(WORK))


def fmt(env):
    run("fmt", ["cargo", "fmt", "--check"], env, cwd=ROOT)


def variants(env):
    for name, features in VARIANTS.items():
        run(name, ["cargo", "test", "--locked", "--lib", "--manifest-path",
                   str(ROOT / "tools/native/Cargo.toml"), "--target", HOST, "--features", features], env)


def tc6(env):
    for name in ("tc6_frame", "tc6_status"):
        binary = WORK / name
        run(f"{name}-build", ["rustc", "--test", "--edition=2024", "--target", HOST,
                              "--cfg", 'feature = "t1s"', str(ROOT / f"tools/{name}_tests.rs"),
                              "-o", str(binary)], env)
        run(name, [str(binary)], env)


def main():
    shutil.rmtree(WORK, ignore_errors=True)
    WORK.mkdir(parents=True)
    env = environment()
    try:
        fmt(env)
        variants(env)
        tc6(env)
    finally:
        shutil.rmtree(WORK, ignore_errors=True)


if __name__ == "__main__":
    main()
