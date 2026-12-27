//! Handles `WPCAP.dll` — the WinPcap/libpcap capture surface (all 111 exports).
//!
//! Host strategy: pure Rust (zero `unsafe`). WIE has no host adapter it can put
//! into promiscuous mode, so every capture handle here is a LOOPBACK session:
//! the device table advertises one pseudo-adapter (`\Device\NPF_Loopback`), it
//! opens, activates, takes a filter and reports statistics, but no frame ever
//! arrives — `pcap_next_ex` reports a read timeout on a live handle and
//! end-of-file on a savefile. That is the honest answer for an emulator: an
//! application that enumerates, opens, compiles a filter and polls for traffic
//! runs its whole code path and sees an idle network, instead of a NULL handle
//! it has to special-case.
//!
//! Handles (`pcap_t`, `pcap_dumper_t`) are opaque to the guest — libpcap never
//! publishes their layout — so they live in host tables under make-believe
//! pointer values, the same shape `device_stubs` and `winspool` use. Everything
//! the guest DOES dereference (`pcap_if_t` lists, `struct bpf_program`,
//! `struct pcap_stat`, `pcap_send_queue`) is real guest memory, freed through
//! the matching `pcap_free*` call.
//!
//! Status codes and warning values are libpcap's (`PCAP_ERROR*`, `PCAP_WARNING*`,
//! `DLT_*`, `PCAP_TSTAMP_*`); the C signature in each handler's doc comment is
//! the one `pcap.h` declares, so argument order is checkable by eye.

use std::collections::VecDeque;

use anyhow::Result;
use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::guest_string::{encode_cp1252, read_arg_string, write_ansi_c_string};
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

mod bpf;

// ── libpcap return codes ─────────────────────────────────────────────────────

/// `PCAP_ERROR` — the generic failure `int` the capture calls return.
const PCAP_ERROR: i32 = -1;
/// `PCAP_ERROR_BREAK` — `pcap_next_ex` end-of-savefile (`-2`).
const PCAP_ERROR_BREAK: i32 = -2;
/// `PCAP_ERROR_NOT_ACTIVATED` — the call needs an activated handle.
const PCAP_ERROR_NOT_ACTIVATED: i32 = -3;
/// `PCAP_ERROR_ACTIVATED` — the call must run before `pcap_activate`.
const PCAP_ERROR_ACTIVATED: i32 = -4;
/// `PCAP_ERROR_NO_SUCH_DEVICE` — no host adapter by that name exists.
const PCAP_ERROR_NO_SUCH_DEVICE: i32 = -5;
/// `PCAP_ERROR_RFMON_NOTSUP` — the adapter cannot do monitor mode.
const PCAP_ERROR_RFMON_NOTSUP: i32 = -6;
/// `PCAP_ERROR_CANTSET_TSTAMP_TYPE` — the timestamp type is not one we offer.
const PCAP_ERROR_CANTSET_TSTAMP_TYPE: i32 = -10;
/// `PCAP_ERROR_TSTAMP_PRECISION_NOTSUP` — only microsecond precision exists.
const PCAP_ERROR_TSTAMP_PRECISION_NOTSUP: i32 = -12;
/// `PCAP_WARNING` — activated, but with an unset capture timeout.
const PCAP_WARNING: i32 = 1;
/// `PCAP_WARNING_PROMISC_NOTSUP` — activated, but promiscuous mode is unavailable.
const PCAP_WARNING_PROMISC_NOTSUP: i32 = 2;
/// `PCAP_WARNING_TSTAMP_TYPE_NOTSUP` — activated without the requested timestamp type.
const PCAP_WARNING_TSTAMP_TYPE_NOTSUP: i32 = 3;

// ── Link types and timestamp types ───────────────────────────────────────────

/// `DLT_EN10MB` — Ethernet. The link type every live WIE handle reports.
const DLT_EN10MB: u32 = 1;
/// `DLT_NULL` — BSD loopback encapsulation (`pcap_open_dead` callers use it).
const DLT_NULL: u32 = 0;
/// `DLT_RAW` — raw IP.
const DLT_RAW: u32 = 12;
/// `DLT_IEEE802_11` — 802.11 without radiotap.
const DLT_IEEE802_11: u32 = 105;

/// `PCAP_TSTAMP_HOST` — the only timestamp source an adapter-less handle has.
const TSTAMP_HOST: u32 = 0;
/// `PCAP_TSTAMP_HOST_LOWPREC`.
const TSTAMP_HOST_LOWPREC: u32 = 1;
/// `PCAP_TSTAMP_HOST_HIPREC`.
const TSTAMP_HOST_HIPREC: u32 = 2;
/// `PCAP_TSTAMP_ADAPTER` — needs a real NIC clock.
const TSTAMP_ADAPTER: u32 = 3;
/// `PCAP_TSTAMP_ADAPTER_UNSYNCED` — needs a real NIC clock.
const TSTAMP_ADAPTER_UNSYNCED: u32 = 4;

/// `PCAP_TSTAMP_PRECISION_MICRO` — the only precision `wpcap` reports.
const TSTAMP_PRECISION_MICRO: u32 = 0;

/// `PCAP_OPENFLAG_PROMISCUOUS`, the one `pcap_open` flag with a meaning here.
const PCAP_OPENFLAG_PROMISCUOUS: u32 = 0x1;

/// `PCAP_SRC_IF_STRING` — an `rpcap://` interface source.
const PCAP_SRC_IF_STRING: u32 = 0;
/// `PCAP_SRC_FILE_STRING` — a `file://` savefile source.
const PCAP_SRC_FILE_STRING: u32 = 1;

/// `MODE_CAPT` — WinPcap's normal capture mode (`pcap_setmode`).
const MODE_CAPT: u32 = 0;
/// `MODE_STAT` — statistics-only mode; the highest mode a handle accepts.
const MODE_STAT: u32 = 1;
/// `PCAP_D_INOUT` — both packet directions (`pcap_setdirection`).
const PCAP_D_INOUT: u32 = 0;
/// `PCAP_D_IN` — inbound frames only.
const PCAP_D_IN: u32 = 1;
/// `PCAP_D_OUT` — outbound frames only.
const PCAP_D_OUT: u32 = 2;
/// `PCAP_SAMP_NOSAMP` — sampling disabled, the only method a handle reports.
const PCAP_SAMP_NOSAMP: u32 = 0;

/// The loopback address the advertised adapter carries (`127.0.0.1`).
const LOOPBACK_ADDRESS: [u8; 4] = [127, 0, 0, 1];
/// The loopback network address (`127.0.0.0`), as `s_addr` stores it.
const LOOPBACK_NETWORK: u32 = u32::from_le_bytes([127, 0, 0, 0]);
/// The loopback netmask (`255.0.0.0`), as `s_addr` stores it.
const LOOPBACK_MASK: u32 = u32::from_le_bytes([255, 0, 0, 0]);

/// Bound on the guest linked lists this module walks (`pcap_freealldevs`,
/// `pcap_sendqueue_destroy`): a cycle in guest memory must end the walk, not the
/// session.
const MAX_LIST_NODES: u32 = 256;

/// Largest `bpf_insn` array this module will copy out of guest memory. A real
/// compiled filter is tens of instructions; the cap only stops a malformed
/// `bf_len` from turning into an unbounded read.
const MAX_PROGRAM_INSNS: usize = 4096;

/// Largest packet body a filter call will read: WinPcap's own snap-length
/// maximum, and the floor for a caller's `buflen`.
const MAX_FRAME_BYTES: usize = 262_144;

/// The `DLT_*` values `pcap_datalink_*` translate, with the name and the
/// one-line description libpcap publishes for each.
const DATALINK_NAMES: [(u32, &str, &str); 4] = [
    (DLT_NULL, "NULL", "BSD loopback encapsulation"),
    (DLT_EN10MB, "EN10MB", "Ethernet"),
    (DLT_RAW, "RAW", "Raw IP"),
    (DLT_IEEE802_11, "IEEE802_11", "IEEE 802.11 wireless"),
];

/// The `PCAP_TSTAMP_*` values `pcap_tstamp_type_*` translate, with the name and
/// the description libpcap publishes for each.
const TSTAMP_TYPE_NAMES: [(u32, &str, &str); 5] = [
    (TSTAMP_HOST, "host", "Host"),
    (TSTAMP_HOST_LOWPREC, "host_lowprec", "Host, low precision"),
    (TSTAMP_HOST_HIPREC, "host_hiprec", "Host, high precision"),
    (TSTAMP_ADAPTER, "adapter", "Adapter"),
    (
        TSTAMP_ADAPTER_UNSYNCED,
        "adapter_unsynced",
        "Adapter, unsynchronised",
    ),
];

// ── Guest structure sizes and field offsets ──────────────────────────────────
//
// Sizes are `usize` where the arena layout indexes a `Vec<u8>`, `u64` where they
// scale a guest pointer. All of them are the x64 SDK layouts; this crate has no
// 32-bit build.

/// `struct pcap_if` on x64: next, name, description, addresses, flags.
const PCAP_IF_SIZE: usize = 40;
/// `struct pcap_addr` on x64: next, addr, netmask, broadaddr, dstaddr.
const PCAP_ADDR_SIZE: usize = 40;
/// `struct sockaddr_in` (`ws2def.h`).
const SOCKADDR_IN_SIZE: usize = 16;

/// `pcap_if.next`.
const IF_NEXT: usize = 0;
/// `pcap_if.name`.
const IF_NAME: usize = 8;
/// `pcap_if.description`.
const IF_DESCRIPTION: usize = 16;
/// `pcap_if.addresses`.
const IF_ADDRESSES: usize = 24;
/// `pcap_if.flags`.
const IF_FLAGS: usize = 32;

/// `PCAP_IF_LOOPBACK | PCAP_IF_UP | PCAP_IF_RUNNING`.
const DEVICE_FLAGS: u32 = 0x1 | 0x2 | 0x4;

/// `AF_INET`.
const AF_INET: u16 = 2;

/// `struct pcap_pkthdr` on x64: `timeval` (two 32-bit longs), caplen, len.
const PKT_HDR_SIZE: u64 = 16;
/// Offset of `caplen` inside `struct pcap_pkthdr`.
const PKT_HDR_CAPLEN: u64 = 8;
/// Offset of `bf_insns` inside `struct bpf_program` (`bf_len` sits at 0).
const BPF_PROGRAM_INSNS: u64 = 8;
/// One `struct bpf_insn`: u16 code, u8 jt, u8 jf, u32 k.
const BPF_INSN_SIZE: u64 = 8;
/// `struct pcap_stat` as WinPcap defines it: recv, drop, ifdrop, capt.
const PCAP_STAT_SIZE: u64 = 16;
/// `pcap_send_queue.len`.
const SEND_QUEUE_LEN: u64 = 4;
/// `pcap_send_queue.buffer`.
const SEND_QUEUE_BUFFER: u64 = 8;
/// `struct pcap_send_queue` itself (`maxlen` sits at 0).
const SEND_QUEUE_SIZE: u64 = 16;
/// `struct pcap_samp`: `Method` then `Value`.
const PCAP_SAMP_SIZE: u64 = 16;

/// `PCAP_ERRBUF_SIZE` — the size of every `errbuf` a caller supplies.
const PCAP_ERRBUF_SIZE: usize = 256;
/// `PCAP_BUF_SIZE` — the size of the source-string buffers `pcap_createsrcstr`
/// and `pcap_parsesrcstr` fill.
const PCAP_BUF_SIZE: usize = 1024;
/// Largest diagnostic string this module interns into guest memory.
const MAX_INTERNED_BYTES: usize = PCAP_ERRBUF_SIZE - 1;

/// Default `snaplen` — WinPcap's maximum, and what a caller asking for "all of
/// it" gets.
const DEFAULT_SNAPLEN: u32 = 262_144;

/// The one capture device WIE advertises (`pcap_findalldevs`, `pcap_lookupdev`).
const LOOPBACK_DEVICE: &str = "\\Device\\NPF_Loopback";
/// The friendly name the device list carries.
const LOOPBACK_DESCRIPTION: &str = "WIE Loopback Capture Adapter";

/// `pcap_lib_version()` / `pcap_version`.
const VERSION_TEXT: &str = "WIE WinPcap 4.1.3 (libpcap 1.10)";

/// The synthetic MAC WIE reports: locally administered, with its own
/// recognisable prefix so a capture of it is identifiable.
const WIE_MAC: [u8; 6] = [0x02, 0x00, 0x57, 0x49, 0x45, 0x01];

/// Error text for a handle the guest never opened, or already closed.
const NO_SUCH_HANDLE: &str = "This is not a live capture handle";

/// `struct pcap_file_header` on disk: magic, version, thiszone, sigfigs,
/// snaplen, network.
const SAVEFILE_HEADER_SIZE: u64 = 24;
/// `pcap_file_header::magic` our savefiles carry (`0xa1b2c3d4`).
const SAVEFILE_MAGIC: u32 = 0xa1b2_c3d4;
/// The same magic seen through a byte-swapped reader.
const SAVEFILE_MAGIC_SWAPPED: u32 = 0xd4c3_b2a1;
/// `pcap_file_header::version_major`.
const SAVEFILE_MAJOR: u16 = 2;
/// `pcap_file_header::version_minor`.
const SAVEFILE_MINOR: u16 = 4;

// ── State ────────────────────────────────────────────────────────────────────

/// One captured frame: the `pcap_pkthdr` fields plus the captured bytes.
///
/// `caplen` is `data.len()` and `len` is `wire_len`, as `pcap_pkthdr` defines
/// them — a snap length shorter than the frame keeps the two apart, which is
/// what a caller's byte accounting reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    /// `pcap_pkthdr::ts.tv_sec` — seconds since the Unix epoch.
    seconds: u32,
    /// `pcap_pkthdr::ts.tv_usec`.
    micros: u32,
    /// `pcap_pkthdr::len` — the frame's length on the wire.
    wire_len: u32,
    /// The captured bytes (the `caplen` of `pcap_pkthdr`).
    data: Vec<u8>,
}

impl Frame {
    /// The 16 guest bytes of `struct pcap_pkthdr` for this frame.
    fn header_bytes(&self) -> [u8; PKT_HDR_SIZE as usize] {
        let mut raw = [0u8; PKT_HDR_SIZE as usize];
        // `struct timeval` on Win64: two 32-bit `long`s, then `caplen`, `len`.
        raw[0..4].copy_from_slice(&self.seconds.to_le_bytes());
        raw[4..8].copy_from_slice(&self.micros.to_le_bytes());
        raw[8..12].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        raw[12..16].copy_from_slice(&self.wire_len.to_le_bytes());
        raw
    }
}

/// `struct pcap_stat` — the counters `pcap_stats` reports.
#[derive(Debug, Clone, Copy, Default)]
struct PcapStat {
    /// `ps_recv`: packets handed to the application.
    received: u32,
    /// `ps_drop`: packets dropped because the buffer was full.
    dropped: u32,
    /// `ps_ifdrop`: packets the interface dropped.
    interface_dropped: u32,
    /// `ps_capt`: WinPcap's own "frames received by the driver" counter.
    captured: u32,
}

