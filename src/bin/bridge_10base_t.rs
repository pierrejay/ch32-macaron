//! Bridge between USB and 10BASE-T on the built-in PHY (`cargo bridge-10base-t`).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use macaron_embassy::internal_port::Internal;
use macaron_embassy::{boot, usb_ncm};

#[embassy_executor::main(
    entry = "qingke_rt::entry",
    executor = "macaron_embassy::executor::Executor"
)]
async fn main(spawner: Spawner) -> ! {
    let (b, id) = boot::board();
    let product = boot::product(b.flash, b.led);
    let core = usb_ncm::start(spawner, b.usb, id, product);
    let mac10 = Internal::prepare(&core, b.eth, b.eth_leds);
    let frames = core.frames();
    usb_ncm::serve(spawner, core, mac10.exit());
    spawner.spawn(frames_task(spawner, frames, mac10).unwrap());
    core::future::pending().await
}

#[embassy_executor::task]
async fn frames_task(spawner: Spawner, frames: usb_ncm::Frames, mac10: Internal) -> ! {
    let mac10 = core::pin::pin!(mac10.run(spawner, frames, None));
    usb_ncm::serve_one(mac10).await
}
