//! Windows Bluetooth RFCOMM (Serial Port Profile) transport, built directly on
//! Winsock's Bluetooth namespace.
//!
//! There is no Windows crate dependency here: the whole thing is raw FFI to
//! `ws2_32.dll`, and every structure layout was verified against the MinGW-w64
//! headers that also drive the linker (see `.tools/ffi-oracle`).
//!
//! Note that `SOCKADDR_BTH` is declared inside `#include <pshpack1.h>`, so it is
//! **packed** and only 30 bytes long — a natural-alignment `#[repr(C)]` version
//! would be 40 bytes and every `bind` would fail with `WSAEFAULT`.
//!
//! Service discovery is handled by `WSASetServiceW`, which makes Windows build
//! and advertise the SDP record for us from the `WSAQUERYSETW` fields. That
//! record disappears when this process exits, by design.
//!
//! Both halves of the transport live here: [`BluetoothListener`] for the
//! execution end and [`connect`] for a client (used by `bsh-client`).

#![cfg(windows)]

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Once};

/// Bluetooth SIG base UUID; short 16 bit service ids are embedded in it.
pub const BT_BASE_UUID: &str = "00000000-0000-1000-8000-00805f9b34fb";
/// Serial Port Profile, the service Android's
/// `createRfcommSocketToServiceRecord` looks for.
pub const DEFAULT_SERVICE_UUID: &str = bshell_proto::SPP_UUID;

type Socket = usize;

const INVALID_SOCKET: Socket = usize::MAX;
const SOCKET_ERROR: i32 = -1;

const AF_BTH: i32 = 32;
const BTHPROTO_RFCOMM: i32 = 3;
const SOCK_STREAM: i32 = 1;
const SOL_RFCOMM: i32 = BTHPROTO_RFCOMM;

const BT_PORT_ANY: u32 = 0xFFFF_FFFF;
const BT_PORT_MIN: u32 = 0x1;
const BT_PORT_MAX: u32 = 0xFFFF;

const NS_BTH: u32 = 16;
const RNRSERVICE_REGISTER: u32 = 0;
const RNRSERVICE_DELETE: u32 = 2;

const SO_BTH_AUTHENTICATE: i32 = 0x8000_0001u32 as i32;
const SO_BTH_ENCRYPT: i32 = 0x0000_0002;
const SO_RCVTIMEO: i32 = 0x1006;
const SOL_SOCKET: i32 = 0xFFFF;
const SHUT_RDWR: i32 = 2;

/// Well known Winsock error codes worth explaining to the user.
const WSAEACCES: i32 = 10013;
const WSAEADDRINUSE: i32 = 10048;
const WSAEAFNOSUPPORT: i32 = 10047;
const WSAENETDOWN: i32 = 10050;
const WSAENETRESET: i32 = 10052;
const WSAECONNRESET: i32 = 10054;
const WSAECONNABORTED: i32 = 10053;
const WSAECONNREFUSED: i32 = 10061;
const WSAEHOSTDOWN: i32 = 10064;
const WSAETIMEDOUT: i32 = 10060;
const WSAEWOULDBLOCK: i32 = 10035;

/// `ioctlsocket` command that switches a socket between blocking and
/// non-blocking mode.
const FIONBIO: i32 = 0x8004_667Eu32 as i32;

// ---------------------------------------------------------------------------
// FFI
// ---------------------------------------------------------------------------

/// `GUID` as it appears inside the packed Bluetooth socket structures.
///
/// Derives are written by hand: `#[derive(Clone, PartialEq, Debug)]` would
/// expand to `&self.field`, and taking a reference to a field of a packed struct
/// is a compile error (E0793).
#[repr(C, packed)]
pub struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

impl Copy for Guid {}
impl Clone for Guid {
    fn clone(&self) -> Self {
        *self
    }
}
impl Default for Guid {
    fn default() -> Self {
        Guid {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        }
    }
}
impl std::fmt::Debug for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_string_canonical())
    }
}
// Compared through the canonical form: comparing packed fields directly would
// need references into the packed struct.
impl PartialEq for Guid {
    fn eq(&self, other: &Self) -> bool {
        self.to_string_canonical() == other.to_string_canonical()
    }
}
impl Eq for Guid {}
impl std::fmt::Display for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_string_canonical())
    }
}