impl PcapStat {
    /// The 16 guest bytes of `struct pcap_stat`.
    fn to_bytes(self) -> [u8; PCAP_STAT_SIZE as usize] {
        let mut raw = [0u8; PCAP_STAT_SIZE as usize];
        raw[0..4].copy_from_slice(&self.received.to_le_bytes());
        raw[4..8].copy_from_slice(&self.dropped.to_le_bytes());
        raw[8..12].copy_from_slice(&self.interface_dropped.to_le_bytes());
        raw[12..16].copy_from_slice(&self.captured.to_le_bytes());
        raw
    }
}

/// One `pcap_t` session.
#[derive(Debug, Clone)]
struct PcapDevice {
    /// Characters per packet the handle promises (`pcap_snapshot`).
    snaplen: u32,
    /// `PCAP_OPENFLAG_PROMISCUOUS` was requested at open time.
    promisc: bool,
    /// Read timeout in milliseconds (`pcap_open_live`'s `to_ms`).
    timeout_ms: u32,
    /// The `DLT_*` value `pcap_datalink` reports.
    datalink: u32,
    /// `pcap_setnonblock` state, as `pcap_getnonblock` reports it.
    nonblock: bool,
    /// `pcap_activate` (or an open that activates implicitly) has run.
    activated: bool,
    /// `pcap_set_immediate_mode` was requested.
    ///
    /// Nothing observable differs: an activated WIE handle never buffers,
    /// because there is no frame source to buffer. The flag is kept because the
    /// setter must accept and remember it, and because a `Debug` snapshot of the
    /// state should describe the configuration the guest asked for.
    immediate_mode: bool,
    /// Host buffer size requested via `pcap_set_buffer_size`/`pcap_setbuff`
    /// (`pcap_bufsize` reports it).
    buffer_size: u32,
    /// A savefile handle: `pcap_next_ex` reports end-of-file instead of a timeout.
    offline: bool,
    /// The source string the handle was opened from, as `pcap_geterr` echoes it.
    source: String,
    /// `pcap_set_tstamp_precision` value (only microseconds exist here).
    tstamp_precision: u32,
    /// Requested `PCAP_TSTAMP_*` type; adapter clocks are unavailable, so
    /// activating with one of those warns.
    tstamp_type: u32,
    /// Last error text, as `pcap_geterr` reports it.
    last_err: String,
    /// Counters `pcap_stats`/`pcap_stats_ex` report.
    stats: PcapStat,
    /// Guest `struct pcap_samp` behind `pcap_setsampling`, allocated on first use.
    sampling_ptr: u64,
    /// Guest `struct pcap_stat` behind `pcap_stats_ex`, allocated on first use.
    stats_ptr: u64,
    /// Captured frames waiting for a read.
    ///
    /// The pseudo-adapter is a **loopback wire**: a frame any handle transmits
    /// (`pcap_sendpacket`, `pcap_sendqueue_transmit`) is delivered to every live
    /// handle, this one included, exactly as loopback traffic appears on the
    /// loopback interface. The queue is where they wait until `pcap_next_ex`
    /// drains them.
    queue: VecDeque<Frame>,
    /// The program `pcap_setfilter` installed, copied out of guest memory so a
    /// guest that frees its `bpf_program` keeps its filter.
    filter: Option<Vec<bpf::Insn>>,
    /// Guest block reused to hand a read's `pcap_pkthdr` and frame bytes back in
    /// one allocation (`pcap_next_ex` returns two pointers into it).
    packet_block: u64,
}

impl PcapDevice {
    /// Frames this handle may hold before the oldest are dropped as
    /// buffer overflow.
    const QUEUE_LIMIT: usize = 1024;

    /// Push `frame` onto this handle's queue, dropping the oldest frame when the
    /// queue is full and accounting the drop in `ps_drop`.
    fn enqueue(&mut self, frame: Frame) {
        if frame.data.len() > usize::try_from(self.snaplen).unwrap_or(0) {
            // A snap length truncates the capture, not the recorded length.
            let mut captured = frame;
            captured
                .data
                .truncate(usize::try_from(self.snaplen).unwrap_or(0));
            self.push_bounded(captured);
            return;
        }
        self.push_bounded(frame);
    }

    fn push_bounded(&mut self, frame: Frame) {
        if self.queue.len() >= Self::QUEUE_LIMIT {
            self.queue.pop_front();
            self.stats.dropped = self.stats.dropped.saturating_add(1);
        }
        self.queue.push_back(frame);
    }

    /// Whether the installed filter accepts `frame`'s bytes.
    fn accepts(&self, frame: &Frame) -> bool {
        match self.filter.as_ref() {
            Some(program) => bpf::evaluate(program, &frame.data, frame.wire_len) != 0,
            None => true,
        }
    }

    /// A freshly opened, not-yet-activated live session for `source`.
    fn new(source: &str, snaplen: u32) -> Self {
        Self {
            snaplen,
            promisc: false,
            timeout_ms: 0,
            datalink: DLT_EN10MB,
            nonblock: false,
            activated: false,
            immediate_mode: false,
            buffer_size: snaplen,
            offline: false,
            source: source.to_string(),
            tstamp_precision: TSTAMP_PRECISION_MICRO,
            tstamp_type: TSTAMP_HOST,
            last_err: String::new(),
            stats: PcapStat::default(),
            sampling_ptr: 0,
            stats_ptr: 0,
            queue: VecDeque::new(),
            filter: None,
            packet_block: 0,
        }
    }
}

/// One `pcap_dumper_t`.
///
/// The savefile it writes is a **session-scoped** pcap file: the libpcap global
/// header goes in at open, every `pcap_dump` appends one `pcap_pkthdr` plus its
/// captured bytes, and `pcap_open_offline` on the same name reads the frames
/// back. That is a real savefile round trip inside the emulator; it is not a
/// host file, because WIE's guest filesystem is a VFS and a capture library
/// writing through it is a separate (and much larger) change.
#[derive(Debug, Clone)]
struct PcapDumper {
    /// The handle this dumper was opened for, so `pcap_close` can retire it.
    pcap: u64,
    /// The savefile key in [`WpcapState::savefiles`].
    savefile: String,
    /// Bytes written so far, as `pcap_dump_ftell`/`_ftell64` report them.
    position: u64,
}

/// WinPcap capture state: live `pcap_t`/`pcap_dumper_t` tables, the guest
/// structures the API hands out, the session savefiles, and the interned
/// diagnostic strings.
#[derive(Debug)]
pub struct WpcapState {
    /// Next make-believe `pcap_t`/`pcap_dumper_t` value.
    next_handle: u64,
    /// Live capture handles.
    devices: HashMap<u64, PcapDevice>,
    /// Live dump handles (`pcap_dump_open`).
    dumpers: HashMap<u64, PcapDumper>,
    /// Savefiles written by `pcap_dump_open` in this session, keyed by the name
    /// the guest supplied: the file's bytes, libpcap global header included.
    savefiles: HashMap<String, Vec<u8>>,
    /// Guest `pcap_send_queue` blocks currently allocated.
    send_queues: HashSet<u64>,
    /// Guest `pcap_if_t` list heads currently allocated.
    device_lists: HashSet<u64>,
    /// Interned guest C strings (version text, device name, diagnostics), keyed
    /// by their contents so a repeated `pcap_statustostr` call reuses one block.
    /// Session-scoped: the key set is bounded by this module's own message table
    /// plus the handful of `DLT_*`/timestamp names a guest asks about.
    strings: HashMap<String, u64>,
    /// Guest copy of [`VERSION_TEXT`], allocated on first `pcap_lib_version`.
    version_ptr: u64,
}

impl Default for WpcapState {
    fn default() -> Self {
        Self {
            next_handle: 0x5700_0001,
            devices: HashMap::new(),
            dumpers: HashMap::new(),
            savefiles: HashMap::new(),
            send_queues: HashSet::new(),
            device_lists: HashSet::new(),
            strings: HashMap::new(),
            version_ptr: 0,
        }
    }
}

impl WpcapState {
    /// Reserve the next make-believe handle value.
    fn reserve_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        handle
    }

    /// Register `session` and return the handle the guest passes back.
    fn open_device(&mut self, session: PcapDevice) -> u64 {
        let handle = self.reserve_handle();
        self.devices.insert(handle, session);
        handle
    }

    /// Deliver `frame` to every live, activated handle — the loopback wire.
    ///
    /// A frame transmitted on this pseudo-adapter is received by every handle on
    /// it, the sender included: that is what loopback means, and it is what makes
    /// `pcap_sendpacket` followed by `pcap_next_ex` a real round trip instead of
    /// a send into nothing.
    fn deliver(&mut self, frame: &Frame) -> u32 {
        let mut delivered = 0u32;
        for device in self.devices.values_mut() {
            if !device.activated {
                continue;
            }
            if !device.accepts(frame) {
                continue;
            }
            device.enqueue(frame.clone());
            delivered = delivered.saturating_add(1);
        }
        delivered
    }

    /// Install `program` as the handle's filter, or clear it with `None`.
    fn set_filter(&mut self, handle: u64, program: Option<Vec<bpf::Insn>>) -> bool {
        match self.devices.get_mut(&handle) {
            Some(device) => {
                device.filter = program;
                true
            }
            None => false,
        }
    }

    /// The savefile bytes for `name`, created with a global header when `create`
    /// is set and the file does not exist yet.
    fn savefile_entry(&mut self, name: &str, create: Option<&[u8]>) -> Option<&mut Vec<u8>> {
        if let Some(header) = create
            && !self.savefiles.contains_key(name)
        {
            self.savefiles.insert(name.to_string(), header.to_vec());
        }
        self.savefiles.get_mut(name)
    }
}

crate::soft_dispatch::soft_exports! {
    // BPF interpreter and the ethertype database (data exports).
    ("bpf_dump", handle_void),
    ("bpf_filter", handle_bpf_filter),
    ("bpf_image", handle_bpf_image),
    ("bpf_validate", handle_bpf_validate),
    ("eproto_db", handle_null),
    // Activation and handle lifecycle.
    ("pcap_activate", handle_pcap_activate),
    ("pcap_breakloop", handle_void),
    ("pcap_bufsize", handle_pcap_bufsize),
    ("pcap_can_set_rfmon", handle_pcap_can_set_rfmon),
    ("pcap_close", handle_pcap_close),
    ("pcap_create", handle_pcap_create),
    ("pcap_get_tstamp_precision", handle_pcap_get_tstamp_precision),
    ("pcap_getnonblock", handle_pcap_getnonblock),
    ("pcap_init", handle_pcap_init),
    ("pcap_is_swapped", handle_pcap_is_swapped),
    ("pcap_lib_version", handle_pcap_lib_version),
    ("pcap_major_version", handle_pcap_major_version),
    ("pcap_minor_version", handle_pcap_minor_version),
    ("pcap_set_buffer_size", handle_pcap_set_buffer_size),
    ("pcap_set_datalink", handle_pcap_set_datalink),
    ("pcap_set_immediate_mode", handle_pcap_set_immediate_mode),
    ("pcap_set_promisc", handle_pcap_set_promisc),
    ("pcap_set_rfmon", handle_pcap_set_rfmon),
    ("pcap_set_snaplen", handle_pcap_set_snaplen),
    ("pcap_set_timeout", handle_pcap_set_timeout),
    ("pcap_set_tstamp_precision", handle_pcap_set_tstamp_precision),
    ("pcap_set_tstamp_type", handle_pcap_set_tstamp_type),
    ("pcap_setbuff", handle_pcap_setbuff),
    ("pcap_setdirection", handle_pcap_setdirection),
    ("pcap_setmintocopy", handle_pcap_setmintocopy),
    ("pcap_setmode", handle_pcap_setmode),
    ("pcap_setnonblock", handle_pcap_setnonblock),
    ("pcap_setsampling", handle_pcap_setsampling),
    ("pcap_setuserbuffer", handle_pcap_setuserbuffer),
    ("pcap_snapshot", handle_pcap_snapshot),
    // Opening, in every flavour the spec exports.
    ("pcap_open", handle_pcap_open),
    ("pcap_open_dead", handle_pcap_open_dead),
    ("pcap_open_dead_with_tstamp_precision", handle_pcap_open_dead_with_precision),
    ("pcap_open_live", handle_pcap_open_live),
    ("pcap_open_offline", handle_pcap_open_offline),
    ("pcap_open_offline_with_tstamp_precision", handle_pcap_open_offline_with_precision),
    ("pcap_hopen_offline", handle_pcap_hopen_offline),
    ("pcap_hopen_offline_with_tstamp_precision", handle_pcap_hopen_offline_with_precision),
    // Device and source enumeration.
    ("pcap_createsrcstr", handle_pcap_createsrcstr),
    ("pcap_parsesrcstr", handle_pcap_parsesrcstr),
    ("pcap_datalink", handle_pcap_datalink),
    ("pcap_datalink_ext", handle_pcap_datalink_ext),
    ("pcap_datalink_name_to_val", handle_pcap_datalink_name_to_val),
    ("pcap_datalink_val_to_description", handle_pcap_datalink_val_to_description),
    ("pcap_datalink_val_to_description_or_dlt", handle_pcap_datalink_val_to_description_or_dlt),
    ("pcap_datalink_val_to_name", handle_pcap_datalink_val_to_name),
    ("pcap_findalldevs", handle_pcap_findalldevs),
    ("pcap_findalldevs_ex", handle_pcap_findalldevs_ex),
    ("pcap_freealldevs", handle_pcap_freealldevs),
    ("pcap_free_datalinks", handle_pcap_free_list),
    ("pcap_free_tstamp_types", handle_pcap_free_list),
    ("pcap_list_datalinks", handle_pcap_list_datalinks),
    ("pcap_list_tstamp_types", handle_pcap_list_tstamp_types),
    ("pcap_lookupdev", handle_pcap_lookupdev),
    ("pcap_lookupnet", handle_pcap_lookupnet),
    ("pcap_tstamp_type_name_to_val", handle_pcap_tstamp_type_name_to_val),
    ("pcap_tstamp_type_val_to_description", handle_pcap_tstamp_type_val_to_description),
    ("pcap_tstamp_type_val_to_name", handle_pcap_tstamp_type_val_to_name),
    // Capture loop.
    ("pcap_dispatch", handle_capture_loop),
    ("pcap_loop", handle_capture_loop),
    ("pcap_next", handle_pcap_next),
    ("pcap_next_ex", handle_pcap_next_ex),
    // Filters.
    ("pcap_compile", handle_pcap_compile),
    ("pcap_compile_nopcap", handle_pcap_compile_nopcap),
    ("pcap_freecode", handle_pcap_freecode),
    ("pcap_offline_filter", handle_pcap_offline_filter),
    ("pcap_setfilter", handle_pcap_setfilter),
    // Statistics and diagnostics.
    ("pcap_geterr", handle_pcap_geterr),
    ("pcap_perror", handle_void),
    ("pcap_stats", handle_pcap_stats),
    ("pcap_stats_ex", handle_pcap_stats_ex),
    ("pcap_statustostr", handle_pcap_statustostr),
    ("pcap_strerror", handle_pcap_strerror),
    // Savefiles.
    ("pcap_dump", handle_pcap_dump),
    ("pcap_dump_close", handle_pcap_dump_close),
    ("pcap_dump_file", handle_null),
    ("pcap_dump_flush", handle_pcap_dump_flush),
    ("pcap_dump_ftell", handle_pcap_dump_ftell),
    ("pcap_dump_ftell64", handle_pcap_dump_ftell64),
    ("pcap_dump_hopen", handle_pcap_dump_hopen),
    ("pcap_dump_open", handle_pcap_dump_open),
    ("pcap_dump_open_append", handle_pcap_dump_open_append),
    ("pcap_file", handle_null),
    // Transmission.
    ("pcap_inject", handle_pcap_sendpacket),
    ("pcap_sendpacket", handle_pcap_sendpacket),
    ("pcap_sendqueue_alloc", handle_pcap_sendqueue_alloc),
    ("pcap_sendqueue_destroy", handle_pcap_sendqueue_destroy),
    ("pcap_sendqueue_queue", handle_pcap_sendqueue_queue),
    ("pcap_sendqueue_transmit", handle_pcap_sendqueue_transmit),
    // WinPcap extensions with no adapter behind them.
    ("pcap_fileno", handle_no_adapter),
    ("pcap_get_airpcap_handle", handle_null),
    ("pcap_getevent", handle_null),
    ("pcap_live_dump", handle_no_adapter),
    ("pcap_live_dump_ended", handle_no_adapter),
    ("pcap_next_etherent", handle_null),
    ("pcap_oid_get_request", handle_no_adapter),
    ("pcap_oid_set_request", handle_no_adapter),
    ("pcap_remoteact_accept", handle_no_adapter),
    ("pcap_remoteact_accept_ex", handle_no_adapter),
    ("pcap_remoteact_cleanup", handle_void),
    ("pcap_remoteact_close", handle_no_adapter),
    ("pcap_remoteact_list", handle_no_adapter),
    // Ethernet-address helpers.
    ("pcap_ether_aton", handle_pcap_ether_aton),
    ("pcap_ether_hostton", handle_pcap_ether_hostton),
    // Version and initialisation.
    ("pcap_version", handle_pcap_lib_version),
    ("pcap_wsockinit", handle_void),
}

