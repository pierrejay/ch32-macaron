#![allow(dead_code)]
#![feature(optimize_attribute)]
#[path="../../../src/t1l/t1l_config.rs"] mod t1l_config;
// Port modules compile with their port, as in the firmware.
#[cfg(feature = "t1l")]
#[path="../../../src/t1l/t1l_control.rs"] mod t1l_control;
#[path="../../../src/clock_boot.rs"]
mod clock_boot;
#[path="../../../vendor/ch32-hal/src/rcc/clock_wait.rs"]
mod clock_wait;
#[cfg(test)]
mod dma_irq_tests;
#[path="../../../vendor/ch32-hal/src/usbhs/diagnostics.rs"]
mod usb_irq;
#[path="../../../vendor/ch32-hal/src/dma/diagnostics.rs"]
mod dma_irq;
#[path="../../../src/system/mod.rs"]
mod system;

#[cfg(test)]
#[path = "../../../vendor/ch32-hal/src/rcc/flash_mode.rs"]
mod settings_flash_mode;
#[cfg(test)]
#[path = "../../../src/settings/settings_boot.rs"]
mod settings_boot;
#[cfg(test)]
#[path="../../../src/settings/settings_runtime.rs"]
mod settings_runtime;

#[cfg(test)]
#[path = "../../../src/settings/settings.rs"]
mod settings;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
#[path = "../../../src/settings/settings_flash.rs"]
mod settings_flash;
#[path = "../../../src/admin/admin_usb.rs"]
mod admin_usb;
#[cfg(test)]
mod admin_usb_tests;
// The bridge variants' console.
#[cfg(all(test, not(switching)))]
mod console_ports_tests;
#[path = "../../../src/admin/management.rs"]
mod management;
#[path="../../../src/admin/health.rs"]
mod health;
#[path="../../../src/admin/reboot.rs"]
mod reboot;

#[cfg(not(switching))]
#[path = "../../../src/switch/bridge.rs"]
mod bridge;
#[cfg(switching)]
#[path = "../../../src/switch/fdb.rs"]
mod fdb;
#[path = "../../../src/switch/port.rs"]
mod port;
#[cfg(switching)]
#[path = "../../../src/switch/switch.rs"]
mod switch;
#[path = "../../../src/switch/routing.rs"]
mod routing;
#[path = "../../../src/usb/usb_session.rs"]
mod usb_session;
#[path = "../../../src/switch/frame.rs"]
mod frame;
#[path = "../../../src/switch/frame_pool.rs"]
mod frame_pool;
#[path = "../../../src/switch/forward.rs"]
mod forward;
#[cfg(test)]

