//! Tests of the firmware's own Engine and Flight, without a second scheduler.
use super::*;
use crate::{
    frame_pool::{Lease, test_pool},
    tc6_wire::odd_parity,
};
fn footer(rca: u8, credits: u8, flags: u32) -> u32 {
    odd_parity((1 << 29) | ((rca as u32) << 24) | ((credits as u32) << 1) | flags)
}
fn chunk(bytes: &[u8], word: u32) -> [u8; CHUNK] {
    let mut b = [0; CHUNK];
    b[..bytes.len()].copy_from_slice(bytes);
    b[PAYLOAD..].copy_from_slice(&word.to_be_bytes());
    b
}
fn exchange(
    e: &mut Engine,
    mut reply: impl FnMut(usize, usize, &[u8]) -> [u8; CHUNK],
    mut emit: impl FnMut(RxEvent) -> Delivery,
) -> Vec<u8> {
    let mut tx = [0; BATCH_BYTES];
    let flight = e.prepare_flight(&mut tx).unwrap();
    let n = flight.chunks();
    let mut rx = vec![];
    for i in 0..n {
        rx.extend(reply(i, n, &tx[i * CHUNK..(i + 1) * CHUNK]));
    }
    flight.complete(&rx, 100, || 101, &mut emit).unwrap();
    tx[..n * CHUNK].to_vec()
}
fn probe(e: &mut Engine, rca: u8, credits: u8) {
    exchange(
        e,
        |_, _, _| chunk(&[], footer(rca, credits, 0)),
        |_| panic!("no RX"),
    );
}
fn queue(e: &mut Engine, bytes: &[u8]) {
    let mut slot = test_pool().allocate_tx().unwrap();
    assert!(slot.append(bytes));
    assert!(e.queue_slot(slot).is_none());
}
fn wire(e: &mut Engine, bytes: &[u8], mut emit: impl FnMut(RxEvent) -> Delivery) {
    let mut wire = bytes.to_vec();
    wire.extend([0xde, 0xad, 0xbe, 0xef]);
    let mut at = 0;
    while at < wire.len() {
        exchange(
            e,
            |_, _, _| {
                let start = at == 0;
                let n = (wire.len() - at).min(PAYLOAD);
                let end = at + n == wire.len();
                let flags = (1 << 21)
                    | ((start as u32) << 20)
                    | ((end as u32) << 14)
                    | if end { ((n - 1) as u32) << 8 } else { 0 };
                let b = chunk(&wire[at..at + n], footer(0, 31, flags));
                at += n;
                b
            },
            &mut emit,
        );
    }
}
fn take(event: RxEvent, frames: &mut Vec<Lease>) -> Delivery {
    match event {
        RxEvent::Frame(f, _) => {
            frames.push(f);
            Delivery::Sent
        }
        RxEvent::DroppedHeader(_) => panic!("unexpected exhaustion"),
    }
}
#[test]
fn twenty_four_chunks_use_three_complete_transactions_and_strip_only_fcs() {
    let mut e = Engine::new(31);
    let bytes = vec![0x5a; 1514];
    let mut wire = bytes.clone();
    wire.extend([1, 2, 3, 4]);
    probe(&mut e, 24, 31);
    let mut at = 0;
    let mut frames = vec![];
    for batch in 0..3 {
        let tx = exchange(
            &mut e,
            |_, n, _| {
                assert_eq!(n, 8);
                let i = at;
                at += 1;
                let start = i == 0;
                let end = i == 23;
                let payload = &wire[i * 64..((i + 1) * 64).min(wire.len())];
                chunk(
                    payload,
                    footer(
                        (23 - i) as u8,
                        31,
                        (1 << 21)
                            | ((start as u32) << 20)
                            | ((end as u32) << 14)
                            | if end {
                                ((payload.len() - 1) as u32) << 8
                            } else {
                                0
                            },
                    ),
                )
            },
            |event| take(event, &mut frames),
        );
        assert_eq!(tx.len(), BATCH_BYTES);
        assert_eq!(e.rx_available(), 16 - batch * 8);
    }
    assert_eq!(at, 24);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data(), bytes);
    assert_eq!(e.counters().rx_frames, 1);
}
#[test]
fn duplex_tx_tokens_finish_only_on_their_final_accepted_footer_and_zero_padding() {
    for len in [14, 64, 65, 1514] {
        let mut e = Engine::new(31);
        queue(&mut e, &vec![9; len]);
        let mut sent = vec![];
        let mut starts = 0;
        let mut ends = 0;
        while e.tx_busy() {
            exchange(
                &mut e,
                |_, _, tx| {
                    let h = u32::from_be_bytes(tx[..4].try_into().unwrap());
                    assert!(h & (1 << 21) != 0);
                    starts += usize::from(h & (1 << 20) != 0);
                    let end = h & (1 << 14) != 0;
                    ends += usize::from(end);
                    let n = if end {
                        ((h >> 8) & 63) as usize + 1
                    } else {
                        64
                    };
                    sent.extend_from_slice(&tx[4..4 + n]);
                    assert!(tx[4 + n..].iter().all(|b| *b == 0));
                    chunk(&[], footer(0, 31, 0))
                },
                |_| panic!("no RX"),
            );
        }
        assert_eq!(sent, vec![9; len]);
        assert_eq!((starts, ends), (1, 1));
        assert_eq!(e.counters().tx_frames, 1);
        assert_eq!(e.counters().tx_accepted_chunks, len.div_ceil(64) as u32);
    }
}
#[test]
fn no_credit_probes_without_consuming_tx_then_resumes_from_the_first_byte() {
    let mut e = Engine::new(0);
    queue(&mut e, &[3; 128]);
    let request = exchange(
        &mut e,
        |_, n, tx| {
            assert_eq!(n, 1);
            assert_eq!(
                u32::from_be_bytes(tx[..4].try_into().unwrap()) & (1 << 21),
                0
            );
            chunk(&[], footer(0, 2, 0))
        },
        |_| panic!(),
    );
    assert_eq!(request.len(), CHUNK);
    assert!(e.tx_busy());
    assert_eq!(e.counters().tx_accepted_chunks, 0);
    exchange(
        &mut e,
        |i, n, tx| {
            assert_eq!(n, 2);
            let h = u32::from_be_bytes(tx[..4].try_into().unwrap());
            assert_eq!(h & (1 << 20) != 0, i == 0);
            chunk(&[], footer(0, 31, 0))
        },
        |_| panic!(),
    );
    assert!(!e.tx_busy());
    assert_eq!(e.counters().tx_frames, 1);
}
#[test]
fn adaptive_size_is_max_rx_and_credited_tx_bounded_by_eight() {
    for (rx, credits, len, wanted) in [
        (0, 31, 0, 1),
        (24, 0, 0, 8),
        (3, 2, 1514, 3),
        (1, 5, 1514, 5),
        (0, 31, 60, 1),
    ] {
        let mut e = Engine::new(credits);
        probe(&mut e, rx, credits);
        if len != 0 {
            queue(&mut e, &vec![7; len]);
        }
        let flight = e.prepare_flight(&mut [0; BATCH_BYTES]).unwrap();
        assert_eq!(flight.chunks(), wanted);
        drop(flight);
    }
}
#[test]
fn rx_lengths_continuations_capacity_and_orphan_frames_are_bounded() {
    for len in [14, 60, 64, 65, 1518, 1519, 1600, 13] {
        let mut e = Engine::new(31);
        let mut frames = vec![];
        wire(&mut e, &vec![8; len], |event| take(event, &mut frames));
        if (14..=1518).contains(&len) {
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].data(), vec![8; len]);
        } else {
            assert!(frames.is_empty());
            assert_eq!(e.counters().rx_dropped + e.counters().rx_invalid, 1);
        }
    }
    let mut e = Engine::new(31);
    exchange(
        &mut e,
        |_, _, _| chunk(&[4; 64], footer(0, 31, (1 << 21) | (1 << 14) | (63 << 8))),
        |_| panic!(),
    );
    assert_eq!(e.counters().rx_invalid, 1);
    assert!(e.fault().is_none());
}
#[test]
fn packed_end_before_start_preserves_wire_order_fcs_and_frame_drop_boundary() {
    for drop_old in [false, true] {
        let mut e = Engine::new(31);
        let mut frames = vec![];
        exchange(
            &mut e,
            |_, _, _| chunk(&[1; 64], footer(0, 31, (1 << 21) | (1 << 20))),
            |event| take(event, &mut frames),
        );
        let mut packed = [0; 64];
        packed[..8].fill(2);
        packed[16..].fill(3);
        exchange(
            &mut e,
            |_, _, _| {
                chunk(
                    &packed,
                    footer(
                        0,
                        31,
                        (1 << 21)
                            | (1 << 20)
                            | (4 << 16)
                            | (1 << 14)
                            | (7 << 8)
                            | ((drop_old as u32) << 15),
                    ),
                )
            },
            |event| take(event, &mut frames),
        );
        exchange(
            &mut e,
            |_, _, _| chunk(&[4; 16], footer(0, 31, (1 << 21) | (1 << 14) | (15 << 8))),
            |event| take(event, &mut frames),
        );
        assert_eq!(frames.len(), if drop_old { 1 } else { 2 });
        if !drop_old {
            assert_eq!(frames[0].data(), [vec![1; 64], vec![2; 4]].concat());
        }
        assert_eq!(
            frames.last().unwrap().data(),
            [vec![3; 48], vec![4; 12]].concat()
        );
        assert_eq!(e.counters().rx_dropped, u32::from(drop_old));
    }
}
#[test]
fn start_word_replaces_old_partial_without_prefix_and_fd_applies_only_at_end() {
    let mut e = Engine::new(31);
    let mut frames = vec![];
    exchange(
        &mut e,
        |_, _, _| chunk(&[1; 64], footer(0, 31, (1 << 21) | (1 << 20))),
        |event| take(event, &mut frames),
    );
    exchange(
        &mut e,
        |_, _, _| {
            chunk(
                &[2; 64],
                footer(0, 31, (1 << 21) | (1 << 20) | (3 << 16) | (1 << 15)),
            )
        },
        |event| take(event, &mut frames),
    );
    exchange(
        &mut e,
        |_, _, _| chunk(&[3; 16], footer(0, 31, (1 << 21) | (1 << 14) | (15 << 8))),
        |event| take(event, &mut frames),
    );
    assert_eq!(e.counters().rx_invalid, 1);
    assert_eq!(frames[0].data(), [vec![2; 52], vec![3; 12]].concat());
}
#[test]
fn full_and_policy_refused_frames_are_consumed_once_and_do_not_stop_rx() {
    let mut e = Engine::new(31);
    wire(&mut e, &[1; 60], |_| Delivery::Full);
    wire(&mut e, &[2; 60], |_| Delivery::Rejected);
    wire(&mut e, &[3; 60], |_| Delivery::Sent);
    assert_eq!((e.counters().rx_dropped, e.counters().rx_frames), (1, 1));
    assert_eq!(
        (e.counters().rx_full_drops, e.counters().rx_policy_rejected),
        (1, 1)
    );
    assert!(e.pool.in_use() == 0);
}
#[test]
fn pool_exhaustion_emits_one_header_learns_no_payload_and_recovers() {
    let pool = test_pool();
    let slots: Vec<_> = (0..crate::frame_pool::SLOTS)
        .map(|_| pool.allocate().unwrap())
        .collect();
    let mut e = Engine::with_pool(31, pool);
    let mut headers = 0;
    wire(&mut e, &[7; 1514], |event| {
        let RxEvent::DroppedHeader(h) = event else {
            panic!()
        };
        assert_eq!(h, [7; 14]);
        headers += 1;
        Delivery::Full
    });
    assert_eq!(headers, 1);
    assert_eq!(pool.copied(), 0);
    assert_eq!(e.counters().rx_dropped, 1);
    drop(slots);
    wire(&mut e, &[8; 60], |event| {
        let RxEvent::Frame(f, _) = event else {
            panic!()
        };
        assert_eq!(f.data(), &[8; 60]);
        Delivery::Sent
    });
    assert_eq!(e.counters().rx_frames, 1);
    assert_eq!(pool.in_use(), 0);
}
#[test]
fn rx_completion_moves_a_lease_without_constructing_a_frame() {
    let mut e = Engine::new(31);
    crate::frame::reset_copied_bytes();
    let mut frames = vec![];
    wire(&mut e, &[5; 1514], |event| take(event, &mut frames));
    assert_eq!(crate::frame::copied_bytes(), 0);
    assert_eq!(e.pool.copied(), 1518);
    assert_eq!(frames[0].data().len(), 1514);
}
#[test]
fn retirement_drops_unsent_tx_once_and_keeps_an_already_delivered_lease() {
    let mut e = Engine::new(31);
    let mut delivered = vec![];
    wire(&mut e, &[5; 60], |event| take(event, &mut delivered));
    queue(&mut e, &[8; 60]);
    assert!(e.retire_usb_tx());
    assert!(!e.retire_usb_tx());
    assert_eq!(e.counters().tx_lost, 1);
    assert_eq!(delivered[0].data(), &[5; 60]);
}
#[test]
fn retired_partial_tx_finishes_without_restarting_sv_or_replaying_admission() {
    let mut e = Engine::new(1);
    queue(&mut e, &[8; 200]);
    exchange(
        &mut e,
        |_, n, _| {
            assert_eq!(n, 1);
            chunk(&[], footer(0, 31, 0))
        },
        |_| panic!(),
    );
    assert!(!e.retire_usb_tx());
    exchange(
        &mut e,
        |_, _, tx| {
            let h = u32::from_be_bytes(tx[..4].try_into().unwrap());
            assert_eq!(h & (1 << 20), 0);
            chunk(&[], footer(0, 31, 0))
        },
        |_| panic!(),
    );
    assert_eq!((e.counters().tx_frames, e.counters().tx_lost), (1, 0));
}
#[test]
fn first_fatal_footer_discards_tx_partial_rx_and_every_later_token() {
    for (flags, expected) in [
        (1 << 29, Error::Unsynchronized),
        (1 << 7, Error::Timestamp),
        (1 << 6, Error::Timestamp),
    ] {
        let mut e = Engine::new(31);
        exchange(
            &mut e,
            |_, _, _| chunk(&[7; 64], footer(8, 31, (1 << 21) | (1 << 20))),
            |_| panic!("partial RX"),
        );
        queue(&mut e, &[7; 1514]);
        let mut req = [0; BATCH_BYTES];
        let flight = e.prepare_flight(&mut req).unwrap();
        let mut rx = [0; BATCH_BYTES];
        rx[..CHUNK].copy_from_slice(&chunk(&[], footer(0, 0, 0) ^ flags));
        // Restore parity after flipping the selected protocol flag.
        let w = u32::from_be_bytes(rx[64..68].try_into().unwrap());
        rx[64..68].copy_from_slice(&odd_parity(w).to_be_bytes());
        assert_eq!(flight.complete(&rx, 0, || 0, |_| panic!()), Err(expected));
        e.transport_failed();
        assert_eq!(e.fault(), Some(expected));
        assert_eq!(e.counters().tx_lost, 1);
        assert_eq!(e.counters().rx_chunks, 2);
        assert_eq!(e.pool.in_use(), 0);
        // The credits stay as the last readable footer gave them; recovery sets them again.
        assert_eq!((e.rx_available(), e.credits), (8, 31));
        assert_eq!(e.counters().rx_ready_n, 0);
    }
}
#[test]
fn cancelled_dma_and_wrong_extent_poison_without_double_release_or_replay() {
    for malformed in [false, true] {
        let pool = test_pool();
        let mut e = Engine::with_pool(31, pool);
        let mut f = pool.allocate_tx().unwrap();
        assert!(f.append(&[7; 60]));
        assert!(e.queue_slot(f).is_none());
        let flight = e.prepare_flight(&mut [0; BATCH_BYTES]).unwrap();
        if malformed {
            assert_eq!(
                flight.complete(&[], 0, || 0, |_| panic!()),
                Err(Error::Offset)
            );
        } else {
            drop(flight);
        }
        let first = e.fault();
        e.transport_failed();
        assert_eq!(e.fault(), first);
        assert_eq!(e.counters().tx_lost, 1);
        assert_eq!(pool.in_use(), 0);
        assert!(e.prepare_flight(&mut [0; BATCH_BYTES]).is_err());
    }
}
#[test]
fn ready_samples_are_amortized_once_per_complete_flight() {
    let mut e = Engine::new(31);
    let mut tx = [0; BATCH_BYTES];
    e.prepare_flight(&mut tx)
        .unwrap()
        .complete(&chunk(&[], footer(8, 31, 0)), 10, || 20, |_| panic!())
        .unwrap();
    let mut rx = [0; BATCH_BYTES];
    for c in rx.chunks_exact_mut(CHUNK) {
        c.copy_from_slice(&chunk(&[], footer(8, 31, 0)));
    }
    e.prepare_flight(&mut tx)
        .unwrap()
        .complete(&rx, 100, || 110, |_| panic!())
        .unwrap();
    assert_eq!(
        (
            e.counters().rx_ready_n,
            e.counters().rx_ready_us,
            e.counters().rx_ready_max_us
        ),
        (8, 80, 10)
    );
}
#[test]
fn exact_production_engine_has_no_alternative_payload_owner() {
    // Leases and a batch's chunk tokens, never a frame buffer (1.5 KB).
    assert!(
        core::mem::size_of::<Engine>() <= 512,
        "test build embeds an alternative Frame owner"
    );
}
#[test]
fn busy_tx_returns_the_identical_slot_and_a_footer_parity_fault_consumes_no_credit() {
    let pool = test_pool();
    let mut e = Engine::with_pool(1, pool);
    let mut first = pool.allocate_tx().unwrap();
    assert!(first.append(&[1; 130]));
    assert!(e.queue_slot(first).is_none());
    let mut second = pool.allocate_tx().unwrap();
    assert!(second.append(&[2; 60]));
    let address = second.data().as_ptr();
    let returned = e.queue_slot(second).expect("busy");
    assert_eq!(returned.data().as_ptr(), address);
    drop(returned);
    let mut reply = chunk(&[], footer(0, 0, 0));
    reply[CHUNK - 1] ^= 1;
    assert_eq!(
        e.prepare_flight(&mut [0; BATCH_BYTES])
            .unwrap()
            .complete(&reply, 0, || 0, |_| panic!()),
        Ok(())
    );
    assert_eq!(e.fault(), None);
    assert_eq!(e.counters().parity_bad, 1);
    assert_eq!(e.counters().tx_accepted_chunks, 0);
    assert_eq!(e.counters().tx_lost, 1);
    assert_eq!(pool.in_use(), 0);
}
#[test]
fn an_unreadable_data_footer_spends_the_credit_its_chunk_used() {
    let mut e = Engine::new(31);
    queue(&mut e, &[3; 100]);
    exchange(
        &mut e,
        |i, n, _| {
            assert_eq!(n, 2);
            let mut b = chunk(&[], footer(0, 5, 0));
            if i == 1 {
                b[CHUNK - 1] ^= 1;
            }
            b
        },
        |_| panic!("no RX"),
    );
    assert_eq!(e.counters().parity_bad, 1);
    assert_eq!(e.credits, 4);
}
#[test]
fn an_unreadable_first_footer_spends_one_credit_not_two() {
    let mut e = Engine::new(2);
    queue(&mut e, &[4; 60]);
    exchange(
        &mut e,
        |_, n, _| {
            assert_eq!(n, 1);
            let mut b = chunk(&[], footer(0, 2, 0));
            b[CHUNK - 1] ^= 1;
            b
        },
        |_| panic!("no RX"),
    );
    assert_eq!(e.credits, 1);
    queue(&mut e, &[5; 60]);
    let mut tx = [0; BATCH_BYTES];
    let flight = e.prepare_flight(&mut tx).unwrap();
    assert_eq!(flight.chunks(), 1);
    drop(flight);
    // The remaining credit carries the next frame: its header has DV set.
    assert_ne!(
        u32::from_be_bytes(tx[..4].try_into().unwrap()) & (1 << 21),
        0
    );
}
#[test]
fn ready_clock_wrap_saturation_and_reversal_do_not_fabricate_intervals() {
    let mut e = Engine::new(31);
    let mut req = [0; BATCH_BYTES];
    let rx = chunk(&[], footer(1, 31, 0));
    e.prepare_flight(&mut req)
        .unwrap()
        .complete(&rx, 10, || 100, |_| panic!())
        .unwrap();
    let end = 100 + u64::from(u32::MAX) + 9;
    e.prepare_flight(&mut req)
        .unwrap()
        .complete(&rx, end, || end + 1, |_| panic!())
        .unwrap();
    assert_eq!(
        (
            e.counters().rx_ready_n,
            e.counters().rx_ready_us,
            e.counters().rx_ready_max_us
        ),
        (1, 8, u32::MAX)
    );
    e.prepare_flight(&mut req)
        .unwrap()
        .complete(&rx, 20, || 19, |_| panic!())
        .unwrap();
    assert_eq!(e.counters().rx_ready_n, 1);
    assert_eq!(e.rx_ready_since_us, None);
}