/// Dispatch a `WPCAP.dll` export by name.
pub fn dispatch_wpcap(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Shared answers ───────────────────────────────────────────────────────────

/// `void` / "nothing observable happened" — the answer for the exports whose
/// whole job is to accept a call on a handle with no host adapter.
fn handle_void(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `NULL` — there is no such object on a handle that captures nothing
/// (`pcap_file`, `pcap_getevent`, `eproto_db`, …).
fn handle_null(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `-1` — the export needs a live adapter, and WIE has none to give it.
fn handle_no_adapter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(int_result(PCAP_ERROR))
}

/// A libpcap `int` result as the 64-bit register value the guest reads: an `int`
/// return is sign-extended into `RAX` by the callee, so a `-1` arrives as
/// `0xffff_ffff_ffff_ffff`.
const fn int_result(value: i32) -> u64 {
    (value as i64) as u64
}

// ── Guest-memory helpers ─────────────────────────────────────────────────────

/// A zeroed guest-visible byte buffer of `len` bytes.
fn zeroed(len: u64) -> Vec<u8> {
    vec![0u8; usize::try_from(len).unwrap_or(0)]
}

/// Allocate `size` bytes from the session heap, `0` on failure.
fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .alloc_coherent(&mut *ctx.engine, size)
}

/// Free a block [`alloc_guest`] handed out. A zero or foreign pointer is a
/// no-op, exactly like `HeapFree` on a bad pointer.
fn free_guest(ctx: &mut HandlerContext<'_>, address: u64) {
    if address == 0 {
        return;
    }
    // The `bool` says whether the block was live; a double free is a guest bug
    // and there is nothing to answer with, so the release is the whole operation.
    let _released = ctx
        .heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .free(address);
}

/// Write `text` into a caller's `errbuf`, truncating to `PCAP_ERRBUF_SIZE`.
fn write_errbuf(ctx: &mut HandlerContext<'_>, errbuf: u64, text: &str) -> Result<()> {
    if errbuf == 0 {
        return Ok(());
    }
    let _ = write_ansi_c_string(&mut *ctx.engine, errbuf, PCAP_ERRBUF_SIZE, text)?;
    Ok(())
}

/// Write `text` into a caller's `PCAP_BUF_SIZE` source-string buffer.
fn write_source_buffer(ctx: &mut HandlerContext<'_>, buffer: u64, text: &str) -> Result<()> {
    if buffer == 0 {
        return Ok(());
    }
    let _ = write_ansi_c_string(&mut *ctx.engine, buffer, PCAP_BUF_SIZE, text)?;
    Ok(())
}

/// Read a guest `char *` argument as an ANSI string (NULL reads as empty).
fn read_string(ctx: &mut HandlerContext<'_>, pointer: u64) -> Result<String> {
    read_arg_string(&mut *ctx.engine, pointer, false)
}

/// The guest copy of `text`, allocated once and reused.
///
/// libpcap's diagnostics are `const char *` results a guest may hold across
/// calls, so each distinct string gets one guest block for the session rather
/// than a fresh allocation per call.
fn interned(ctx: &mut HandlerContext<'_>, text: &str) -> Result<u64> {
    if let Some(pointer) = ctx.state.wpcap().strings.get(text).copied() {
        return Ok(pointer);
    }
    let mut bytes = encode_cp1252(text);
    bytes.truncate(MAX_INTERNED_BYTES);
    bytes.push(0);
    let block = alloc_guest(ctx, u64::try_from(bytes.len()).unwrap_or(0));
    if block == 0 {
        return Ok(0);
    }
    write_bytes(&mut *ctx.engine, block, &bytes)?;
    ctx.state.wpcap().strings.insert(text.to_string(), block);
    Ok(block)
}

/// The guest copy of [`VERSION_TEXT`].
fn version_string(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    let cached = ctx.state.wpcap().version_ptr;
    if cached != 0 {
        return Ok(cached);
    }
    let pointer = interned(ctx, VERSION_TEXT)?;
    ctx.state.wpcap().version_ptr = pointer;
    Ok(pointer)
}

/// Whether `source` names a device this host can open.
///
/// The loopback pseudo-adapter is the only one: `pcap_findalldevs` advertises
/// it, `rpcap://` sources and the `any` pseudo-device fold onto it, and a name
/// that is not it (a real NIC the guest assumed exists) is refused rather than
/// silently papered over.
fn is_known_device(source: &str) -> bool {
    let folded = source.trim().to_ascii_lowercase();
    folded.is_empty() || folded == "any" || folded.contains("npf_loopback")
}

/// `snaplen` clamped to what a handle can honour: WinPcap's maximum when the
/// caller asks for none, at most that maximum otherwise.
fn clamp_snaplen(raw: u32) -> u32 {
    if raw == 0 {
        DEFAULT_SNAPLEN
    } else {
        raw.min(DEFAULT_SNAPLEN)
    }
}

// ── Version, initialisation, constants ───────────────────────────────────────

/// `int pcap_init(unsigned int opts, char *errbuf)`
fn handle_pcap_init(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let errbuf = ctx.engine.read_rdx()?;
    write_errbuf(ctx, errbuf, "")?;
    ctx.finish(0)
}

/// `const char *pcap_lib_version(void)` — also answers `pcap_version`.
fn handle_pcap_lib_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pointer = version_string(ctx)?;
    ctx.finish(pointer)
}

/// `int pcap_major_version(pcap_t *p)` — the savefile format major libpcap writes.
fn handle_pcap_major_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(2)
}

/// `int pcap_minor_version(pcap_t *p)` — the savefile format minor.
fn handle_pcap_minor_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(4)
}

/// `int pcap_is_swapped(pcap_t *p)` — savefiles this library writes are
/// native-endian, so the answer is always "no".
fn handle_pcap_is_swapped(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

// ── BPF ──────────────────────────────────────────────────────────────────────

/// Read `count` `struct bpf_insn` records out of guest memory.
///
/// A program the guest wrote itself is executed, so the read is bounded (a
/// caller cannot make the host walk an unbounded instruction array) and a short
/// read becomes as many instructions as it produced.
fn read_program(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    count: u32,
) -> Result<Vec<bpf::Insn>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let wanted = usize::try_from(count)
        .unwrap_or(usize::MAX)
        .min(MAX_PROGRAM_INSNS);
    let mut program = Vec::with_capacity(wanted);
    for index in 0..wanted {
        let entry = address.wrapping_add(u64::try_from(index).unwrap_or(0).saturating_mul(8));
        let mut raw = [0u8; 8];
        if read_bytes(engine, entry, &mut raw).is_err() {
            break;
        }
        program.push(bpf::Insn::from_bytes(&raw));
    }
    Ok(program)
}

/// The captured bytes a filter call points at: the packet operand, capped at the
/// caller's `buflen`, never past a plausible frame.
fn read_packet(engine: &mut dyn wie_cpu::CpuEngine, address: u64, length: u32) -> Result<Vec<u8>> {
    if address == 0 || length == 0 {
        return Ok(Vec::new());
    }
    let wanted = usize::try_from(length)
        .unwrap_or(usize::MAX)
        .min(MAX_FRAME_BYTES);
    let mut packet = zeroed(u64::try_from(wanted).unwrap_or(0));
    if read_bytes(engine, address, &mut packet).is_err() {
        packet.clear();
    }
    Ok(packet)
}

/// `u_int bpf_filter(const struct bpf_insn *pc, const u_char *p, u_int wirelen,
/// u_int buflen)`
///
/// Executes the guest's own program: `PCAP_ERROR`-style "no program" is `0`
/// (reject), and an accepted frame returns the length the program's `ret`
/// carries — the documented `u_int` result, not a hardcoded accept-all.
fn handle_bpf_filter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program_ptr = ctx.engine.read_rcx()?;
    let packet_ptr = ctx.engine.read_rdx()?;
    let wire_len = low_u32(ctx.engine.read_r8()?, "bpf_filter")?;
    let buf_len = low_u32(ctx.engine.read_r9()?, "bpf_filter")?;
    // A program is a flat array of instructions; without a length in the ABI the
    // interpreter stops at the first `ret`, so a generous cap is only a guard
    // against walking unmapped guest memory.
    let program = read_program(&mut *ctx.engine, program_ptr, MAX_PROGRAM_INSNS as u32)?;
    let packet = read_packet(&mut *ctx.engine, packet_ptr, buf_len)?;
    let accepted = bpf::evaluate(&program, &packet, wire_len);
    ctx.finish(u64::from(accepted))
}

/// `u_int pcap_offline_filter(const struct bpf_program *fp,
/// const struct pcap_pkthdr *h, const u_char *pkt)`
///
/// The handle-less form: the program comes out of the caller's `bpf_program`
/// (`bf_len` + `bf_insns`) and the packet length out of its `pcap_pkthdr`, so a
/// caller filtering frames it already captured gets the same answer a live
/// handle would give it.
fn handle_pcap_offline_filter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program_ptr = ctx.engine.read_rcx()?;
    let header_ptr = ctx.engine.read_rdx()?;
    let packet_ptr = ctx.engine.read_r8()?;
    if program_ptr == 0 || header_ptr == 0 {
        return ctx.finish(0);
    }
    let length = read_u32(&mut *ctx.engine, program_ptr)?;
    let insns = read_u64(
        &mut *ctx.engine,
        program_ptr.wrapping_add(BPF_PROGRAM_INSNS),
    )?;
    let captured = read_u32(&mut *ctx.engine, header_ptr.wrapping_add(PKT_HDR_CAPLEN))?;
    let wire_len = read_u32(&mut *ctx.engine, header_ptr.wrapping_add(12))?;
    let program = read_program(&mut *ctx.engine, insns, length)?;
    let packet = read_packet(&mut *ctx.engine, packet_ptr, captured)?;
    let accepted = bpf::evaluate(&program, &packet, wire_len);
    ctx.finish(u64::from(accepted))
}

/// `char *bpf_image(const struct bpf_insn *p, int n)` — the disassembly of one
/// instruction. There is no interpreter to disassemble with, so the guest gets
/// an empty (but non-NULL) line.
fn handle_bpf_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pointer = interned(ctx, "")?;
    ctx.finish(pointer)
}

/// `int bpf_validate(const struct bpf_insn *f, int len)` — `1` means "this
/// program is well formed", which an accept-all filter always is.
fn handle_bpf_validate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

// ── Handle lifecycle ─────────────────────────────────────────────────────────

/// `pcap_t *pcap_create(const char *source, char *errbuf)`
fn handle_pcap_create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source_ptr = ctx.engine.read_rcx()?;
    let errbuf = ctx.engine.read_rdx()?;
    let source = read_string(ctx, source_ptr)?;
    if source.trim().is_empty() {
        write_errbuf(ctx, errbuf, "No capture source was supplied")?;
        return ctx.finish(0);
    }
    let session = PcapDevice::new(&source, DEFAULT_SNAPLEN);
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// `int pcap_activate(pcap_t *p)`
///
/// The reservations are real: no host adapter can be promiscuous, no adapter
/// clock exists for the `PCAP_TSTAMP_ADAPTER*` types, and an unset timeout is
/// the configuration libpcap warns about.
fn handle_pcap_activate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    let status = if device.activated {
        int_result(PCAP_ERROR_ACTIVATED)
    } else if !is_known_device(&device.source) {
        device.last_err = format!("The capture device {} is not present", device.source);
        int_result(PCAP_ERROR_NO_SUCH_DEVICE)
    } else {
        device.activated = true;
        if device.promisc {
            int_result(PCAP_WARNING_PROMISC_NOTSUP)
        } else if device.tstamp_type >= TSTAMP_ADAPTER {
            int_result(PCAP_WARNING_TSTAMP_TYPE_NOTSUP)
        } else if device.timeout_ms == 0 {
            int_result(PCAP_WARNING)
        } else {
            0
        }
    };
    ctx.finish(status)
}

/// `void pcap_close(pcap_t *p)`
///
/// Retires the handle, the guest `struct pcap_stat`/`struct pcap_samp` blocks it
/// handed out, and every dumper opened for it (libpcap's dumpers do not outlive
/// their `pcap_t`).
fn handle_pcap_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let retired = ctx.state.wpcap().devices.remove(&handle);
    if let Some(device) = retired {
        free_guest(ctx, device.stats_ptr);
        free_guest(ctx, device.sampling_ptr);
        free_guest(ctx, device.packet_block);
    }
    let state = ctx.state.wpcap();
    state.dumpers.retain(|_, dumper| dumper.pcap != handle);
    ctx.finish(0)
}

/// `int pcap_can_set_rfmon(pcap_t *p)` — monitor mode needs an adapter, and
/// there is none.
fn handle_pcap_can_set_rfmon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

// ── Opening ──────────────────────────────────────────────────────────────────

