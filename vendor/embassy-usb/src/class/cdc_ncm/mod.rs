//! CDC-NCM class implementation, aka Ethernet over USB.
//!
//! # Compatibility
//!
//! Windows: NOT supported in Windows 10 (though there's apparently a driver you can install?). Supported out of the box in Windows 11.
//!
//! Linux: Well-supported since forever.
//!
//! Android: Support for CDC-NCM is spotty and varies across manufacturers.
//!
//! - On Pixel 4a, it refused to work on Android 11, worked on Android 12.
//! - if the host's MAC address has the "locally-administered" bit set (bit 1 of first byte),
//!   it doesn't work! The "Ethernet tethering" option in settings doesn't get enabled.
//!   This is due to regex spaghetti: <https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-mainline-12.0.0_r84/core/res/res/values/config.xml#417>
//!   and this nonsense in the linux kernel: <https://github.com/torvalds/linux/blob/c00c5e1d157bec0ef0b0b59aa5482eb8dc7e8e49/drivers/net/usb/usbnet.c#L1751-L1757>

use core::{cell::Cell, future::poll_fn, mem::MaybeUninit, task::Poll};
use embassy_futures::select::{select, Either};
use embassy_sync::waitqueue::AtomicWaker;

use crate::control::{self, InResponse, OutResponse, Recipient, Request, RequestType};
use crate::driver::{Driver, Endpoint, EndpointError, EndpointIn, EndpointOut};
use crate::types::{InterfaceNumber, StringIndex};
use crate::{Builder, Handler};

pub mod embassy_net;
mod ntb16;
pub use ntb16::{InLimit, TransmitNtb};
mod protocol;

// What the host lets the device send in one NTB (SET_NTB_INPUT_SIZE), back to the device's
// own bounds at each bus reset.
static IN_NTB_LIMIT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(InLimit::MAX.packed());

// NTBs from the host the parser refused; their datagrams are lost.
static REJECTED_NTBS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// NTBs from the host that could not be parsed, since boot or the last reset.
pub fn rejected_ntbs() -> u32 {
    REJECTED_NTBS.load(core::sync::atomic::Ordering::Relaxed)
}
/// Clears the rejected NTB and excess datagram counts.
pub fn reset_rejected_ntbs() {
    REJECTED_NTBS.store(0, core::sync::atomic::Ordering::Relaxed);
    EXCESS_DATAGRAMS.store(0, core::sync::atomic::Ordering::Relaxed);
}

// Datagrams a host packed beyond the count it was told (the first ones were delivered).
static EXCESS_DATAGRAMS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Datagrams dropped because an NTB held more than the advertised count, since boot or the
/// last reset.
pub fn excess_datagrams() -> u32 {
    EXCESS_DATAGRAMS.load(core::sync::atomic::Ordering::Relaxed)
}

/// What the device may send in one NTB now; NTB producers start each NTB with it
/// (TransmitNtb::reset).
pub fn in_ntb_limit() -> InLimit {
    InLimit::unpacked(IN_NTB_LIMIT.load(core::sync::atomic::Ordering::Relaxed))
}

/// This should be used as `device_class` when building the `UsbDevice`.
pub const USB_CLASS_CDC: u8 = 0x02;

const USB_CLASS_CDC_DATA: u8 = 0x0a;
const CDC_SUBCLASS_NCM: u8 = 0x0d;

const CDC_PROTOCOL_NONE: u8 = 0x00;
const CDC_PROTOCOL_NTB: u8 = 0x01;

const CS_INTERFACE: u8 = 0x24;
const CDC_TYPE_HEADER: u8 = 0x00;
const CDC_TYPE_UNION: u8 = 0x06;
const CDC_TYPE_ETHERNET: u8 = 0x0F;
const CDC_TYPE_NCM: u8 = 0x1A;