#[cfg(test)]
mod tests {
    use super::usb_session::{Session, UsbEvents};
    use core::{future::Future, pin::pin, task::{Context, Poll, Waker}};
    use embassy_futures::select::{select,Either};
    use embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel};
    use embassy_usb::{Handler, driver::EndpointAddress, types::InterfaceNumber};
    fn interface() -> InterfaceNumber { InterfaceNumber(1) }
    fn endpoints() -> [EndpointAddress;2] { [0x03.into(),0x84.into()] }
    fn activate(events: &mut UsbEvents<'_>) { events.configured(true);events.set_alternate_setting(interface(),1); }

    #[test]
    fn initialization_waits_for_the_acknowledged_current_connection() {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface(),endpoints());
        activate(&mut events);let first=session.current();assert_eq!(session.active(),0);
        events.set_alternate_setting(interface(),1);let second=session.current();assert_ne!(first,second);
        assert!(!session.mark_ready(first));assert_eq!(session.active(),0);
        assert!(session.mark_ready(second));assert_eq!(session.active(),second);
        events.reset();assert_eq!(session.active(),0);assert!(!session.mark_ready(second));
        activate(&mut events);let third=session.current();assert_eq!(session.active(),0);
        assert!(session.mark_ready(third));assert_eq!(session.active(),third);
    }
    #[test]
    fn late_usb_errors_cannot_poison_new_generation_or_clear_its_own_failure() {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface(),endpoints());activate(&mut events);
        let first=session.current();session.report_failure(first);assert!(session.failed());
        events.reset();assert!(!session.failed());activate(&mut events);let next=session.current();
        session.report_failure(first);assert!(!session.failed());session.report_failure(next);assert!(session.failed());
        session.report_failure(first);assert!(session.failed());session.report_failure(0);assert!(session.failed());
        events.reset();let closed=session.current();session.report_failure(closed);assert!(!session.failed());
        activate(&mut events);assert!(!session.failed());
    }
    #[test]
    fn reset_interrupts_real_full_embassy_queue_and_does_not_replay_admitted_copy() {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface(),endpoints());activate(&mut events);
        let epoch=session.current();assert_eq!(epoch&1,1);
        let a=Channel::<NoopRawMutex,u8,2>::new();let b=Channel::<NoopRawMutex,u8,2>::new();
        b.try_send(1).unwrap();b.try_send(2).unwrap();
        let mut operation=pin!(select(session.changed(epoch),async {
            a.send(9).await;b.send(9).await;
        }));
        let mut cx=Context::from_waker(Waker::noop());
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        assert_eq!(a.len(),1);events.reset();assert_eq!(session.current()&1,0);
        assert!(matches!(operation.as_mut().poll(&mut cx),Poll::Ready(Either::First(()))));
        drop(operation);assert_eq!(a.try_receive().unwrap(),9);assert!(a.is_empty());
        assert_eq!(b.try_receive().unwrap(),1);assert_eq!(b.try_receive().unwrap(),2);assert!(b.is_empty());
        activate(&mut events);assert_ne!(session.current(),epoch);
    }
    #[test]
    fn all_control_transitions_retire_old_generation_without_rx_writer() {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface(),endpoints());activate(&mut events);
        let mut previous=session.current();
        events.set_alternate_setting(InterfaceNumber(3),0);assert_eq!(session.current(),previous);
        events.endpoint_stalled(0x86.into(),true);assert_eq!(session.current(),previous);
        for operation in 2..7 {
            match operation {
                0=>events.endpoint_stalled(endpoints()[0],true),
                1=>events.endpoint_stalled(endpoints()[0],false),
                2=>events.configured(true),
                3=>events.set_alternate_setting(interface(),0),
                4=>events.set_alternate_setting(interface(),1),
                5=>events.configured(false),
                _=>events.enabled(false),
            }
            assert_ne!(session.current(),previous);previous=session.current();
        }
        assert_eq!(previous&1,0);
    }
    #[test]
    fn pending_tx_and_rx_are_both_woken_and_stale_tx_is_cancelled_before_poll() {
        use std::sync::{Arc,atomic::{AtomicU32,Ordering}};
        struct Count(AtomicU32);impl std::task::Wake for Count { fn wake(self:Arc<Self>) { self.0.fetch_add(1,Ordering::Relaxed); } }
        let session=Session::new();let mut events=UsbEvents::new(&session,interface(),endpoints());activate(&mut events);let epoch=session.current();
        let counter=Arc::new(Count(AtomicU32::new(0)));let waker=Waker::from(counter.clone());let mut cx=Context::from_waker(&waker);
        let mut rx=pin!(session.changed(epoch));let mut tx=pin!(session.changed(epoch));
        assert!(rx.as_mut().poll(&mut cx).is_pending());assert!(tx.as_mut().poll(&mut cx).is_pending());
        events.reset();assert_eq!(counter.0.load(Ordering::Relaxed),1); // Watch deduplicates the same task waker.
        assert!(rx.as_mut().poll(&mut cx).is_ready());assert!(tx.as_mut().poll(&mut cx).is_ready());
        let polls=core::cell::Cell::new(0);
        let mut stale=pin!(select(session.changed(epoch),core::future::poll_fn(|_| { polls.set(polls.get()+1);Poll::Ready(()) })));
        assert!(matches!(stale.as_mut().poll(&mut cx),Poll::Ready(Either::First(()))));assert_eq!(polls.get(),0);
    }
}