#[test]
fn every_packed_start_word_and_end_byte_preserves_offsets_fcs_and_boundary_order() {
    let pool = test_pool();
    let payload: Vec<_> = (0..64).collect();
    for start_word in 0..16 {
        for end in 0..64 {
            let start = start_word * 4;
            let mut e = Engine::with_pool(31, pool);
            let mut frames = vec![];
            exchange(
                &mut e,
                |_, _, _| {
                    chunk(
                        &payload,
                        footer(
                            0,
                            31,
                            (1 << 21)
                                | (1 << 20)
                                | ((start_word as u32) << 16)
                                | (1 << 14)
                                | ((end as u32) << 8),
                        ),
                    )
                },
                |event| take(event, &mut frames),
            );
            if start <= end {
                if end + 1 - start >= 18 {
                    assert_eq!(frames.len(), 1);
                    assert_eq!(frames[0].data(), &payload[start..end - 3]);
                } else {
                    assert!(frames.is_empty());
                    assert_eq!(e.counters().rx_invalid, 1);
                }
            } else {
                assert!(frames.is_empty());
                assert_eq!(e.counters().rx_invalid, 1);
                exchange(
                    &mut e,
                    |_, _, _| chunk(&[7; 16], footer(0, 31, (1 << 21) | (1 << 14) | (15 << 8))),
                    |event| take(event, &mut frames),
                );
                assert_eq!(frames.len(), 1);
                assert_eq!(
                    frames[0].data(),
                    [payload[start..].to_vec(), vec![7; 12]].concat()
                );
            }
        }
    }
}