const REQ_SEND_ENCAPSULATED_COMMAND: u8 = 0x00;
//const REQ_GET_ENCAPSULATED_COMMAND: u8 = 0x01;
//const REQ_SET_ETHERNET_MULTICAST_FILTERS: u8 = 0x40;
//const REQ_SET_ETHERNET_POWER_MANAGEMENT_PATTERN_FILTER: u8 = 0x41;
//const REQ_GET_ETHERNET_POWER_MANAGEMENT_PATTERN_FILTER: u8 = 0x42;
const REQ_SET_ETHERNET_PACKET_FILTER: u8 = 0x43;
//const REQ_GET_ETHERNET_STATISTIC: u8 = 0x44;
const REQ_GET_NTB_PARAMETERS: u8 = 0x80;
//const REQ_GET_NET_ADDRESS: u8 = 0x81;
//const REQ_SET_NET_ADDRESS: u8 = 0x82;
const REQ_GET_NTB_FORMAT: u8 = 0x83;
const REQ_SET_NTB_FORMAT: u8 = 0x84;
const REQ_GET_NTB_INPUT_SIZE: u8 = 0x85;
const REQ_SET_NTB_INPUT_SIZE: u8 = 0x86;
//const REQ_GET_MAX_DATAGRAM_SIZE: u8 = 0x87;
//const REQ_SET_MAX_DATAGRAM_SIZE: u8 = 0x88;
//const REQ_GET_CRC_MODE: u8 = 0x89;
//const REQ_SET_CRC_MODE: u8 = 0x8A;

//const NOTIF_MAX_PACKET_SIZE: u16 = 8;
//const NOTIF_POLL_INTERVAL: u8 = 20;

const NTB_MAX_SIZE: usize = ntb16::MAX_OUT_NTB;

const ALTERNATE_SETTING_DISABLED: u8 = 0x00;
const ALTERNATE_SETTING_ENABLED: u8 = 0x01;

/// Internal state for the CDC-NCM class.
pub struct State<'a> {
    control: MaybeUninit<Control<'a>>,
    shared: ControlShared,
}

impl<'a> Default for State<'a> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> State<'a> {
    /// Create a new `State`.
    pub const fn new() -> Self {
        Self {
            control: MaybeUninit::uninit(),
            shared: ControlShared::new(),
        }
    }
}

/// Shared state between NCM control, data and notification owners.
struct ControlShared {
    generation: Cell<u32>,
    rx_waker: AtomicWaker,
    notifications: NotificationState,
    mac_addr: [u8; 6],

}

impl Default for ControlShared {
    fn default() -> Self { Self::new() }
}
impl ControlShared {
    const fn new() -> Self {
        Self { generation: Cell::new(0), rx_waker: AtomicWaker::new(), notifications: NotificationState::new(), mac_addr: [0; 6],
            }
    }
    fn retire(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.notifications.advance();
        self.rx_waker.wake();
    }
    async fn rx_changed(&self, generation: u32) {
        poll_fn(|cx| {
            self.rx_waker.register(cx.waker());
            if self.generation.get() != generation { Poll::Ready(()) } else { Poll::Pending }
        }).await
    }
}

struct NotificationState {
    generation: Cell<u32>,
    configured: Cell<bool>,
    alternate: Cell<bool>,
    suspended: Cell<bool>,
    link_up: Cell<bool>,
    speed_bps: Cell<u32>,
    waker: AtomicWaker,
}
impl Default for NotificationState {
    fn default() -> Self { Self::new() }
}
impl NotificationState {
    const fn new() -> Self {
        Self { generation: Cell::new(0), configured: Cell::new(false),
            alternate: Cell::new(false), suspended: Cell::new(false),
            link_up: Cell::new(false), speed_bps: Cell::new(0), waker: AtomicWaker::new() }
    }
    fn advance(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.waker.wake();
    }
    async fn candidate(&self) -> u32 {
        poll_fn(|cx| {
            self.waker.register(cx.waker());
            if self.configured.get() && self.alternate.get() && !self.suspended.get() {
                Poll::Ready(self.generation.get())
            } else { Poll::Pending }
        }).await
    }
    async fn changed(&self, generation: u32) {
        poll_fn(|cx| {
            self.waker.register(cx.waker());
            if self.generation.get() != generation { Poll::Ready(()) }
            else { Poll::Pending }
        }).await
    }
}

struct Control<'a> {
    mac_addr_string: StringIndex,
    shared: &'a ControlShared,
    mac_addr_str: [u8; 12],
    comm_if: InterfaceNumber,
    data_if: InterfaceNumber,
    data_endpoints: [crate::driver::EndpointAddress; 2],
    notification_endpoint: crate::driver::EndpointAddress,
}

