//! Execute the actual HAL copy with traced native volatile stores.
//! The shim records access widths; it performs the real memory operation too.
use std::cell::RefCell;
thread_local! {
    static STORES: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
    static READS: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}
mod actual {
    macro_rules! error { ($($args:tt)*) => {{ let _ = format_args!($($args)*); }}; }
    mod core {
        pub use ::core::mem;
        pub mod ptr {
            pub use ::core::ptr::read_volatile;
            pub unsafe fn read<T>(p: *const T) -> T {
                assert_eq!(p as usize % ::core::mem::align_of::<T>(), 0);
                super::super::super::READS.with(|r| r.borrow_mut().push((p as usize, size_of::<T>())));
                unsafe { ::core::ptr::read(p) }
            }
            pub unsafe fn read_unaligned<T>(p: *const T) -> T {
                super::super::super::READS.with(|r| r.borrow_mut().push((p as usize, size_of::<T>())));
                unsafe { ::core::ptr::read_unaligned(p) }
            }
            pub unsafe fn write_volatile<T>(p: *mut T, value: T) {
                assert_eq!(p as usize % ::core::mem::align_of::<T>(), 0);
                super::super::super::STORES.with(|r| r.borrow_mut().push((p as usize, size_of::<T>())));
                unsafe { ::core::ptr::write_volatile(p, value) };
            }
        }
    }
    include!("../../../vendor/ch32-hal/src/usb/mod.rs");
}
use actual::EndpointDataBuffer;

#[repr(align(4))]
struct Source([u8; 516]);
fn source() -> Source {
    Source(core::array::from_fn(|i| (i as u8).wrapping_mul(17).wrapping_add(3)))
}
fn clear() {
    STORES.with(|r| r.borrow_mut().clear());
    READS.with(|r| r.borrow_mut().clear());
}

#[test]
fn full_in_packet_uses_128_word_stores_instead_of_512_byte_stores() {
    let src = source();
    let mut ep = EndpointDataBuffer::<512>::default();
    clear();
    ep.write_volatile(&src.0[..512]);
    let widths = STORES.with(|r| r.borrow().iter().map(|x| x.1).collect::<Vec<_>>());
    assert_eq!(widths, vec![4; 128], "bulk IN copies whole words into its owned DMA buffer");
    let mut got = [0; 512];
    ep.read_volatile(&mut got);
    assert_eq!(got, src.0[..512]);
}

fn word_and_endpoint_boundaries<const N: usize>() {
    let src = source();
    let mut ep = EndpointDataBuffer::<N>::default();
    let mut lengths = vec![0, 1, 2, 3, 4, 5, 7, 8, N / 2 - 1, N / 2, N / 2 + 1,
                           N - 3, N - 2, N - 1, N];
    lengths.retain(|&n| n <= N);
    lengths.sort_unstable();
    lengths.dedup();
    for offset in 0..4 {
        for &length in &lengths {
            ep.write_volatile(&[0xa5; N]);
            clear();
            let bytes = &src.0[offset..offset + length];
            ep.write_volatile(bytes);
            let stores = STORES.with(|r| r.borrow().clone());
            assert_eq!(stores.iter().filter(|x| x.1 == 4).count(), length / 4);
            assert_eq!(stores.iter().filter(|x| x.1 == 1).count(), length % 4);
            let base = ep.addr();
            let mut expected = base;
            for (address, width) in stores {
                assert_eq!(address, expected, "every destination byte exactly once");
                expected += width;
            }
            assert_eq!(expected, base + length);
            READS.with(|r| {
                for &(address, width) in r.borrow().iter() {
                    assert!(address >= bytes.as_ptr() as usize);
                    assert!(address + width <= bytes.as_ptr() as usize + length, "no padding read");
                }
            });
            let mut got = [0; N];
            ep.read_volatile(&mut got);
            assert_eq!(&got[..length], bytes);
            assert!(got[length..].iter().all(|&v| v == 0xa5), "no rounded-up tail store");
        }
    }
}
#[test]
fn source_alignments_and_word_endpoint_boundaries_preserve_exact_bytes_and_tail() {
    word_and_endpoint_boundaries::<8>(); word_and_endpoint_boundaries::<16>();
    word_and_endpoint_boundaries::<32>(); word_and_endpoint_boundaries::<64>();
    word_and_endpoint_boundaries::<512>();
}
#[test]
fn oversized_input_fails_before_any_store_and_preserves_dma_storage() {
    let mut ep = EndpointDataBuffer::<512>::default();
    ep.write_volatile(&[0xa5; 512]);
    clear();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ep.write_volatile(&[0; 513]))).is_err());
    assert!(STORES.with(|r| r.borrow().is_empty()));
    let mut got = [0; 512]; ep.read_volatile(&mut got); assert_eq!(got, [0xa5; 512]);
}
