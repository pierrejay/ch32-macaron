# ch32-hal, patched

Source: https://github.com/ch32-rs/ch32-hal, commit `bbcabaac96f482b1cfaea111d2fc938095b9a2fd`,
without its examples and CI. MIT / Apache-2.0 notices are kept. The local fixes are listed in
the top-level README.

`src/eth/v1/` is newer: it is ch32-hal `main` at `e02fd620e3e6c5e9e9b60a440541469343601eb0`
(#256), with the commits above it in this repository on top, each one written to apply to
ch32-hal as it is.