impl Guid {
    /// Parse the canonical `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` form.
    pub fn parse(s: &str) -> Result<Guid, String> {
        let hex: String = s.chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("{s:?} is not a valid GUID"));
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        let mut data4 = [0u8; 8];
        for (i, slot) in data4.iter_mut().enumerate() {
            *slot = byte(8 + i);
        }
        Ok(Guid {
            data1: u32::from_str_radix(&hex[0..8], 16).unwrap(),
            data2: u16::from_str_radix(&hex[8..12], 16).unwrap(),
            data3: u16::from_str_radix(&hex[12..16], 16).unwrap(),
            data4,
        })
    }

    pub fn to_string_canonical(self) -> String {
        let d1 = self.data1;
        let d2 = self.data2;
        let d3 = self.data3;
        let d4 = self.data4;
        format!(
            "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]
        )
    }

    /// Bluetooth base UUID with the short 16 bit form substituted in, which is
    /// how `00001101-...` shortens to `0x1101`.
    pub fn bluetooth_short_id(self) -> Option<u16> {
        let base = Guid::parse(BT_BASE_UUID).unwrap();
        let (b1, b2, b3, b4) = (base.data1, base.data2, base.data3, base.data4);
        if self.data2 == b2 && self.data3 == b3 && self.data4 == b4 {
            let d1 = self.data1;
            if d1 >> 16 == b1 >> 16 {
                return Some((d1 & 0xFFFF) as u16);
            }
        }
        None
    }
}

#[repr(C, packed)]
struct SockaddrBth {
    address_family: u16,
    bt_addr: u64,
    service_class_id: Guid,
    port: u32,
}
const _: () = assert!(std::mem::size_of::<SockaddrBth>() == 30);

#[repr(C)]
#[allow(dead_code)]
struct SocketAddress {
    lp_sockaddr: *mut SockaddrBth,
    i_sockaddr_length: i32,
}

#[repr(C)]
struct CsaddrInfo {
    local_addr: SocketAddress,
    remote_addr: SocketAddress,
    i_socket_type: i32,
    i_protocol: i32,
}
const _: () = assert!(std::mem::size_of::<CsaddrInfo>() == 40);

#[repr(C)]
#[allow(dead_code)]
struct Blob {
    cb_size: u32,
    p_blob_data: *mut u8,
}

#[repr(C)]
struct WsaQuerySetW {
    dw_size: u32,
    lpsz_service_instance_name: *mut u16,
    lp_service_class_id: *mut Guid,
    lp_version: *mut core::ffi::c_void,
    lpsz_comment: *mut u16,
    dw_name_space: u32,
    lp_ns_provider_id: *mut Guid,
    lpsz_context: *mut u16,
    dw_number_of_protocols: u32,
    lpafp_protocols: *mut core::ffi::c_void,
    lpsz_query_string: *mut u16,
    dw_number_of_cs_addrs: u32,
    lpcsa_buffer: *mut CsaddrInfo,
    dw_output_flags: u32,
    lp_blob: *mut Blob,
}
const _: () = assert!(std::mem::size_of::<WsaQuerySetW>() == 120);

/// `WSADATA` is 400+ bytes; a zeroed scratch buffer avoids transcribing it.
#[repr(C, align(8))]
struct WsaDataBuf([u8; 512]);

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAStartup(version_requested: u16, data: *mut WsaDataBuf) -> i32;
    fn socket(af: i32, socket_type: i32, protocol: i32) -> Socket;
    fn bind(s: Socket, name: *const u8, name_len: i32) -> i32;
    fn getsockname(s: Socket, name: *mut u8, name_len: *mut i32) -> i32;
    fn listen(s: Socket, backlog: i32) -> i32;
    fn accept(s: Socket, addr: *mut u8, addr_len: *mut i32) -> Socket;
    fn closesocket(s: Socket) -> i32;
    fn send(s: Socket, buf: *const u8, len: i32, flags: i32) -> i32;
    fn recv(s: Socket, buf: *mut u8, len: i32, flags: i32) -> i32;
    fn setsockopt(s: Socket, level: i32, name: i32, value: *const u8, value_len: i32) -> i32;
    fn shutdown(s: Socket, how: i32) -> i32;
    #[link_name = "connect"]
    fn wsa_connect(s: Socket, name: *const u8, name_len: i32) -> i32;
    fn ioctlsocket(s: Socket, cmd: i32, argp: *mut u32) -> i32;
    fn WSALookupServiceBeginW(
        restrictions: *mut WsaQuerySetW,
        flags: u32,
        lookup: *mut *mut core::ffi::c_void,
    ) -> i32;
    fn WSALookupServiceNextW(
        lookup: *mut core::ffi::c_void,
        flags: u32,
        length: *mut u32,
        results: *mut WsaQuerySetW,
    ) -> i32;
    fn WSALookupServiceEnd(lookup: *mut core::ffi::c_void) -> i32;
    fn WSAAddressToStringW(
        address: *mut u8,
        address_length: u32,
        protocol_info: *mut core::ffi::c_void,
        address_string: *mut u16,
        address_string_length: *mut u32,
    ) -> i32;
    fn WSASetServiceW(qs: *mut WsaQuerySetW, operation: u32, flags: u32) -> i32;
    fn WSAGetLastError() -> i32;
}