impl<'d> Handler for Control<'d> {
    fn reset(&mut self) {
        IN_NTB_LIMIT.store(InLimit::MAX.packed(), core::sync::atomic::Ordering::Relaxed);
        self.shared.notifications.configured.set(false);
        self.shared.notifications.alternate.set(false);
        self.shared.notifications.suspended.set(false);
        self.shared.retire();
    }
    fn configured(&mut self, configured: bool) {
        self.shared.notifications.configured.set(configured);
        self.shared.retire();
    }
    fn enabled(&mut self, enabled: bool) {
        if !enabled { self.reset(); } else { self.shared.retire(); }
    }
    fn suspended(&mut self, suspended: bool) {
        if self.shared.notifications.suspended.replace(suspended) != suspended {
            self.shared.notifications.advance();
        }
    }
    fn endpoint_stalled(&mut self, address: crate::driver::EndpointAddress, _stalled: bool) {
        // The HAL keeps or retires the endpoint transfer itself. A halt does
        // not change the data alternate, so cached frames and RX stay valid.
        if self.data_endpoints.contains(&address) { return; }
        if address == self.notification_endpoint { self.shared.notifications.advance(); }
    }

    fn set_alternate_setting(&mut self, iface: InterfaceNumber, alternate_setting: u8) {
        if iface != self.data_if {
            return;
        }

        // Alternate 0 resets the function, the host's NTB input size included (CDC NCM 1.0,
        // 7.2): a host that does not send it again gets the full size.
        if alternate_setting == ALTERNATE_SETTING_DISABLED {
            IN_NTB_LIMIT.store(InLimit::MAX.packed(), core::sync::atomic::Ordering::Relaxed);
        }
        self.shared.notifications.alternate.set(alternate_setting == ALTERNATE_SETTING_ENABLED);
        self.shared.retire();
        match alternate_setting {
            ALTERNATE_SETTING_ENABLED => info!("ncm: interface enabled"),
            ALTERNATE_SETTING_DISABLED => info!("ncm: interface disabled"),
            _ => unreachable!(),
        }
    }

    fn control_out(&mut self, req: control::Request, data: &[u8]) -> Option<OutResponse> {
        if (req.request_type, req.recipient, req.index)
            != (RequestType::Class, Recipient::Interface, self.comm_if.0 as u16)
        {
            return None;
        }

        match req.request {
            REQ_SEND_ENCAPSULATED_COMMAND => {
                // We don't actually support encapsulated commands but pretend we do for standards
                // compatibility.
                Some(OutResponse::Accepted)
            }
            // The host sends it while the data interface is off, so no NTB is being built.
            REQ_SET_NTB_INPUT_SIZE => Some(match protocol::input_size(req.value, req.length, data) {
                Some(limit) => {
                    IN_NTB_LIMIT.store(limit.packed(), core::sync::atomic::Ordering::Relaxed);
                    OutResponse::Accepted
                }
                None => OutResponse::Rejected,
            }),
            REQ_SET_NTB_FORMAT => Some(if req.value == 0 && req.length == 0 && data.is_empty() {
                OutResponse::Accepted
            } else {
                OutResponse::Rejected
            }),
            // Announced in bmNetworkCapabilities; accepted, not applied: every frame goes
            // to the host.
            REQ_SET_ETHERNET_PACKET_FILTER => Some(if req.length == 0 && data.is_empty() && req.value & !0x1f == 0 {
                OutResponse::Accepted
            } else {
                OutResponse::Rejected
            }),
            _ => Some(OutResponse::Rejected),
        }
    }

    fn control_in<'a>(&'a mut self, req: Request, buf: &'a mut [u8]) -> Option<InResponse<'a>> {
        if (req.request_type, req.recipient, req.index)
            != (RequestType::Class, Recipient::Interface, self.comm_if.0 as u16)
        {
            return None;
        }

        match req.request {
            REQ_GET_NTB_PARAMETERS if req.value == 0 && buf.len() >= 28 => {
                buf[..28].copy_from_slice(&protocol::parameters());
                Some(InResponse::Accepted(&buf[..28]))
            }
            REQ_GET_NTB_FORMAT if req.value == 0 => Some(InResponse::Accepted(&protocol::FORMAT)),
            REQ_GET_NTB_INPUT_SIZE if req.value == 0 && req.length >= 4 && buf.len() >= 8 => {
                buf[..8].copy_from_slice(&protocol::input_size_reply(in_ntb_limit()));
                Some(InResponse::Accepted(&buf[..8]))
            }
            _ => Some(InResponse::Rejected),
        }
    }

