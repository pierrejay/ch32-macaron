//! The T1S port of a variant: its PLCA control, its egress queue and its owner.
use crate::usb_ncm::{Core, Exit, Frames, PortQueue};

/// The prepared T1S port; its owner runs in its own task.
pub struct T1s {
    pub(crate) plca: &'static crate::plca::Control,
    ingress: &'static PortQueue,
    device: crate::ncn_device::Device,
}

impl T1s {
    /// Loads the saved PLCA configuration and gives the settings store to the owner.
    pub fn prepare(core: &Core, device: crate::ncn_device::Device) -> Self {
        static PLCA: crate::static_cell::StaticCell<crate::plca::Control> =
            crate::static_cell::StaticCell::new();
        let plca: &'static crate::plca::Control = PLCA.init_with(crate::plca::Control::new);
        let _ = plca.load(crate::plca::Config::from_bytes(core.saved.plca()));
        plca.bind_settings(core.settings);
        static mut STORAGE: crate::slot_port::Storage<{ crate::slot_port::EGRESS_FRAMES }> =
            crate::slot_port::Storage::new();
        static mut INGRESS: PortQueue = PortQueue::with_storage(
            unsafe { &*core::ptr::addr_of!(STORAGE) },
            crate::frame_pool::init(),
            &crate::forward::T1S_POLICY,
        );
        // SAFETY: prepared once, before any task; only shared access follows.
        let ingress = unsafe { &*core::ptr::addr_of!(INGRESS) };
        Self {
            plca,
            ingress,
            device,
        }
    }
    /// Where other ports send frames bound for T1S.
    pub fn exit(&self) -> Exit {
        Exit(crate::port::Port::T1s, self.ingress)
    }
    /// The T1S owner, for its port task. `other` is the second physical port, if any.
    pub async fn run(self, frames: Frames, other: Option<Exit>) -> core::convert::Infallible {
        static mut BUFFERS: crate::tc6_frames::DataBuffers = crate::tc6_frames::DataBuffers::new();
        // SAFETY: the only T1S owner, started once.
        let buffers = unsafe { &mut *core::ptr::addr_of_mut!(BUFFERS) };
        let sink = crate::routing::PhysicalSink {
            router: frames.router,
            queue: frames.queue,
            port: crate::port::Port::T1s,
            other: other.map(|exit| exit.1),
        };
        crate::tc6_runtime::run(self.device, buffers, self.ingress, &sink, self.plca).await
    }
}