static WSA_INIT: Once = Once::new();
/// `WSAStartup` return code; `i32::MIN` means "not attempted yet".
static WSA_RESULT: AtomicI32 = AtomicI32::new(i32::MIN);

fn start_winsock() -> io::Result<()> {
    WSA_INIT.call_once(|| {
        let mut data = WsaDataBuf([0u8; 512]);
        let rc = unsafe { WSAStartup(0x0202, &mut data) };
        WSA_RESULT.store(rc, Ordering::Release);
    });
    let rc = WSA_RESULT.load(Ordering::Acquire);
    if rc != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("WSAStartup failed with code {rc}"),
        ));
    }
    Ok(())
}

fn last_error(context: &str) -> io::Error {
    let code = unsafe { WSAGetLastError() };
    let hint = match code {
        WSAEAFNOSUPPORT => " (no Bluetooth adapter, or the Bluetooth stack is not running)",
        WSAEADDRINUSE => " (that RFCOMM channel is already in use)",
        WSAEACCES => " (access denied; is the Bluetooth radio turned on?)",
        WSAENETDOWN => " (the Bluetooth stack is down)",
        WSAENETRESET | WSAECONNRESET | WSAECONNABORTED => " (the peer dropped the connection)",
        WSAETIMEDOUT => " (timed out)",
        WSAEWOULDBLOCK => " (would block)",
        _ => "",
    };
    io::Error::new(
        io::ErrorKind::Other,
        format!("{context} failed with Winsock error {code}{hint}"),
    )
}

// ---------------------------------------------------------------------------
// listener
// ---------------------------------------------------------------------------

/// Everything `WSASetServiceW` needs kept alive until the service is deleted.
///
/// The last four fields are never read: they exist so that the pointers stored
/// in `query` stay valid for as long as Windows holds the registration.
#[allow(dead_code)]
struct Registration {
    /// Boxed so the addresses we hand to Windows never move.
    sockaddr: Box<SockaddrBth>,
    csaddr: Box<CsaddrInfo>,
    service_class: Box<Guid>,
    name: Vec<u16>,
    comment: Vec<u16>,
    query: Box<WsaQuerySetW>,
    registered: AtomicBool,
}

impl Registration {
    fn build(guid: Guid, service_name: &str, channel: u32) -> Registration {
        let mut sockaddr = Box::new(SockaddrBth {
            address_family: AF_BTH as u16,
            bt_addr: 0,
            service_class_id: guid,
            port: channel,
        });
        let mut csaddr = Box::new(CsaddrInfo {
            local_addr: SocketAddress {
                lp_sockaddr: &mut *sockaddr as *mut SockaddrBth,
                i_sockaddr_length: std::mem::size_of::<SockaddrBth>() as i32,
            },
            remote_addr: SocketAddress {
                lp_sockaddr: std::ptr::null_mut(),
                i_sockaddr_length: 0,
            },
            i_socket_type: SOCK_STREAM,
            i_protocol: BTHPROTO_RFCOMM,
        });
        let mut service_class = Box::new(guid);
        let mut name = wide(service_name);
        let mut comment = wide("Bluetooth shell command execution service");

        let mut query = Box::new(WsaQuerySetW {
            dw_size: std::mem::size_of::<WsaQuerySetW>() as u32,
            lpsz_service_instance_name: name.as_mut_ptr(),
            lp_service_class_id: &mut *service_class as *mut Guid,
            lp_version: std::ptr::null_mut(),
            lpsz_comment: comment.as_mut_ptr(),
            dw_name_space: NS_BTH,
            lp_ns_provider_id: std::ptr::null_mut(),
            lpsz_context: std::ptr::null_mut(),
            dw_number_of_protocols: 0,
            lpafp_protocols: std::ptr::null_mut(),
            lpsz_query_string: std::ptr::null_mut(),
            dw_number_of_cs_addrs: 1,
            lpcsa_buffer: &mut *csaddr as *mut CsaddrInfo,
            dw_output_flags: 0,
            lp_blob: std::ptr::null_mut(),
        });

        // Keep the raw pointers honest even if the boxes above were moved.
        let addr_ptr = &mut *sockaddr as *mut SockaddrBth;
        csaddr.local_addr.lp_sockaddr = addr_ptr;
        query.lpcsa_buffer = &mut *csaddr as *mut CsaddrInfo;
        query.lp_service_class_id = &mut *service_class as *mut Guid;
        query.lpsz_service_instance_name = name.as_mut_ptr();
        query.lpsz_comment = comment.as_mut_ptr();

        Registration {
            sockaddr,
            csaddr,
            service_class,
            name,
            comment,
            query,
            registered: AtomicBool::new(false),
        }
    }

    fn channel(&self) -> u32 {
        self.sockaddr.port
    }

