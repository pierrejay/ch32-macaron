#[path = "../src/switch/frame_pool.rs"] mod frame_pool;
#[path = "../src/switch/frame.rs"]
mod frame;
// Native tests of the production ownership and chunk-word code.
#[path = "../src/t1s/tc6_wire.rs"]
mod tc6_wire;
#[path = "../src/t1s/tc6_frames.rs"]
mod tc6_frames;