/// `pcap_t *pcap_open_live(const char *device, int snaplen, int promisc, int to_ms, char *errbuf)`
fn handle_pcap_open_live(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_ptr = ctx.engine.read_rcx()?;
    let snaplen = clamp_snaplen(low_u32(ctx.engine.read_rdx()?, "pcap_open_live")?);
    let promisc = low_u32(ctx.engine.read_r8()?, "pcap_open_live")? != 0;
    let to_ms = low_u32(ctx.engine.read_r9()?, "pcap_open_live")?;
    let errbuf = arg(&mut *ctx.engine, 4)?;
    let device = read_string(ctx, device_ptr)?;
    if !is_known_device(&device) {
        write_errbuf(
            ctx,
            errbuf,
            &format!("Error opening adapter: the capture device {device} is not present"),
        )?;
        return ctx.finish(0);
    }
    let session = PcapDevice {
        activated: true,
        promisc,
        timeout_ms: to_ms,
        buffer_size: snaplen,
        ..PcapDevice::new(&device, snaplen)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// `pcap_t *pcap_open(const char *source, int snaplen, int flags, int read_timeout, struct pcap_rmtauth *auth, char *errbuf)`
fn handle_pcap_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source_ptr = ctx.engine.read_rcx()?;
    let snaplen = clamp_snaplen(low_u32(ctx.engine.read_rdx()?, "pcap_open")?);
    let flags = low_u32(ctx.engine.read_r8()?, "pcap_open")?;
    let read_timeout = low_u32(ctx.engine.read_r9()?, "pcap_open")?;
    let errbuf = arg(&mut *ctx.engine, 5)?;
    let source = read_string(ctx, source_ptr)?;
    if !is_known_device(&source) {
        write_errbuf(
            ctx,
            errbuf,
            &format!("Error opening adapter: the capture source {source} is not present"),
        )?;
        return ctx.finish(0);
    }
    let session = PcapDevice {
        activated: true,
        promisc: flags & PCAP_OPENFLAG_PROMISCUOUS != 0,
        timeout_ms: read_timeout,
        buffer_size: snaplen,
        ..PcapDevice::new(&source, snaplen)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// `pcap_t *pcap_open_dead(int linktype, int snaplen)`
fn handle_pcap_open_dead(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let linktype = low_u32(ctx.engine.read_rcx()?, "pcap_open_dead")?;
    let snaplen = clamp_snaplen(low_u32(ctx.engine.read_rdx()?, "pcap_open_dead")?);
    let session = PcapDevice {
        activated: true,
        offline: true,
        datalink: linktype,
        buffer_size: snaplen,
        ..PcapDevice::new("", snaplen)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// `pcap_t *pcap_open_dead_with_tstamp_precision(int linktype, int snaplen, u_int precision)`
fn handle_pcap_open_dead_with_precision(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let linktype = low_u32(
        ctx.engine.read_rcx()?,
        "pcap_open_dead_with_tstamp_precision",
    )?;
    let snaplen = clamp_snaplen(low_u32(
        ctx.engine.read_rdx()?,
        "pcap_open_dead_with_tstamp_precision",
    )?);
    let precision = low_u32(
        ctx.engine.read_r8()?,
        "pcap_open_dead_with_tstamp_precision",
    )?;
    let session = PcapDevice {
        activated: true,
        offline: true,
        datalink: linktype,
        tstamp_precision: precision,
        buffer_size: snaplen,
        ..PcapDevice::new("", snaplen)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// Open a savefile handle for `name`, or `0` with `errbuf` filled.
///
/// Two sources, in that order: a savefile this session's `pcap_dump_open` wrote
/// (its frames are parsed back into the handle's queue, so capture → save →
/// replay works), then a guest-visible file on disk. A host file is opened as an
/// empty savefile because WIE has no frame source to replay from it; a *missing*
/// file is still the error `pcap_open_offline` documents.
fn open_savefile(
    ctx: &mut HandlerContext<'_>,
    name_ptr: u64,
    errbuf: u64,
    precision: u32,
) -> Result<WinApiHandlerResult> {
    let name = read_string(ctx, name_ptr)?;
    if name.trim().is_empty() {
        write_errbuf(ctx, errbuf, "A file name must be supplied")?;
        return ctx.finish(0);
    }
    let session_bytes = ctx.state.wpcap().savefiles.get(&name).cloned();
    if let Some(bytes) = session_bytes {
        let Some((datalink, frames)) = parse_savefile(&bytes) else {
            write_errbuf(ctx, errbuf, &format!("{name}: not a libpcap savefile"))?;
            return ctx.finish(0);
        };
        let mut session = PcapDevice {
            activated: true,
            offline: true,
            datalink,
            tstamp_precision: precision,
            buffer_size: DEFAULT_SNAPLEN,
            ..PcapDevice::new(&name, DEFAULT_SNAPLEN)
        };
        session.queue.extend(frames);
        let handle = ctx.state.wpcap().open_device(session);
        return ctx.finish(handle);
    }
    let present = crate::vfs::guest_path_to_host(ctx.state.volumes(), &name)
        .is_some_and(|mapped| mapped.host.is_file());
    if !present {
        write_errbuf(ctx, errbuf, &format!("{name}: No such file or directory"))?;
        return ctx.finish(0);
    }
    let session = PcapDevice {
        activated: true,
        offline: true,
        tstamp_precision: precision,
        buffer_size: DEFAULT_SNAPLEN,
        ..PcapDevice::new(&name, DEFAULT_SNAPLEN)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// The wall clock as the `pcap_pkthdr` timeval pair (`tv_sec`, `tv_usec` since
/// the Unix epoch), derived from the same host clock the kernel32 handlers read.
fn capture_timestamp() -> (u32, u32) {
    const FILETIME_EPOCH_DELTA_SECONDS: u64 = 11_644_473_600;
    let filetime = crate::kernel32::clock::system_time_filetime();
    let hundred_nanos =
        filetime.saturating_sub(FILETIME_EPOCH_DELTA_SECONDS.saturating_mul(10_000_000));
    let seconds = hundred_nanos / 10_000_000;
    let micros = (hundred_nanos % 10_000_000) / 10;
    (
        u32::try_from(seconds).unwrap_or(0),
        u32::try_from(micros).unwrap_or(0),
    )
}

/// `pcap_t *pcap_open_offline(const char *fname, char *errbuf)`
fn handle_pcap_open_offline(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let errbuf = ctx.engine.read_rdx()?;
    open_savefile(ctx, name_ptr, errbuf, TSTAMP_PRECISION_MICRO)
}

/// `pcap_t *pcap_open_offline_with_tstamp_precision(const char *fname, u_int precision, char *errbuf)`
fn handle_pcap_open_offline_with_precision(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let precision = low_u32(
        ctx.engine.read_rdx()?,
        "pcap_open_offline_with_tstamp_precision",
    )?;
    let errbuf = ctx.engine.read_r8()?;
    open_savefile(ctx, name_ptr, errbuf, precision)
}

/// `pcap_t *pcap_hopen_offline(intptr_t osfd, char *errbuf)`
///
/// The descriptor names a host file WIE never reads, so the handle behaves like
/// the savefile it stands for: end-of-file on the first read.
fn handle_pcap_hopen_offline(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    let errbuf = ctx.engine.read_rdx()?;
    if descriptor == 0 {
        write_errbuf(ctx, errbuf, "A file descriptor must be supplied")?;
        return ctx.finish(0);
    }
    let session = PcapDevice {
        activated: true,
        offline: true,
        buffer_size: DEFAULT_SNAPLEN,
        ..PcapDevice::new("", DEFAULT_SNAPLEN)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

/// `pcap_t *pcap_hopen_offline_with_tstamp_precision(intptr_t osfd, u_int precision, char *errbuf)`
fn handle_pcap_hopen_offline_with_precision(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    let precision = low_u32(
        ctx.engine.read_rdx()?,
        "pcap_hopen_offline_with_tstamp_precision",
    )?;
    let errbuf = ctx.engine.read_r8()?;
    if descriptor == 0 {
        write_errbuf(ctx, errbuf, "A file descriptor must be supplied")?;
        return ctx.finish(0);
    }
    let session = PcapDevice {
        activated: true,
        offline: true,
        tstamp_precision: precision,
        buffer_size: DEFAULT_SNAPLEN,
        ..PcapDevice::new("", DEFAULT_SNAPLEN)
    };
    let handle = ctx.state.wpcap().open_device(session);
    ctx.finish(handle)
}

// ── Configuration setters ───────────────────────────────────────────────────
//
// libpcap accepts these only before `pcap_activate`, and answers
// `PCAP_ERROR_ACTIVATED` afterwards. The handles the opening calls return are
// already activated, so these setters are reached on the `pcap_create` path —
// exactly the one a real capture application uses.

/// `int pcap_set_snaplen(pcap_t *p, int snaplen)`
fn handle_pcap_set_snaplen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let snaplen = clamp_snaplen(low_u32(ctx.engine.read_rdx()?, "pcap_set_snaplen")?);
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else {
            device.snaplen = snaplen;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_promisc(pcap_t *p, int promisc)`
///
/// The flag is always accepted: no adapter here can filter, so the reservation
/// is reported once, by `pcap_activate` (`PCAP_WARNING_PROMISC_NOTSUP`).
fn handle_pcap_set_promisc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let promisc = low_u32(ctx.engine.read_rdx()?, "pcap_set_promisc")? != 0;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else {
            device.promisc = promisc;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_timeout(pcap_t *p, int to_ms)`
fn handle_pcap_set_timeout(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let timeout_ms = low_u32(ctx.engine.read_rdx()?, "pcap_set_timeout")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else {
            device.timeout_ms = timeout_ms;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_buffer_size(pcap_t *p, int size)`
fn handle_pcap_set_buffer_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let size = low_u32(ctx.engine.read_rdx()?, "pcap_set_buffer_size")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else {
            device.buffer_size = size;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_immediate_mode(pcap_t *p, int immediate)`
///
/// Remembered, not observable: an activated WIE handle never buffers, because
/// there is no frame source to buffer.
fn handle_pcap_set_immediate_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let immediate = low_u32(ctx.engine.read_rdx()?, "pcap_set_immediate_mode")? != 0;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else {
            device.immediate_mode = immediate;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_rfmon(pcap_t *p, int rfmon)`
///
/// `pcap_can_set_rfmon` reports 0, so asking for monitor mode is refused rather
/// than silently accepted: an application that then waited for 802.11 frames
/// would wait forever for traffic this handle cannot see.
fn handle_pcap_set_rfmon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let rfmon = low_u32(ctx.engine.read_rdx()?, "pcap_set_rfmon")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else if rfmon != 0 {
            device.last_err = "Monitor mode is not supported on this device".to_string();
            int_result(PCAP_ERROR_RFMON_NOTSUP)
        } else {
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_datalink(pcap_t *p, int dlt)`
///
/// Unlike the pre-activation setters this one needs an activated handle: the
/// link type is only selectable from the list `pcap_list_datalinks` reports.
fn handle_pcap_set_datalink(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let dlt = low_u32(ctx.engine.read_rdx()?, "pcap_set_datalink")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if !device.activated {
            int_result(PCAP_ERROR_NOT_ACTIVATED)
        } else if device.offline || dlt == DLT_EN10MB {
            device.datalink = dlt;
            0
        } else {
            device.last_err = format!("The capture device does not support data link type {dlt}");
            int_result(PCAP_ERROR)
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_tstamp_precision(pcap_t *p, int tstamp_precision)`
fn handle_pcap_set_tstamp_precision(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let precision = low_u32(ctx.engine.read_rdx()?, "pcap_set_tstamp_precision")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else if precision != TSTAMP_PRECISION_MICRO {
            device.last_err = "Only microsecond time stamp precision is available".to_string();
            int_result(PCAP_ERROR_TSTAMP_PRECISION_NOTSUP)
        } else {
            device.tstamp_precision = precision;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_tstamp_type(pcap_t *p, int tstamp_type)`
fn handle_pcap_set_tstamp_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let tstamp_type = low_u32(ctx.engine.read_rdx()?, "pcap_set_tstamp_type")?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        if device.activated {
            int_result(PCAP_ERROR_ACTIVATED)
        } else if tstamp_type > TSTAMP_ADAPTER_UNSYNCED {
            device.last_err = format!("Unknown time stamp type {tstamp_type} was requested");
            int_result(PCAP_ERROR_CANTSET_TSTAMP_TYPE)
        } else {
            device.tstamp_type = tstamp_type;
            0
        }
    };
    ctx.finish(status)
}

/// `int pcap_set_immediate_mode`'s post-activation sibling shape for the
/// WinPcap buffer knobs: `pcap_setbuff`, `pcap_setuserbuffer`, and
/// `pcap_setmintocopy` all size the one ring this handle has, so all three
/// record the value `pcap_bufsize` reports.
fn set_buffer(ctx: &mut HandlerContext<'_>, api_name: &str) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let size = low_u32(ctx.engine.read_rdx()?, api_name)?;
    let status = {
        let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) else {
            return ctx.finish(int_result(PCAP_ERROR));
        };
        device.buffer_size = size;
        0
    };
    ctx.finish(status)
}

/// `int pcap_setbuff(pcap_t *p, int dim)` — WinPcap's driver-buffer size.
fn handle_pcap_setbuff(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_buffer(ctx, "pcap_setbuff")
}

/// `int pcap_setuserbuffer(pcap_t *p, int size)` — WinPcap's user-buffer size.
fn handle_pcap_setuserbuffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_buffer(ctx, "pcap_setuserbuffer")
}

/// `int pcap_setmintocopy(pcap_t *p, int size)` — WinPcap's copy threshold.
fn handle_pcap_setmintocopy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_buffer(ctx, "pcap_setmintocopy")
}

/// `int pcap_setmode(pcap_t *p, int mode)`
fn handle_pcap_setmode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let mode = low_u32(ctx.engine.read_rdx()?, "pcap_setmode")?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    if mode != MODE_CAPT && mode != MODE_STAT {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    ctx.finish(0)
}

/// `int pcap_setdirection(pcap_t *p, pcap_direction_t d)`
fn handle_pcap_setdirection(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let direction = low_u32(ctx.engine.read_rdx()?, "pcap_setdirection")?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known || !matches!(direction, PCAP_D_INOUT | PCAP_D_IN | PCAP_D_OUT) {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    ctx.finish(0)
}

/// `const struct pcap_samp *pcap_setsampling(pcap_t *p)`
///
/// Returns the one sampling configuration a handle has: sampling off. The
/// `struct pcap_samp` lives in guest memory (16 bytes: `Method`, then `Value`)
/// and is reused across calls, since libpcap returns a pointer into `pcap_t`.
fn handle_pcap_setsampling(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let existing = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.sampling_ptr);
    let Some(existing_ptr) = existing else {
        return ctx.finish(0);
    };
    let mut pointer = existing_ptr;
    if pointer == 0 {
        pointer = alloc_guest(ctx, PCAP_SAMP_SIZE);
        if pointer == 0 {
            return ctx.finish(0);
        }
        if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
            device.sampling_ptr = pointer;
        }
    }
    write_u32(&mut *ctx.engine, pointer, PCAP_SAMP_NOSAMP)?;
    write_u32(&mut *ctx.engine, pointer.wrapping_add(4), 0)?;
    ctx.finish(pointer)
}

/// `int pcap_setnonblock(pcap_t *p, int nonblock, char *errbuf)`
fn handle_pcap_setnonblock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let nonblock = low_u32(ctx.engine.read_rdx()?, "pcap_setnonblock")? != 0;
    let errbuf = ctx.engine.read_r8()?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known {
        write_errbuf(ctx, errbuf, NO_SUCH_HANDLE)?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
        device.nonblock = nonblock;
    }
    ctx.finish(0)
}

// ── Handle getters ──────────────────────────────────────────────────────────

/// The `u32` a getter reads out of a handle, or `None` when the guest passed a
/// handle it never opened.
fn device_field(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    field: fn(&PcapDevice) -> u32,
) -> Option<u32> {
    ctx.state.wpcap().devices.get(&handle).map(field)
}

/// Shared body of the `int pcap_get_*(pcap_t *p)` getters: the handle's value,
/// or `PCAP_ERROR` for a handle that is not live.
fn get_device_value(
    ctx: &mut HandlerContext<'_>,
    field: fn(&PcapDevice) -> u32,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let value = device_field(ctx, handle, field);
    match value {
        Some(value) => ctx.finish(u64::from(value)),
        None => ctx.finish(int_result(PCAP_ERROR)),
    }
}

/// `int pcap_snapshot(pcap_t *p)` — characters per packet the handle promises.
fn handle_pcap_snapshot(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_device_value(ctx, |device| device.snaplen)
}

/// `int pcap_bufsize(pcap_t *p)` — WinPcap's buffer size getter.
fn handle_pcap_bufsize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_device_value(ctx, |device| device.buffer_size)
}

/// `int pcap_datalink(pcap_t *p)` — the `DLT_*` value the handle delivers.
fn handle_pcap_datalink(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_device_value(ctx, |device| device.datalink)
}

/// `int pcap_get_tstamp_precision(pcap_t *p)`
fn handle_pcap_get_tstamp_precision(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_device_value(ctx, |device| device.tstamp_precision)
}

/// `int pcap_datalink_ext(pcap_t *p)` — no link type here carries extensions.
fn handle_pcap_datalink_ext(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `int pcap_getnonblock(pcap_t *p, char *errbuf)`
fn handle_pcap_getnonblock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let errbuf = ctx.engine.read_rdx()?;
    let nonblock = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.nonblock);
    let Some(nonblock) = nonblock else {
        write_errbuf(ctx, errbuf, NO_SUCH_HANDLE)?;
        return ctx.finish(int_result(PCAP_ERROR));
    };
    ctx.finish(u64::from(nonblock))
}

/// `char *pcap_geterr(pcap_t *p)`
///
/// The text lives in an interned guest block, so the pointer a caller caches
/// stays valid for as long as the session reports the same message — the
/// stability `pcap_t`'s own `errbuf` gives it on Windows.
fn handle_pcap_geterr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let text = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.last_err.clone());
    let pointer = match text {
        Some(text) if !text.is_empty() => interned(ctx, &text)?,
        Some(_) => interned(ctx, "")?,
        None => interned(ctx, NO_SUCH_HANDLE)?,
    };
    ctx.finish(pointer)
}

// ── Link-type and timestamp-type translation ────────────────────────────────

/// `int pcap_datalink_name_to_val(const char *name)`
fn handle_pcap_datalink_name_to_val(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let name = read_string(ctx, name_ptr)?.trim().to_ascii_uppercase();
    let value = DATALINK_NAMES
        .iter()
        .find(|(_, label, _)| *label == name)
        .map(|(value, _, _)| *value);
    match value {
        Some(value) => ctx.finish(u64::from(value)),
        None => ctx.finish(int_result(PCAP_ERROR)),
    }
}

/// `const char *pcap_datalink_val_to_name(int dlt)`
fn handle_pcap_datalink_val_to_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dlt = low_u32(ctx.engine.read_rcx()?, "pcap_datalink_val_to_name")?;
    let name = DATALINK_NAMES
        .iter()
        .find(|(value, _, _)| *value == dlt)
        .map(|(_, label, _)| *label);
    let pointer = match name {
        Some(label) => interned(ctx, label)?,
        None => 0,
    };
    ctx.finish(pointer)
}

/// `const char *pcap_datalink_val_to_description(int dlt)`
fn handle_pcap_datalink_val_to_description(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let dlt = low_u32(ctx.engine.read_rcx()?, "pcap_datalink_val_to_description")?;
    let description = DATALINK_NAMES
        .iter()
        .find(|(value, _, _)| *value == dlt)
        .map(|(_, _, description)| *description);
    let pointer = match description {
        Some(text) => interned(ctx, text)?,
        None => 0,
    };
    ctx.finish(pointer)
}

/// `const char *pcap_datalink_val_to_description_or_dlt(int dlt)`
///
/// libpcap never returns NULL here: an unknown link type is described by its own
/// number, which is what a caller printing a device list wants to see.
fn handle_pcap_datalink_val_to_description_or_dlt(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let dlt = low_u32(
        ctx.engine.read_rcx()?,
        "pcap_datalink_val_to_description_or_dlt",
    )?;
    let description = DATALINK_NAMES
        .iter()
        .find(|(value, _, _)| *value == dlt)
        .map(|(_, _, description)| *description);
    let pointer = match description {
        Some(text) => interned(ctx, text)?,
        None => {
            let fallback = format!("DLT {dlt}");
            interned(ctx, &fallback)?
        }
    };
    ctx.finish(pointer)
}

/// `int pcap_tstamp_type_name_to_val(const char *name)`
fn handle_pcap_tstamp_type_name_to_val(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let name = read_string(ctx, name_ptr)?.trim().to_ascii_lowercase();
    let value = TSTAMP_TYPE_NAMES
        .iter()
        .find(|(_, label, _)| *label == name)
        .map(|(value, _, _)| *value);
    match value {
        Some(value) => ctx.finish(u64::from(value)),
        None => ctx.finish(int_result(PCAP_ERROR)),
    }
}

/// `const char *pcap_tstamp_type_val_to_name(int tstamp_type)`
fn handle_pcap_tstamp_type_val_to_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let tstamp_type = low_u32(ctx.engine.read_rcx()?, "pcap_tstamp_type_val_to_name")?;
    let name = TSTAMP_TYPE_NAMES
        .iter()
        .find(|(value, _, _)| *value == tstamp_type)
        .map(|(_, label, _)| *label);
    let pointer = match name {
        Some(label) => interned(ctx, label)?,
        None => 0,
    };
    ctx.finish(pointer)
}

/// `const char *pcap_tstamp_type_val_to_description(int tstamp_type)`
fn handle_pcap_tstamp_type_val_to_description(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let tstamp_type = low_u32(
        ctx.engine.read_rcx()?,
        "pcap_tstamp_type_val_to_description",
    )?;
    let description = TSTAMP_TYPE_NAMES
        .iter()
        .find(|(value, _, _)| *value == tstamp_type)
        .map(|(_, _, description)| *description);
    let pointer = match description {
        Some(text) => interned(ctx, text)?,
        None => 0,
    };
    ctx.finish(pointer)
}

// ── Device enumeration ──────────────────────────────────────────────────────

/// Copy `text` into a fresh guest C-string block, or `0` on allocation failure.
fn alloc_c_string(ctx: &mut HandlerContext<'_>, text: &str) -> Result<u64> {
    let mut bytes = encode_cp1252(text);
    bytes.truncate(MAX_INTERNED_BYTES);
    bytes.push(0);
    let block = alloc_guest(ctx, u64::try_from(bytes.len()).unwrap_or(0));
    if block == 0 {
        return Ok(0);
    }
    write_bytes(&mut *ctx.engine, block, &bytes)?;
    Ok(block)
}

/// Write one `struct sockaddr_in` holding `address` into a fresh guest block, or
/// `0` on allocation failure.
fn alloc_sockaddr_in(ctx: &mut HandlerContext<'_>, address: [u8; 4]) -> Result<u64> {
    let block = alloc_guest(ctx, SOCKADDR_IN_SIZE as u64);
    if block == 0 {
        return Ok(0);
    }
    let mut raw = zeroed(SOCKADDR_IN_SIZE as u64);
    raw[0..2].copy_from_slice(&AF_INET.to_le_bytes());
    raw[4..8].copy_from_slice(&address);
    write_bytes(&mut *ctx.engine, block, &raw)?;
    Ok(block)
}

/// Build the one-entry `pcap_if_t` list every enumeration export hands out:
/// the loopback pseudo-adapter with its `127.0.0.1/8` address pair.
///
/// The loop is one node long on purpose — `pcap_if_t` is a linked list, and a
/// caller walks it until NULL, so the empty case is `0`, not a one-node list with
/// nothing in it.
fn build_device_list(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    let name = alloc_c_string(ctx, LOOPBACK_DEVICE)?;
    let description = alloc_c_string(ctx, LOOPBACK_DESCRIPTION)?;
    let address = alloc_sockaddr_in(ctx, LOOPBACK_ADDRESS)?;
    let netmask = alloc_sockaddr_in(ctx, netmask_bytes())?;
    if name == 0 || description == 0 || address == 0 || netmask == 0 {
        return Ok(0);
    }

    let address_block = alloc_guest(ctx, PCAP_ADDR_SIZE as u64);
    let node = alloc_guest(ctx, PCAP_IF_SIZE as u64);
    if address_block == 0 || node == 0 {
        return Ok(0);
    }

    // `struct pcap_addr`: next, addr, netmask, broadaddr, dstaddr.
    write_u64(&mut *ctx.engine, address_block, 0)?;
    write_u64(&mut *ctx.engine, address_block.wrapping_add(8), address)?;
    write_u64(&mut *ctx.engine, address_block.wrapping_add(16), netmask)?;
    write_u64(&mut *ctx.engine, address_block.wrapping_add(24), 0)?;
    write_u64(&mut *ctx.engine, address_block.wrapping_add(32), 0)?;

    let mut raw = zeroed(PCAP_IF_SIZE as u64);
    raw[IF_NAME..IF_NAME + 8].copy_from_slice(&name.to_le_bytes());
    raw[IF_DESCRIPTION..IF_DESCRIPTION + 8].copy_from_slice(&description.to_le_bytes());
    raw[IF_ADDRESSES..IF_ADDRESSES + 8].copy_from_slice(&address_block.to_le_bytes());
    raw[IF_FLAGS..IF_FLAGS + 4].copy_from_slice(&DEVICE_FLAGS.to_le_bytes());
    write_bytes(&mut *ctx.engine, node, &raw)?;

    ctx.state.wpcap().device_lists.insert(node);
    Ok(node)
}

/// The four bytes of the loopback netmask, for `alloc_sockaddr_in`.
const fn netmask_bytes() -> [u8; 4] {
    LOOPBACK_MASK.to_le_bytes()
}

/// `int pcap_findalldevs(pcap_if_t **alldevsp, char *errbuf)`
fn handle_pcap_findalldevs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let list_out = ctx.engine.read_rcx()?;
    let errbuf = ctx.engine.read_rdx()?;
    if list_out == 0 {
        write_errbuf(ctx, errbuf, "A device-list pointer must be supplied")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_errbuf(ctx, errbuf, "")?;
    let list = build_device_list(ctx)?;
    if list == 0 {
        write_errbuf(ctx, errbuf, "Not enough memory for the device list")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_u64(&mut *ctx.engine, list_out, list)?;
    ctx.finish(0)
}

/// `int pcap_findalldevs_ex(const char *source, struct pcap_rmtauth *auth, pcap_if_t **alldevs, char *errbuf)`
///
/// A remote source is not contacted: the list is the local one, which is what a
/// `rpcap://` query against this host resolves to.
fn handle_pcap_findalldevs_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let list_out = ctx.engine.read_r8()?;
    let errbuf = ctx.engine.read_r9()?;
    if list_out == 0 {
        write_errbuf(ctx, errbuf, "A device-list pointer must be supplied")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_errbuf(ctx, errbuf, "")?;
    let list = build_device_list(ctx)?;
    if list == 0 {
        write_errbuf(ctx, errbuf, "Not enough memory for the device list")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_u64(&mut *ctx.engine, list_out, list)?;
    ctx.finish(0)
}

/// `void pcap_freealldevs(pcap_if_t *alldevs)` — release the whole list, node by
/// node: the address chain (four sockaddrs each), the two strings, then the node.
fn handle_pcap_freealldevs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mut node = ctx.engine.read_rcx()?;
    let mut walked = 0u32;
    while node != 0 && walked < MAX_LIST_NODES {
        walked = walked.saturating_add(1);
        let next = read_u64(&mut *ctx.engine, node.wrapping_add(IF_NEXT as u64))?;
        let name = read_u64(&mut *ctx.engine, node.wrapping_add(IF_NAME as u64))?;
        let description = read_u64(&mut *ctx.engine, node.wrapping_add(IF_DESCRIPTION as u64))?;
        let mut address = read_u64(&mut *ctx.engine, node.wrapping_add(IF_ADDRESSES as u64))?;
        let mut addresses_walked = 0u32;
        while address != 0 && addresses_walked < MAX_LIST_NODES {
            addresses_walked = addresses_walked.saturating_add(1);
            let address_next = read_u64(&mut *ctx.engine, address)?;
            for offset in [8u64, 16, 24, 32] {
                let sockaddr = read_u64(&mut *ctx.engine, address.wrapping_add(offset))?;
                free_guest(ctx, sockaddr);
            }
            free_guest(ctx, address);
            address = address_next;
        }
        free_guest(ctx, name);
        free_guest(ctx, description);
        free_guest(ctx, node);
        ctx.state.wpcap().device_lists.remove(&node);
        node = next;
    }
    ctx.finish(0)
}

/// `char *pcap_lookupdev(char *errbuf)`
fn handle_pcap_lookupdev(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let errbuf = ctx.engine.read_rcx()?;
    let pointer = interned(ctx, LOOPBACK_DEVICE)?;
    if pointer == 0 {
        write_errbuf(ctx, errbuf, "Not enough memory for the device name")?;
        return ctx.finish(0);
    }
    ctx.finish(pointer)
}

/// `int pcap_lookupnet(const char *device, bpf_u_int32 *netp, bpf_u_int32 *maskp, char *errbuf)`
///
/// The advertised adapter is `127.0.0.1/8`, so the network is `127.0.0.0` and the
/// mask `255.0.0.0` — the pair a loopback interface reports anywhere.
fn handle_pcap_lookupnet(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_ptr = ctx.engine.read_rcx()?;
    let net_out = ctx.engine.read_rdx()?;
    let mask_out = ctx.engine.read_r8()?;
    let errbuf = ctx.engine.read_r9()?;
    let device = read_string(ctx, device_ptr)?;
    if !is_known_device(&device) {
        write_errbuf(
            ctx,
            errbuf,
            &format!("The capture device {device} is not present"),
        )?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    if net_out != 0 {
        write_u32(&mut *ctx.engine, net_out, LOOPBACK_NETWORK)?;
    }
    if mask_out != 0 {
        write_u32(&mut *ctx.engine, mask_out, LOOPBACK_MASK)?;
    }
    ctx.finish(0)
}

/// `int pcap_list_datalinks(pcap_t *p, int **dlt_buf)`
///
/// One entry — Ethernet — in a guest block the caller releases with
/// `pcap_free_datalinks`.
fn handle_pcap_list_datalinks(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_rdx()?;
    let datalink = device_field(ctx, handle, |device| device.datalink);
    let Some(datalink) = datalink else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    if list_out == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let block = alloc_guest(ctx, 4);
    if block == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_u32(&mut *ctx.engine, block, datalink)?;
    write_u64(&mut *ctx.engine, list_out, block)?;
    ctx.finish(1)
}

/// `int pcap_list_tstamp_types(pcap_t *p, int **tstamp_types)`
fn handle_pcap_list_tstamp_types(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_rdx()?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known || list_out == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let block = alloc_guest(ctx, 4);
    if block == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_u32(&mut *ctx.engine, block, TSTAMP_HOST)?;
    write_u64(&mut *ctx.engine, list_out, block)?;
    ctx.finish(1)
}

/// `void pcap_free_datalinks(int *dlt_buf)` and
/// `void pcap_free_tstamp_types(int *tstamp_types)` — the two lists above are
/// single guest blocks, so both frees are the same call.
fn handle_pcap_free_list(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let block = ctx.engine.read_rcx()?;
    free_guest(ctx, block);
    ctx.finish(0)
}

// ── Source strings ──────────────────────────────────────────────────────────

/// Split an `rpcap://host:port/name` (or `file://name`) source string into its
/// type and the three parts WinPcap's `pcap_parsesrcstr` reports, so the create
/// and parse halves of the pair agree on the grammar.
fn split_source(source: &str) -> (u32, String, String, String) {
    let trimmed = source.trim();
    if let Some(name) = trimmed.strip_prefix("file://") {
        return (
            PCAP_SRC_FILE_STRING,
            String::new(),
            String::new(),
            name.to_string(),
        );
    }
    let rest = match trimmed.strip_prefix("rpcap://") {
        Some(rest) => rest,
        None => trimmed,
    };
    let (authority, name) = match rest.split_once('/') {
        Some((authority, name)) => (authority, name),
        None => (rest, ""),
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, port),
        None => (authority, ""),
    };
    (
        PCAP_SRC_IF_STRING,
        host.to_string(),
        port.to_string(),
        name.to_string(),
    )
}

/// `int pcap_createsrcstr(char *source, int type, const char *host, const char *port, const char *name, char *errbuf)`
///
/// The buffer is `PCAP_BUF_SIZE` bytes, which is what every caller of this
/// allocates, so the write is capped there.
fn handle_pcap_createsrcstr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let source_type = low_u32(ctx.engine.read_rdx()?, "pcap_createsrcstr")?;
    let host_ptr = ctx.engine.read_r8()?;
    let port_ptr = ctx.engine.read_r9()?;
    let name_ptr = arg(&mut *ctx.engine, 4)?;
    let errbuf = arg(&mut *ctx.engine, 5)?;
    if buffer == 0 {
        write_errbuf(ctx, errbuf, "A source buffer must be supplied")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let host = read_string(ctx, host_ptr)?;
    let port = read_string(ctx, port_ptr)?;
    let name = read_string(ctx, name_ptr)?;
    let text = match source_type {
        PCAP_SRC_FILE_STRING => format!("file://{name}"),
        PCAP_SRC_IF_STRING => {
            if port.trim().is_empty() {
                format!("rpcap://{host}/{name}")
            } else {
                format!("rpcap://{host}:{port}/{name}")
            }
        }
        _ => {
            write_errbuf(ctx, errbuf, "Unknown source type")?;
            return ctx.finish(int_result(PCAP_ERROR));
        }
    };
    write_source_buffer(ctx, buffer, &text)?;
    ctx.finish(0)
}

/// `int pcap_parsesrcstr(const char *source, int *type, char *host, char *port, char *name, char *errbuf)`
fn handle_pcap_parsesrcstr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source_ptr = ctx.engine.read_rcx()?;
    let type_out = ctx.engine.read_rdx()?;
    let host_out = ctx.engine.read_r8()?;
    let port_out = ctx.engine.read_r9()?;
    let name_out = arg(&mut *ctx.engine, 4)?;
    let errbuf = arg(&mut *ctx.engine, 5)?;
    let source = read_string(ctx, source_ptr)?;
    if source.trim().is_empty() {
        write_errbuf(ctx, errbuf, "A source string must be supplied")?;
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let (source_type, host, port, name) = split_source(&source);
    if type_out != 0 {
        write_u32(&mut *ctx.engine, type_out, source_type)?;
    }
    write_source_buffer(ctx, host_out, &host)?;
    write_source_buffer(ctx, port_out, &port)?;
    write_source_buffer(ctx, name_out, &name)?;
    ctx.finish(0)
}

// ── Capture loop ────────────────────────────────────────────────────────────

/// `int pcap_dispatch(pcap_t *p, int cnt, pcap_handler callback, u_char *user)`
/// and `int pcap_loop(pcap_t *p, int cnt, pcap_handler callback, u_char *user)`
///
/// The frames are real (the loopback wire fills the queue), but the guest
/// callback is deliberately not bridged: `pcap_handler` is
/// `(u_char *user, const struct pcap_pkthdr *hdr, const u_char *bytes)`, whose
/// third argument is a 64-bit guest pointer, and the runtime's enumeration frame
/// writer carries only a 32-bit third argument. Rather than pass a truncated
/// pointer to guest code, the loop reports 0 delivered frames and leaves the
/// queue intact: `pcap_next_ex` is the read path that works end to end, and a
/// caller mixing the two loses nothing.
fn handle_capture_loop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    ctx.finish(0)
}

/// Take the next frame a handle's queue holds that its filter accepts, or `None`
/// when the queue is empty or everything in it was filtered out.
fn take_frame(ctx: &mut HandlerContext<'_>, handle: u64) -> Option<Frame> {
    let device = ctx.state.wpcap().devices.get_mut(&handle)?;
    while let Some(frame) = device.queue.pop_front() {
        if device.accepts(&frame) {
            device.stats.received = device.stats.received.saturating_add(1);
            return Some(frame);
        }
    }
    None
}

/// Publish `frame` into the handle's reusable guest block and return
/// `(pcap_pkthdr_address, frame_address)`, or `(0, 0)` when the guest heap is
/// exhausted.
///
/// The header and the captured bytes live in one allocation, because the two
/// out-pointers a read hands back are consumed together and a caller reads
/// `hdr->caplen` to know how much of `bytes` is valid.
fn publish_frame(ctx: &mut HandlerContext<'_>, handle: u64, frame: &Frame) -> Result<(u64, u64)> {
    let existing = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.packet_block);
    let block = match existing {
        Some(block) if block != 0 => block,
        _ => {
            let size = PKT_HDR_SIZE.saturating_add(u64::from(DEFAULT_SNAPLEN));
            let block = alloc_guest(ctx, size);
            if block == 0 {
                return Ok((0, 0));
            }
            if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
                device.packet_block = block;
            }
            block
        }
    };
    write_bytes(&mut *ctx.engine, block, &frame.header_bytes())?;
    let payload = block.wrapping_add(PKT_HDR_SIZE);
    write_bytes(&mut *ctx.engine, payload, &frame.data)?;
    Ok((block, payload))
}

/// `int pcap_next_ex(pcap_t *p, struct pcap_pkthdr **pkt_header,
/// const u_char **pkt_data)`
///
/// `1` is a frame, `0` is "the read timed out" on a live handle, and `-2`
/// (`PCAP_ERROR_BREAK`) is end-of-file on a savefile. Both out-pointers are
/// cleared first, so a caller that ignores the return value hands NULL to
/// nothing.
fn handle_pcap_next_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let header_out = ctx.engine.read_rdx()?;
    let data_out = ctx.engine.read_r8()?;
    let Some(offline) = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.offline)
    else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    if header_out != 0 {
        write_u64(&mut *ctx.engine, header_out, 0)?;
    }
    if data_out != 0 {
        write_u64(&mut *ctx.engine, data_out, 0)?;
    }
    let Some(frame) = take_frame(ctx, handle) else {
        return ctx.finish(if offline {
            int_result(PCAP_ERROR_BREAK)
        } else {
            0
        });
    };
    let (header, payload) = publish_frame(ctx, handle, &frame)?;
    if header == 0 {
        // The frame was consumed but cannot be published: report the read as
        // timed out rather than hand the guest a NULL pair with a success.
        return ctx.finish(0);
    }
    if header_out != 0 {
        write_u64(&mut *ctx.engine, header_out, header)?;
    }
    if data_out != 0 {
        write_u64(&mut *ctx.engine, data_out, payload)?;
    }
    ctx.finish(1)
}