    fn register(&self) -> io::Result<()> {
        // WSASetService only reads the query set (we pass no record handle), so
        // handing it a const-derived pointer is safe and avoids needing `&mut`.
        let query = &*self.query as *const WsaQuerySetW as *mut WsaQuerySetW;
        let rc = unsafe { WSASetServiceW(query, RNRSERVICE_REGISTER, 0) };
        if rc == SOCKET_ERROR {
            return Err(last_error("WSASetService(register)"));
        }
        self.registered.store(true, Ordering::Release);
        Ok(())
    }

    fn deregister(&self) {
        if self
            .registered
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let query = &*self.query as *const WsaQuerySetW as *mut WsaQuerySetW;
            unsafe {
                WSASetServiceW(query, RNRSERVICE_DELETE, 0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A bound and listening RFCOMM server socket.
pub struct BluetoothListener {
    socket: Socket,
    registration: Registration,
    guid: Guid,
    /// Set when the socket has been handed over to a string of accepted
    /// connections and must not be closed twice.
    closed: AtomicBool,
}

// 需要能从句柄另一侧的线程（Ctrl+C 处理函数）把监听关掉，好让阻塞中的
// `accept()` 立刻返回。这不是数据竞争：
//
//   * `accept()` 只读句柄，`close()` 只关句柄——「关掉套接字来打断阻塞的 accept」
//     正是 Winsock 的标准用法；
//   * `Registration` 里的指针在构造完成后就不再改动，`deregister()` 由
//     `closed` 这个 AtomicBool 保证只跑一次，而 `WSASetService` 只读那块内存。
unsafe impl Send for BluetoothListener {}
unsafe impl Sync for BluetoothListener {}

/// Options for [`BluetoothListener::bind`].
#[derive(Clone, Debug)]
pub struct ListenerOptions {
    pub guid: Guid,
    pub service_name: String,
    /// Ask the stack to authenticate the remote device before accepting
    /// (i.e. require a paired device).
    pub authenticate: bool,
    /// Also require an encrypted link.
    pub encrypt: bool,
    /// Publish an SDP record so remote devices can find the service by UUID.
    pub advertise: bool,
    /// `0` lets the stack choose a free channel.
    pub channel: u32,
    pub backlog: i32,
}

impl Default for ListenerOptions {
    fn default() -> Self {
        ListenerOptions {
            guid: Guid::parse(DEFAULT_SERVICE_UUID).unwrap(),
            service_name: "Bluetooth Shell".to_string(),
            authenticate: true,
            encrypt: false,
            advertise: true,
            channel: 0,
            backlog: 8,
        }
    }
}

impl BluetoothListener {
    /// Create the RFCOMM socket, bind it and start listening.
    pub fn bind(options: &ListenerOptions) -> io::Result<BluetoothListener> {
        start_winsock()?;

        let port = if options.channel == 0 {
            BT_PORT_ANY
        } else {
            if options.channel < BT_PORT_MIN || options.channel > BT_PORT_MAX {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "RFCOMM channel {} is out of range ({BT_PORT_MIN}..{BT_PORT_MAX})",
                        options.channel
                    ),
                ));
            }
            options.channel
        };

        let socket = unsafe { socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM) };
        if socket == INVALID_SOCKET {
            let err = last_error("socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM)");
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err}. This machine needs a working Bluetooth adapter; \
                     check that the radio is on and the 'Bluetooth Support Service' is running."
                ),
            ));
        }

        let mut listener = BluetoothListener {
            socket,
            registration: Registration::build(options.guid, &options.service_name, port),
            guid: options.guid,
            closed: AtomicBool::new(false),
        };

        // Socket options must be set before bind for the RFCOMM listener.
        if options.authenticate {
            listener.set_bool_option(SO_BTH_AUTHENTICATE, true, "SO_BTH_AUTHENTICATE")?;
        }
        if options.encrypt {
            listener.set_bool_option(SO_BTH_ENCRYPT, true, "SO_BTH_ENCRYPT")?;
        }

        let mut addr = SockaddrBth {
            address_family: AF_BTH as u16,
            bt_addr: 0,
            service_class_id: options.guid,
            port,
        };
        let rc = unsafe {
            bind(
                listener.socket,
                &addr as *const SockaddrBth as *const u8,
                std::mem::size_of::<SockaddrBth>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            return Err(last_error("bind(AF_BTH)"));
        }

        // Learn which RFCOMM channel the stack picked.
        let mut len = std::mem::size_of::<SockaddrBth>() as i32;
        let rc = unsafe {
            getsockname(
                listener.socket,
                &mut addr as *mut SockaddrBth as *mut u8,
                &mut len,
            )
        };
        if rc == SOCKET_ERROR {
            return Err(last_error("getsockname"));
        }
        listener.registration.sockaddr.port = addr.port;

        if unsafe { listen(listener.socket, options.backlog.max(1)) } == SOCKET_ERROR {
            return Err(last_error("listen"));
        }

        if options.advertise {
            listener.registration.register()?;
        }
        Ok(listener)
    }

    fn set_bool_option(&self, name: i32, value: bool, label: &str) -> io::Result<()> {
        set_bool_option(self.socket, name, value, label)
    }

    /// RFCOMM channel the service is reachable on.
    pub fn channel(&self) -> u32 {
        self.registration.channel()
    }

    /// Service class UUID that was advertised.
    pub fn guid(&self) -> Guid {
        self.guid
    }

    /// Block until a remote device connects.
    pub fn accept(&self) -> io::Result<BluetoothStream> {
        let mut addr = SockaddrBth {
            address_family: AF_BTH as u16,
            bt_addr: 0,
            service_class_id: self.guid,
            port: 0,
        };
        let mut len = std::mem::size_of::<SockaddrBth>() as i32;
        let socket = unsafe {
            accept(
                self.socket,
                &mut addr as *mut SockaddrBth as *mut u8,
                &mut len,
            )
        };
        if socket == INVALID_SOCKET {
            return Err(last_error("accept"));
        }
        let bt_addr = addr.bt_addr;
        let peer = format_bt_addr(bt_addr);
        Ok(BluetoothStream {
            handle: Arc::new(SocketHandle { socket }),
            peer,
        })
    }

    pub fn peer_address(&self) -> Option<u64> {
        let mut addr = SockaddrBth {
            address_family: AF_BTH as u16,
            bt_addr: 0,
            service_class_id: self.guid,
            port: 0,
        };
        let mut len = std::mem::size_of::<SockaddrBth>() as i32;
        let rc = unsafe {
            getsockname(
                self.socket,
                &mut addr as *mut SockaddrBth as *mut u8,
                &mut len,
            )
        };
        if rc == SOCKET_ERROR {
            return None;
        }
        Some(addr.bt_addr)
    }

    /// 立刻注销 SDP 记录并关闭监听套接字，让阻塞中的 `accept()` 返回错误。
    ///
    /// `Drop` 会做同样的事，所以重复调用是安全的（内部用 `closed` 保证只做一次）。
    /// 优雅退出用得上：Ctrl+C 时先关监听，`accept()` 立刻返回，主循环就能正常收尾。
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.registration.deregister();
            unsafe {
                shutdown(self.socket, SHUT_RDWR);
                closesocket(self.socket);
            }
        }
    }
}

