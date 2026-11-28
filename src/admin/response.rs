//! The single path that sends console replies over ACM.
use super::Connection;
use embassy_futures::select::{Either3, select3};
use embassy_usb::{
    class::cdc_acm::{ControlChanged, Sender},
    driver::Driver,
};
pub(super) async fn send<'d, D: Driver<'d>>(
    tx: &mut Sender<'d, D>,
    control: &ControlChanged<'d>,
    connection: &Connection,
    generation: u32,
    data: &[u8],
) -> bool {
    // Long reports span several packets (512 bytes at high speed, 64 at full speed). A reply
    // of an exact multiple ends with a zero-length packet, so the host sees its end.
    let size = usize::from(tx.max_packet_size());
    for part in 0..data.len() / size + 1 {
        let start = part * size;
        let bytes = &data[start..(start + size).min(data.len())];
        match select3(
            connection.changed(generation),
            control.control_changed(),
            tx.write_packet(bytes),
        )
        .await
        {
            Either3::Third(Ok(())) => {}
            _ => return false,
        }
    }
    true
}