    fn get_string(&mut self, index: StringIndex, _lang_id: u16) -> Option<&str> {
        if index == self.mac_addr_string {
            let mac_addr = self.shared.mac_addr;
            let s = &mut self.mac_addr_str;
            for i in 0..12 {
                let n = (mac_addr[i / 2] >> ((1 - i % 2) * 4)) & 0xF;
                s[i] = match n {
                    0x0..=0x9 => b'0' + n,
                    0xA..=0xF => b'A' + n - 0xA,
                    _ => unreachable!(),
                }
            }

            Some(unsafe { core::str::from_utf8_unchecked(s) })
        } else {
            warn!("unknown string index requested");
            None
        }
    }
}

/// CDC-NCM class
pub struct CdcNcmClass<'d, D: Driver<'d>> {
    comm_if: InterfaceNumber,
    comm_ep: D::EndpointIn,

    read_ep: D::EndpointOut,
    write_ep: D::EndpointIn,

    data_if: InterfaceNumber,
    _control: &'d ControlShared,
}

impl<'d, D: Driver<'d>> CdcNcmClass<'d, D> {
    /// Create a new CDC NCM class.
    pub fn new(
        builder: &mut Builder<'d, D>,
        state: &'d mut State<'d>,
        mac_address: [u8; 6],
        max_packet_size: u16,
    ) -> Self {
        Self::new_with_name(builder, state, mac_address, max_packet_size, None)
    }

    /// Create a class with a communication-interface string served by another handler.
    pub fn new_with_name(
        builder: &mut Builder<'d, D>, state: &'d mut State<'d>,
        mac_address: [u8; 6], max_packet_size: u16, name: Option<StringIndex>,
    ) -> Self {
        state.shared.mac_addr = mac_address;

        let mut func = builder.function(USB_CLASS_CDC, CDC_SUBCLASS_NCM, CDC_PROTOCOL_NONE);

        // Control interface
        let mut iface = func.interface();
        let mac_addr_string = iface.string();
        let comm_if = iface.interface_number();
        let mut alt = iface.alt_setting(USB_CLASS_CDC, CDC_SUBCLASS_NCM, CDC_PROTOCOL_NONE, name);

        alt.descriptor(
            CS_INTERFACE,
            &[
                CDC_TYPE_HEADER, // bDescriptorSubtype
                0x10,
                0x01, // bcdCDC (1.10)
            ],
        );
        alt.descriptor(
            CS_INTERFACE,
            &[
                CDC_TYPE_UNION,        // bDescriptorSubtype
                comm_if.into(),        // bControlInterface
                u8::from(comm_if) + 1, // bSubordinateInterface
            ],
        );
        alt.descriptor(
            CS_INTERFACE,
            &[
                CDC_TYPE_ETHERNET,      // bDescriptorSubtype
                mac_addr_string.into(), // iMACAddress
                0,                      // bmEthernetStatistics
                0,                      // |
                0,                      // |
                0,                      // |
                0xee,                   // wMaxSegmentSize = 1518, a full-size VLAN frame
                0x05,                   // |
                0,                      // wNumberMCFilters
                0,                      // |
                0,                      // bNumberPowerFilters
            ],
        );
        alt.descriptor(
            CS_INTERFACE,
            &[
                CDC_TYPE_NCM,                    // bDescriptorSubtype
                0x00,                            // bcdNCMVersion
                0x01,                            // |
                protocol::NETWORK_CAPABILITIES, // bmNetworkCapabilities
            ],
        );

        // Raw USB bInterval=8 is valid at both FS (8 ms) and HS (16 ms). A 64-byte
        // packet carries the whole 16-byte speed notification.
        let comm_ep = alt.endpoint_interrupt_in(None, 64, 8);

        // Data interface
        let mut iface = func.interface();
        let data_if = iface.interface_number();
        let _alt = iface.alt_setting(USB_CLASS_CDC_DATA, 0x00, CDC_PROTOCOL_NTB, None);
        let mut alt = iface.alt_setting(USB_CLASS_CDC_DATA, 0x00, CDC_PROTOCOL_NTB, None);
        let read_ep = alt.endpoint_bulk_out(None, max_packet_size);
        let write_ep = alt.endpoint_bulk_in(None, max_packet_size);

        drop(func);

        let control = state.control.write(Control {
            mac_addr_string,
            shared: &state.shared,
            mac_addr_str: [0; 12],
            comm_if,
            data_if,
            data_endpoints: [read_ep.info().addr, write_ep.info().addr],
            notification_endpoint: comm_ep.info().addr,
        });
        builder.handler(control);

        CdcNcmClass {
            comm_if,
            comm_ep,
            read_ep,
            write_ep,
            data_if,
            _control: &state.shared,
        }
    }

    /// The data interface number.
    pub fn data_interface(&self) -> InterfaceNumber { self.data_if }
    /// The OUT and IN data endpoint addresses.
    pub fn data_endpoints(&self) -> [crate::driver::EndpointAddress; 2] {
        [self.read_ep.info().addr, self.write_ep.info().addr]
    }

    /// Allocated OUT handle for platform-specific endpoint policy, before bus enable.
    pub fn data_out_endpoint(&mut self) -> &mut D::EndpointOut { &mut self.read_ep }

    /// Initialize the three permanent owners without a 9 KiB tuple on the stack.
    pub fn split_in_place<'s>(self,
        tx: &'s mut MaybeUninit<Sender<'d, D>>,
        rx: &'s mut MaybeUninit<Receiver<'d, D>>,
        notify: &'s mut MaybeUninit<Notifications<'d, D>>,
    ) -> (&'s mut Sender<'d, D>, &'s mut Receiver<'d, D>, &'s mut Notifications<'d, D>) {
        let receiver = rx.as_mut_ptr();
        // SAFETY: distinct exclusive uninitialized storage, every field is
        // written once before assume_init_mut. No reference to the NTB is made
        // before write_bytes initialized it. Driver DMA registration occurs only
        // after this Receiver has reached its permanent address.
        unsafe {
            core::ptr::addr_of_mut!((*receiver).ntb).write_bytes(0, 1);
            core::ptr::addr_of_mut!((*receiver).read_ep).write(self.read_ep);
            core::ptr::addr_of_mut!((*receiver).datagrams).write(ntb16::Datagrams::EMPTY);
            core::ptr::addr_of_mut!((*receiver).next).write(0);
            core::ptr::addr_of_mut!((*receiver).shared).write(self._control);
            core::ptr::addr_of_mut!((*receiver).generation).write(self._control.generation.get());

            let tx = tx.write(Sender { write_ep: self.write_ep, seq: 0 });
            let notify = notify.write(Notifications { comm_if: self.comm_if,
                comm_ep: self.comm_ep, shared: &self._control.notifications });
            (tx, rx.assume_init_mut(), notify)
        }
    }

    /// Split into data sender/receiver and an independent notification runner.
    ///
    /// Poll `Notifications::run` alongside the data paths. Host notification
    /// consumption is never a prerequisite for data reception.
    pub fn split(self) -> (Sender<'d, D>, Receiver<'d, D>, Notifications<'d, D>) {
        (
            Sender {
                write_ep: self.write_ep,
                seq: 0,
            },
            Receiver {
                read_ep: self.read_ep,
                ntb: NtbBuffer([0; NTB_MAX_SIZE]),
                datagrams: ntb16::Datagrams::EMPTY,
                next: 0,
                shared: self._control,
                generation: self._control.generation.get(),

            },
            Notifications { comm_if: self.comm_if, comm_ep: self.comm_ep,
                shared: &self._control.notifications },
        )
    }
}