impl Drop for BluetoothListener {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// outbound connections
// ---------------------------------------------------------------------------

fn set_bool_option(socket: Socket, name: i32, value: bool, label: &str) -> io::Result<()> {
    let raw: u32 = if value { 1 } else { 0 };
    let rc = unsafe {
        setsockopt(
            socket,
            SOL_RFCOMM,
            name,
            &raw as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(last_error(&format!("setsockopt({label})")));
    }
    Ok(())
}

/// Parse `AA:BB:CC:DD:EE:FF` (or `AABBCCDDEEFF`) into a Bluetooth address.
pub fn parse_bt_addr(s: &str) -> Result<u64, String> {
    let hex: String = s
        .chars()
        .filter(|c| *c != ':' && *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "{s:?} is not a Bluetooth address; expected AA:BB:CC:DD:EE:FF"
        ));
    }
    u64::from_str_radix(&hex, 16).map_err(|e| e.to_string())
}

/// Options for an outgoing RFCOMM connection.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Remote radio address.
    pub peer: u64,
    /// Service class UUID. Windows resolves the RFCOMM channel for this UUID
    /// over SDP when `channel` is zero.
    pub guid: Guid,
    /// Require an authenticated (paired) link.
    pub authenticate: bool,
    /// Require an encrypted link.
    pub encrypt: bool,
    /// Connect straight to this RFCOMM channel, skipping SDP entirely.
    pub channel: u32,
}

/// Open an RFCOMM connection to a remote device.
pub fn connect(options: &ConnectOptions) -> io::Result<BluetoothStream> {
    start_winsock()?;

    let socket = unsafe { socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM) };
    if socket == INVALID_SOCKET {
        return Err(last_error("socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM)"));
    }

    let setup = (|| -> io::Result<()> {
        if options.authenticate {
            set_bool_option(socket, SO_BTH_AUTHENTICATE, true, "SO_BTH_AUTHENTICATE")?;
        }
        if options.encrypt {
            set_bool_option(socket, SO_BTH_ENCRYPT, true, "SO_BTH_ENCRYPT")?;
        }
        Ok(())
    })();
    if let Err(e) = setup {
        unsafe { closesocket(socket) };
        return Err(e);
    }

    let addr = SockaddrBth {
        address_family: AF_BTH as u16,
        bt_addr: options.peer,
        service_class_id: options.guid,
        port: options.channel,
    };
    // Port 0 tells the stack to look the channel up over SDP using the service
    // class UUID. This can take a few seconds: it pages the remote device.
    let rc = unsafe {
        wsa_connect(
            socket,
            &addr as *const SockaddrBth as *const u8,
            std::mem::size_of::<SockaddrBth>() as i32,
        )
    };
    if rc == SOCKET_ERROR {
        let code = unsafe { WSAGetLastError() };
        unsafe { closesocket(socket) };
        let hint = match code {
            WSAETIMEDOUT | WSAEHOSTDOWN => {
                " (the device did not answer; is it on, in range, and paired?)"
            }
            WSAECONNREFUSED => {
                " (the device is reachable but nothing is listening on that service)"
            }
            WSAECONNRESET | WSAECONNABORTED | WSAENETRESET => " (the link dropped)",
            _ => "",
        };
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("Bluetooth connect failed with Winsock error {code}{hint}"),
        ));
    }

    Ok(BluetoothStream {
        handle: Arc::new(SocketHandle { socket }),
        peer: format_bt_addr(options.peer),
    })
}