#[test]
fn header_streak_spans_batches_then_reset_preserves_first_fault_counts_and_completed_rx() {
    let pool = test_pool();
    let mut e = Engine::with_pool(31, pool);
    let mut complete = None;
    wire(&mut e, &[9; 60], |event| {
        let RxEvent::Frame(frame, _) = event else {
            panic!()
        };
        complete = Some(frame);
        Delivery::Sent
    });
    let address = complete.as_ref().unwrap().data().as_ptr();
    probe(&mut e, 8, 31);
    queue(&mut e, &[7; 1514]);
    let mut request = [0; BATCH_BYTES];
    let mut bad = [0; BATCH_BYTES];
    for c in bad.chunks_exact_mut(CHUNK) {
        c[PAYLOAD..].copy_from_slice(&footer(0, 0, 1 << 30).to_be_bytes());
    }
    let flight = e.prepare_flight(&mut request).unwrap();
    assert_eq!(flight.chunks(), 8);
    assert_eq!(flight.complete(&bad, 0, || 0, |_| panic!()), Ok(()));
    assert_eq!(e.counters().tx_lost, 1);
    assert_eq!(e.fault(), None);
    let flight = e.prepare_flight(&mut request).unwrap();
    assert_eq!(
        flight.complete(&bad, 0, || 0, |_| panic!()),
        Err(Error::HeaderBad)
    );
    assert_eq!(e.first_fault(), Some(Error::HeaderBad));
    assert_eq!(e.counters().header_bad, 16);
    e.restart_after_reset(31);
    assert_eq!(e.fault(), None);
    assert_eq!(e.first_fault(), Some(Error::HeaderBad));
    assert_eq!(e.counters().tx_lost, 1);
    assert_eq!(pool.in_use(), 1);
    assert_eq!(complete.as_ref().unwrap().data().as_ptr(), address);
    assert_eq!(complete.as_ref().unwrap().data(), &[9; 60]);
    drop(complete);
    assert_eq!(pool.in_use(), 0);
    queue(&mut e, &[4; 60]);
    probe(&mut e, 0, 31);
    assert_eq!(e.counters().tx_frames, 1);
    e.transport_failed();
    assert_eq!(e.first_fault(), Some(Error::HeaderBad));
}