/// CDC NCM class packet sender.
///
/// You can obtain a `Sender` with [`CdcNcmClass::split`]
pub struct Sender<'d, D: Driver<'d>> {
    write_ep: D::EndpointIn,

    seq: u16,
}

impl<'d, D: Driver<'d>> Sender<'d, D> {
    /// The packet size of the speed the bus runs at: 512 at high speed, 64 at full speed.
    fn packet_size(&self) -> usize {
        usize::from(self.write_ep.info().max_packet_size)
    }

    /// Expose the allocated IN endpoint and the negotiated NTB termination rule
    /// to drivers that can own and send the whole buffer in one transfer: `length`
    /// bytes of an NTB started for the host's size `limit`.
    pub fn transfer_endpoint(&mut self, length: usize, limit: usize) -> (&mut D::EndpointIn, bool) {
        // A transfer that fills the host's NTB size ends by length; a shorter one ending on a
        // packet boundary needs a zero-length packet.
        let zlp = length < limit && length % self.packet_size() == 0;
        (&mut self.write_ep, zlp)
    }

    /// The caller exclusively owns this NTB until completion or cancellation.
    pub async fn write_ntb(&mut self,ntb:&TransmitNtb)->Result<(),EndpointError> {
        if ntb.is_empty() {return Err(EndpointError::BufferOverflow);}

        let bytes=ntb.bytes();
        let packet_size = self.packet_size();
        for part in bytes.chunks(packet_size) {
            self.write_ep.write(part).await?;

        }
        // The full negotiated window completes by length; shorter full packets need a ZLP.
        if bytes.len()<ntb.limit() && bytes.len()%packet_size==0 {self.write_ep.write(&[]).await?;}

        Ok(())
    }

    /// Write a packet.
    ///
    /// This waits until the packet is successfully stored in the CDC-NCM endpoint buffers.
    pub async fn write_packet(&mut self, data: &[u8]) -> Result<(), EndpointError> {
        const OUT_HEADER_LEN: usize = ntb16::OUT_HEADER_LEN;
        const ABS_MAX_PACKET_SIZE: usize = 512;

        let max_packet_size = self.packet_size();
        if !(14..=ntb16::MAX_FRAME).contains(&data.len())
            || !(OUT_HEADER_LEN..=ABS_MAX_PACKET_SIZE).contains(&max_packet_size)
        {
            return Err(EndpointError::BufferOverflow);
        }

        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);

        // Build first packet on a buffer, send next packets straight from `data`.
        let mut buf = [core::mem::MaybeUninit::uninit(); ABS_MAX_PACKET_SIZE];
        let first = ntb16::first_packet(&mut buf, data, seq, max_packet_size)
            .map_err(|_| EndpointError::BufferOverflow)?;

        if OUT_HEADER_LEN + data.len() < max_packet_size {
            // First packet is not full, just send it.
            // No need to send ZLP because it's short for sure.
            self.write_ep.write(first).await?;

        } else {
            let (_, d2) = data.split_at(max_packet_size - OUT_HEADER_LEN);

            self.write_ep.write(first).await?;

            for chunk in d2.chunks(max_packet_size) {
                self.write_ep.write(chunk).await?;

            }

            // Send ZLP if needed.
            if d2.len() % max_packet_size == 0 {
                self.write_ep.write(&[]).await?;
            }
        }

        Ok(())
    }
}