// ---------------------------------------------------------------------------
// SDP queries (used by `bsh-client --bt-discover`)
// ---------------------------------------------------------------------------

/// WSAQUERYSET query flags.
const LUP_RETURN_NAME: u32 = 0x0010;
const LUP_RETURN_TYPE: u32 = 0x0008;
const LUP_RETURN_COMMENT: u32 = 0x0080;
const LUP_RETURN_ADDR: u32 = 0x0100;
const LUP_FLUSHCACHE: u32 = 0x1000;
const WSAEFAULT: i32 = 10014;
const WSA_E_NO_MORE: i32 = 10110;
const WSASERVICE_NOT_FOUND: i32 = 10108;
const WSATYPE_NOT_FOUND: i32 = 10109;

/// One service record returned by an SDP query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceRecord {
    pub name: String,
    pub comment: String,
    pub service_class: Option<Guid>,
    /// RFCOMM channel the service listens on.
    pub channel: u32,
    /// Radio the record belongs to.
    pub address: u64,
}

/// Ask a radio (local or remote) which services it advertises.
///
/// Passing the local radio address queries the local SDP database, which is
/// exactly how "the record was published" can be told apart from "WSASetService
/// returned success".
///
/// Per the documented restrictions for `WSALookupServiceBegin` with `NS_BTH`:
/// `dwNumberOfCsAddrs` must be **0**, `lpszContext` must be the address string
/// produced by `WSAAddressToString`, and `lpServiceClassId` scopes the search.
/// Loopback RFCOMM connections are not supported, but local SDP queries are.
pub fn query_services(
    peer: u64,
    service_class: Option<Guid>,
    timeout: std::time::Duration,
) -> io::Result<Vec<ServiceRecord>> {
    start_winsock()?;

    let context = address_to_string(peer)?;
    let mut context_wide = wide(&context);
    let mut class_storage = service_class;

    let mut query = Box::new(WsaQuerySetW {
        dw_size: std::mem::size_of::<WsaQuerySetW>() as u32,
        lpsz_service_instance_name: std::ptr::null_mut(),
        lp_service_class_id: match class_storage.as_mut() {
            Some(g) => g as *mut Guid,
            None => std::ptr::null_mut(),
        },
        lp_version: std::ptr::null_mut(),
        lpsz_comment: std::ptr::null_mut(),
        dw_name_space: NS_BTH,
        lp_ns_provider_id: std::ptr::null_mut(),
        lpsz_context: context_wide.as_mut_ptr(),
        dw_number_of_protocols: 0,
        lpafp_protocols: std::ptr::null_mut(),
        lpsz_query_string: std::ptr::null_mut(),
        dw_number_of_cs_addrs: 0,
        lpcsa_buffer: std::ptr::null_mut(),
        dw_output_flags: 0,
        lp_blob: std::ptr::null_mut(),
    });

    let flags =
        LUP_RETURN_NAME | LUP_RETURN_TYPE | LUP_RETURN_COMMENT | LUP_RETURN_ADDR | LUP_FLUSHCACHE;
    let mut handle: *mut core::ffi::c_void = std::ptr::null_mut();
    let rc = unsafe { WSALookupServiceBeginW(&mut *query as *mut WsaQuerySetW, flags, &mut handle) };
    if rc == SOCKET_ERROR {
        let code = unsafe { WSAGetLastError() };
        if code == WSASERVICE_NOT_FOUND || code == WSATYPE_NOT_FOUND {
            return Ok(Vec::new());
        }
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("WSALookupServiceBegin(NS_BTH) failed with Winsock error {code}"),
        ));
    }

    let mut records = Vec::new();
    let mut buffer = vec![0u8; 4096];
    let started = std::time::Instant::now();

    loop {
        if started.elapsed() > timeout {
            break;
        }
        let mut length = buffer.len() as u32;
        let results = buffer.as_mut_ptr() as *mut WsaQuerySetW;
        unsafe {
            (*results).dw_size = length;
            (*results).dw_name_space = NS_BTH;
        }
        let rc = unsafe { WSALookupServiceNextW(handle, flags, &mut length, results) };
        if rc == SOCKET_ERROR {
            let code = unsafe { WSAGetLastError() };
            if code == WSA_E_NO_MORE || code == WSASERVICE_NOT_FOUND {
                break;
            }
            if code == WSAEFAULT && (length as usize) > buffer.len() {
                buffer.resize(length as usize, 0);
                continue;
            }
            unsafe { WSALookupServiceEnd(handle) };
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("WSALookupServiceNext failed with Winsock error {code}"),
            ));
        }

        let results = unsafe { &*results };
        let mut record = ServiceRecord {
            name: wide_to_string(results.lpsz_service_instance_name),
            comment: wide_to_string(results.lpsz_comment),
            service_class: if results.lp_service_class_id.is_null() {
                None
            } else {
                Some(unsafe { *results.lp_service_class_id })
            },
            channel: 0,
            address: peer,
        };
        if !results.lpcsa_buffer.is_null() && results.dw_number_of_cs_addrs > 0 {
            let info = unsafe { &*results.lpcsa_buffer };
            // LUP_RETURN_ADDR fills the address to connect to, which is the
            // remote slot; the local slot is used by some providers.
            for candidate in [info.remote_addr.lp_sockaddr, info.local_addr.lp_sockaddr] {
                if candidate.is_null() {
                    continue;
                }
                let addr = unsafe { &*candidate };
                let port = addr.port;
                if port != 0 {
                    record.channel = port;
                    let bt = addr.bt_addr;
                    if bt != 0 {
                        record.address = bt;
                    }
                    break;
                }
            }
        }
        records.push(record);
    }

    unsafe { WSALookupServiceEnd(handle) };
    Ok(records)
}