/// `const u_char *pcap_next(pcap_t *p, struct pcap_pkthdr *h)`
///
/// The pre-1.0 read: it returns the frame bytes directly and fills the caller's
/// own `pcap_pkthdr`. `NULL` is "nothing arrived", the same answer as
/// `pcap_next_ex`'s timeout.
fn handle_pcap_next(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let header_ptr = ctx.engine.read_rdx()?;
    if !ctx.state.wpcap().devices.contains_key(&handle) {
        return ctx.finish(0);
    }
    let Some(frame) = take_frame(ctx, handle) else {
        return ctx.finish(0);
    };
    let payload = alloc_guest(ctx, u64::try_from(frame.data.len()).unwrap_or(0));
    if payload == 0 {
        return ctx.finish(0);
    }
    write_bytes(&mut *ctx.engine, payload, &frame.data)?;
    if header_ptr != 0 {
        write_bytes(&mut *ctx.engine, header_ptr, &frame.header_bytes())?;
    }
    ctx.finish(payload)
}

// ── Filters ─────────────────────────────────────────────────────────────────

/// Copy `program` into a caller's `struct bpf_program` — `bf_len` and a fresh
/// guest block of `struct bpf_insn` records — and return the block, or 0 when the
/// guest heap is exhausted.
///
/// The block is the caller's: `pcap_freecode` releases it, exactly as libpcap's
/// contract says, which is why each compile allocates rather than reusing.
fn install_program(
    ctx: &mut HandlerContext<'_>,
    program_ptr: u64,
    program: &[bpf::Insn],
) -> Result<bool> {
    let bytes = u64::try_from(program.len())
        .unwrap_or(0)
        .saturating_mul(BPF_INSN_SIZE);
    let insns = alloc_guest(ctx, bytes);
    if insns == 0 {
        return Ok(false);
    }
    for (index, insn) in program.iter().enumerate() {
        let entry = insns.wrapping_add(
            u64::try_from(index)
                .unwrap_or(0)
                .saturating_mul(BPF_INSN_SIZE),
        );
        write_bytes(&mut *ctx.engine, entry, &insn.to_bytes())?;
    }
    let length = u32::try_from(program.len()).unwrap_or(u32::MAX);
    write_u32(&mut *ctx.engine, program_ptr, length)?;
    write_u64(
        &mut *ctx.engine,
        program_ptr.wrapping_add(BPF_PROGRAM_INSNS),
        insns,
    )?;
    Ok(true)
}