#[repr(align(4))]
struct NtbBuffer([u8; NTB_MAX_SIZE]);

/// CDC NCM class packet receiver.
///
/// You can obtain a `Receiver` with [`CdcNcmClass::split`]
pub struct Receiver<'d, D: Driver<'d>> {

    read_ep: D::EndpointOut,
    ntb: NtbBuffer,
    datagrams: ntb16::Datagrams,
    next: u8,
    shared: &'d ControlShared,
    generation: u32,
}

impl<'d, D: Driver<'d>> Receiver<'d, D> {
    /// Parts for a driver-specific permanent DMA registration, before USB starts.
    /// The caller must keep this Receiver immobile for the controller lifetime.
    pub fn transfer_buffer_parts(&mut self) -> (&mut D::EndpointOut, *mut u8, usize) {
        (&mut self.read_ep, self.ntb.0.as_mut_ptr(), NTB_MAX_SIZE)
    }

    /// Retire all remaining validated datagrams at a connection boundary.
    /// This never frees or reuses hardware DMA storage.
    pub fn discard_pending(&mut self) {
        self.datagrams = ntb16::Datagrams::EMPTY;
        self.next = 0;
        self.generation = self.shared.generation.get();
    }

    fn check_generation(&mut self) -> Result<(), EndpointError> {
        if self.generation != self.shared.generation.get() {
            self.discard_pending();
            return Err(EndpointError::Disabled);
        }
        Ok(())
    }

    /// Copy one frame to the caller, retiring the NTB on an undersized output.
    pub async fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let packet = self.read_packet_ref().await?;
        let length = packet.len();
        if length > buf.len() {
            self.discard_pending();
            return Err(EndpointError::BufferOverflow);
        }
        buf[..length].copy_from_slice(packet);
        Ok(length)
    }

    /// Borrow one frame from ONE retained, wholly validated NTB.
    /// The borrow prevents another receive/retirement until the caller releases it.
    /// Call wait_connection/discard_pending on generation changes. This reference
    /// stays immutable until the next receive; a registered HAL transfer is
    /// complete and NAK before this borrow is returned.
    pub async fn read_packet_ref(&mut self) -> Result<&[u8], EndpointError> {
        loop {
            self.check_generation()?;
            if let Some(range) = self.datagrams.range(usize::from(self.next)) {
                self.next += 1;
                return Ok(&self.ntb.0[range]);
            }
            self.discard_pending();

            let received = select(self.shared.rx_changed(self.generation),
                self.read_ep.read_transfer(&mut self.ntb.0)).await;
            let pos = match received {
                Either::First(()) => { self.discard_pending(); return Err(EndpointError::Disabled); }
                Either::Second(Ok(n)) => n,
                Either::Second(Err(e)) => { self.discard_pending(); return Err(e); }
            };
            self.check_generation()?;

            match ntb16::parse(&self.ntb.0[..pos]) {
                Ok(datagrams) => {
                    if datagrams.excess() != 0 {
                        EXCESS_DATAGRAMS.store(
                            excess_datagrams().wrapping_add(datagrams.excess() as u32),
                            core::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    if !datagrams.is_empty() {
                        self.datagrams = datagrams;
                    }
                }
                Err(_error) => {
                    warn!("Rejected malformed NTB");
                    REJECTED_NTBS.store(rejected_ntbs().wrapping_add(1), core::sync::atomic::Ordering::Relaxed);
                }
            }

            if self.datagrams.is_empty() {
                // Yield so a stream of empty or malformed NTBs cannot starve other tasks.
                embassy_futures::yield_now().await;
            }
        }
    }

    /// Waits for the USB host to enable this interface
    pub async fn wait_connection(&mut self) -> Result<(), EndpointError> {
        self.discard_pending();
        self.read_ep.wait_enabled().await;
        self.discard_pending();
        Ok(())
    }
}

/// Independently services the communication interrupt endpoint.
/// This owns the endpoint throughout a pending notification; RX owns only data.
pub struct Notifications<'d, D: Driver<'d>> {
    comm_if: InterfaceNumber,
    comm_ep: D::EndpointIn,
    shared: &'d NotificationState,
}
/// Physical carrier updates for the notification owner in the same executor.
#[derive(Clone,Copy)]
pub struct LinkState<'d> { shared: &'d NotificationState }
impl LinkState<'_> {
    /// Announce carrier and its speed. Zero retains the last nonzero speed.
    /// Repeated state does not wake the owner; a down-link speed change is silent.
    pub fn set_link(self,up:bool,speed_bps:u32) {
        let old_speed=self.shared.speed_bps.get();
        let speed=if speed_bps==0 {old_speed}else{speed_bps};
        let changed=self.shared.link_up.replace(up)!=up || (up && speed!=old_speed);
        self.shared.speed_bps.set(speed);
        if changed {self.shared.advance();}
    }
}
impl<'d, D: Driver<'d>> Notifications<'d, D> {
    /// Obtain the carrier handle without borrowing the interrupt endpoint.
    pub fn link_state(&self)->LinkState<'d> {LinkState {shared:self.shared}}

    /// Send once per active generation. Control or carrier changes cancel obsolete
    /// endpoint work; the driver must retire cancelled transfers before reuse.
    pub async fn run(&mut self) -> ! {
        loop {
            let generation = self.shared.candidate().await;
            let send = async {
                self.comm_ep.wait_enabled().await;
                // Speed first, then the current carrier: TinyUSB's NCM order.
                let speed=self.shared.speed_bps.get();
                let speed=if speed==0 {480_000_000}else{speed};
                let buf=protocol::speed_notification(self.comm_if.into(),speed);
                self.comm_ep.write(&buf).await?;
                let buf = protocol::connection_notification(self.comm_if.into(),self.shared.link_up.get());
                self.comm_ep.write(&buf).await
            };
            match select(self.shared.changed(generation), send).await {
                Either::First(()) => {}
                // Return control to UsbDevice even if the driver reports
                // Disabled before its control callback has advanced our state.
                Either::Second(Err(EndpointError::Disabled)) => self.shared.changed(generation).await,
                Either::Second(Ok(())) => self.shared.changed(generation).await,
                Either::Second(Err(e)) => {
                    warn!("NCM notification failed: {:?}", e);
                    self.shared.changed(generation).await;
                }
            }
        }
    }
}
