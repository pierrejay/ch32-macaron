//! Owned Ethernet frame for the single-executor USB/physical-port queues.
// Header, 802.1Q tag and 1500 bytes of payload, without the FCS: a full-size VLAN frame.
// Also the NCM segment size the host is given.
pub const MAX_FRAME: usize = 1518;
#[cfg(test)]
std::thread_local! { static COPIED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) }; }
#[cfg(test)]
pub(crate) fn copied_bytes() -> usize {
    COPIED.with(|n| n.get())
}
#[cfg(test)]
pub(crate) fn reset_copied_bytes() {
    COPIED.with(|n| n.set(0));
}
use core::mem::MaybeUninit;

pub struct Frame {
    // Only bytes[..length] is initialized. Moves may carry the uninitialized
    // tail as MaybeUninit, but no payload API or trait may observe that tail.
    bytes: [MaybeUninit<u8>; MAX_FRAME],
    length: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FrameSize;

impl Frame {
    /// Construct in caller-owned storage; only publish a complete valid frame.
    pub(crate) fn copy_into<'a>(
        storage: &'a mut MaybeUninit<Self>,
        bytes: &[u8],
    ) -> Result<&'a mut Self, FrameSize> {
        if !(14..=MAX_FRAME).contains(&bytes.len()) {
            return Err(FrameSize);
        }
        #[cfg(test)]
        COPIED.with(|n| n.set(n.get() + bytes.len()));
        let frame = storage.as_mut_ptr();
        // The byte array permits uninitialized storage. Copy exactly the valid
        // payload, then initialize length before forming/publishing a Frame.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                core::ptr::addr_of_mut!((*frame).bytes).cast::<u8>(),
                bytes.len(),
            );
            core::ptr::addr_of_mut!((*frame).length).write(bytes.len() as u16);
            Ok(&mut *frame)
        }
    }

    pub fn copy_from(bytes: &[u8]) -> Result<Self, FrameSize> {
        let mut storage = MaybeUninit::<Self>::uninit();
        Self::copy_into(&mut storage, bytes)?;
        // copy_into initialized every field required by Frame's invariant.
        Ok(unsafe { storage.assume_init() })
    }

    pub fn data(&self) -> &[u8] {
        // Construction initializes this exact prefix; the tail never escapes.
        unsafe {
            core::slice::from_raw_parts(self.bytes.as_ptr().cast::<u8>(), self.length as usize)
        }
    }
}

impl Clone for Frame {
    fn clone(&self) -> Self {
        Self::copy_from(self.data()).unwrap()
    }
}
impl core::fmt::Debug for Frame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.data().fmt(f)
    }
}
impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        self.data() == other.data()
    }
}
impl Eq for Frame {}

#[cfg(test)]
mod initialization_tests {
    use super::*;
    use core::mem::{MaybeUninit, size_of};

    fn poisoned(value: u8) -> MaybeUninit<Frame> {
        let mut storage = MaybeUninit::<Frame>::uninit();
        // Every byte is initialized here, including the otherwise unused tail.
        unsafe {
            core::ptr::write_bytes(storage.as_mut_ptr().cast::<u8>(), value, size_of::<Frame>())
        };
        storage
    }

    #[test]
    fn frame_construction_does_not_zero_or_write_the_unused_tail() {
        for length in [14, 60, 128, MAX_FRAME - 1, MAX_FRAME] {
            let source = vec![0x39; length];
            let mut storage = poisoned(0xa5);
            let frame = Frame::copy_into(&mut storage, &source).unwrap();
            assert_eq!(frame.data(), source);
            // Safe to inspect: poisoned() initialized these bytes, and this
            // test requires construction to leave that initialization intact.
            let bytes = unsafe {
                core::slice::from_raw_parts(frame.bytes.as_ptr().cast::<u8>(), MAX_FRAME)
            };
            assert!(
                bytes[length..].iter().all(|&b| b == 0xa5),
                "construction must only initialize len bytes"
            );
        }
    }

    #[test]
    fn frame_traits_observe_only_the_initialized_payload_and_invalid_size_writes_nothing() {
        let source = [9; 60];
        let (mut a, mut b) = (poisoned(0xa5), poisoned(0x5a));
        let (a, b) = (
            Frame::copy_into(&mut a, &source).unwrap(),
            Frame::copy_into(&mut b, &source).unwrap(),
        );
        assert_eq!(a, b);
        assert_eq!(a.clone().data(), source);
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        for length in [0, 13, MAX_FRAME + 1] {
            let mut storage = poisoned(0xa5);
            assert!(Frame::copy_into(&mut storage, &vec![0; length]).is_err());
            let raw = unsafe {
                core::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), size_of::<Frame>())
            };
            assert!(raw.iter().all(|&b| b == 0xa5));
        }
    }
}