#[cfg(test)]
mod isolation_tests {
    use crate::{frame::Frame,forward::{Port,PortStats,RETENTION_MS}};
    fn frame(seq:u32)->Frame { let mut bytes=[0x55;60];bytes[..4].copy_from_slice(&seq.to_le_bytes());Frame::copy_from(&bytes).unwrap() }
    #[test]
    fn either_full_port_cannot_starve_the_healthy_one_or_duplicate_a_copy() {
        for blocked in 0..2 {
            let a=PortStats::new();let b=PortStats::new();let ports=[Port::new(&a),Port::new(&b)];
            for p in &ports {p.bind_epoch(3);p.set_available(true);}
            let healthy=1-blocked;
            for seq in 0..100 {
                crate::test_support::offer_each(frame(seq),3,3,0,&[&ports[0],&ports[1]]);
                assert_eq!(ports[healthy].take(3).unwrap().frame,frame(seq));
                assert!(ports[healthy].take(3).is_none());
            }
            let stats=[&a,&b];assert_eq!(stats[blocked].snapshot()[1..3],[2,98]);
            ports[blocked].set_available(false);assert_eq!(stats[blocked].snapshot()[6],2);
            for seq in 100..150 {
                crate::test_support::offer_each(frame(seq),3,3,10,&[&ports[0],&ports[1]]);
                assert_eq!(ports[healthy].take(3).unwrap().frame,frame(seq));
            }
            assert_eq!(stats[blocked].snapshot()[3],50);
            assert_eq!(stats[healthy].snapshot()[1],150);
            assert!(ports[blocked].take(3).is_none());
        }
    }
    #[test]
    fn carrier_loss_purges_old_copies_and_cannot_replay_them_on_return() {
        let stats=PortStats::new();let port=Port::new(&stats);port.bind_epoch(3);port.set_available(true);
        for seq in 0..2 {crate::test_support::offer_each(frame(seq),3,3,0,&[&port]);}
        port.set_available(false);crate::test_support::offer_each(frame(2),3,3,1,&[&port]);port.bind_epoch(3);port.set_available(true);
        assert!(port.take(3).is_none());crate::test_support::offer_each(frame(3),3,3,2,&[&port]);
        assert_eq!(port.take(3).unwrap().frame,frame(3));assert!(port.take(3).is_none());
        assert_eq!(stats.snapshot(),[1,3,0,1,0,0,2]);
    }
    #[test]
    fn retired_epochs_are_rejected_but_admitted_frames_have_no_private_retention_timer() {
        let stats=PortStats::new();let port=Port::new(&stats);port.bind_epoch(3);port.set_available(true);
        crate::test_support::offer_each(frame(0),3,5,0,&[&port]);assert!(port.take(5).is_none());
        crate::test_support::offer_each(frame(1),3,3,0,&[&port]);assert!(port.take(5).is_none());
        port.bind_epoch(5);crate::test_support::offer_each(frame(2),5,5,0,&[&port]);assert_eq!(port.take(5).unwrap().frame,frame(2));
        crate::test_support::offer_each(frame(3),5,5,RETENTION_MS,&[&port]);
        assert_eq!(port.take(5).unwrap().frame,frame(3));
        assert_eq!(stats.snapshot()[4..6],[0,2]);
    }
}

#[cfg(test)]
extern crate self as ch32_metapac;
#[cfg(test)]
pub mod usbhs { pub use crate::usbhs_harness::vals; }
#[cfg(test)]
pub mod usb {
    pub trait Dir {}
    pub struct InOut; impl Dir for InOut {}
    pub struct In; impl Dir for In {}
    pub struct Out; impl Dir for Out {}
}
#[cfg(test)]
mod usbhs_harness;
#[cfg(test)]
mod endpoint_buffer_tests;
#[cfg(test)]
#[path = "../../../vendor/embassy-usb/src/class/cdc_ncm/ntb16.rs"]
mod ntb_initialization;
// The NCM control replies; they read the NTB16 module as their sibling `ntb16`.
#[cfg(test)]
use ntb_initialization as ntb16;
#[cfg(test)]
#[path = "../../../vendor/embassy-usb/src/class/cdc_ncm/protocol.rs"]
mod ncm_protocol;
#[cfg(test)]
#[path = "../../../vendor/embassy-usb/src/speed.rs"]
mod usb_speed;

