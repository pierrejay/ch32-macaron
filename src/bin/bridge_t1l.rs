//! Bridge between USB and 10BASE-T1L (`cargo bridge-t1l`).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use macaron_embassy::t1l_port::T1l;
use macaron_embassy::{boot, usb_ncm};

#[embassy_executor::main(
    entry = "qingke_rt::entry",
    executor = "macaron_embassy::executor::Executor"
)]
async fn main(spawner: Spawner) -> ! {
    let (b, id) = boot::board();
    let product = boot::product(b.flash, b.led);
    let core = usb_ncm::start(spawner, b.usb, id, product);
    let t1l = T1l::prepare(&core, b.rmii);
    let frames = core.frames();
    usb_ncm::serve(spawner, core, t1l.exit());
    spawner.spawn(frames_task(spawner, frames, t1l).unwrap());
    core::future::pending().await
}

#[embassy_executor::task]
async fn frames_task(spawner: Spawner, frames: usb_ncm::Frames, t1l: T1l) -> ! {
    let t1l = core::pin::pin!(t1l.run(spawner, frames, None));
    usb_ncm::serve_one(t1l).await
}