/// Compile `text` for `snaplen`, install it in the caller's `bpf_program`, and
/// report libpcap's verdict: 0 on success, `PCAP_ERROR` with the handle's
/// `pcap_geterr` text on a syntax error.
fn compile_into(
    ctx: &mut HandlerContext<'_>,
    handle: Option<u64>,
    program_ptr: u64,
    filter: &str,
    snaplen: u32,
) -> Result<WinApiHandlerResult> {
    if program_ptr == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let Some(program) = bpf::compile(filter, snaplen) else {
        let message = format!(
            "can't parse filter expression `{}`: syntax error",
            filter.trim()
        );
        if let Some(handle) = handle
            && let Some(device) = ctx.state.wpcap().devices.get_mut(&handle)
        {
            device.last_err = message;
        }
        return ctx.finish(int_result(PCAP_ERROR));
    };
    if !install_program(ctx, program_ptr, &program)? {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    ctx.finish(0)
}

/// `int pcap_compile(pcap_t *p, struct bpf_program *fp, const char *str,
/// int optimize, bpf_u_int32 netmask)`
///
/// The expression is parsed into a real BPF program (see [`bpf::compile`]) whose
/// accept value is this handle's snap length, so a guest can install it, keep it,
/// or evaluate it against a frame it already has.
fn handle_pcap_compile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let program_ptr = ctx.engine.read_rdx()?;
    let text_ptr = ctx.engine.read_r8()?;
    let filter = read_string(ctx, text_ptr)?;
    let Some(snaplen) = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.snaplen)
    else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    compile_into(ctx, Some(handle), program_ptr, &filter, snaplen)
}

/// `int pcap_compile_nopcap(int snaplen, int linktype, struct bpf_program *fp,
/// const char *str, int optimize, bpf_u_int32 netmask)`
///
/// The handle-less form a caller uses to filter a frame it already has: same
/// compiler, no handle to report errors through.
fn handle_pcap_compile_nopcap(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let snaplen = clamp_snaplen(low_u32(ctx.engine.read_rcx()?, "pcap_compile_nopcap")?);
    let program_ptr = ctx.engine.read_r8()?;
    let text_ptr = ctx.engine.read_r9()?;
    let filter = read_string(ctx, text_ptr)?;
    compile_into(ctx, None, program_ptr, &filter, snaplen)
}

/// `void pcap_freecode(struct bpf_program *fp)` — release the instruction block
/// and zero the descriptor, so a double free is a no-op.
fn handle_pcap_freecode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program_ptr = ctx.engine.read_rcx()?;
    if program_ptr != 0 {
        let insns = read_u64(
            &mut *ctx.engine,
            program_ptr.wrapping_add(BPF_PROGRAM_INSNS),
        )?;
        write_u32(&mut *ctx.engine, program_ptr, 0)?;
        write_u64(
            &mut *ctx.engine,
            program_ptr.wrapping_add(BPF_PROGRAM_INSNS),
            0,
        )?;
        free_guest(ctx, insns);
    }
    ctx.finish(0)
}

/// `int pcap_setfilter(pcap_t *p, struct bpf_program *fp)`
///
/// The program is copied into host state, so a guest may free its
/// `bpf_program` (or its instruction block) immediately afterwards and the
/// filter keeps applying. Every frame a read or a transmit considers is then
/// filtered with it — `pcap_next_ex` skips the frames it rejects and
/// `pcap_sendpacket` only delivers to handles whose filter accepts.
fn handle_pcap_setfilter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let program_ptr = ctx.engine.read_rdx()?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known || program_ptr == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let length = read_u32(&mut *ctx.engine, program_ptr)?;
    let insns = read_u64(
        &mut *ctx.engine,
        program_ptr.wrapping_add(BPF_PROGRAM_INSNS),
    )?;
    if length == 0 || insns == 0 {
        if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
            device.last_err = "No filter program was compiled".to_string();
        }
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let program = read_program(&mut *ctx.engine, insns, length)?;
    if program.is_empty() {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let installed = ctx.state.wpcap().set_filter(handle, Some(program));
    ctx.finish(if installed { 0 } else { int_result(PCAP_ERROR) })
}

// ── Diagnostics ─────────────────────────────────────────────────────────────

/// The `int` a guest register holds: its low 32 bits read as a signed value.
const fn low_i32(value: u64) -> i32 {
    value as i32
}