/// The address string form Windows expects for `lpszContext`.
fn address_to_string(peer: u64) -> io::Result<String> {
    start_winsock()?;
    let addr = SockaddrBth {
        address_family: AF_BTH as u16,
        bt_addr: peer,
        service_class_id: Guid::default(),
        port: 0,
    };
    let mut buf = vec![0u16; 128];
    let mut len: u32 = buf.len() as u32;
    let rc = unsafe {
        WSAAddressToStringW(
            &addr as *const SockaddrBth as *mut u8,
            std::mem::size_of::<SockaddrBth>() as u32,
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(last_error("WSAAddressToString(AF_BTH)"));
    }
    buf.truncate(len as usize);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    Ok(String::from_utf16_lossy(&buf))
}

/// Read a NUL terminated UTF-16 string.
fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
            if len > 4096 {
                break;
            }
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

// ---------------------------------------------------------------------------
// stream
// ---------------------------------------------------------------------------

struct SocketHandle {
    socket: Socket,
}

impl Drop for SocketHandle {
    fn drop(&mut self) {
        unsafe {
            shutdown(self.socket, SHUT_RDWR);
            closesocket(self.socket);
        }
    }
}

/// One accepted RFCOMM connection. Cheap to clone: all clones share the socket.
#[derive(Clone)]
pub struct BluetoothStream {
    handle: Arc<SocketHandle>,
    peer: String,
}

impl BluetoothStream {
    pub fn peer(&self) -> &str {
        &self.peer
    }

    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        // SO_RCVTIMEO takes milliseconds as a DWORD on Winsock.
        let millis: u32 = match timeout {
            Some(d) => d.as_millis().min(u32::MAX as u128) as u32,
            None => 0,
        };
        let rc = unsafe {
            setsockopt(
                self.handle.socket,
                SOL_SOCKET,
                SO_RCVTIMEO,
                &millis as *const u32 as *const u8,
                std::mem::size_of::<u32>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            return Err(last_error("setsockopt(SO_RCVTIMEO)"));
        }
        Ok(())
    }

    /// Switch between blocking and non-blocking reads.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        let mut value: u32 = if nonblocking { 1 } else { 0 };
        let rc = unsafe { ioctlsocket(self.handle.socket, FIONBIO, &mut value) };
        if rc == SOCKET_ERROR {
            return Err(last_error("ioctlsocket(FIONBIO)"));
        }
        Ok(())
    }
}

impl Read for BluetoothStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let rc = unsafe {
            recv(
                self.handle.socket,
                buf.as_mut_ptr(),
                buf.len().min(i32::MAX as usize) as i32,
                0,
            )
        };
        if rc > 0 {
            return Ok(rc as usize);
        }
        if rc == 0 {
            // The peer closed the connection cleanly.
            return Ok(0);
        }
        let code = unsafe { WSAGetLastError() };
        if code == WSAEWOULDBLOCK {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Bluetooth read timed out",
            ));
        }
        if code == WSAETIMEDOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Bluetooth read timed out",
            ));
        }
        Err(last_error("recv"))
    }
}

