//! Switch between USB, 10BASE-T on the built-in PHY and 10BASE-T1S (`cargo switch-10base-t-t1s`).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use macaron_embassy::internal_port::Internal;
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
    let mac10 = Internal::prepare(&core, b.eth, b.eth_leds);
    let frames = core.frames();
    usb_ncm::serve(spawner, core, &t1s, mac10.exit());
    let (to_mac, to_t1s) = (mac10.exit(), t1s.exit());
    spawner.spawn(mac_task(spawner, frames, mac10, to_t1s).unwrap());
    spawner.spawn(t1s_task(frames, t1s, to_mac).unwrap());
    core::future::pending().await
}

// One task per physical port: a wake of one never polls the other (see `usb_ncm::serve_one`).
#[embassy_executor::task]
async fn mac_task(
    spawner: Spawner,
    frames: usb_ncm::Frames,
    mac10: Internal,
    to_t1s: usb_ncm::Exit,
) -> ! {
    usb_ncm::serve_one(core::pin::pin!(mac10.run(spawner, frames, Some(to_t1s)))).await
}
#[embassy_executor::task]
async fn t1s_task(frames: usb_ncm::Frames, t1s: T1s, to_mac: usb_ncm::Exit) -> ! {
    usb_ncm::serve_one(core::pin::pin!(t1s.run(frames, Some(to_mac)))).await
}