/// `const char *pcap_statustostr(int status)` — libpcap's own wording for each
/// status code, so a caller's log line matches what Windows builds print.
fn handle_pcap_statustostr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let status = low_i32(ctx.engine.read_rcx()?);
    let text = match status {
        0 => "Success",
        PCAP_WARNING => "Generic warning",
        PCAP_WARNING_PROMISC_NOTSUP => "Promiscuous mode not supported on the device",
        PCAP_WARNING_TSTAMP_TYPE_NOTSUP => "The requested time stamp type is not supported",
        PCAP_ERROR => "Generic error",
        PCAP_ERROR_BREAK => "Break loop requested",
        PCAP_ERROR_NOT_ACTIVATED => "The capture handle has not been activated",
        PCAP_ERROR_ACTIVATED => "The capture handle has already been activated",
        PCAP_ERROR_NO_SUCH_DEVICE => "No such device exists",
        PCAP_ERROR_RFMON_NOTSUP => "Monitor mode is not supported on that device",
        PCAP_ERROR_CANTSET_TSTAMP_TYPE => "The requested time stamp type cannot be set",
        PCAP_ERROR_TSTAMP_PRECISION_NOTSUP => "Time stamp precision cannot be set",
        _ => "Unknown error",
    };
    let pointer = interned(ctx, text)?;
    ctx.finish(pointer)
}

/// The C library's wording for the errno values a capture call can report.
fn strerror_text(errnum: i32) -> Option<&'static str> {
    match errnum {
        0 => Some("Success"),
        1 => Some("Operation not permitted"),
        2 => Some("No such file or directory"),
        5 => Some("Input/output error"),
        9 => Some("Bad file descriptor"),
        12 => Some("Not enough memory"),
        13 => Some("Permission denied"),
        22 => Some("Invalid argument"),
        28 => Some("No space left on device"),
        10013 => Some("Permission denied"),
        10024 => Some("Too many open files"),
        10049 => Some("Cannot assign requested address"),
        10055 => Some("No buffer space available"),
        10060 => Some("Connection timed out"),
        10061 => Some("Connection refused"),
        _ => None,
    }
}

/// `char *pcap_strerror(int errnum)`
fn handle_pcap_strerror(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let errnum = low_i32(ctx.engine.read_rcx()?);
    let pointer = match strerror_text(errnum) {
        Some(text) => interned(ctx, text)?,
        None => {
            let fallback = format!("Unknown error {errnum}");
            interned(ctx, &fallback)?
        }
    };
    ctx.finish(pointer)
}

/// `int pcap_stats(pcap_t *p, struct pcap_stat *ps)`
///
/// The counters are real and always zero: no frame reached this handle, none was
/// dropped, and no adapter dropped one either.
fn handle_pcap_stats(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let stats_out = ctx.engine.read_rdx()?;
    let stats = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| device.stats);
    let Some(stats) = stats else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    if stats_out == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    write_bytes(&mut *ctx.engine, stats_out, &stats.to_bytes())?;
    ctx.finish(0)
}

/// `struct pcap_stat *pcap_stats_ex(pcap_t *p, int *pcap_stat_size)`
///
/// WinPcap's extended form returns a pointer into `pcap_t` plus the size of its
/// `struct pcap_stat` (16 bytes: four counters), so a caller built against a
/// different layout can tell what it got.
fn handle_pcap_stats_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let size_out = ctx.engine.read_rdx()?;
    let existing = ctx
        .state
        .wpcap()
        .devices
        .get(&handle)
        .map(|device| (device.stats, device.stats_ptr));
    let Some((stats, existing_ptr)) = existing else {
        return ctx.finish(0);
    };
    let mut pointer = existing_ptr;
    if pointer == 0 {
        pointer = alloc_guest(ctx, PCAP_STAT_SIZE);
        if pointer == 0 {
            return ctx.finish(0);
        }
        if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
            device.stats_ptr = pointer;
        }
    }
    write_bytes(&mut *ctx.engine, pointer, &stats.to_bytes())?;
    if size_out != 0 {
        write_u32(
            &mut *ctx.engine,
            size_out,
            u32::try_from(PCAP_STAT_SIZE).unwrap_or(0),
        )?;
    }
    ctx.finish(pointer)
}

// ── Savefiles ───────────────────────────────────────────────────────────────

/// The savefile's 24-byte global header (`struct pcap_file_header`).
///
/// Magic `0xa1b2c3d4` in host order, version 2.4, a zeroed timezone and
/// timestamp accuracy, the handle's snap length, and its `DLT_*` value — what
/// libpcap writes, so a savefile WIE produced is one tcpdump reads.
fn savefile_header(snaplen: u32, datalink: u32) -> Vec<u8> {
    let mut header = Vec::with_capacity(SAVEFILE_HEADER_SIZE as usize);
    header.extend_from_slice(&SAVEFILE_MAGIC.to_le_bytes());
    header.extend_from_slice(&SAVEFILE_MAJOR.to_le_bytes());
    header.extend_from_slice(&SAVEFILE_MINOR.to_le_bytes());
    header.extend_from_slice(&0i32.to_le_bytes()); // thiszone
    header.extend_from_slice(&0u32.to_le_bytes()); // sigfigs
    header.extend_from_slice(&snaplen.to_le_bytes());
    header.extend_from_slice(&datalink.to_le_bytes());
    header
}

/// Parse a savefile into its link type and frames.
///
/// Returns `None` for a header that is not a libpcap savefile (wrong magic or
/// short of 24 bytes); a truncated record ends the walk with the frames read so
/// far, which is what libpcap's reader does rather than failing the whole file.
fn parse_savefile(bytes: &[u8]) -> Option<(u32, Vec<Frame>)> {
    let header = bytes.get(0..SAVEFILE_HEADER_SIZE as usize)?;
    let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let swapped = magic != SAVEFILE_MAGIC;
    if swapped && magic != SAVEFILE_MAGIC_SWAPPED {
        return None;
    }
    let read_u32_from = |raw: &[u8], offset: usize| -> Option<u32> {
        let field = raw.get(offset..offset.checked_add(4)?)?;
        let array = <[u8; 4]>::try_from(field).ok()?;
        Some(if swapped {
            u32::from_be_bytes(array)
        } else {
            u32::from_le_bytes(array)
        })
    };
    let datalink = read_u32_from(header, 20)?;
    let mut frames = Vec::new();
    let mut offset = SAVEFILE_HEADER_SIZE as usize;
    while let Some(record) = bytes.get(offset..) {
        if record.len() < PKT_HDR_SIZE as usize {
            break;
        }
        let Some(seconds) = read_u32_from(record, 0) else {
            break;
        };
        let Some(micros) = read_u32_from(record, 4) else {
            break;
        };
        let Some(captured) = read_u32_from(record, 8) else {
            break;
        };
        let Some(wire_len) = read_u32_from(record, 12) else {
            break;
        };
        let capture = usize::try_from(captured).unwrap_or(usize::MAX);
        let start = PKT_HDR_SIZE as usize;
        let Some(data) = record.get(start..start.saturating_add(capture)) else {
            break;
        };
        frames.push(Frame {
            seconds,
            micros,
            wire_len,
            data: data.to_vec(),
        });
        offset = offset
            .saturating_add(PKT_HDR_SIZE as usize)
            .saturating_add(capture);
    }
    Some((datalink, frames))
}

/// Register a dumper over `pcap_handle` and return its handle.
///
/// The savefile's global header is written at open (or left alone for
/// `pcap_dump_open_append`), so `pcap_dump_ftell` starts at 24 — the offset a
/// caller's progress reporting expects.
fn open_dumper(ctx: &mut HandlerContext<'_>, pcap_handle: u64, name: &str, append: bool) -> u64 {
    let (snaplen, datalink) = match ctx.state.wpcap().devices.get(&pcap_handle) {
        Some(device) => (device.snaplen, device.datalink),
        None => return 0,
    };
    let header = savefile_header(snaplen, datalink);
    let state = ctx.state.wpcap();
    if append {
        let _existing = state.savefile_entry(name, None);
    } else {
        state.savefiles.insert(name.to_string(), header);
    }
    let position = state
        .savefiles
        .get(name)
        .map(|bytes| u64::try_from(bytes.len()).unwrap_or(0))
        .unwrap_or(0);
    let dumper = state.reserve_handle();
    state.dumpers.insert(
        dumper,
        PcapDumper {
            pcap: pcap_handle,
            savefile: name.to_string(),
            position,
        },
    );
    dumper
}

/// `pcap_dumper_t *pcap_dump_open(pcap_t *p, const char *fname)` and
/// `pcap_dumper_t *pcap_dump_open_append(pcap_t *p, const char *fname)`
///
/// Creates (or, for the `_append` spelling, extends) the session savefile:
/// the libpcap global header first, then one record per `pcap_dump` call.
/// `pcap_open_offline` on the same name reads those frames back, so a capture →
/// save → replay cycle works without a host file.
fn handle_pcap_dump_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let name_ptr = ctx.engine.read_rdx()?;
    let name = read_string(ctx, name_ptr)?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known {
        return ctx.finish(0);
    }
    if name.trim().is_empty() {
        if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
            device.last_err = "A savefile name must be supplied".to_string();
        }
        return ctx.finish(0);
    }
    let dumper = open_dumper(ctx, handle, &name, false);
    ctx.finish(dumper)
}

/// `pcap_dumper_t *pcap_dump_open_append(pcap_t *p, const char *fname)`
fn handle_pcap_dump_open_append(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let name_ptr = ctx.engine.read_rdx()?;
    let name = read_string(ctx, name_ptr)?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known || name.trim().is_empty() {
        return ctx.finish(0);
    }
    let dumper = open_dumper(ctx, handle, &name, true);
    ctx.finish(dumper)
}

/// `pcap_dumper_t *pcap_dump_hopen(pcap_t *p, intptr_t fp)`
///
/// WinPcap's descriptor-based form of `pcap_dump_open`. The descriptor does not
/// name a file WIE can write (it is a guest CRT handle), so the savefile is keyed
/// by the descriptor's decimal spelling — still a real, reopenable savefile,
/// which is what a caller's follow-up `pcap_dump`/`pcap_dump_ftell` needs.
fn handle_pcap_dump_hopen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let descriptor = ctx.engine.read_rdx()?;
    let known = ctx.state.wpcap().devices.contains_key(&handle);
    if !known || descriptor == 0 {
        return ctx.finish(0);
    }
    let name = format!("fd:{descriptor}");
    let dumper = open_dumper(ctx, handle, &name, false);
    ctx.finish(dumper)
}

/// `void pcap_dump_close(pcap_dumper_t *p)`
fn handle_pcap_dump_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dumper = ctx.engine.read_rcx()?;
    let state = ctx.state.wpcap();
    let _closed = state.dumpers.remove(&dumper);
    ctx.finish(0)
}

/// `void pcap_dump(u_char *user, const struct pcap_pkthdr *h, const u_char *sp)`
///
/// Appends one `pcap_pkthdr` + captured bytes to the dumper's savefile — the
/// record `libpcap` writes — so the file this session accumulates really holds
/// the frames the caller handed over, and `pcap_dump_ftell` reports its true
/// length.
fn handle_pcap_dump(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dumper = ctx.engine.read_rcx()?;
    let header_ptr = ctx.engine.read_rdx()?;
    let data_ptr = ctx.engine.read_r8()?;
    let Some((savefile, _position)) = ctx
        .state
        .wpcap()
        .dumpers
        .get(&dumper)
        .map(|dumper| (dumper.savefile.clone(), dumper.position))
    else {
        return ctx.finish(0);
    };
    if header_ptr == 0 {
        return ctx.finish(0);
    }
    let mut header = [0u8; PKT_HDR_SIZE as usize];
    read_bytes(&mut *ctx.engine, header_ptr, &mut header)?;
    let captured = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let payload = read_packet(&mut *ctx.engine, data_ptr, captured)?;
    let mut record = Vec::with_capacity(header.len().saturating_add(payload.len()));
    record.extend_from_slice(&header);
    record.extend_from_slice(&payload);
    let written = match ctx.state.wpcap().savefile_entry(&savefile, None) {
        Some(bytes) => {
            bytes.extend_from_slice(&record);
            u64::try_from(bytes.len()).unwrap_or(0)
        }
        None => return ctx.finish(0),
    };
    if let Some(dumper) = ctx.state.wpcap().dumpers.get_mut(&dumper) {
        dumper.position = written;
    }
    ctx.finish(0)
}

/// `int pcap_dump_flush(pcap_dumper_t *p)` — nothing is buffered, so there is
/// nothing to push out.
fn handle_pcap_dump_flush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `long pcap_dump_ftell(pcap_dumper_t *p)`
fn handle_pcap_dump_ftell(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dumper = ctx.engine.read_rcx()?;
    let position = ctx
        .state
        .wpcap()
        .dumpers
        .get(&dumper)
        .map(|dumper| dumper.position);
    ctx.finish(position.unwrap_or(0))
}

/// `int64_t pcap_dump_ftell64(pcap_dumper_t *p)` — the 64-bit form of the same
/// offset.
fn handle_pcap_dump_ftell64(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dumper = ctx.engine.read_rcx()?;
    let position = ctx
        .state
        .wpcap()
        .dumpers
        .get(&dumper)
        .map(|dumper| dumper.position);
    ctx.finish(position.unwrap_or(0))
}

// ── Transmission ────────────────────────────────────────────────────────────