impl Write for BluetoothStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // RFCOMM send() takes at most the negotiated MTU; loop until done.
        let mut written = 0usize;
        while written < buf.len() {
            let rc = unsafe {
                send(
                    self.handle.socket,
                    buf[written..].as_ptr(),
                    (buf.len() - written).min(i32::MAX as usize) as i32,
                    0,
                )
            };
            if rc > 0 {
                written += rc as usize;
                continue;
            }
            let code = unsafe { WSAGetLastError() };
            if code == WSAEWOULDBLOCK {
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            }
            if written > 0 {
                // Partial write: report what got through.
                return Ok(written);
            }
            return Err(last_error("send"));
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        // RFCOMM has no user visible buffering to flush.
        Ok(())
    }
}

pub fn format_bt_addr(addr: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (addr >> 40) & 0xFF,
        (addr >> 32) & 0xFF,
        (addr >> 24) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 8) & 0xFF,
        addr & 0xFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_parsing_round_trips() {
        let g = Guid::parse("00001101-0000-1000-8000-00805f9b34fb").unwrap();
        assert_eq!(g.to_string_canonical(), "00001101-0000-1000-8000-00805f9b34fb");
        assert_eq!(g.bluetooth_short_id(), Some(0x1101));
    }

    #[test]
    fn guid_parsing_rejects_bad_input() {
        assert!(Guid::parse("").is_err());
        assert!(Guid::parse("00001101-0000-1000-8000-00805f9b34f").is_err());
        assert!(Guid::parse("zzzz1101-0000-1000-8000-00805f9b34fb").is_err());
    }

    #[test]
    fn custom_uuids_have_no_short_form() {
        let g = Guid::parse("7f3a9c21-4d5e-4f6a-9b8c-1d2e3f405162").unwrap();
        assert_eq!(g.bluetooth_short_id(), None);
    }

    #[test]
    fn addresses_are_formatted_like_bluetooth_does() {
        assert_eq!(format_bt_addr(0x0011_2233_4455), "00:11:22:33:44:55");
        assert_eq!(format_bt_addr(0xAABB_CCDD_EEFF), "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn bluetooth_addresses_parse_in_every_common_spelling() {
        let expected = 0xAABB_CCDD_EEFFu64;
        assert_eq!(parse_bt_addr("AA:BB:CC:DD:EE:FF").unwrap(), expected);
        assert_eq!(parse_bt_addr("aa:bb:cc:dd:ee:ff").unwrap(), expected);
        assert_eq!(parse_bt_addr("AABBCCDDEEFF").unwrap(), expected);
        assert_eq!(parse_bt_addr("aa-bb-cc-dd-ee-ff").unwrap(), expected);
        assert!(parse_bt_addr("").is_err());
        assert!(parse_bt_addr("AA:BB:CC:DD:EE").is_err());
        assert!(parse_bt_addr("zz:bb:cc:dd:ee:ff").is_err());
    }

    #[test]
    fn winsock_initialises() {
        start_winsock().expect("WSAStartup");
        start_winsock().expect("WSAStartup is idempotent");
    }

    #[test]
    fn bluetooth_addresses_render_to_the_string_windows_expects() {
        // WSAAddressToString needs no radio, so this always runs.
        let text = address_to_string(0xAABB_CCDD_EEFF).expect("WSAAddressToString");
        let normalised = text.to_ascii_lowercase().replace(['(', ')', ':'], "");
        assert!(
            normalised.contains("aabbccddeeff"),
            "unexpected address string {text:?}"
        );
    }

    #[test]
    fn a_query_for_an_unreachable_device_fails_but_does_not_panic() {
        // 11:22:33:44:55:66 is not a real device; the call must return either an
        // error or an empty list, never hang or panic.
        match query_services(
            0x1122_3344_5566,
            Some(Guid::parse(DEFAULT_SERVICE_UUID).unwrap()),
            std::time::Duration::from_secs(2),
        ) {
            Ok(records) => assert!(records.is_empty(), "{records:?}"),
            Err(e) => {
                let text = e.to_string();
                assert!(text.contains("Winsock error"), "{text}");
            }
        }
    }

    #[test]
    fn binding_without_a_radio_fails_with_a_helpful_message() {
        // This development machine has no Bluetooth adapter, so this documents
        // the failure mode rather than asserting a successful bind.
        let options = ListenerOptions {
            advertise: false,
            authenticate: false,
            ..Default::default()
        };
        match BluetoothListener::bind(&options) {
            Ok(listener) => {
                // A machine with a radio landed here; the socket must be sane.
                assert!(listener.channel() > 0);
            }
            Err(e) => {
                let text = e.to_string();
                assert!(
                    text.contains("Bluetooth") || text.contains("Winsock"),
                    "unhelpful error: {text}"
                );
            }
        }
    }
}
