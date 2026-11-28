//! Payload ownership is transferred without moving its initialized storage.
use crate::frame_pool::test_pool;
#[test]
fn moving_a_frame_owner_keeps_payload_in_place_and_owner_small() {
    let mut frame = test_pool().allocate().unwrap();
    assert!(frame.append(&[7; 1514]));
    let address = frame.data().as_ptr();
    assert!(core::mem::size_of_val(&frame) <= 24, "the owner must not contain the payload");
    let moved = Box::new(frame);
    assert_eq!(moved.data().as_ptr(), address);
    assert_eq!(moved.data(), &[7; 1514]);
}

#[test]
fn shared_usb_queue_contains_only_small_owners() {
    assert!(core::mem::size_of::<crate::forward::Queue>() <= 384,
        "the shared queue must not contain payload copies");
}

#[test]
fn ntb_writer_owns_one_buffer_and_cancellation_returns_it_without_holding_slots() {
    let pool=test_pool();let queue=crate::forward::Queue::with_pool(pool);
    assert!(queue.try_send_bytes(&[3;1514],3).is_ok());
    let writer=queue.try_take().unwrap();assert_eq!(writer.ntb().payload_bytes(),1514);
    assert_eq!(queue.resident(),1);assert_eq!(pool.in_use(),0);
    assert_eq!(crate::test_support::fill_usb(&queue,3),32);
    assert!(queue.try_send_bytes(&[7;60],3).is_err());assert_eq!(writer.ntb().bytes()[152],3);
    drop(writer);assert_eq!(queue.resident(),2);
    queue.purge(5);assert!(queue.is_empty());assert_eq!(pool.in_use(),0);
}

#[test]
fn usb_admission_copies_and_releases_each_slot_while_building_thirty_two_datagrams() {
    let pool=test_pool();let queue=crate::forward::Queue::with_pool(pool);
    for tag in 0..32 {
        let mut frame=pool.allocate().unwrap();assert!(frame.append(&[tag;60]));
        assert!(queue.try_send_slot(crate::forward::SlotPacket {epoch:3,frame}).is_ok());
        assert_eq!(pool.in_use(),0,"USB admission copies into NTB and immediately releases its input slot");
    }
}