/// Transmit one frame on the loopback wire: deliver it to every live handle.
///
/// Returns the frame's length on success (libpcap returns 0 from
/// `pcap_sendpacket` and the byte count from `pcap_inject`; both spellings of
/// "it went out" are accepted by callers), or `PCAP_ERROR` for a handle that is
/// not live or a frame that is empty.
fn transmit(ctx: &mut HandlerContext<'_>, handle: u64, size: u32) -> Result<WinApiHandlerResult> {
    if !ctx.state.wpcap().devices.contains_key(&handle) {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let buffer = ctx.engine.read_rdx()?;
    let frame = read_packet(&mut *ctx.engine, buffer, size)?;
    if frame.is_empty() {
        if let Some(device) = ctx.state.wpcap().devices.get_mut(&handle) {
            device.last_err = "A frame must have at least one byte".to_string();
        }
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let (seconds, micros) = capture_timestamp();
    let wire_len = u32::try_from(frame.len()).unwrap_or(u32::MAX);
    let captured = Frame {
        seconds,
        micros,
        wire_len,
        data: frame,
    };
    let delivered = ctx.state.wpcap().deliver(&captured);
    // A send into an empty wire (no other handle) still succeeded: the frame
    // left this handle, which is all `pcap_sendpacket` promises.
    let _ = delivered;
    ctx.finish(0)
}

/// `int pcap_sendpacket(pcap_t *p, const u_char *buf, int size)` and
/// `int pcap_inject(pcap_t *p, const void *buf, size_t size)`
///
/// Both write to the pseudo-adapter's loopback wire, so a frame this call sends
/// is what `pcap_next_ex` reads back — including on this very handle, as
/// loopback traffic is.
fn handle_pcap_sendpacket(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let size = low_u32(ctx.engine.read_r8()?, "pcap_sendpacket")?;
    transmit(ctx, handle, size)
}

/// `int pcap_sendqueue_transmit(pcap_t *p, pcap_send_queue *queue, int sync)`
///
/// Walks the guest's `pcap_send_queue` — a run of `pcap_pkthdr` + frame records
/// — and puts every frame on the wire, returning how many were sent. A queue with
/// no frames is 0, the same as a real transmit of nothing.
fn handle_pcap_sendqueue_transmit(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let queue = ctx.engine.read_rdx()?;
    if !ctx.state.wpcap().devices.contains_key(&handle) || queue == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let maxlen = u64::from(read_u32(&mut *ctx.engine, queue)?);
    let used = u64::from(read_u32(
        &mut *ctx.engine,
        queue.wrapping_add(SEND_QUEUE_LEN),
    )?);
    let buffer = read_u64(&mut *ctx.engine, queue.wrapping_add(SEND_QUEUE_BUFFER))?;
    if buffer == 0 {
        return ctx.finish(0);
    }
    let mut offset = 0u64;
    let mut sent = 0u32;
    while offset.saturating_add(PKT_HDR_SIZE) <= used && offset < maxlen {
        let record = buffer.wrapping_add(offset);
        let caplen = u64::from(read_u32(
            &mut *ctx.engine,
            record.wrapping_add(PKT_HDR_CAPLEN),
        )?);
        let wire_len = read_u32(&mut *ctx.engine, record.wrapping_add(12))?;
        let data = read_packet(
            &mut *ctx.engine,
            record.wrapping_add(PKT_HDR_SIZE),
            u32::try_from(caplen).unwrap_or(u32::MAX),
        )?;
        let (seconds, micros) = capture_timestamp();
        let frame = Frame {
            seconds,
            micros,
            wire_len,
            data,
        };
        let _delivered = ctx.state.wpcap().deliver(&frame);
        sent = sent.saturating_add(1);
        offset = offset.saturating_add(PKT_HDR_SIZE).saturating_add(caplen);
    }
    ctx.finish(u64::from(sent))
}

/// `pcap_send_queue *pcap_sendqueue_alloc(u_int memsize)`
///
/// A WinPcap send queue is a guest struct — `maxlen`, `len`, `buffer` — over a
/// guest buffer of `memsize` bytes, and both are handed back by
/// `pcap_sendqueue_destroy`.
fn handle_pcap_sendqueue_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let requested = low_u32(ctx.engine.read_rcx()?, "pcap_sendqueue_alloc")?;
    if requested == 0 {
        return ctx.finish(0);
    }
    let queue = alloc_guest(ctx, SEND_QUEUE_SIZE);
    let buffer = alloc_guest(ctx, u64::from(requested));
    if queue == 0 || buffer == 0 {
        free_guest(ctx, queue);
        free_guest(ctx, buffer);
        return ctx.finish(0);
    }
    write_u32(&mut *ctx.engine, queue, requested)?;
    write_u32(&mut *ctx.engine, queue.wrapping_add(SEND_QUEUE_LEN), 0)?;
    write_u64(
        &mut *ctx.engine,
        queue.wrapping_add(SEND_QUEUE_BUFFER),
        buffer,
    )?;
    ctx.state.wpcap().send_queues.insert(queue);
    ctx.finish(queue)
}

/// `void pcap_sendqueue_destroy(pcap_send_queue *queue)`
fn handle_pcap_sendqueue_destroy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let owned = ctx.state.wpcap().send_queues.remove(&queue);
    if owned {
        let buffer = read_u64(&mut *ctx.engine, queue.wrapping_add(SEND_QUEUE_BUFFER))?;
        free_guest(ctx, buffer);
        free_guest(ctx, queue);
    }
    ctx.finish(0)
}

/// `int pcap_sendqueue_queue(pcap_send_queue *queue, const struct pcap_pkthdr *pkt_header, const u_char *pkt_data)`
///
/// Appends one frame to the queue the way WinPcap lays it out — the `pcap_pkthdr`
/// followed by `caplen` bytes of frame — and answers `-1` when the queue is full,
/// which is the error a caller is supposed to handle by transmitting.
fn handle_pcap_sendqueue_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let header_ptr = ctx.engine.read_rdx()?;
    let data_ptr = ctx.engine.read_r8()?;
    let owned = ctx.state.wpcap().send_queues.contains(&queue);
    if !owned || header_ptr == 0 {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let maxlen = u64::from(read_u32(&mut *ctx.engine, queue)?);
    let used = u64::from(read_u32(
        &mut *ctx.engine,
        queue.wrapping_add(SEND_QUEUE_LEN),
    )?);
    let buffer = read_u64(&mut *ctx.engine, queue.wrapping_add(SEND_QUEUE_BUFFER))?;
    let caplen = u64::from(read_u32(
        &mut *ctx.engine,
        header_ptr.wrapping_add(PKT_HDR_CAPLEN),
    )?);
    let framed = PKT_HDR_SIZE.saturating_add(caplen);
    if buffer == 0 || used.saturating_add(framed) > maxlen {
        return ctx.finish(int_result(PCAP_ERROR));
    }
    let mut frame = zeroed(framed);
    let header_len = PKT_HDR_SIZE as usize;
    // `framed` is the header plus `caplen`, so the split always lands inside the
    // buffer; the checked form keeps a wrong arithmetic assumption from being a
    // panic in a guest-reachable handler.
    let Some((header_slice, payload_slice)) = frame.split_at_mut_checked(header_len) else {
        return ctx.finish(int_result(PCAP_ERROR));
    };
    read_bytes(&mut *ctx.engine, header_ptr, header_slice)?;
    if caplen != 0 && data_ptr != 0 {
        read_bytes(&mut *ctx.engine, data_ptr, payload_slice)?;
    }
    write_bytes(&mut *ctx.engine, buffer.wrapping_add(used), &frame)?;
    let appended = u32::try_from(used.saturating_add(framed)).unwrap_or(u32::MAX);
    write_u32(
        &mut *ctx.engine,
        queue.wrapping_add(SEND_QUEUE_LEN),
        appended,
    )?;
    ctx.finish(0)
}

// ── Ethernet addresses ──────────────────────────────────────────────────────

/// Parse the six colon-separated hex fields of a MAC address.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut fields = text.trim().split(':');
    for slot in mac.iter_mut() {
        let field = fields.next()?;
        *slot = u8::from_str_radix(field, 16).ok()?;
    }
    if fields.next().is_some() {
        return None;
    }
    Some(mac)
}

/// Write six bytes of hardware address into a fresh guest block, or `0` on
/// allocation failure.
fn alloc_ether(ctx: &mut HandlerContext<'_>, mac: [u8; 6]) -> Result<u64> {
    let block = alloc_guest(ctx, 6);
    if block == 0 {
        return Ok(0);
    }
    write_bytes(&mut *ctx.engine, block, &mac)?;
    Ok(block)
}

/// `u_char *pcap_ether_aton(const char *mac)`
///
/// The parse is textual and the result is guest memory, so a caller may keep the
/// pointer; a malformed string is NULL, the answer libpcap gives for a name it
/// cannot parse.
fn handle_pcap_ether_aton(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let text_ptr = ctx.engine.read_rcx()?;
    let text = read_string(ctx, text_ptr)?;
    let Some(mac) = parse_mac(&text) else {
        return ctx.finish(0);
    };
    let block = alloc_ether(ctx, mac)?;
    ctx.finish(block)
}

/// `u_char *pcap_ether_hostton(const char *name)`
///
/// There is no `/etc/ethers` to consult, so every name resolves to the one
/// adapter WIE has — the same MAC its loopback capture device carries. A caller
/// asking for a host it will never reach gets a usable address rather than NULL
/// it has to handle separately.
fn handle_pcap_ether_hostton(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let name = read_string(ctx, name_ptr)?;
    if name.trim().is_empty() {
        return ctx.finish(0);
    }
    let block = alloc_ether(ctx, WIE_MAC)?;
    ctx.finish(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 54-byte Ethernet frame carrying a minimal IPv4/TCP segment.
    fn tcp_frame(dst_port: u16) -> Vec<u8> {
        let mut frame = vec![0u8; 14];
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let mut ip = vec![0u8; 20];
        ip[0] = 0x45;
        ip[9] = 6; // TCP
        ip[12..16].copy_from_slice(&[10, 0, 0, 1]);
        ip[16..20].copy_from_slice(&[10, 0, 0, 2]);
        let mut tcp = vec![0u8; 20];
        tcp[0..2].copy_from_slice(&1234u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        frame.extend_from_slice(&ip);
        frame.extend_from_slice(&tcp);
        frame
    }

    fn frame_for(bytes: &[u8]) -> Frame {
        Frame {
            seconds: 1,
            micros: 2,
            wire_len: u32::try_from(bytes.len()).unwrap_or(0),
            data: bytes.to_vec(),
        }
    }

    fn open_activated(state: &mut WpcapState) -> u64 {
        let mut session = PcapDevice::new(LOOPBACK_DEVICE, DEFAULT_SNAPLEN);
        session.activated = true;
        state.open_device(session)
    }

    #[test]
    fn loopback_wire_delivers_a_sent_frame_to_every_live_handle() {
        let mut state = WpcapState::default();
        let first = open_activated(&mut state);
        let second = open_activated(&mut state);
        let delivered = state.deliver(&frame_for(&tcp_frame(80)));
        assert_eq!(delivered, 2);
        for handle in [first, second] {
            let device = state.devices.get(&handle).expect("handle live");
            assert_eq!(device.queue.len(), 1);
        }
        // A handle that was never activated receives nothing.
        let created = state.open_device(PcapDevice::new(LOOPBACK_DEVICE, DEFAULT_SNAPLEN));
        assert_eq!(state.deliver(&frame_for(&tcp_frame(80))), 2);
        let dormant = state.devices.get(&created).expect("handle live");
        assert!(dormant.queue.is_empty());
    }

    #[test]
    fn installed_filter_decides_what_a_read_delivers() {
        let mut state = WpcapState::default();
        let handle = open_activated(&mut state);
        let program = bpf::compile("tcp port 443", DEFAULT_SNAPLEN).expect("compiles");
        assert!(state.set_filter(handle, Some(program)));
        state.deliver(&frame_for(&tcp_frame(80)));
        state.deliver(&frame_for(&tcp_frame(443)));
        let device = state.devices.get_mut(&handle).expect("handle live");
        let mut accepted = Vec::new();
        while let Some(frame) = device.queue.pop_front() {
            if device.accepts(&frame) {
                accepted.push(frame);
            }
        }
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted.first().map(|f| f.wire_len), Some(54));
        // Clearing the filter accepts everything again.
        assert!(state.set_filter(handle, None));
        let device = state.devices.get(&handle).expect("handle live");
        assert!(device.accepts(&frame_for(&tcp_frame(80))));
    }

    #[test]
    fn queue_overflow_drops_the_oldest_frame_and_counts_it() {
        let mut state = WpcapState::default();
        let handle = open_activated(&mut state);
        {
            let device = state.devices.get_mut(&handle).expect("handle live");
            for index in 0..PcapDevice::QUEUE_LIMIT.saturating_add(3) {
                let mut frame = frame_for(&[0u8; 4]);
                frame.seconds = u32::try_from(index).unwrap_or(0);
                device.enqueue(frame);
            }
            assert_eq!(device.queue.len(), PcapDevice::QUEUE_LIMIT);
            assert_eq!(device.stats.dropped, 3);
            assert_eq!(device.queue.front().map(|f| f.seconds), Some(3));
        }
    }

    #[test]
    fn snap_length_truncates_the_capture_not_the_wire_length() {
        let mut device = PcapDevice::new(LOOPBACK_DEVICE, 20);
        device.enqueue(frame_for(&tcp_frame(80)));
        let frame = device.queue.front().expect("frame queued");
        assert_eq!(frame.wire_len, 54);
        assert_eq!(frame.data.len(), 20);
    }

    #[test]
    fn savefile_round_trips_frames_and_link_type() {
        let frame = frame_for(&tcp_frame(8080));
        let mut bytes = savefile_header(DEFAULT_SNAPLEN, DLT_EN10MB);
        bytes.extend_from_slice(&frame.header_bytes());
        bytes.extend_from_slice(&frame.data);
        let (datalink, frames) = parse_savefile(&bytes).expect("parse");
        assert_eq!(datalink, DLT_EN10MB);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames.first(), Some(&frame));
    }

    #[test]
    fn savefile_parser_rejects_foreign_bytes_and_stops_at_truncation() {
        assert!(parse_savefile(b"not a savefile at all.....").is_none());
        assert!(parse_savefile(&[]).is_none());

        let frame = frame_for(&tcp_frame(80));
        let mut bytes = savefile_header(DEFAULT_SNAPLEN, DLT_EN10MB);
        bytes.extend_from_slice(&frame.header_bytes());
        bytes.extend_from_slice(&frame.data);
        // A second, truncated record: its header parses, its payload does not.
        bytes.extend_from_slice(&frame.header_bytes());
        let (_, frames) = parse_savefile(&bytes).expect("parse");
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn savefile_header_is_the_documented_libpcap_layout() {
        let header = savefile_header(1500, DLT_RAW);
        assert_eq!(header.len(), SAVEFILE_HEADER_SIZE as usize);
        assert_eq!(
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]),
            SAVEFILE_MAGIC
        );
        assert_eq!(u16::from_le_bytes([header[4], header[5]]), SAVEFILE_MAJOR);
        assert_eq!(u16::from_le_bytes([header[6], header[7]]), SAVEFILE_MINOR);
        assert_eq!(
            u32::from_le_bytes([header[16], header[17], header[18], header[19]]),
            1500
        );
        assert_eq!(
            u32::from_le_bytes([header[20], header[21], header[22], header[23]]),
            DLT_RAW
        );
    }

    #[test]
    fn frame_header_bytes_match_struct_pcap_pkthdr() {
        let mut frame = frame_for(&[1u8, 2, 3, 4]);
        frame.seconds = 7;
        frame.micros = 9;
        frame.wire_len = 4;
        let header = frame.header_bytes();
        assert_eq!(
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]),
            7
        );
        assert_eq!(
            u32::from_le_bytes([header[4], header[5], header[6], header[7]]),
            9
        );
        assert_eq!(
            u32::from_le_bytes([header[8], header[9], header[10], header[11]]),
            4
        );
        assert_eq!(
            u32::from_le_bytes([header[12], header[13], header[14], header[15]]),
            4
        );
    }

    #[test]
    fn transmit_delivers_only_to_filters_that_accept() {
        let mut state = WpcapState::default();
        let anything = open_activated(&mut state);
        let https_only = open_activated(&mut state);
        let program = bpf::compile("tcp port 443", DEFAULT_SNAPLEN).expect("compiles");
        assert!(state.set_filter(https_only, Some(program)));
        assert_eq!(state.deliver(&frame_for(&tcp_frame(80))), 1);
        assert_eq!(state.deliver(&frame_for(&tcp_frame(443))), 2);
        let general = state.devices.get(&anything).expect("live");
        assert_eq!(general.queue.len(), 2);
        let focused = state.devices.get(&https_only).expect("live");
        assert_eq!(focused.queue.len(), 1);
    }
}
