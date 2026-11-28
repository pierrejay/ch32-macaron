#![allow(dead_code)]
#[path = "../src/switch/frame.rs"]
mod frame;
#[path = "../src/switch/frame_pool.rs"]
mod frame_pool;
#[path = "../src/t1s/ncn_init.rs"]
mod ncn_init;
#[path = "../src/t1s/tc6_control.rs"]
mod tc6_control;
#[path = "../src/t1s/tc6_frames.rs"]
mod tc6_frames;
#[path = "../src/t1s/tc6_status.rs"]
mod tc6_status;
#[path = "../src/t1s/tc6_wire.rs"]
mod tc6_wire;
#[cfg(test)]
mod status_tests {
    use super::*;
    use tc6_frames::{BATCH_BYTES, Delivery, Engine, RxEvent};
    use tc6_status::{Error, service};
    use tc6_wire::{CHUNK, odd_parity};
    struct Io {
        word: u32,
        read_error: bool,
        ack_error: bool,
        calls: Vec<(u8, u16, Option<u32>)>,
    }
    impl Io {
        fn new(word: u32) -> Self {
            Self {
                word,
                read_error: false,
                ack_error: false,
                calls: vec![],
            }
        }
    }
    impl ncn_init::Port for Io {
        type Error = ();
        fn read(&mut self, m: u8, a: u16) -> Result<u32, ()> {
            self.calls.push((m, a, None));
            if self.read_error {
                Err(())
            } else {
                Ok(self.word)
            }
        }
        fn write(&mut self, m: u8, a: u16, v: u32) -> Result<(), ()> {
            self.calls.push((m, a, Some(v)));
            if self.ack_error { Err(()) } else { Ok(()) }
        }
        fn transient_reply(_: &()) -> bool {
            false
        }
        async fn delay(&mut self, _: u64) {
            panic!("no retry")
        }
        fn now_ms(&self) -> u64 {
            0
        }
        fn reset(&mut self, _: bool) {
            panic!("no reset")
        }
        fn reset_low(&self) -> bool {
            panic!("no reset read")
        }
    }
    fn chunk(bytes: &[u8], flags: u32, rca: u8) -> [u8; CHUNK] {
        let mut c = [0; CHUNK];
        c[..bytes.len()].copy_from_slice(bytes);
        c[64..].copy_from_slice(
            &odd_parity((1 << 29) | (31 << 1) | ((rca as u32) << 24) | flags).to_be_bytes(),
        );
        c
    }
    fn one(e: &mut Engine, c: [u8; CHUNK], emit: impl FnMut(RxEvent) -> Delivery) {
        let mut tx = [0; BATCH_BYTES];
        let f = e.prepare_flight(&mut tx).unwrap();
        assert_eq!(f.chunks(), 1);
        f.complete(&c, 10, || 11, emit).unwrap();
    }
    fn exst(e: &mut Engine) {
        one(e, chunk(&[], 1 << 31, 0), |_| panic!("no RX"));
    }
    #[test]
    fn eight_exst_footers_are_drained_before_one_status_read_and_ack() {
        let mut e = Engine::new(31);
        one(&mut e, chunk(&[], 0, 8), |_| panic!());
        let mut tx = [0; BATCH_BYTES];
        let flight = e.prepare_flight(&mut tx).unwrap();
        assert_eq!(flight.chunks(), 8);
        let mut response = [0; BATCH_BYTES];
        for c in response.chunks_exact_mut(CHUNK) {
            c.copy_from_slice(&chunk(
                &[7; 64],
                (1 << 31) | (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8),
                0,
            ));
        }
        let mut frames = vec![];
        flight
            .complete(
                &response,
                100,
                || 101,
                |event| {
                    let RxEvent::Frame(f,_) = event else { panic!() };
                    frames.push(f.data().to_vec());
                    Delivery::Sent
                },
            )
            .unwrap();
        assert_eq!(frames, vec![vec![7; 60]; 8]);
        let mut io = Io::new(8);
        service(&mut io, &mut e).unwrap();
        service(&mut io, &mut e).unwrap();
        assert_eq!(io.calls, [(0, 8, None), (0, 8, Some(8))]);
        assert_eq!(e.counters().rxboe_isolated_reads, 1);
    }
    #[test]
    fn isolated_rxboe_is_read_and_acked_once_without_reset_or_replay() {
        let mut e = Engine::new(31);
        exst(&mut e);
        let mut io = Io::new(8);
        service(&mut io, &mut e).unwrap();
        let mut n = 0;
        one(
            &mut e,
            chunk(
                &[0x42; 64],
                (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8),
                0,
            ),
            |event| {
                let RxEvent::Frame(f,_) = event else { panic!() };
                assert_eq!(f.data(), &[0x42; 60]);
                n += 1;
                Delivery::Sent
            },
        );
        assert_eq!(n, 1);
        assert_eq!(e.counters().rx_frames, 1);
        assert!(e.fault().is_none());
        assert_eq!(io.calls.len(), 2);
    }
    #[test]
    fn isolated_latch_preserves_every_valid_partial_length_and_position() {
        for len in [60usize, 61, 64, 65, 128, 1514] {
            let mut wire = vec![0x5a; len];
            wire.extend([1, 2, 3, 4]);
            let count = wire.len().div_ceil(64);
            for latch in 0..count {
                let mut e = Engine::new(31);
                let mut delivered = vec![];
                let mut io = Io::new(8);
                for (i, bytes) in wire.chunks(64).enumerate() {
                    let flags = (1 << 21)
                        | (u32::from(i == 0) << 20)
                        | (u32::from(i + 1 == count) << 14)
                        | if i + 1 == count {
                            ((bytes.len() - 1) as u32) << 8
                        } else {
                            0
                        }
                        | (u32::from(i == latch) << 31);
                    one(&mut e, chunk(bytes, flags, 0), |event| {
                        let RxEvent::Frame(f,_) = event else { panic!() };
                        delivered.push(f.data().to_vec());
                        Delivery::Sent
                    });
                    service(&mut io, &mut e).unwrap();
                }
                assert_eq!(delivered, vec![vec![0x5a; len]]);
                assert_eq!(e.counters().rxboe_isolated_reads, 1);
                assert_eq!(io.calls.len(), 2);
            }
        }
    }
    #[test]
    fn status_between_partial_frames_keeps_fd_scoped_to_its_own_end() {
        for fd in [false, true] {
            let mut e = Engine::new(31);
            one(
                &mut e,
                chunk(&[7; 64], (1 << 31) | (1 << 21) | (1 << 20), 0),
                |_| panic!(),
            );
            service(&mut Io::new(8), &mut e).unwrap();
            let mut frames = vec![];
            one(
                &mut e,
                chunk(
                    &[8; 16],
                    (1 << 21) | (1 << 14) | (15 << 8) | (u32::from(fd) << 15),
                    0,
                ),
                |event| {
                    let RxEvent::Frame(f,_) = event else { panic!() };
                    frames.push(f.data().to_vec());
                    Delivery::Sent
                },
            );
            assert_eq!(frames.len(), usize::from(!fd));
            assert_eq!(e.counters().rx_dropped, u32::from(fd));
            if !fd {
                assert_eq!(frames[0], [vec![7; 64], vec![8; 12]].concat());
            }
        }
    }
    #[test]
    fn truncation_needs_ev_and_new_sv_cannot_splice_the_old_frame() {
        let mut e = Engine::new(31);
        one(
            &mut e,
            chunk(&[1; 64], (1 << 31) | (1 << 21) | (1 << 20), 0),
            |_| panic!(),
        );
        service(&mut Io::new(8), &mut e).unwrap();
        one(&mut e, chunk(&[], 0, 0), |_| panic!("no EV"));
        one(
            &mut e,
            chunk(&[2; 64], (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8), 0),
            |event| {
                let RxEvent::Frame(f,_) = event else { panic!() };
                assert_eq!(f.data(), &[2; 60]);
                Delivery::Sent
            },
        );
        assert_eq!(e.counters().rx_invalid, 1);
        assert_eq!(e.counters().rx_frames, 1);
    }
    #[test]
    fn benign_status_is_acked_without_reset_or_abandoning_a_valid_partial_rx() {
        for word in [0x20,0x28,0x48,0x88,0x808,0x1008,0x18e8] {
            let mut e=Engine::new(31);one(&mut e,chunk(&[7;64],(1<<20)|(1<<21)|(1<<31),0),|_|panic!());
            let mut io=Io::new(word);assert_eq!(service(&mut io,&mut e),Ok(()));
            assert_eq!(io.calls,vec![(0,8,None),(0,8,Some(word))]);assert_eq!(e.fault(),None);
            let mut received=Vec::new();
            one(&mut e,chunk(&[7;20],(1<<21)|(1<<14)|(19<<8),0),|event| {
                let RxEvent::Frame(frame,_)=event else {panic!()};received.extend_from_slice(frame.data());Delivery::Sent
            });
            assert_eq!(received,vec![7;80]);assert_eq!(e.counters().rxboe_isolated_reads,u32::from(word&8!=0));
        }
    }
    #[test]
    fn every_status0_combination_uses_only_the_c_fatal_mask() {
        // C NCN register definitions: TXPE, TXBOE, TXBUE, RXBOE, LOFE,
        // HDRE, RESETC, PHYINT, TXFCSE, CDPE. Reserved bits are benign too.
        let bits=[0,1,2,3,4,5,6,7,11,12];
        let defined=bits.iter().fold(0u32,|mask,bit|mask|(1<<bit));
        let pool=frame_pool::test_pool();
        for reserved in [0,!defined] {
            for combination in 0..1024 {
                let word=bits.iter().enumerate().fold(reserved,|word,(i,bit)|word|(((combination>>i)&1)<<bit));
                let mut engine=Engine::with_pool(31,pool);exst(&mut engine);let mut io=Io::new(word);
                let result=service(&mut io,&mut engine);
                if word&0x17!=0 {
                    assert_eq!(result,Err(Error::Status(word)),"STATUS0={word:08x}");
                    assert_eq!(io.calls,[(0,8,None)]);
                    assert!(engine.fault().is_some());
                }else {
                    assert_eq!(result,Ok(()),"STATUS0={word:08x}");
                    assert_eq!(io.calls,[(0,8,None),(0,8,Some(word))]);
                    assert!(engine.fault().is_none());assert!(!engine.extended_status());
                }
                assert_eq!(engine.counters().rxboe_isolated_reads,u32::from(word&8!=0));
            }
        }
    }
    #[test]
    fn all_fatal_status_combinations_and_read_ack_errors_preserve_first_fault() {
        for word in [
            1,
            2,
            4,
            0x10,
            8 | 1,
            8 | 0x10,
            0x800 | 2,
        ] {
            let mut e = Engine::new(31);
            exst(&mut e);
            let mut io = Io::new(word);
            assert_eq!(service(&mut io, &mut e), Err(Error::Status(word)));
            assert_eq!(io.calls, [(0, 8, None)]);
            let fault = e.fault();
            e.transport_failed();
            assert_eq!(e.fault(), fault);
            assert!(e.prepare_flight(&mut [0; BATCH_BYTES]).is_err());
        }
        for ack in [false, true] {
            let mut e = Engine::new(31);
            exst(&mut e);
            let mut io = Io::new(8);
            io.read_error = !ack;
            io.ack_error = ack;
            assert_eq!(
                service(&mut io, &mut e),
                Err(if ack { Error::Ack } else { Error::Read })
            );
            assert!(e.fault().is_some());
        }
    }
    #[test]
    fn full_drop_and_rxboe_preserve_partial_tx_credits_without_replaying_sv() {
        let mut e = Engine::new(1);
        let mut lease = frame_pool::test_pool().allocate_tx().unwrap();
        assert!(lease.append(&[3; 130]));
        assert!(e.queue_slot(lease).is_none());
        one(
            &mut e,
            chunk(
                &[7; 64],
                (1 << 31) | (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8),
                0,
            ),
            |_| Delivery::Full,
        );
        assert_eq!(e.counters().rx_dropped, 1);
        service(&mut Io::new(8), &mut e).unwrap();
        let mut tx = [0; BATCH_BYTES];
        let flight = e.prepare_flight(&mut tx).unwrap();
        assert_eq!(flight.chunks(), 2);
        assert!(
            tx[..2 * CHUNK]
                .chunks_exact(CHUNK)
                .all(|c| u32::from_be_bytes(c[..4].try_into().unwrap()) & (1 << 20) == 0)
        );
        let mut reply = vec![];
        reply.extend(chunk(&[], 0, 0));
        reply.extend(chunk(&[], 0, 0));
        flight
            .complete(&reply, 0, || 0, |_| panic!())
            .unwrap();
        assert_eq!((e.counters().tx_frames, e.counters().tx_lost), (1, 0));
    }
}
