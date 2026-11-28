//! Switch between USB, 10BASE-T1L and 10BASE-T1S (`cargo switch-t1l-t1s`).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use macaron_embassy::t1l_port::T1l;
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
    let t1l = T1l::prepare(&core, b.rmii);
    let frames = core.frames();
    usb_ncm::serve(spawner, core, &t1s, t1l.exit());
    let (to_t1l, to_t1s) = (t1l.exit(), t1s.exit());
    spawner.spawn(t1l_task(spawner, frames, t1l, to_t1s).unwrap());
    spawner.spawn(t1s_task(frames, t1s, to_t1l).unwrap());
    core::future::pending().await
}

// One task per physical port: a wake of one never polls the other (see `usb_ncm::serve_one`).
#[embassy_executor::task]
async fn t1l_task(spawner: Spawner, frames: usb_ncm::Frames, t1l: T1l, to_t1s: usb_ncm::Exit) -> ! {
    usb_ncm::serve_one(core::pin::pin!(t1l.run(spawner, frames, Some(to_t1s)))).await
}
#[embassy_executor::task]
async fn t1s_task(frames: usb_ncm::Frames, t1s: T1s, to_t1l: usb_ncm::Exit) -> ! {
    usb_ncm::serve_one(core::pin::pin!(t1s.run(frames, Some(to_t1l)))).await
}
