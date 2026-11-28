# flash_split

Sets the option bytes to the 192 KiB Flash / 128 KiB RAM split the firmware needs, for a probe tool
that cannot write option bytes itself. With probe-rs, write [`../option-bytes.bin`](../option-bytes.bin)
instead (top-level README): no read protection (`a5`), the split (`3f`), the data bytes and write
protection left blank (`ff`), each byte followed by its complement.

```bash
cargo build --release --features board-t1s-t1l-wcu6   # or board-devkit-vct6, board-t1s-10base-t-wcu6
```

Flash `target/riscv32imfc-ch32v307/release/flash-split` like the firmware and reset the board. Leave
it powered for a few seconds: it waits two seconds, then rewrites the option bytes, and a reset in the
middle of the rewrite leaves them erased, which turns read protection on. The LED gives the result:

- slow blink: the split was already set;
- fast blink: written; reset the board, then flash the firmware;
- steady: failed.