#[cfg(test)]
#[path="../../../src/t1l/mdio_c22.rs"]
mod mdio_c22;
#[cfg(all(test, feature = "t1l"))]
#[path="../../../src/t1l/dp83.rs"]
mod dp83;

#[cfg(test)]
mod no_traffic_snapshot_tests {
    use crate::usb_session::{Session,UsbEvents};
    use embassy_usb::{Handler,control::{Request,RequestType,Recipient},driver::Direction,types::InterfaceNumber};
    #[test]
    fn traffic_request_is_unhandled_without_recovery_feature() {
        let session=Session::new();let mut observer=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);let mut buf=[0xa5;64];
        let req=Request {direction:Direction::In,request_type:RequestType::Vendor,recipient:Recipient::Device,request:0x60,value:0x4d41,index:0,length:64};
        assert!(observer.control_in(req,&mut buf).is_none());assert_eq!(buf,[0xa5;64]);assert_eq!(session.current(),0);
    }
}

#[cfg(any(test, feature = "t1s"))]
#[path = "../../../src/t1s/tc6_frames.rs"]
mod tc6_frames;
#[cfg(any(test, feature = "t1s"))]
#[path = "../../../src/t1s/tc6_wire.rs"]
mod tc6_wire;

#[cfg(test)]
mod ncm_batch_tests;

#[cfg(feature = "t1s")]
#[path = "../../../src/t1s/plca.rs"]
mod plca;
#[cfg(feature = "t1s")]
#[path = "../../../src/t1s/tc6_stats.rs"]
mod tc6_stats;
#[cfg(feature = "t1s")]
#[path = "../../../src/t1s/wire_counters.rs"]
mod wire_counters;
#[path = "../../../src/t1s/ncn_init.rs"]
mod ncn_init;
#[path = "../../../src/t1s/tc6_control.rs"]
mod tc6_control;
#[cfg(all(test, feature = "t1s"))]
mod plca_tests;

#[cfg(test)]
mod frame_pool_tests;


#[path = "../../../src/t1s/tc6_status.rs"]
mod tc6_status;

#[cfg(test)]
mod task_migration_tests {
    use super::usb_session::{Session, UsbEvents};
    use core::{future::Future, pin::pin, task::{Context, Poll, Waker}};
    use embassy_usb::{Handler, types::InterfaceNumber};
    use std::sync::{Arc, atomic::{AtomicU32, Ordering}};
    struct Count(AtomicU32);
    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) { self.0.fetch_add(1, Ordering::Relaxed); }
    }
    #[test]
    fn session_change_wakes_all_eight_cooperative_consumers() {
        let session = Session::new();
        let mut events = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        events.configured(true); events.set_alternate_setting(InterfaceNumber(1), 1);
        let counters: [_; 8] = core::array::from_fn(|_| Arc::new(Count(AtomicU32::new(0))));
        let wakers: [_; 8] = core::array::from_fn(|i| Waker::from(counters[i].clone()));
        let epoch = session.current();
        let mut waiters = core::array::from_fn::<_, 8, _>(|_| Box::pin(session.changed(epoch)));
        for (waiter, waker) in waiters.iter_mut().zip(&wakers) {
            assert_eq!(waiter.as_mut().poll(&mut Context::from_waker(waker)), Poll::Pending);
        }
        events.reset();
        for counter in &counters { assert_eq!(counter.0.load(Ordering::Relaxed), 1); }
    }
    #[test]
    fn session_readiness_waits_for_ready_ack_and_lab_arm_without_a_timer() {
        let session=Session::new();
        let mut events=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);

        let mut wait=pin!(session.wait_ready());
        let mut cx=Context::from_waker(Waker::noop());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        events.configured(true);events.set_alternate_setting(InterfaceNumber(1),1);
        assert!(wait.as_mut().poll(&mut cx).is_pending(),"candidate is not an acknowledged session");
        let epoch=session.current();assert!(session.mark_ready(epoch));

        assert_eq!(wait.as_mut().poll(&mut cx),Poll::Ready(epoch));
    }
    #[test]
    fn same_epoch_io_failure_cancels_all_pending_data_owners() {
        let session = Session::new();
        let mut events = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        events.configured(true); events.set_alternate_setting(InterfaceNumber(1), 1);
        let epoch = session.current(); assert!(session.mark_ready(epoch));
        let mut rx = pin!(session.invalidated(epoch));
        let mut tx = pin!(session.invalidated(epoch));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(rx.as_mut().poll(&mut cx).is_pending());
        assert!(tx.as_mut().poll(&mut cx).is_pending());
        session.report_failure(epoch);
        assert_eq!(session.current(), epoch);
        assert!(rx.as_mut().poll(&mut cx).is_ready());
        assert!(tx.as_mut().poll(&mut cx).is_ready());
        assert!(!session.mark_ready(epoch));
    }
    #[cfg(feature = "t1s")]
    #[test]
    fn cancelled_admin_reply_is_consumed_before_a_new_request() {
        use crate::plca::{Control, Request, Kind};
        let control = Control::new(); control.owner_ready();
        let id = control.submit(Request::Read).unwrap();
        control.owner_stopped(); // terminal reply, with no CDC receiver currently polling
        control.owner_ready();
        assert_eq!(control.submit(Request::Read).unwrap_err().kind, Kind::Busy);
        let mut reply = pin!(control.completed(id));
        assert!(matches!(reply.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(Err(_))));
        assert!(control.submit(Request::Read).is_ok());
    }
}

