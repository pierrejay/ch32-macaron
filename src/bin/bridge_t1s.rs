//! Bridge between USB and 10BASE-T1S (`cargo bridge-t1s`).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use macaron_embassy::t1s_port::T1s;
use macaron_embassy::{boot, ncn_device, usb_ncm};

#[embassy_executor::main(
    entry = "qingke_rt::entry",
    executor = "macaron_embassy::executor::Executor"
)]
async fn main(spawner: Spawner) -> ! {
    let (b, id) = boot::board();
    let product = boot::product(b.flash, b.led);
    #[cfg(term_relay)]
    macaron_embassy::term_control::init(b.relay, product.settings.term(), spawner);
    let core = usb_ncm::start(spawner, b.usb, id, product);
    let t1s = T1s::prepare(&core, ncn_device::Device::new(b.spi, b.ncn));
    let frames = core.frames();
    usb_ncm::serve(spawner, core, &t1s);
    spawner.spawn(frames_task(frames, t1s).unwrap());
    core::future::pending().await
}

#[embassy_executor::task]
async fn frames_task(frames: usb_ncm::Frames, t1s: T1s) -> ! {
    let t1s = core::pin::pin!(t1s.run(frames, None));
    usb_ncm::serve_one(t1s).await
}