#[test]
fn parity_escalates_at_thirty_two_and_a_valid_footer_breaks_the_streak() {
    let mut e = Engine::new(0);
    let mut request = [0; BATCH_BYTES];
    let bad = chunk(&[], footer(0, 0, 0) ^ 1);
    for n in 1..=32 {
        let flight = e.prepare_flight(&mut request).unwrap();
        assert_eq!(
            flight.complete(&bad, 0, || 0, |_| panic!()),
            if n == 32 { Err(Error::Parity) } else { Ok(()) }
        );
    }
    assert_eq!(e.counters().parity_bad, 32);
    assert_eq!(e.first_fault(), Some(Error::Parity));
    e.restart_after_reset(0);
    for _ in 0..2 {
        for _ in 0..31 {
            e.prepare_flight(&mut request)
                .unwrap()
                .complete(&bad, 0, || 0, |_| panic!())
                .unwrap();
        }
        probe(&mut e, 0, 0);
        assert_eq!(e.fault(), None);
    }
    assert_eq!(e.counters().parity_bad, 94);
}

// Independent byte-by-byte model of SV/EV reassembly, to check the Engine against.
#[derive(Default)]
struct ByteOracle {
    partial: Option<Vec<u8>>,
    frames: Vec<Vec<u8>>,
    invalid: u32,
    dropped: u32,
}
impl ByteOracle {
    fn consume(&mut self, bytes: &[u8], start: usize, end: usize, fd: bool) {
        for (i, &byte) in bytes.iter().enumerate() {
            if i == start {
                if self.partial.is_some() {
                    self.invalid += 1;
                }
                self.partial = Some(vec![]);
            }
            if let Some(frame) = self.partial.as_mut() {
                frame.push(byte);
            }
            if i == end {
                match self.partial.take() {
                    None => self.invalid += 1,
                    Some(_) if fd => self.dropped += 1,
                    Some(frame) if frame.len() < 18 => self.invalid += 1,
                    Some(mut frame) => {
                        frame.truncate(frame.len() - 4);
                        self.frames.push(frame);
                    }
                }
            }
        }
    }
}
#[test]
fn every_sv_ev_fd_shape_matches_former_byte_events_and_counters() {
    let pool = test_pool();
    let payload: Vec<u8> = (0..64).collect();
    for initial in [false, true] {
        for fd in [false, true] {
            for start_word in 0..16 {
                for end in 0..64 {
                    let mut e = Engine::with_pool(31, pool);
                    let mut reference = ByteOracle::default();
                    if initial {
                        e.start_frame();
                        e.append_rx(&[0xa5; 64]);
                        reference.partial = Some(vec![0xa5; 64]);
                    }
                    let flags = (1 << 21)
                        | (1 << 20)
                        | (start_word << 16)
                        | (1 << 14)
                        | (end << 8)
                        | ((fd as u32) << 15);
                    let mut frames = vec![];
                    exchange(
                        &mut e,
                        |_, _, _| chunk(&payload, footer(0, 31, flags)),
                        |event| {
                            let RxEvent::Frame(frame, _) = event else {
                                panic!("unexpected pool pressure")
                            };
                            frames.push(frame.data().to_vec());
                            Delivery::Sent
                        },
                    );
                    reference.consume(&payload, start_word as usize * 4, end as usize, fd);
                    assert_eq!(
                        frames, reference.frames,
                        "initial={initial} fd={fd} start={start_word} end={end}"
                    );
                    assert_eq!(
                        (
                            e.counters.rx_frames,
                            e.counters.rx_invalid,
                            e.counters.rx_dropped
                        ),
                        (frames.len() as u32, reference.invalid, reference.dropped)
                    );
                    assert_eq!(e.in_frame, reference.partial.is_some());
                    assert_eq!(e.rx.as_ref().map(|s| s.data().to_vec()), reference.partial);
                }
            }
        }
    }
    assert_eq!(pool.in_use(), 0);
}
#[test]
fn complete_small_frame_appends_one_range_instead_of_sixty_four_single_bytes() {
    let pool = test_pool();
    let mut e = Engine::with_pool(31, pool);
    let before = pool.append_calls();
    exchange(
        &mut e,
        |_, _, _| {
            chunk(
                &[7; 64],
                footer(0, 31, (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8)),
            )
        },
        |_| Delivery::Sent,
    );
    assert_eq!(pool.append_calls() - before, 1);
}
#[test]
fn packed_boundary_appends_two_ranges_with_only_the_old_frame_dropped_by_fd() {
    let pool = test_pool();
    let mut e = Engine::with_pool(31, pool);
    e.start_frame();
    e.append_rx(&[1; 64]);
    let before = pool.append_calls();
    exchange(
        &mut e,
        |_, _, _| {
            chunk(
                &[3; 64],
                footer(
                    0,
                    31,
                    (1 << 21) | (1 << 20) | (4 << 16) | (1 << 14) | (7 << 8) | (1 << 15),
                ),
            )
        },
        |_| panic!("FD frame"),
    );
    assert_eq!(pool.append_calls() - before, 2);
    assert_eq!(e.counters.rx_dropped, 1);
    assert_eq!(e.rx.as_ref().unwrap().data(), &[3; 48]);
}
// Two complete one-chunk frames in one two-chunk batch.
fn two_frames(e: &mut Engine, emit: impl FnMut(RxEvent) -> Delivery) {
    probe(e, 2, 31);
    exchange(
        e,
        |i, n, _| {
            assert_eq!(n, 2);
            let flags = (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8);
            chunk(&[i as u8 + 1; 64], footer(1 - i as u8, 31, flags))
        },
        emit,
    );
}
#[test]
fn a_frame_the_usb_refuses_for_now_is_kept_and_stops_its_batch_until_released() {
    let mut e = Engine::new(31);
    let mut seen = vec![];
    two_frames(&mut e, |event| {
        let RxEvent::Frame(f, epoch) = event else {
            panic!()
        };
        seen.push(f.data()[0]);
        Delivery::Held(f, epoch)
    });
    // The second frame is not read yet, and nothing may be exchanged before it is.
    assert_eq!((seen.as_slice(), e.held_len()), (&[1][..], Some(60)));
    let mut tx = [0; BATCH_BYTES];
    assert!(matches!(e.prepare_flight(&mut tx), Err(Error::InFlight)));
    // Still no room: both stay.
    let mut response = vec![];
    for i in 0..2u8 {
        let flags = (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8);
        response.extend(chunk(&[i + 1; 64], footer(1 - i, 31, flags)));
    }
    e.release(
        &response,
        || 0,
        |event| {
            let RxEvent::Frame(f, epoch) = event else {
                panic!()
            };
            Delivery::Held(f, epoch)
        },
    )
    .unwrap();
    assert_eq!(e.held_len(), Some(60));
    let mut order = vec![];
    e.release(
        &response,
        || 0,
        |event| {
            let RxEvent::Frame(f, _) = event else {
                panic!()
            };
            order.push(f.data()[0]);
            Delivery::Sent
        },
    )
    .unwrap();
    assert_eq!((order, e.held_len()), (vec![1, 2], None));
    assert_eq!((e.counters().rx_frames, e.counters().rx_dropped), (2, 0));
    assert!(e.prepare_flight(&mut tx).is_ok());
}
#[test]
fn nothing_is_exchanged_while_a_frame_is_kept_and_a_reset_drops_it() {
    let mut e = Engine::new(31);
    let mut kept = true;
    wire(&mut e, &[5; 60], |event| {
        let RxEvent::Frame(f, epoch) = event else {
            panic!()
        };
        Delivery::Held(f, epoch)
    });
    assert_eq!(e.held_len(), Some(60));
    let mut tx = [0; BATCH_BYTES];
    assert!(matches!(e.prepare_flight(&mut tx), Err(Error::InFlight)));
    e.restart_after_reset(31);
    e.release(
        &[],
        || 0,
        |_| {
            kept = false;
            Delivery::Sent
        },
    )
    .unwrap();
    assert!(
        kept && e.held_len().is_none(),
        "a reset drops the kept frame"
    );
    assert!(e.prepare_flight(&mut tx).is_ok());
}