#[path = "../../../src/static_cell.rs"]
mod static_cell;
#[path = "../../../src/slot.rs"]
mod slot;

#[path="../../../src/usb/ncm_tasks.rs"]
mod ncm_tasks;

#[cfg(test)]
mod queue_storage_tests {
    #[test]
    fn physical_port_headers_do_not_embed_their_zero_payload_storage() {
        assert!(core::mem::size_of::<crate::forward::Port<'_>>() <= 32);
        assert!(core::mem::size_of::<crate::slot_port::Port<'_>>() <= 32);
    }
}

#[path="../../../src/t1l/rmii_owner.rs"]
mod rmii_owner;
#[path="../../../src/t1l/rmii_recovery.rs"]
mod rmii_recovery;
// The MAC owner's counts; the native console tests run without a MAC.
#[cfg(feature = "mac-port")]
mod rmii_runtime {
    pub(crate) fn counts() -> [u32; 3] {
        [0, 0, 0]
    }
    pub(crate) fn reset_counts() {}
}
#[cfg(test)]
mod rmii_owner_tests;

#[path="../../../src/switch/slot_port.rs"]
mod slot_port;
#[cfg(feature = "t1s")]
#[path="../../../src/t1s/tc6_owner.rs"]
mod tc6_owner;

#[cfg(all(test, feature = "t1s"))]
mod tc6_owner_tests;

#[cfg(test)]
mod test_support;

// Three ports and isolation: the switch only.
#[cfg(all(test, switching))]
mod isolated_routing_tests;

#[path="../../../src/switch/usb_ingress.rs"]
mod usb_ingress;
#[cfg(test)]
mod usb_ingress_tests;

#[path="../../../src/executor.rs"]
mod executor;


#[cfg(feature = "t1s")]
#[path="../../../src/t1s/tc6_recovery.rs"]
mod tc6_recovery;


use settings::format as settings_format;
#[cfg(test)]
mod settings_format_tests;

#[cfg(all(test, feature = "t1s"))]
mod ncn_boot_tests;

#[path="../../../src/t1l/mac_diag.rs"]
mod mac_diag;

#[path="../../../src/usb/ntb_egress.rs"] mod ntb_egress;

#[path="../../../src/t1s/term.rs"] mod term;
#[path="../../../src/t1s/term_control.rs"] mod term_control;

#[path="../../../src/settings/mac_config.rs"] mod mac_config;
#[path="../../../src/settings/mac_control.rs"] mod mac_control;

#[path="../../../src/identity.rs"] mod identity;




#[cfg(all(test, feature = "t1l", feature = "t1s"))]
mod config_console_tests;



#[cfg(feature = "t1s")]
mod tc6_runtime { pub fn identity()->[u32;4] { [0xbc0189a1,0,0,0] } }

#[path="../../../src/usb/msos.rs"] mod usb_msos;
