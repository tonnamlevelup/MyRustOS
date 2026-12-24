// net.rs — ระบบเครือข่าย (network stack) ทั้งชุด: Ethernet → ARP/IPv4 → ICMP/UDP/TCP → DHCP/DNS
//
// แนวคิด OS: เน็ตทำงานเป็น "ชั้น" ซ้อนกันเหมือนซองจดหมายซ้อนซอง
//   [Ethernet: MAC ปลายทาง/ต้นทาง] [IPv4: IP ปลายทาง/ต้นทาง] [TCP: พอร์ต, เลขลำดับ] [ข้อมูลจริง เช่น HTTP]
// ตอนส่งเราห่อทีละชั้นจากในออกนอก ตอนรับแกะทีละชั้นจากนอกเข้าใน แต่ละชั้นดูแค่หัวของตัวเอง
//
// - Ethernet: ส่งในวง LAN เดียวกัน ใช้ที่อยู่ MAC (เลขประจำการ์ด 6 ไบต์)
// - ARP: ถามในวง LAN ว่า "ใครเป็นเจ้าของ IP นี้ ขอ MAC หน่อย"
// - IPv4: ที่อยู่ระดับอินเทอร์เน็ต 4 ไบต์ เช่น 10.0.2.15 ส่งข้ามเครือข่ายผ่าน "gateway" (เราเตอร์)
// - ICMP: ข้อความควบคุม เช่น ping (echo request/reply)
// - UDP: ส่งก้อนข้อมูลเดี่ยว ๆ ไม่รับประกันว่าถึง (ใช้กับ DHCP, DNS)
// - TCP: ท่อส่งข้อมูลที่ "ถึงครบและเรียงลำดับ" ใช้เลขลำดับ (sequence number) + ตอบรับ (ACK)
//   ก้อนไหนหายก็ส่งใหม่ (retransmit) ใช้กับเว็บ
// - DHCP: ขอ IP อัตโนมัติจากเราเตอร์ตอนเปิดเครื่อง
// - DNS: แปลงชื่อ (example.com) เป็น IP
//
// ใน QEMU (-nic user) เครือข่ายจำลองมีเราเตอร์ 10.0.2.2, DNS 10.0.2.3 และเราจะได้ IP 10.0.2.15
// QEMU ส่งต่อข้อมูลออกอินเทอร์เน็ตจริงผ่าน Windows ให้

use crate::nic::Nic;
use crate::spin::SpinLock;
use crate::tasks;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

// ---------- ที่อยู่ IP ----------

#[path = "net6.rs"]
mod v6;
use v6::{ETHERTYPE_IPV6, V6};

// enum ที่แต่ละแบบพกข้อมูลขนาดต่างกัน: ที่อยู่เป็น IPv4 (4 ไบต์) หรือ IPv6 (16 ไบต์) อย่างใดอย่างหนึ่ง
// ส่วนที่ไม่สนว่าเป็นแบบไหน (TCP, UDP, DNS) ส่งต่อค่านี้ไปได้เลย
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ip {
    V4([u8; 4]),
    V6([u8; 16]),
}

impl Ip {
    pub const ZERO: Ip = Ip::V4([0, 0, 0, 0]);
    pub const ZERO6: Ip = Ip::V6([0; 16]);
    pub const BROADCAST: Ip = Ip::V4([255, 255, 255, 255]);
    pub const LOCAL: Ip = Ip::V4([127, 0, 0, 1]);
    pub const LOCAL6: Ip = Ip::V6([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

    pub fn is_v6(self) -> bool {
        matches!(self, Ip::V6(_))
    }

    pub fn is_zero(self) -> bool {
        self == Ip::ZERO || self == Ip::ZERO6
    }

    // ::ffff:1.2.3.4 = ที่อยู่ IPv4 ที่เขียนในรูป IPv6 (โปรแกรมที่ใช้ socket แบบ IPv6 อย่างเดียวคุยกับ IPv4 ด้วยวิธีนี้)
    pub fn from_v6(b: [u8; 16]) -> Ip {
        if b[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF] { Ip::V4([b[12], b[13], b[14], b[15]]) } else { Ip::V6(b) }
    }

    pub fn as_v6(self) -> [u8; 16] {
        match self {
            Ip::V6(b) => b,
            Ip::V4(b) => core::net::Ipv4Addr::from(b).to_ipv6_mapped().octets(),
        }
    }

    // 4 ไบต์สำหรับส่วนที่เป็นเรื่องของ IPv4 ล้วน ๆ (ARP, DHCP)
    fn four(self) -> [u8; 4] {
        if let Ip::V4(b) = self { b } else { [0; 4] }
    }

    // 127.x.x.x = "เครื่องนี้เอง" (loopback) ข้อมูลไม่ออกไปที่สาย
    pub fn is_local(self) -> bool {
        match self {
            Ip::V4(b) => b[0] == 127,
            Ip::V6(_) => self == Ip::LOCAL6, // ::1
        }
    }

    // แปลงข้อความ "1.2.3.4", "2001:db8::1" หรือ "[2001:db8::1]" (แบบใน URL) เป็น Ip (ไม่ใช่รูปแบบนี้ → None)
    pub fn parse(text: &str) -> Option<Ip> {
        if text.contains(':') {
            let text = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')).unwrap_or(text);
            let text = text.split('%').next().unwrap_or(text); // fe80::1%eth0: มีการ์ดเดียว ไม่ต้องดูชื่อ
            return text.parse::<core::net::Ipv6Addr>().ok().map(|a| Ip::from_v6(a.octets()));
        }
        let mut bytes = [0u8; 4];
        let mut parts = text.split('.');
        for byte in bytes.iter_mut() {
            *byte = parts.next()?.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(Ip::V4(bytes))
    }

    fn same_subnet(self, other: Ip, mask: Ip) -> bool {
        let (a, b, m) = (self.four(), other.four(), mask.four());
        (0..4).all(|i| a[i] & m[i] == b[i] & m[i])
    }
}

impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Ip::V4(b) => write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3]),
            Ip::V6(b) => write!(f, "{}", core::net::Ipv6Addr::from(b)),
        }
    }
}

pub struct Mac(pub [u8; 6]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}

const BROADCAST_MAC: [u8; 6] = [0xFF; 6];
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

const MSS: usize = 1460; // ข้อมูล TCP สูงสุดต่อก้อน (1500 - หัว IP 20 - หัว TCP 20)

// หัวของ IPv6 ยาว 40 ไบต์ ข้อมูลต่อก้อนจึงน้อยลง 20
fn mss_for(ip: Ip) -> usize {
    if ip.is_v6() { MSS - 20 } else { MSS }
}

const RX_WINDOW: usize = 32 * 1024; // รับข้อมูลค้างไว้ได้เท่านี้ (บอกฝั่งโน้นว่าส่งมาได้อีกเท่าไร)
const MAX_SEND_BUFFER: usize = 64 * 1024;

// อ่านเลข 2/4 ไบต์แบบ "big endian" (ไบต์สำคัญมาก่อน) ซึ่งเป็นลำดับมาตรฐานของเครือข่าย
// x86 เก็บแบบ little endian จึงต้องกลับลำดับเอง
fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

// checksum แบบอินเทอร์เน็ต: บวกทีละ 16 บิต เอาส่วนที่ล้นวนกลับมาบวก แล้วกลับบิต
// ผู้รับคำนวณซ้ำ ถ้าข้อมูลเพี้ยนระหว่างทางผลจะไม่ตรง
fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    let mut odd: Option<u8> = None; // ไบต์ค้างจากท่อนก่อน (ท่อนความยาวคี่)
    for part in parts {
        for &byte in part.iter() {
            match odd.take() {
                Some(high) => sum += u16::from_be_bytes([high, byte]) as u32,
                None => odd = Some(byte),
            }
        }
    }
    if let Some(high) = odd {
        sum += (high as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

// เปรียบเทียบเลขลำดับ TCP ที่วนกลับได้ (หลัง 4294967295 คือ 0) ด้วยการลบแล้วดูเครื่องหมาย
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn seq_le(a: u32, b: u32) -> bool {
    a == b || seq_lt(a, b)
}

// ---------- TCP ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TcpState {
    SynSent,     // ส่ง SYN ไปแล้ว รอตอบ
    SynReceived, // มีคนขอเชื่อมต่อเข้ามา เราตอบ SYN+ACK แล้ว รอเขายืนยัน
    Established, // เชื่อมต่อแล้ว ส่ง/รับข้อมูลได้
    Closed,      // จบแล้ว (ฝั่งโน้นปิดครบ หรือ reset หรือหมดเวลา)
}

const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x02;
const FLAG_RST: u8 = 0x04;
const FLAG_PSH: u8 = 0x08;
const FLAG_ACK: u8 = 0x10;

struct Tcp {
    id: u32,
    local_ip: Ip,
    local_port: u16,
    remote_ip: Ip,
    remote_port: u16,
    state: TcpState,
    error: Option<&'static str>,
    // ฝั่งส่ง: tx เก็บข้อมูลตั้งแต่ snd_una (ส่งแล้วแต่ยังไม่ได้รับ ACK + ยังไม่ได้ส่ง)
    snd_una: u32, // ไบต์แรกที่ฝั่งโน้นยังไม่ตอบรับ
    snd_nxt: u32, // ไบต์ถัดไปที่จะส่ง
    tx: Vec<u8>,
    peer_window: u32,
    peer_mss: usize,
    // ฝั่งรับ
    rcv_nxt: u32, // ไบต์ถัดไปที่เรารอรับ
    rx: Vec<u8>,  // ข้อมูลที่รับแล้ว รอโปรแกรมมาอ่าน
    advertised: usize,
    // ปิดการเชื่อมต่อ
    want_fin: bool,     // โปรแกรมสั่งปิดแล้ว (ส่งข้อมูลหมดแล้วค่อยส่ง FIN)
    fin_sent: bool,
    fin_acked: bool,
    fin_received: bool, // ฝั่งโน้นส่งครบแล้ว (อ่านหมดแล้วได้ EOF)
    app_closed: bool,   // โปรแกรมเลิกใช้ socket แล้ว ลบทิ้งได้เมื่อปิดเสร็จ
    // ส่งใหม่เมื่อไม่ได้ ACK ทันเวลา
    retransmit_at: u64,
    retries: u32,
    closed_at: u64,
    listener: u32, // มาจากช่องฟังไหน และยังไม่มีโปรแกรมมารับ (0 = มีเจ้าของแล้ว)
}

impl Tcp {
    fn new(id: u32, (local_ip, local_port): (Ip, u16), (remote_ip, remote_port): (Ip, u16), state: TcpState) -> Tcp {
        let iss = crate::random::u32(); // เลขลำดับเริ่มต้นแบบสุ่ม (กันคนอื่นเดาแล้วแทรกข้อมูล)
        Tcp {
            id,
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            state,
            error: None,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            tx: Vec::new(),
            peer_window: 0,
            peer_mss: 536,
            rcv_nxt: 0,
            rx: Vec::new(),
            advertised: RX_WINDOW,
            want_fin: false,
            fin_sent: false,
            fin_acked: false,
            fin_received: false,
            app_closed: false,
            retransmit_at: now() + retransmit_delay(0),
            retries: 0,
            closed_at: 0,
            listener: 0,
        }
    }
}

// พอร์ตที่เปิดไว้รับจากใครบ้าง
#[derive(Clone, Copy)]
pub struct Audience {
    pub v4: bool,
    pub v6: bool,
    pub local_only: bool, // ฟังที่ 127.0.0.1 หรือ ::1 = รับเฉพาะโปรแกรมในเครื่องนี้
}

impl Audience {
    fn accepts(self, ip: Ip) -> bool {
        (if ip.is_v6() { self.v6 } else { self.v4 }) && (!self.local_only || ip.is_local())
    }

    // สองโปรแกรมใช้พอร์ตเดียวกันได้ ถ้าอันหนึ่งรับแต่ IPv4 อีกอันรับแต่ IPv6
    fn overlaps(self, other: Audience) -> bool {
        self.v4 && other.v4 || self.v6 && other.v6
    }
}

// พอร์ตที่มีโปรแกรมรอรับสาย (server) สายที่ต่อติดแล้วรออยู่ใน sockets โดยมี listener = id นี้
struct Listening {
    id: u32,
    port: u16,
    from: Audience,
    backlog: usize,   // สายที่ค้างรอได้
}

// พอร์ต UDP ที่โปรแกรมเปิดไว้
struct UdpPort {
    id: u32,
    port: u16,
    from: Audience,
    inbox: VecDeque<(Ip, u16, Vec<u8>)>,
}

// ---------- ตัว stack ----------

pub struct UdpPacket {
    pub src: Ip,
    pub dst_port: u16,
    pub data: Vec<u8>,
}

pub struct Stack {
    nic: Nic,
    mac: [u8; 6],
    pub ip: Ip,
    pub netmask: Ip,
    pub gateway: Ip,
    pub dns: Ip,
    arp: Vec<(Ip, [u8; 6])>,
    udp_inbox: Vec<UdpPacket>,
    pings: Vec<(u16, u16)>, // ping ที่ได้คำตอบแล้ว (id, ลำดับ)
    sockets: Vec<Tcp>,
    listening: Vec<Listening>,
    udp_ports: Vec<UdpPort>,
    loopback: VecDeque<Vec<u8>>,       // ก้อน IP ที่ส่งหาตัวเอง รอวนกลับเข้าทางรับ
    unrouted: Vec<(u64, Ip, Ip, Vec<u8>)>, // ก้อน UDP ที่รอรู้ MAC ก่อน (หมดอายุเมื่อไร, จาก, ถึง, เนื้อหา)
    next_socket: u32,
    next_port: u16,
    ip_id: u16,
    dns_cache: Vec<(String, Vec<Ip>)>,
    v6: V6,
    dns_override: Option<Ip>,
    card: &'static str,
    link: bool,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

pub static NET: SpinLock<Option<Stack>> = SpinLock::new(None);

// สถานะรวมของเครือข่าย (ให้คำสั่ง ifconfig, browser และ UI ดู)
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,  // ยังไม่ได้เช็กการ์ด
    NoCard,    // ไม่มีการ์ดแลนที่เรารู้จัก
    Disabled,  // ผู้ใช้กด Disconnect
    NoCable,   // การ์ดบอกว่าไม่มีสัญญาณ (สายแลนไม่ได้เสียบ)
    NoAddress, // กำลังขอ IP (DHCP)
    Ready,     // ใช้เน็ตได้
}

impl Status {
    pub fn text(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::NoCard => "no network card",
            Status::Disabled => "disconnected",
            Status::NoCable => "cable unplugged",
            Status::NoAddress => "connecting...",
            Status::Ready => "connected",
        }
    }
}

static STATUS: SpinLock<Status> = SpinLock::new(Status::Starting);
// ปุ่มจาก UI: ผู้ใช้อยากให้เชื่อมต่อไหม / ขอ IP ใหม่
static ENABLED: AtomicBool = AtomicBool::new(true);
static RENEW: AtomicBool = AtomicBool::new(false);
// ข่าวสำหรับแจ้งเตือนบนจอ (desktop มาหยิบไปแสดง)
static EVENTS: SpinLock<Vec<String>> = SpinLock::new(Vec::new());

pub fn status() -> Status {
    *STATUS.lock()
}

fn set_status(s: Status) {
    *STATUS.lock() = s;
}

fn event(text: String) {
    serial_println!("net: {}", text);
    let mut events = EVENTS.lock();
    if events.len() >= 8 {
        events.remove(0);
    }
    events.push(text);
}

// desktop เรียก: เอาข่าวทั้งหมดที่ค้างอยู่ (ไม่มี = Vec ว่าง)
pub fn take_events() -> Vec<String> {
    core::mem::take(&mut *EVENTS.lock())
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

// ขอ IP ใหม่ (เช่นย้ายไปเสียบเราเตอร์ตัวอื่น)
pub fn renew() {
    RENEW.store(true, Ordering::Relaxed);
}

const SETTINGS_FILE: &str = "network.cfg";

// ดิสก์เพิ่งถูกปลดล็อก: อ่านการตั้งค่าที่ตอนเปิดเครื่องยังอ่านไม่ได้
pub fn reload_settings() {
    let dns = { let _root = crate::tasks::AsUser::root(); load_dns_setting() };
    with_stack(|s| s.dns_override = dns);
}

// ตั้ง DNS เอง (None = ใช้ที่ DHCP ให้) แล้วจำลงไฟล์ network.cfg บนดิสก์
pub fn set_dns(dns: Option<Ip>) {
    with_stack(|s| {
        s.dns_override = dns;
        s.dns_cache.clear(); // คำตอบเก่ามาจาก DNS ตัวเดิม
    });
    // ใครที่นั่งอยู่หน้าเครื่องตั้งค่าเน็ตได้ (แบบ desktop ของ Linux) แต่ตัวไฟล์เป็นของระบบ
    let _root = crate::tasks::AsUser::root();
    let mut fs = crate::fs::FS.lock();
    match dns {
        Some(ip) => {
            let _ = fs.write(SETTINGS_FILE, alloc::format!("dns={}\n", ip).as_bytes(), false);
        }
        None => {
            let _ = fs.remove(SETTINGS_FILE);
        }
    }
}

fn load_dns_setting() -> Option<Ip> {
    let data = crate::fs::FS.lock().read(SETTINGS_FILE).ok()?;
    let text = core::str::from_utf8(&data).ok()?;
    text.lines().find_map(|line| line.strip_prefix("dns=")).and_then(|v| Ip::parse(v.trim()))
}

fn now() -> u64 {
    crate::pic::ticks()
}

impl Stack {
    // ---------- ส่ง ----------

    fn send_frame(&mut self, dst_mac: [u8; 6], ethertype: u16, payload: &[u8]) {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.extend_from_slice(&dst_mac);
        frame.extend_from_slice(&self.mac);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        if self.nic.send(&frame) {
            self.tx_packets += 1;
            self.tx_bytes += frame.len() as u64;
        }
    }

    // ส่งไปทางไหน: ปลายทางอยู่วงเดียวกับเรา → ส่งตรง, ไม่ใช่ → ส่งให้ gateway ส่งต่อ
    // ไม่มีทางไป (IPv6 ที่ยังไม่มีเราเตอร์) = ::
    fn next_hop(&self, dst: Ip) -> Ip {
        if let Ip::V6(b) = dst {
            return self.next_hop6(&b).map_or(Ip::ZERO6, Ip::V6);
        }
        if dst == Ip::BROADCAST || self.netmask == Ip::ZERO || dst.same_subnet(self.ip, self.netmask) {
            dst
        } else {
            self.gateway
        }
    }

    fn lookup_mac(&self, ip: Ip) -> Option<[u8; 6]> {
        if ip == Ip::BROADCAST {
            return Some(BROADCAST_MAC);
        }
        self.arp.iter().find(|(i, _)| *i == ip).map(|(_, mac)| *mac)
    }

    fn send_arp_request(&mut self, target: Ip) {
        if let Ip::V6(target) = target {
            return self.ask_neighbour(target);
        }
        let mut arp = [0u8; 28];
        arp[0..2].copy_from_slice(&1u16.to_be_bytes()); // ฮาร์ดแวร์ = Ethernet
        arp[2..4].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes()); // ถามเรื่อง IPv4
        arp[4] = 6; // ความยาว MAC
        arp[5] = 4; // ความยาว IP
        arp[6..8].copy_from_slice(&1u16.to_be_bytes()); // 1 = คำถาม
        arp[8..14].copy_from_slice(&self.mac);
        arp[14..18].copy_from_slice(&self.ip.four());
        arp[24..28].copy_from_slice(&target.four()); // MAC ปลายทางเว้น 0 ไว้ (ไม่รู้ จึงถาม)
        self.send_frame(BROADCAST_MAC, ETHERTYPE_ARP, &arp);
    }

    // ห่อหัว IPv4 แล้วส่ง คืน false ถ้ายังไม่รู้ MAC ของทางผ่าน (ส่งคำถาม ARP ไปแล้ว ให้ลองใหม่ทีหลัง)
    fn send_ip(&mut self, src: Ip, dst: Ip, protocol: u8, payload: &[u8]) -> bool {
        if let (Ip::V6(src), Ip::V6(dst)) = (src, dst) {
            return self.send_ip6(src, dst, protocol, 64, payload);
        }
        let to_self = self.is_self(dst);
        let hop = self.next_hop(dst);
        let mac = match self.lookup_mac(hop) {
            Some(mac) => mac,
            None if to_self => self.mac,
            None => {
                self.send_arp_request(hop);
                return false;
            }
        };
        let total = 20 + payload.len();
        let mut packet = Vec::with_capacity(total);
        packet.push(0x45); // เวอร์ชัน 4, หัวยาว 5 x 4 = 20 ไบต์
        packet.push(0); // ประเภทบริการ
        packet.extend_from_slice(&(total as u16).to_be_bytes());
        packet.extend_from_slice(&self.ip_id.to_be_bytes());
        self.ip_id = self.ip_id.wrapping_add(1);
        packet.extend_from_slice(&0x4000u16.to_be_bytes()); // ห้ามแบ่งก้อน (Don't Fragment)
        packet.push(64); // TTL: ผ่านเราเตอร์ได้ 64 ตัวก่อนถูกทิ้ง (กันวนไม่รู้จบ)
        packet.push(protocol);
        packet.extend_from_slice(&[0, 0]); // ช่อง checksum ใส่ทีหลัง
        packet.extend_from_slice(&src.four());
        packet.extend_from_slice(&dst.four());
        let sum = checksum(&[&packet[..20]]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        packet.extend_from_slice(payload);
        if to_self {
            if self.loopback.len() >= 512 {
                return false; // เต็ม: เหมือนก้อนหายกลางทาง TCP ส่งใหม่เอง
            }
            self.loopback.push_back(packet);
        } else {
            self.send_frame(mac, ETHERTYPE_IPV4, &packet);
        }
        true
    }

    fn is_self(&self, ip: Ip) -> bool {
        ip.is_local() || (ip == self.ip && ip != Ip::ZERO) || matches!(ip, Ip::V6(b) if self.is_self6(&b))
    }

    // ส่งหา dst เราใช้ชื่อ (IP) อะไร
    fn source_for(&self, dst: Ip) -> Ip {
        match dst {
            _ if self.is_self(dst) => dst,
            Ip::V4(_) => self.ip,
            Ip::V6(b) => self.source6(&b).map_or(Ip::ZERO6, Ip::V6),
        }
    }

    // มีที่อยู่และทางไปหา dst ไหม
    fn can_reach(&self, dst: Ip) -> bool {
        self.is_self(dst) || match dst {
            Ip::V4(_) => self.ip != Ip::ZERO,
            Ip::V6(b) => self.can_reach6(&b),
        }
    }

    // ก้อน UDP ที่ใส่ checksum แล้ว (IPv4 ใส่ 0 = ไม่ใช้ก็ได้ แต่ IPv6 บังคับ เพราะหัวของมันไม่มี checksum)
    fn udp_bytes(&self, src: Ip, src_port: u16, dst: Ip, dst_port: u16, data: &[u8]) -> Vec<u8> {
        let mut udp = Vec::with_capacity(8 + data.len());
        for v in [src_port, dst_port, 8 + data.len() as u16, 0] {
            udp.extend_from_slice(&v.to_be_bytes());
        }
        udp.extend_from_slice(data);
        if dst.is_v6() {
            let sum = checksum(&[pseudo_header(src, dst, PROTO_UDP, udp.len()).bytes(), &udp]);
            udp[6..8].copy_from_slice(&(if sum == 0 { 0xFFFF } else { sum }).to_be_bytes());
        }
        udp
    }

    fn send_udp(&mut self, src_port: u16, dst: Ip, dst_port: u16, data: &[u8]) -> bool {
        let src = self.source_for(dst);
        let udp = self.udp_bytes(src, src_port, dst, dst_port, data);
        self.send_ip(src, dst, PROTO_UDP, &udp)
    }

    fn send_ping(&mut self, dst: Ip, id: u16, seq: u16) -> bool {
        if let Ip::V6(dst) = dst {
            return self.send_ping6(dst, id, seq);
        }
        let mut icmp = Vec::with_capacity(40);
        icmp.extend_from_slice(&[8, 0, 0, 0]); // type 8 = echo request
        icmp.extend_from_slice(&id.to_be_bytes());
        icmp.extend_from_slice(&seq.to_be_bytes());
        icmp.extend_from_slice(b"MyRustOS ping data 0123456789"); // ข้อมูลอะไรก็ได้ ฝั่งโน้นส่งกลับมาเหมือนเดิม
        let sum = checksum(&[&icmp]);
        icmp[2..4].copy_from_slice(&sum.to_be_bytes());
        self.send_ip(self.source_for(dst), dst, PROTO_ICMP, &icmp)
    }

    fn ephemeral_port(&mut self) -> u16 {
        // พอร์ตชั่วคราวฝั่งเรา 49152-65535 (ช่วงที่มาตรฐานกันไว้ให้)
        loop {
            self.next_port = if self.next_port >= 65535 { 49152 } else { self.next_port + 1 };
            let port = self.next_port;
            if !self.sockets.iter().any(|s| s.local_port == port) && !self.listening.iter().any(|l| l.port == port) && !self.udp_ports.iter().any(|u| u.port == port) {
                return port;
            }
        }
    }

    fn new_id(&mut self) -> u32 {
        self.next_socket += 1;
        self.next_socket - 1
    }

    // ปฏิเสธก้อน TCP ที่ไม่มีใครรับ: ฝั่งโน้นรู้ทันทีว่า "connection refused" ไม่ต้องรอจนหมดเวลา
    fn send_reset(&mut self, src: Ip, dst: Ip, tcp: &[u8], length: usize) {
        let flags = tcp[13];
        let (seq, ack, kind) = if flags & FLAG_ACK != 0 {
            (be32(tcp, 8), 0, FLAG_RST)
        } else {
            (0, be32(tcp, 4).wrapping_add(length as u32 + (flags & FLAG_SYN != 0) as u32), FLAG_RST | FLAG_ACK)
        };
        let mut reply = [0u8; 20];
        reply[0..2].copy_from_slice(&tcp[2..4]); // สลับพอร์ตต้นทาง/ปลายทาง
        reply[2..4].copy_from_slice(&tcp[0..2]);
        reply[4..8].copy_from_slice(&seq.to_be_bytes());
        reply[8..12].copy_from_slice(&ack.to_be_bytes());
        reply[12] = 5 << 4;
        reply[13] = kind;
        let sum = checksum(&[pseudo_header(src, dst, PROTO_TCP, 20).bytes(), &reply]);
        reply[16..18].copy_from_slice(&sum.to_be_bytes());
        self.send_ip(src, dst, PROTO_TCP, &reply);
    }

    // สร้างก้อน TCP: หัว 20 ไบต์ (+ ตัวเลือก MSS ตอน SYN) + ข้อมูล แล้วส่ง
    fn send_segment(&mut self, index: usize, flags: u8, seq: u32, data: &[u8]) -> bool {
        let s = &self.sockets[index];
        let window = RX_WINDOW.saturating_sub(s.rx.len()).min(65535) as u16;
        let mss = mss_for(s.remote_ip);
        let options: &[u8] = if flags & FLAG_SYN != 0 { &[2, 4, (mss >> 8) as u8, mss as u8] } else { &[] };
        let header_len = 20 + options.len();
        let mut tcp = Vec::with_capacity(header_len + data.len());
        tcp.extend_from_slice(&s.local_port.to_be_bytes());
        tcp.extend_from_slice(&s.remote_port.to_be_bytes());
        tcp.extend_from_slice(&seq.to_be_bytes());
        let ack = if flags & FLAG_ACK != 0 { s.rcv_nxt } else { 0 };
        tcp.extend_from_slice(&ack.to_be_bytes());
        tcp.push(((header_len / 4) as u8) << 4); // ความยาวหัว (หน่วย 4 ไบต์) อยู่ 4 บิตบน
        tcp.push(flags);
        tcp.extend_from_slice(&window.to_be_bytes());
        tcp.extend_from_slice(&[0, 0, 0, 0]); // checksum + urgent pointer
        tcp.extend_from_slice(options);
        tcp.extend_from_slice(data);
        // checksum ของ TCP คิดรวม "หัวเทียม" (IP ต้นทาง/ปลายทาง, โปรโตคอล, ความยาว) ด้วย
        let (local, remote) = (s.local_ip, s.remote_ip);
        let sum = checksum(&[pseudo_header(local, remote, PROTO_TCP, tcp.len()).bytes(), &tcp]);
        tcp[16..18].copy_from_slice(&sum.to_be_bytes());
        self.sockets[index].advertised = window as usize;
        self.send_ip(local, remote, PROTO_TCP, &tcp)
    }

    fn send_ack(&mut self, index: usize) {
        let seq = self.sockets[index].snd_nxt;
        self.send_segment(index, FLAG_ACK, seq, &[]);
    }

    // ---------- รับ ----------

    fn handle_frame(&mut self, frame: &[u8]) {
        if frame.len() < 14 {
            return;
        }
        self.rx_packets += 1;
        self.rx_bytes += frame.len() as u64;
        let payload = &frame[14..];
        match be16(frame, 12) {
            ETHERTYPE_ARP => self.handle_arp(payload),
            ETHERTYPE_IPV4 => self.handle_ipv4(payload, false),
            ETHERTYPE_IPV6 => self.handle_ipv6(payload, false),
            _ => {}
        }
    }

    fn handle_arp(&mut self, arp: &[u8]) {
        if arp.len() < 28 {
            return;
        }
        let op = be16(arp, 6);
        let mut sender_mac = [0u8; 6];
        sender_mac.copy_from_slice(&arp[8..14]);
        let sender_ip = Ip::V4([arp[14], arp[15], arp[16], arp[17]]);
        let target_ip = Ip::V4([arp[24], arp[25], arp[26], arp[27]]);
        if sender_ip != Ip::ZERO {
            self.learn(sender_ip, sender_mac);
        }
        // มีคนถามหา IP ของเรา → ตอบ
        if op == 1 && target_ip == self.ip && self.ip != Ip::ZERO {
            let mut reply = [0u8; 28];
            reply[..8].copy_from_slice(&arp[..8]);
            reply[6..8].copy_from_slice(&2u16.to_be_bytes()); // 2 = คำตอบ
            reply[8..14].copy_from_slice(&self.mac);
            reply[14..18].copy_from_slice(&self.ip.four());
            reply[18..24].copy_from_slice(&sender_mac);
            reply[24..28].copy_from_slice(&sender_ip.four());
            self.send_frame(sender_mac, ETHERTYPE_ARP, &reply);
        }
    }

    // จำไว้ว่า IP นี้มี MAC นี้ (ARP cache ของ IPv4 และเพื่อนบ้านของ IPv6 อยู่ตารางเดียวกัน)
    fn learn(&mut self, ip: Ip, mac: [u8; 6]) {
        if mac[0] & 1 != 0 {
            return; // MAC ของกลุ่ม ไม่ใช่ของเครื่องใดเครื่องหนึ่ง
        }
        if let Some(entry) = self.arp.iter_mut().find(|(i, _)| *i == ip) {
            entry.1 = mac;
            return;
        }
        if self.arp.len() >= 256 {
            self.arp.remove(0); // เต็ม (วงใหญ่ หรือมีคนส่งมามั่ว ๆ): ทิ้งตัวเก่าสุด จำเป็นเมื่อไรถามใหม่ได้
        }
        self.arp.push((ip, mac));
        // ก้อนที่รอรู้ทางอยู่: ส่งได้แล้ว
        for (until, src, dst, udp) in core::mem::take(&mut self.unrouted) {
            if self.lookup_mac(self.next_hop(dst)).is_some() {
                self.send_ip(src, dst, PROTO_UDP, &udp);
            } else {
                self.unrouted.push((until, src, dst, udp));
            }
        }
        let t = now();
        self.sockets.iter_mut().filter(|s| s.state == TcpState::SynSent && s.retries == 0).for_each(|s| s.retransmit_at = t);
    }

    // local = ก้อนที่เราส่งหาตัวเอง ไม่ได้มาจากสาย
    fn handle_ipv4(&mut self, packet: &[u8], local: bool) {
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return;
        }
        let header_len = (packet[0] & 0x0F) as usize * 4;
        let total = (be16(packet, 2) as usize).min(packet.len()); // ตัดส่วนที่การ์ดเติมท้ายทิ้ง
        if header_len < 20 || total < header_len {
            return;
        }
        let dst = Ip::V4([packet[16], packet[17], packet[18], packet[19]]);
        let src = Ip::V4([packet[12], packet[13], packet[14], packet[15]]);
        if !local {
            if dst != self.ip && dst != Ip::BROADCAST && self.ip != Ip::ZERO {
                return; // ไม่ใช่ของเรา
            }
            if dst.is_local() || src.is_local() {
                return; // คนข้างนอกแอบอ้างว่าเป็นเครื่องเราเอง
            }
        }
        let body = &packet[header_len..total];
        match packet[9] {
            PROTO_ICMP => self.handle_icmp(src, dst, body),
            PROTO_UDP => self.handle_udp(src, dst, body),
            PROTO_TCP => self.handle_tcp(src, dst, body),
            _ => {}
        }
    }

    fn handle_icmp(&mut self, src: Ip, dst: Ip, icmp: &[u8]) {
        if icmp.len() < 8 {
            return;
        }
        match icmp[0] {
            0 => {
                // echo reply: คำตอบของ ping ที่เราส่งไป
                if self.pings.len() < 64 {
                    self.pings.push((be16(icmp, 4), be16(icmp, 6)));
                }
            }
            8 => {
                // มีคน ping เรา → ส่งข้อมูลเดิมกลับไป เปลี่ยน type เป็น 0
                let mut reply = Vec::from(icmp);
                reply[0] = 0;
                reply[2] = 0;
                reply[3] = 0;
                let sum = checksum(&[&reply]);
                reply[2..4].copy_from_slice(&sum.to_be_bytes());
                let me = if dst == Ip::BROADCAST { self.ip } else { dst };
                self.send_ip(me, src, PROTO_ICMP, &reply);
            }
            _ => {}
        }
    }

    fn handle_udp(&mut self, src: Ip, dst: Ip, udp: &[u8]) {
        if udp.len() < 8 {
            return;
        }
        let length = (be16(udp, 4) as usize).clamp(8, udp.len());
        let port = be16(udp, 2);
        if let Some(open) = self.udp_ports.iter_mut().find(|u| u.port == port && if src.is_v6() { u.from.v6 } else { u.from.v4 }) {
            if (dst.is_local() || !open.from.local_only) && open.inbox.len() < 64 {
                open.inbox.push_back((src, be16(udp, 0), Vec::from(&udp[8..length])));
            }
            return;
        }
        if self.udp_inbox.len() >= 32 {
            self.udp_inbox.remove(0); // ไม่มีใครมารับนานแล้ว ทิ้งของเก่า
        }
        self.udp_inbox.push(UdpPacket {
            src,
            dst_port: be16(udp, 2),
            data: Vec::from(&udp[8..length]),
        });
    }

    fn handle_tcp(&mut self, src: Ip, dst: Ip, tcp: &[u8]) {
        if tcp.len() < 20 {
            return;
        }
        let src_port = be16(tcp, 0);
        let dst_port = be16(tcp, 2);
        let seq = be32(tcp, 4);
        let ack = be32(tcp, 8);
        let header_len = ((tcp[12] >> 4) as usize * 4).max(20).min(tcp.len());
        let flags = tcp[13];
        let window = be16(tcp, 14) as u32;
        let data = &tcp[header_len..];

        // หา socket ที่ตรงกับ (IP, พอร์ตปลายทาง, พอร์ตเรา)
        let Some(index) = self
            .sockets
            .iter()
            .position(|s| s.state != TcpState::Closed && s.remote_ip == src && s.local_ip == dst && s.remote_port == src_port && s.local_port == dst_port)
        else {
            if flags & (FLAG_SYN | FLAG_ACK | FLAG_RST) == FLAG_SYN {
                if let Some((id, backlog)) = self.listening.iter().find(|l| l.port == dst_port && l.from.accepts(src)).map(|l| (l.id, l.backlog)) {
                    // มีคนโทรเข้า: ขั้นที่ 2 ของ three-way handshake (คิวเต็ม = เงียบไว้ ฝั่งโน้นจะลองใหม่เอง)
                    if self.sockets.iter().filter(|s| s.listener == id && s.state != TcpState::Closed).count() < backlog {
                        let mut s = Tcp::new(self.new_id(), (dst, dst_port), (src, src_port), TcpState::SynReceived);
                        s.listener = id;
                        s.rcv_nxt = seq.wrapping_add(1);
                        s.peer_window = window;
                        s.peer_mss = parse_mss(&tcp[20..header_len]).unwrap_or(536).clamp(64, mss_for(src));
                        let iss = s.snd_una;
                        self.sockets.push(s);
                        self.send_segment(self.sockets.len() - 1, FLAG_SYN | FLAG_ACK, iss, &[]);
                    }
                    return;
                }
            }
            if flags & FLAG_RST == 0 && (flags & FLAG_SYN != 0 || !data.is_empty()) {
                self.send_reset(dst, src, tcp, data.len());
            }
            return;
        };
        let t = now();
        let s = &mut self.sockets[index];

        if flags & FLAG_RST != 0 {
            if s.error.is_none() {
                s.error = Some(if s.state == TcpState::SynSent {
                    "connection refused" // ฝั่งโน้นไม่มีโปรแกรมรอที่พอร์ตนี้
                } else {
                    "connection reset by the other side"
                });
            }
            s.state = TcpState::Closed;
            s.closed_at = t;
            s.app_closed |= s.listener != 0; // ยังไม่มีใครรับสาย: ลบทิ้งได้เลย
            return;
        }

        if s.state == TcpState::SynReceived {
            if flags & FLAG_SYN != 0 {
                let seq = s.snd_una; // SYN+ACK ของเราหาย เขาจึงถามซ้ำ
                self.send_segment(index, FLAG_SYN | FLAG_ACK, seq, &[]);
                return;
            }
            if flags & FLAG_ACK == 0 || ack != s.snd_nxt {
                return;
            }
            s.snd_una = ack; // ขั้นที่ 3: ต่อติดแล้ว (ก้อนนี้อาจมีข้อมูลมาด้วย ทำต่อข้างล่าง)
            s.state = TcpState::Established;
            s.retries = 0;
        }

        if s.state == TcpState::SynSent {
            // รอ SYN+ACK ที่ตอบ SYN ของเรา
            if flags & FLAG_SYN != 0 && flags & FLAG_ACK != 0 && ack == s.snd_nxt {
                s.snd_una = ack;
                s.rcv_nxt = seq.wrapping_add(1); // SYN กินเลขลำดับ 1 ตัว
                s.peer_window = window;
                s.peer_mss = parse_mss(&tcp[20..header_len]).unwrap_or(536).clamp(64, mss_for(src));
                s.state = TcpState::Established;
                s.retries = 0;
                self.send_ack(index); // ขั้นที่ 3 ของ "three-way handshake"
            }
            return;
        }

        // ACK: ฝั่งโน้นได้รับข้อมูลเราถึงไหนแล้ว → ลบส่วนนั้นออกจากบัฟเฟอร์ส่ง
        if flags & FLAG_ACK != 0 && seq_lt(s.snd_una, ack) && seq_le(ack, s.snd_nxt) {
            let acked = ack.wrapping_sub(s.snd_una) as usize;
            let data_acked = acked.min(s.tx.len());
            s.tx.drain(..data_acked); // drain = ลบช่วงหัวออกจาก Vec
            if s.fin_sent && ack == s.snd_nxt {
                s.fin_acked = true;
            }
            s.snd_una = ack;
            s.retries = 0;
            s.retransmit_at = t + retransmit_delay(0);
            if s.app_closed {
                s.closed_at = t; // โปรแกรมปิดแล้วแต่ข้อมูลยังส่งไม่หมด: ตราบใดที่ยังคืบหน้าก็ส่งต่อ
            }
        }
        if flags & FLAG_ACK != 0 {
            s.peer_window = window;
        }

        // ข้อมูลเข้า: รับเฉพาะส่วนที่ต่อจากที่มีอยู่พอดี (ก้อนที่มาข้ามลำดับทิ้งไป ฝั่งโน้นจะส่งใหม่เอง)
        // ACK เปล่า ๆ ไม่ต้องตอบ: ถ้าทั้งสองฝั่งตอบ ACK ด้วย ACK จะคุยกันไม่จบ (เคยเกิดตอนต่อหาเครื่องตัวเอง)
        let should_ack = !data.is_empty() || flags & FLAG_FIN != 0;
        let offset = s.rcv_nxt.wrapping_sub(seq) as usize; // ข้อมูลส่วนหัวที่เคยได้แล้ว (ส่งซ้ำ)
        if !s.fin_received && (s.rcv_nxt.wrapping_sub(seq) as i32) >= 0 && offset <= data.len() {
            let fresh = &data[offset..];
            let room = RX_WINDOW.saturating_sub(s.rx.len());
            let take = if s.app_closed { fresh.len() } else { fresh.len().min(room) };
            if !s.app_closed {
                s.rx.extend_from_slice(&fresh[..take]);
            }
            s.rcv_nxt = s.rcv_nxt.wrapping_add(take as u32);
            if flags & FLAG_FIN != 0 && take == fresh.len() {
                s.rcv_nxt = s.rcv_nxt.wrapping_add(1); // FIN กินเลขลำดับ 1 ตัว
                s.fin_received = true;
            }
        }
        if s.fin_received && s.fin_acked {
            s.state = TcpState::Closed;
            s.closed_at = t;
        }
        if should_ack {
            self.send_ack(index); // ตอบรับเสมอ (ถ้ามาข้ามลำดับ ACK เดิมซ้ำ = บอกว่ายังรอก้อนเก่าอยู่)
        }
    }

    // ---------- งานตามเวลา (เรียกทุกรอบ poll) ----------

    fn service_sockets(&mut self) {
        let t = now();
        self.unrouted.retain(|(until, ..)| t < *until);
        let mut index = 0;
        while index < self.sockets.len() {
            let s = &self.sockets[index];
            // ลบ socket ที่โปรแกรมเลิกใช้และปิดเสร็จแล้ว (หรือปิดไม่เสร็จใน 5 วินาที)
            if s.app_closed && (s.state == TcpState::Closed || t > s.closed_at + 500) {
                self.sockets.remove(index);
                continue;
            }
            match s.state {
                TcpState::SynSent => {
                    if t >= s.retransmit_at {
                        if s.retries >= 6 {
                            let s = &mut self.sockets[index];
                            s.state = TcpState::Closed;
                            s.closed_at = t;
                            s.error = Some("connection timed out");
                        } else {
                            let seq = s.snd_una;
                            let s = &mut self.sockets[index];
                            s.retries += 1;
                            s.retransmit_at = t + retransmit_delay(s.retries);
                            self.send_segment(index, FLAG_SYN, seq, &[]);
                        }
                    }
                }
                TcpState::SynReceived => {
                    if t >= s.retransmit_at {
                        let seq = s.snd_una;
                        let s = &mut self.sockets[index];
                        s.retries += 1;
                        s.retransmit_at = t + retransmit_delay(s.retries);
                        if s.retries > 5 {
                            s.state = TcpState::Closed;
                            s.app_closed = true;
                        } else {
                            self.send_segment(index, FLAG_SYN | FLAG_ACK, seq, &[]);
                        }
                    }
                }
                TcpState::Established => self.transmit(index, t),
                TcpState::Closed => {}
            }
            index += 1;
        }
    }

    // ส่งข้อมูลที่ยังไม่ได้ส่ง (ไม่เกินที่ฝั่งโน้นบอกว่ารับไหว) และส่งซ้ำถ้า ACK มาไม่ทัน
    fn transmit(&mut self, index: usize, t: u64) {
        let s = &mut self.sockets[index];
        let in_flight = s.snd_nxt.wrapping_sub(s.snd_una) as usize;
        if in_flight > 0 && t >= s.retransmit_at {
            if s.retries >= 10 {
                s.state = TcpState::Closed;
                s.closed_at = t;
                s.error = Some("connection timed out");
                return;
            }
            // หมดเวลารอ ACK: ย้อนกลับไปส่งใหม่ตั้งแต่ไบต์แรกที่ยังไม่ได้ตอบรับ (go-back-N)
            s.retries += 1;
            s.snd_nxt = s.snd_una;
            s.fin_sent = false;
            if s.retries == 3 {
                // เงียบนาน: เราเตอร์อาจเปลี่ยนตัว (MAC ใหม่) ลืมที่จำไว้แล้วถามใหม่
                let hop = self.next_hop(self.sockets[index].remote_ip);
                self.arp.retain(|(ip, _)| *ip != hop);
            }
        }
        loop {
            let s = &self.sockets[index];
            let sent = (s.snd_nxt.wrapping_sub(s.snd_una) as usize).min(s.tx.len());
            let window = (s.peer_window as usize).max(1);
            let room = window.saturating_sub(sent);
            let available = s.tx.len() - sent;
            if available == 0 || room == 0 {
                break;
            }
            let n = available.min(s.peer_mss).min(room);
            let seq = s.snd_nxt;
            let chunk: Vec<u8> = Vec::from(&s.tx[sent..sent + n]);
            if !self.send_segment(index, FLAG_ACK | FLAG_PSH, seq, &chunk) {
                break; // ยังไม่รู้ MAC (รอ ARP) ไว้รอบหน้า
            }
            let s = &mut self.sockets[index];
            if s.snd_nxt == s.snd_una {
                s.retransmit_at = t + retransmit_delay(s.retries);
            }
            s.snd_nxt = s.snd_nxt.wrapping_add(n as u32);
        }
        // ส่งข้อมูลหมดแล้วและโปรแกรมสั่งปิด → ส่ง FIN
        let s = &self.sockets[index];
        let all_sent = s.snd_nxt.wrapping_sub(s.snd_una) as usize >= s.tx.len();
        if s.want_fin && !s.fin_sent && all_sent {
            let seq = s.snd_nxt;
            if self.send_segment(index, FLAG_FIN | FLAG_ACK, seq, &[]) {
                let s = &mut self.sockets[index];
                if s.snd_nxt == s.snd_una {
                    s.retransmit_at = t + retransmit_delay(s.retries);
                }
                s.snd_nxt = s.snd_nxt.wrapping_add(1);
                s.fin_sent = true;
            }
        }
    }

    // ตั้งเองก่อน แล้วค่อยที่ DHCP ให้ แล้วค่อยที่เราเตอร์ IPv6 ประกาศ (ตัวไหนก็ตอบได้ทั้งสองแบบ)
    fn dns_server(&self) -> Ip {
        self.dns_override.or(Some(self.dns).filter(|d| *d != Ip::ZERO)).or(self.dns6()).unwrap_or(Ip::ZERO)
    }

    fn socket(&self, id: u32) -> Option<usize> {
        self.sockets.iter().position(|s| s.id == id)
    }
}

// เวลารอ ACK ก่อนส่งใหม่: 0.5 วินาที แล้วเพิ่มเป็นสองเท่าทุกครั้ง (exponential backoff) ไม่เกิน 8 วินาที
fn retransmit_delay(retries: u32) -> u64 {
    (50u64 << retries.min(4)).min(800)
}

fn parse_mss(options: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < options.len() {
        match options[i] {
            0 => break,       // จบรายการ
            1 => i += 1,      // ช่องว่าง
            2 if i + 3 < options.len() => return Some(be16(options, i + 2) as usize),
            _ => {
                let len = *options.get(i + 1)? as usize;
                if len < 2 {
                    break;
                }
                i += len;
            }
        }
    }
    None
}

// หัวเทียม: IPv4 ยาว 12 ไบต์, IPv6 ยาว 40 ไบต์
struct Pseudo([u8; 40], usize);

impl Pseudo {
    fn bytes(&self) -> &[u8] {
        &self.0[..self.1]
    }
}

fn pseudo_header(src: Ip, dst: Ip, protocol: u8, length: usize) -> Pseudo {
    let mut p = [0u8; 40];
    if let (Ip::V6(src), Ip::V6(dst)) = (src, dst) {
        p[..16].copy_from_slice(&src);
        p[16..32].copy_from_slice(&dst);
        p[32..36].copy_from_slice(&(length as u32).to_be_bytes());
        p[39] = protocol;
        return Pseudo(p, 40);
    }
    p[0..4].copy_from_slice(&src.four());
    p[4..8].copy_from_slice(&dst.four());
    p[9] = protocol;
    p[10..12].copy_from_slice(&(length as u16).to_be_bytes());
    Pseudo(p, 12)
}

// ---------- ใช้จากข้างนอก ----------

// ทำงานกับ stack ภายใต้กุญแจ (ไม่มีการ์ด → None)
fn with_stack<R>(f: impl FnOnce(&mut Stack) -> R) -> Option<R> {
    let mut guard = NET.lock();
    guard.as_mut().map(f)
}

// รับเฟรมที่ค้างอยู่ทั้งหมด แล้วดูแล TCP (ส่งต่อ/ส่งซ้ำ) เรียกบ่อย ๆ ได้
pub fn poll() {
    let busy = with_stack(|stack| {
        let mut busy = false;
        let mut buffer = [0u8; 1518];
        for _ in 0..256 {
            let Some(length) = stack.nic.receive(&mut buffer) else { break };
            if length > 0 {
                busy = true;
                stack.handle_frame(&buffer[..length]);
            }
        }
        stack.service6();
        stack.service_sockets();
        for _ in 0..512 {
            let Some(packet) = stack.loopback.pop_front() else { break };
            busy = true;
            if packet[0] >> 4 == 6 { stack.handle_ipv6(&packet, true) } else { stack.handle_ipv4(&packet, true) }
        }
        busy
    });
    if busy == Some(true) {
        tasks::ring(tasks::NET); // โปรแกรมที่รอ socket อยู่มาดูได้แล้ว
    }
}

// รอจนกว่า check จะได้ค่า (Some) หรือหมดเวลา (หน่วย tick: 100 = 1 วินาที) ระหว่างรอก็ poll ไปด้วย
fn wait_for<T>(timeout: u64, mut check: impl FnMut(&mut Stack) -> Option<T>) -> Option<T> {
    let deadline = now() + timeout;
    loop {
        poll();
        if let Some(Some(value)) = with_stack(&mut check) {
            return Some(value);
        }
        if now() >= deadline || tasks::should_stop() || !enabled() {
            return None; // หมดเวลา / งานถูกสั่งหยุด / ผู้ใช้กด Disconnect
        }
        tasks::sleep(1);
    }
}

// งานระบบ "net": เปิดการ์ด ขอ IP แล้วคอยรับข้อมูลไปตลอด
pub fn run() -> String {
    let Some(nic) = Nic::init() else {
        set_status(Status::NoCard);
        serial_println!("net: no supported network card (RTL8139, RTL8111/8168, Intel e1000)");
        return String::from("no network card");
    };
    let mac = nic.mac();
    let card = nic.name();
    serial_println!("net: {} found, MAC {}", card, Mac(mac));
    *NET.lock() = Some(Stack {
        nic,
        mac,
        ip: Ip::ZERO,
        netmask: Ip::ZERO,
        gateway: Ip::ZERO,
        dns: Ip::ZERO,
        arp: Vec::new(),
        udp_inbox: Vec::new(),
        pings: Vec::new(),
        sockets: Vec::new(),
        listening: Vec::new(),
        udp_ports: Vec::new(),
        loopback: VecDeque::new(),
        unrouted: Vec::new(),
        next_socket: 1,
        next_port: 49152 + (crate::random::u32() % 10000) as u16,
        ip_id: 1,
        dns_cache: Vec::new(),
        v6: V6::default(),
        dns_override: load_dns_setting(),
        card,
        link: true,
        rx_packets: 0,
        tx_packets: 0,
        rx_bytes: 0,
        tx_bytes: 0,
    });
    set_status(Status::NoAddress);
    let mut next_dhcp = 0; // มีแต่ IPv6: ลองขอ IPv4 ใหม่เมื่อไร
    loop {
        // เช็กสาย + ปุ่ม Connect/Disconnect ทุกรอบ (สถานะเปลี่ยนได้ตลอดเวลา)
        let link = with_stack(|s| {
            s.link = s.nic.link_up();
            s.link
        })
        .unwrap_or(false);
        let wanted = enabled();
        if !wanted || !link {
            let new = if !wanted { Status::Disabled } else { Status::NoCable };
            let old = status();
            if old != new {
                if old == Status::Ready {
                    event(String::from(if !wanted { "Network disconnected" } else { "Network cable unplugged" }));
                }
                forget_address();
                set_status(new);
            }
            poll(); // อ่านทิ้งให้การ์ดไม่ล้น
            tasks::sleep(10);
            continue;
        }
        with_stack(|s| s.start6());
        if RENEW.swap(false, Ordering::Relaxed) && status() == Status::Ready {
            forget_address();
            set_status(Status::NoAddress);
        }
        if status() != Status::Ready {
            set_status(Status::NoAddress);
            match dhcp() {
                Ok(ip) => {
                    set_status(Status::Ready);
                    event(alloc::format!("Connected - IP address {}", ip));
                }
                Err(_) if with_stack(|s| s.online6()) == Some(true) => {
                    set_status(Status::Ready); // วงนี้มีแต่ IPv6 ก็ใช้เน็ตได้
                    next_dhcp = now() + 6000;
                    event(String::from("Connected - IPv6 only"));
                }
                Err(e) => {
                    serial_println!("net: DHCP failed ({}), trying again", e);
                    // รอ 3 วินาทีแบบแบ่งช่วง: ผู้ใช้กด Disconnect/Renew ระหว่างนี้ก็ตอบสนองทันที
                    for _ in 0..30 {
                        if !enabled() || RENEW.load(Ordering::Relaxed) {
                            break;
                        }
                        tasks::sleep(10);
                    }
                }
            }
            continue;
        }
        if now() >= next_dhcp && with_stack(|s| s.ip == Ip::ZERO) == Some(true) {
            next_dhcp = now() + 6000;
            if with_stack(|s| s.online6()) != Some(true) {
                set_status(Status::NoAddress); // IPv6 ก็หายไปแล้ว
            } else if let Ok(ip) = dhcp() {
                event(alloc::format!("Connected - IP address {}", ip));
            }
        }
        poll();
        tasks::sleep(1);
    }
}

// ลืม IP และปิดการเชื่อมต่อทั้งหมด (สายหลุด, กด Disconnect, ขอ IP ใหม่)
fn forget_address() {
    let t = now();
    with_stack(|s| {
        s.ip = Ip::ZERO;
        s.netmask = Ip::ZERO;
        s.gateway = Ip::ZERO;
        s.dns = Ip::ZERO;
        s.stop6();
        s.unrouted.clear();
        s.arp.clear();
        s.dns_cache.clear();
        for sock in s.sockets.iter_mut() {
            if sock.state != TcpState::Closed && !sock.remote_ip.is_local() {
                sock.state = TcpState::Closed;
                sock.closed_at = t;
                sock.error = Some("the network was disconnected");
            }
        }
    });
}

// ---------- DHCP ----------

// ขอ IP แบบ DHCP 4 ขั้น: DISCOVER (มีใครแจก IP ไหม) → OFFER (เอานี่ไหม)
//                       → REQUEST (ขอตัวนั้นนะ) → ACK (ได้เลย พร้อม gateway, DNS)
fn dhcp() -> Result<Ip, &'static str> {
    let xid = crate::random::u32(); // เลขประจำรอบ ใช้จับคู่คำตอบกับคำถาม
    let mac = with_stack(|s| s.mac).ok_or("no network card")?;
    let discover = dhcp_message(xid, mac, 1, None);
    let offer = dhcp_exchange(&discover, xid, 2).ok_or("no DHCP server answered")?;
    let offered = Ip::V4([offer[16], offer[17], offer[18], offer[19]]); // yiaddr = IP ที่เสนอให้
    let server = dhcp_option(&offer, 54).filter(|o| o.len() >= 4).map(|o| Ip::V4([o[0], o[1], o[2], o[3]]));
    let request = dhcp_message(xid, mac, 3, Some((offered, server.unwrap_or(Ip::ZERO))));
    let ack = dhcp_exchange(&request, xid, 5).ok_or("the DHCP server did not confirm")?;
    let read_ip = |code| dhcp_option(&ack, code).filter(|o| o.len() >= 4).map(|o| Ip::V4([o[0], o[1], o[2], o[3]]));
    with_stack(|s| {
        s.ip = offered;
        s.netmask = read_ip(1).unwrap_or(Ip::V4([255, 255, 255, 0]));
        s.gateway = read_ip(3).unwrap_or(Ip::ZERO);
        s.dns = read_ip(6).unwrap_or(s.gateway);
    });
    Ok(offered)
}

fn dhcp_message(xid: u32, mac: [u8; 6], kind: u8, request: Option<(Ip, Ip)>) -> Vec<u8> {
    let mut m = alloc::vec![0u8; 240];
    m[0] = 1; // 1 = คำขอจาก client
    m[1] = 1; // ฮาร์ดแวร์ Ethernet
    m[2] = 6; // ความยาว MAC
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    m[10] = 0x80; // ขอให้ตอบแบบ broadcast (เรายังไม่มี IP รับแบบปกติไม่ได้)
    m[28..34].copy_from_slice(&mac);
    m[236..240].copy_from_slice(&[99, 130, 83, 99]); // "magic cookie" บอกว่าหลังจากนี้เป็นตัวเลือก DHCP
    m.extend_from_slice(&[53, 1, kind]); // ตัวเลือก 53 = ชนิดข้อความ
    if let Some((ip, server)) = request {
        m.extend_from_slice(&[50, 4]);
        m.extend_from_slice(&ip.four()); // 50 = IP ที่ขอ
        m.extend_from_slice(&[54, 4]);
        m.extend_from_slice(&server.four()); // 54 = ขอจาก server ตัวไหน
    }
    m.extend_from_slice(&[55, 3, 1, 3, 6]); // 55 = ขอข้อมูล: netmask(1) gateway(3) DNS(6)
    m.push(255); // จบตัวเลือก
    m
}

// ส่งข้อความ DHCP แล้วรอคำตอบชนิด want (ลองส่งซ้ำ 4 ครั้ง)
fn dhcp_exchange(message: &[u8], xid: u32, want: u8) -> Option<Vec<u8>> {
    for _ in 0..4 {
        with_stack(|s| s.send_udp(68, Ip::BROADCAST, 67, message));
        let reply = wait_for(200, |s| {
            let i = s.udp_inbox.iter().position(|p| {
                p.dst_port == 68
                    && p.data.len() >= 240
                    && be32(&p.data, 4) == xid
                    && dhcp_option(&p.data, 53).map(|o| o[0]) == Some(want)
            })?;
            Some(s.udp_inbox.remove(i).data)
        });
        if reply.is_some() {
            return reply;
        }
        if message[242] == 1 && with_stack(|s| s.online6()) == Some(true) {
            break; // ใช้ IPv6 ได้แล้ว ไม่ต้องให้ผู้ใช้รอ IPv4 ครบทุกรอบ
        }
    }
    None
}

// หาตัวเลือก DHCP หมายเลข code (รูปแบบ: [รหัส][ความยาว][ข้อมูล] ต่อกันไป)
fn dhcp_option(message: &[u8], code: u8) -> Option<&[u8]> {
    let mut i = 240;
    while i + 1 < message.len() {
        match message[i] {
            255 => break,
            0 => i += 1,
            c => {
                let len = message[i + 1] as usize;
                let data = message.get(i + 2..i + 2 + len)?;
                if c == code && !data.is_empty() {
                    return Some(data);
                }
                i += 2 + len;
            }
        }
    }
    None
}

// ---------- ARP + ping ----------

// รอจนรู้ MAC ของทางผ่านไป ip (ถาม ARP ซ้ำทุก 0.3 วินาที รอไม่เกิน 2 วินาที)
fn resolve_route(ip: Ip) -> Result<(), &'static str> {
    if with_stack(|s| s.is_self(ip)) == Some(true) {
        return Ok(());
    }
    if with_stack(|s| s.can_reach(ip)) == Some(false) {
        return Err(NO_ROUTE);
    }
    for _ in 0..7 {
        let known = with_stack(|s| {
            let hop = s.next_hop(ip);
            let known = s.lookup_mac(hop).is_some();
            if !known {
                s.send_arp_request(hop);
            }
            known
        })
        .ok_or("no network card")?;
        if known {
            return Ok(());
        }
        let found = wait_for(30, |s| s.lookup_mac(s.next_hop(ip)).map(|_| ()));
        if found.is_some() {
            return Ok(());
        }
    }
    Err("no route: the gateway did not answer ARP")
}

const NO_ROUTE: &str = "no route to that address (this network has no address of that kind)";

// มีทางไปหา ip ไหม (ถามก่อนเปิดสาย จะได้รู้ผลทันทีไม่ต้องรอจนหมดเวลา)
pub fn check_route(ip: Ip) -> Result<(), &'static str> {
    if ip.is_local() {
        return Ok(());
    }
    require_ready()?;
    if with_stack(|s| s.can_reach(ip)) == Some(true) { Ok(()) } else { Err(NO_ROUTE) }
}

// ที่อยู่ของเราที่จะใช้เมื่อคุยกับ ip
pub fn source_for(ip: Ip) -> Ip {
    with_stack(|s| s.source_for(ip)).unwrap_or(ip)
}

pub fn is_ours(ip: Ip) -> bool {
    with_stack(|s| s.is_self(ip)).unwrap_or(false)
}

// ส่ง ping 1 ครั้ง คืนเวลาที่ใช้ (มิลลิวินาที) หรือ None ถ้าไม่มีคำตอบใน 2 วินาที
pub fn ping(ip: Ip, seq: u16) -> Result<Option<u64>, &'static str> {
    require_ready()?;
    resolve_route(ip)?;
    let id = 0x4D52; // "MR"
    let start_ticks = now();
    with_stack(|s| s.send_ping(ip, id, seq));
    let got = wait_for(200, |s| {
        let i = s.pings.iter().position(|&(pid, pseq)| pid == id && pseq == seq)?;
        s.pings.remove(i);
        Some(())
    });
    Ok(got.map(|_| (now() - start_ticks) * 10))
}

pub fn require_ready() -> Result<(), &'static str> {
    match status() {
        Status::Ready => Ok(()),
        Status::NoCard => Err("no network card (in QEMU start with .\\run.ps1, it adds one)"),
        Status::Disabled => Err("the network is disconnected (connect it in Network Settings)"),
        Status::NoCable => Err("the network cable is unplugged"),
        Status::Starting | Status::NoAddress => Err("network is not ready yet (waiting for DHCP), try again"),
    }
}

// ---------- DNS ----------

// แปลงชื่อเป็น IP (ตัวที่ควรใช้ที่สุด)
pub fn resolve(name: &str) -> Result<Ip, &'static str> {
    resolve_all(name).map(|all| all[0])
}

// ทุกที่อยู่ของชื่อนี้ เรียงตัวที่ควรลองก่อนไว้หน้า (มีอย่างน้อยหนึ่งเสมอ)
// เป็นตัวเลขอยู่แล้วก็ใช้เลย, เคยถามแล้วก็ใช้คำตอบเดิม, ไม่งั้นถาม DNS server
pub fn resolve_all(name: &str) -> Result<Vec<Ip>, &'static str> {
    if let Some(ip) = Ip::parse(name) {
        return Ok(alloc::vec![ip]);
    }
    if name.eq_ignore_ascii_case("localhost") {
        return Ok(alloc::vec![Ip::LOCAL, Ip::LOCAL6]);
    }
    require_ready()?;
    let name = name.to_ascii_lowercase();
    if let Some(Some(all)) = with_stack(|s| s.dns_cache.iter().find(|(n, _)| *n == name).map(|(_, all)| all.clone())) {
        return Ok(all);
    }
    // ถามเฉพาะแบบที่เราใช้ได้
    let (four, six) = with_stack(|s| (s.ip != Ip::ZERO, s.online6())).ok_or("no network card")?;
    let mut all = ask_dns(&name, four, six)?;
    with_stack(|s| {
        // ที่อยู่ชนิดเดียวกับของเราก่อน แล้วสลับ IPv6/IPv4: แบบหนึ่งใช้ไม่ได้ อันถัดไปเป็นอีกแบบทันที
        let (mut six, mut four): (Vec<Ip>, Vec<Ip>) = all.iter().partition(|ip| ip.is_v6());
        let first_six = six.first().is_some_and(|ip| matches!(ip, Ip::V6(b) if s.rank6(b) == 0));
        all.clear();
        if !first_six {
            core::mem::swap(&mut six, &mut four);
        }
        for i in 0..six.len().max(four.len()) {
            all.extend(six.get(i).into_iter().chain(four.get(i)));
        }
        all.truncate(8);
        if s.dns_cache.len() > 64 {
            s.dns_cache.remove(0);
        }
        s.dns_cache.push((name, all.clone()));
    });
    Ok(all)
}

// ถาม DNS: A (IPv4) และ/หรือ AAAA (IPv6) พร้อมกัน
pub fn ask_dns(name: &str, four: bool, six: bool) -> Result<Vec<Ip>, &'static str> {
    if name.is_empty() || name.len() > 253 {
        return Err("bad host name");
    }
    let server = with_stack(|s| s.dns_server()).ok_or("no network card")?;
    resolve_route(server)?;
    let port = with_stack(|s| s.ephemeral_port()).ok_or("no network card")?;
    let mut waiting: Vec<(u16, Vec<u8>)> = Vec::new();
    for kind in [(four, 1), (six, 28)].into_iter().filter(|k| k.0).map(|k| k.1) {
        let id = crate::random::u32() as u16;
        waiting.push((id, dns_query(id, name, kind).ok_or("bad host name")?));
    }
    let mut found = Vec::new();
    let mut problem = "the DNS server did not answer";
    for _ in 0..3 {
        for (_, query) in &waiting {
            with_stack(|s| s.send_udp(port, server, 53, query));
        }
        while !waiting.is_empty() {
            // ได้คำตอบแบบหนึ่งแล้ว: รออีกแบบไม่เกิน 0.3 วินาที (server บางตัวไม่ตอบเรื่อง IPv6)
            let patience = if found.is_empty() { 200 } else { 30 };
            let reply = wait_for(patience, |s| {
                let fits = |p: &UdpPacket| p.dst_port == port && p.src == server && p.data.len() >= 12 && waiting.iter().any(|w| w.0 == be16(&p.data, 0));
                let i = s.udp_inbox.iter().position(fits)?;
                Some(s.udp_inbox.remove(i).data)
            });
            let Some(reply) = reply else { break };
            waiting.retain(|w| w.0 != be16(&reply, 0));
            match dns_answer(&reply) {
                Ok(more) => found.extend(more),
                Err(e) => problem = e,
            }
        }
        if !found.is_empty() {
            return Ok(found);
        }
        if waiting.is_empty() || tasks::should_stop() {
            break;
        }
    }
    Err(problem)
}

// คำถาม DNS: หัว 12 ไบต์ + ชื่อแบบ [ความยาว]ตัวอักษร... เช่น 7example3com0 + ชนิด (1 = A = IPv4, 28 = AAAA = IPv6) + คลาส IN
fn dns_query(id: u16, name: &str, kind: u8) -> Option<Vec<u8>> {
    let mut q = Vec::new();
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // ขอให้ server ไปถามต่อให้จนได้คำตอบ (recursion)
    q.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // คำถาม 1 ข้อ
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0, kind, 0, 1]);
    Some(q)
}

// ข้ามชื่อในข้อความ DNS (อาจย่อเป็น "pointer" 2 ไบต์ที่ชี้ไปชื่อเดิมข้างหน้า บิตบน 2 บิตเป็น 11)
fn skip_name(m: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = *m.get(i)? as usize;
        if len == 0 {
            return Some(i + 1);
        }
        if len & 0xC0 == 0xC0 {
            return Some(i + 2);
        }
        i += 1 + len;
    }
}

fn dns_answer(m: &[u8]) -> Result<Vec<Ip>, &'static str> {
    let mut found = Vec::new();
    let flags = be16(m, 2);
    match flags & 0x000F {
        0 => {}
        3 => return Err("no such host name"),
        _ => return Err("the DNS server reported an error"),
    }
    let questions = be16(m, 4) as usize;
    let answers = be16(m, 6) as usize;
    let mut i = 12;
    for _ in 0..questions {
        i = skip_name(m, i).ok_or("bad DNS reply")? + 4;
    }
    // คำตอบอาจมีหลายข้อ เช่น CNAME (ชื่อเล่น) ก่อน แล้วค่อยเป็น A จึงเก็บเฉพาะข้อที่เป็นที่อยู่
    for _ in 0..answers {
        i = skip_name(m, i).ok_or("bad DNS reply")?;
        if i + 10 > m.len() {
            break;
        }
        let kind = be16(m, i);
        let length = be16(m, i + 8) as usize;
        let data = m.get(i + 10..i + 10 + length).ok_or("bad DNS reply")?;
        if kind == 1 && length == 4 {
            found.push(Ip::V4([data[0], data[1], data[2], data[3]]));
        }
        if let (28, Ok(b)) = (kind, data.try_into()) {
            found.push(Ip::V6(b));
        }
        i += 10 + length;
    }
    if found.is_empty() { Err("the name has no address of the kind this network uses") } else { Ok(found) }
}

// ---------- TCP แบบที่โปรแกรมใช้ ----------

// "socket" ฝั่งโปรแกรม: เก็บแค่หมายเลข ตัวข้อมูลจริงอยู่ใน stack
pub struct TcpStream {
    id: u32,
}

// เริ่มเชื่อมต่อ ไม่รอผล (ดูผลด้วย state())
pub fn connect_start(ip: Ip, port: u16, local_port: Option<u16>) -> Result<TcpStream, &'static str> {
    check_route(ip)?;
    with_stack(|s| {
        let id = s.new_id();
        let local_port = local_port.unwrap_or_else(|| s.ephemeral_port());
        let sock = Tcp::new(id, (s.source_for(ip), local_port), (ip, port), TcpState::SynSent);
        let iss = sock.snd_una;
        s.sockets.push(sock);
        s.send_segment(s.sockets.len() - 1, FLAG_SYN, iss, &[]); // ขั้นที่ 1 ของ three-way handshake
        TcpStream { id }
    })
    .ok_or("no network card")
}

// ต่อไปที่ชื่อ: ลองที่อยู่แรก ถ้า 0.25 วินาทียังไม่ติดก็เริ่มอันถัดไปคู่กันไป ใครติดก่อนใช้อันนั้น ("Happy Eyeballs")
// เครือข่ายที่ IPv6 เสียจึงไม่ทำให้ผู้ใช้ต้องนั่งรอ
pub fn connect_name(name: &str, port: u16) -> Result<(TcpStream, Ip), String> {
    let all = resolve_all(name).map_err(|e| alloc::format!("{}: {}", name, e))?;
    let mut rest = all.iter().copied();
    let mut trying: Vec<(TcpStream, Ip)> = Vec::new();
    let mut problem = String::new();
    let end = now() + 1000;
    let mut next_at = 0;
    loop {
        if now() >= next_at || trying.is_empty() {
            match rest.next() {
                Some(ip) => match connect_start(ip, port, None) {
                    Ok(stream) => {
                        trying.push((stream, ip));
                        next_at = now() + 25;
                    }
                    Err(e) => {
                        problem = alloc::format!("{} ({}): {}", name, ip, e);
                        continue;
                    }
                },
                None if trying.is_empty() => return Err(problem),
                None => next_at = u64::MAX,
            }
        }
        poll();
        let mut i = 0;
        while i < trying.len() {
            let r = trying[i].0.ready();
            if r.closed {
                let (_, ip) = trying.remove(i);
                problem = alloc::format!("{} ({} port {}): {}", name, ip, port, r.error.unwrap_or("connection closed"));
            } else if !r.connecting {
                return Ok(trying.swap_remove(i)); // ที่เหลือหมดอายุตรงนี้ = ยกเลิก
            } else {
                i += 1;
            }
        }
        if tasks::should_stop() {
            return Err(String::from("stopped"));
        }
        if now() >= end || !enabled() {
            return Err(alloc::format!("{} ({}:{}): connection timed out", name, all[0], port));
        }
        if !trying.is_empty() {
            tasks::sleep(1);
        }
    }
}

// socket ตอนนี้ทำอะไรได้ (poll/select/epoll ของโปรแกรม Linux ถาม)
#[derive(Clone, Copy, Default)]
pub struct Ready {
    pub connecting: bool,
    pub readable: bool, // มีข้อมูล หรืออ่านแล้วได้คำตอบทันที (จบสาย/ผิดพลาด)
    pub writable: bool,
    pub ended: bool,  // ฝั่งโน้นส่งครบแล้ว
    pub closed: bool, // ปิดทั้งสองทาง
    pub error: Option<&'static str>,
}

impl TcpStream {
    pub fn ready(&self) -> Ready {
        with_stack(|s| {
            let k = &s.sockets[s.socket(self.id)?];
            let closed = k.state == TcpState::Closed;
            Some(Ready {
                connecting: matches!(k.state, TcpState::SynSent | TcpState::SynReceived),
                readable: !k.rx.is_empty() || k.fin_received || closed,
                writable: closed || k.state == TcpState::Established && k.tx.len() < MAX_SEND_BUFFER,
                ended: k.fin_received || closed,
                closed,
                error: k.error,
            })
        })
        .flatten()
        .unwrap_or(Ready { readable: true, writable: true, ended: true, closed: true, ..Ready::default() })
    }

    // เลขที่เปลี่ยนทุกครั้งที่มีของเข้ามา (รวมการบอกว่าจบสาย)
    pub fn arrived(&self) -> u32 {
        with_stack(|s| {
            let k = &s.sockets[s.socket(self.id)?];
            Some(k.rcv_nxt.wrapping_add((k.state == TcpState::Closed) as u32))
        })
        .flatten()
        .unwrap_or(0)
    }

    // (ฝั่งเรา, ฝั่งโน้น)
    pub fn names(&self) -> Option<((Ip, u16), (Ip, u16))> {
        with_stack(|s| {
            let k = &s.sockets[s.socket(self.id)?];
            Some(((k.local_ip, k.local_port), (k.remote_ip, k.remote_port)))
        })
        .flatten()
    }

    pub fn waiting_bytes(&self) -> usize {
        with_stack(|s| s.socket(self.id).map(|i| s.sockets[i].rx.len())).flatten().unwrap_or(0)
    }

    // อ่านเท่าที่มี ไม่รอ: None = ยังไม่มีอะไร, Ok(ว่าง) = ฝั่งโน้นจบแล้ว  peek = ดูเฉย ๆ ไม่เอาออก
    pub fn try_read(&self, most: usize, peek: bool) -> Option<Result<Vec<u8>, &'static str>> {
        with_stack(|s| {
            let Some(index) = s.socket(self.id) else { return Some(Ok(Vec::new())) };
            let k = &mut s.sockets[index];
            if k.rx.is_empty() {
                return match (k.fin_received, k.state == TcpState::Closed, k.error) {
                    (true, ..) | (_, true, None) => Some(Ok(Vec::new())),
                    (_, true, Some(e)) => Some(Err(e)),
                    _ => None,
                };
            }
            let n = k.rx.len().min(most);
            if peek {
                return Some(Ok(Vec::from(&k.rx[..n])));
            }
            let data: Vec<u8> = k.rx.drain(..n).collect();
            // หน้าต่างรับเคยแคบ ตอนนี้ว่างพอสมควรแล้ว → บอกฝั่งโน้นว่าส่งต่อได้
            if k.advertised < 4 * MSS && RX_WINDOW - k.rx.len() >= k.advertised + 2 * MSS && k.state == TcpState::Established {
                s.send_ack(index);
            }
            Some(Ok(data))
        })
        .unwrap_or(Some(Err("no network card")))
    }

    // ส่งเท่าที่บัฟเฟอร์รับไหว ไม่รอ: None = เต็มอยู่
    pub fn try_write(&self, data: &[u8]) -> Option<Result<usize, &'static str>> {
        with_stack(|s| {
            let Some(index) = s.socket(self.id) else { return Some(Err("connection closed")) };
            let k = &mut s.sockets[index];
            match k.state {
                TcpState::SynSent | TcpState::SynReceived => return None,
                TcpState::Closed => return Some(Err(k.error.unwrap_or("connection closed"))),
                TcpState::Established if k.want_fin => return Some(Err("connection closed")),
                TcpState::Established => {}
            }
            let n = MAX_SEND_BUFFER.saturating_sub(k.tx.len()).min(data.len());
            if n == 0 && !data.is_empty() {
                return None;
            }
            k.tx.extend_from_slice(&data[..n]);
            s.transmit(index, now());
            Some(Ok(n))
        })
        .unwrap_or(Some(Err("no network card")))
    }

    // บอกฝั่งโน้นว่าเราส่งครบแล้ว (ยังรับต่อได้)
    pub fn finish_writing(&self) {
        with_stack(|s| {
            if let Some(index) = s.socket(self.id) {
                s.sockets[index].want_fin = true;
                if s.sockets[index].state == TcpState::Established {
                    s.transmit(index, now());
                }
            }
        });
    }

    // ส่งข้อมูลทั้งหมด (ถ้าบัฟเฟอร์ส่งเต็มก็รอให้ฝั่งโน้นรับไปก่อน)
    pub fn write_all(&self, mut data: &[u8]) -> Result<(), &'static str> {
        while !data.is_empty() {
            let id = self.id;
            let written = wait_for(3000, |s| {
                let index = s.socket(id)?;
                let sock = &mut s.sockets[index];
                if sock.state != TcpState::Established || sock.want_fin {
                    return Some(Err(sock.error.unwrap_or("connection closed")));
                }
                let room = MAX_SEND_BUFFER.saturating_sub(sock.tx.len());
                if room == 0 {
                    return None;
                }
                let n = room.min(data.len());
                sock.tx.extend_from_slice(&data[..n]);
                s.transmit(index, now());
                Some(Ok(n))
            });
            match written {
                Some(Ok(n)) => data = &data[n..],
                Some(Err(e)) => return Err(e),
                None => return Err("timed out while sending"),
            }
        }
        Ok(())
    }

    // อ่านข้อมูลที่มาถึงแล้วต่อท้าย out คืนจำนวนไบต์ (0 = ฝั่งโน้นปิดแล้ว ไม่มีอีก) รอไม่เกิน timeout tick
    pub fn read(&self, out: &mut Vec<u8>, timeout: u64) -> Result<usize, &'static str> {
        let id = self.id;
        let result = wait_for(timeout, |s| {
            let index = s.socket(id)?;
            let sock = &mut s.sockets[index];
            if !sock.rx.is_empty() {
                let n = sock.rx.len();
                out.extend_from_slice(&sock.rx);
                sock.rx.clear();
                // หน้าต่างรับเคยแคบ ตอนนี้ว่างแล้ว → บอกฝั่งโน้นว่าส่งต่อได้ (window update)
                if sock.advertised < 4 * MSS && sock.state == TcpState::Established {
                    s.send_ack(index);
                }
                return Some(Ok(n));
            }
            if sock.fin_received {
                return Some(Ok(0));
            }
            if sock.state == TcpState::Closed {
                return Some(match sock.error {
                    Some(e) => Err(e),
                    None => Ok(0),
                });
            }
            None
        });
        match result {
            Some(r) => r,
            None if tasks::should_stop() => Err("stopped"),
            None => Err("timed out waiting for data"),
        }
    }
}

// Drop = ทำงานเองตอนตัวแปรหมดอายุ: โปรแกรมเลิกใช้ socket → ส่ง FIN ปิดให้เรียบร้อย แล้วให้ stack ลบทีหลัง
impl Drop for TcpStream {
    fn drop(&mut self) {
        let id = self.id;
        let t = now();
        with_stack(|s| {
            if let Some(index) = s.socket(id) {
                let sock = &mut s.sockets[index];
                sock.want_fin = true;
                sock.app_closed = true;
                if sock.state != TcpState::Closed {
                    sock.closed_at = t;
                }
                match sock.state {
                    TcpState::Established => s.transmit(index, t),
                    _ => sock.state = TcpState::Closed, // ยังต่อไม่ติด: ไม่มีอะไรต้องส่งต่อ
                }
            }
        });
    }
}

// ---------- รอรับสาย (server) และ UDP ----------

pub struct Listener {
    id: u32,
}

// เริ่มฟังที่ port (0 = เลือกให้) Err = พอร์ตนี้มีคนใช้แล้ว หรือไม่มีการ์ดแลน
pub fn listen(port: u16, from: Audience, backlog: usize) -> Result<Listener, &'static str> {
    with_stack(|s| {
        let port = if port == 0 { s.ephemeral_port() } else { port };
        if s.listening.iter().any(|l| l.port == port && l.from.overlaps(from)) {
            return Err(IN_USE);
        }
        let id = s.new_id();
        s.listening.push(Listening { id, port, from, backlog: backlog.clamp(1, 128) });
        Ok(Listener { id })
    })
    .unwrap_or(Err("no network card"))
}

pub const IN_USE: &str = "the port is already in use";

pub fn port_in_use(port: u16, from: Audience) -> bool {
    with_stack(|s| s.listening.iter().any(|l| l.port == port && l.from.overlaps(from))).unwrap_or(false)
}

pub fn free_port() -> u16 {
    with_stack(|s| s.ephemeral_port()).unwrap_or(0)
}

impl Listener {
    pub fn port(&self) -> u16 {
        with_stack(|s| s.listening.iter().find(|l| l.id == self.id).map(|l| l.port)).flatten().unwrap_or(0)
    }

    pub fn ready(&self) -> bool {
        with_stack(|s| s.sockets.iter().any(|k| k.listener == self.id && k.state == TcpState::Established)).unwrap_or(false)
    }

    // รับสายแรกในคิว (ไม่มี = None)
    pub fn accept(&self) -> Option<TcpStream> {
        with_stack(|s| {
            let k = s.sockets.iter_mut().find(|k| k.listener == self.id && k.state == TcpState::Established)?;
            k.listener = 0;
            Some(TcpStream { id: k.id })
        })
        .flatten()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let t = now();
        with_stack(|s| {
            s.listening.retain(|l| l.id != self.id);
            // สายที่ยังไม่มีใครรับ: ตัดทิ้ง
            for index in 0..s.sockets.len() {
                if s.sockets[index].listener == self.id {
                    let seq = s.sockets[index].snd_nxt;
                    s.send_segment(index, FLAG_RST | FLAG_ACK, seq, &[]);
                    let k = &mut s.sockets[index];
                    (k.state, k.app_closed, k.closed_at, k.listener) = (TcpState::Closed, true, t, 0);
                }
            }
        });
    }
}

pub struct UdpSocket {
    id: u32,
}

// เราไม่แบ่งก้อน IP: 1500 - หัว IP 20 (IPv6 = 40) - หัว UDP 8
pub fn max_datagram(ip: Ip) -> usize {
    if ip.is_v6() { 1452 } else { 1472 }
}

impl UdpSocket {
    pub fn open(port: u16, from: Audience) -> Result<UdpSocket, &'static str> {
        with_stack(|s| {
            let port = if port == 0 { s.ephemeral_port() } else { port };
            // 68 = DHCP ของระบบเอง
            if port == 68 || s.udp_ports.iter().any(|u| u.port == port && u.from.overlaps(from)) {
                return Err(IN_USE);
            }
            let id = s.new_id();
            s.udp_ports.push(UdpPort { id, port, from, inbox: VecDeque::new() });
            Ok(UdpSocket { id })
        })
        .unwrap_or(Err("no network card"))
    }

    pub fn port(&self) -> u16 {
        with_stack(|s| s.udp_ports.iter().find(|u| u.id == self.id).map(|u| u.port)).flatten().unwrap_or(0)
    }

    pub fn waiting(&self) -> Option<usize> {
        with_stack(|s| s.udp_ports.iter().find(|u| u.id == self.id)?.inbox.front().map(|p| p.2.len())).flatten()
    }

    pub fn send(&self, to: Ip, port: u16, data: &[u8]) -> Result<(), &'static str> {
        check_route(to)?;
        let from = self.port();
        with_stack(|s| {
            if !s.send_udp(from, to, port, data) && !s.is_self(to) && s.unrouted.len() < 32 {
                // ยังไม่รู้ MAC (ถาม ARP ไปแล้ว): เก็บไว้ส่งตอนได้คำตอบ
                let src = s.source_for(to);
                let udp = s.udp_bytes(src, from, to, port, data);
                s.unrouted.push((now() + 200, src, to, udp));
            }
        });
        Ok(())
    }

    pub fn receive(&self, peek: bool) -> Option<(Ip, u16, Vec<u8>)> {
        with_stack(|s| {
            let u = s.udp_ports.iter_mut().find(|u| u.id == self.id)?;
            if peek { u.inbox.front().cloned() } else { u.inbox.pop_front() }
        })
        .flatten()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        with_stack(|s| s.udp_ports.retain(|u| u.id != self.id));
    }
}

// DNS ที่ใช้อยู่ (โปรแกรม Linux อ่านจาก /etc/resolv.conf)
pub fn dns_server() -> Option<Ip> {
    with_stack(|s| s.dns_server()).filter(|ip| !ip.is_zero())
}

// ข้อมูลสำหรับคำสั่ง ifconfig
pub struct Info {
    pub card: &'static str,
    pub link: bool,
    pub custom_dns: bool,
    pub mac: Mac,
    pub ip: Ip,
    pub netmask: Ip,
    pub gateway: Ip,
    pub dns: Ip,
    pub v6: Vec<Ip>, // ที่อยู่ที่ใช้จริงก่อน แล้วค่อย fe80::
    pub gateway6: Option<Ip>,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub sockets: usize,
}

impl Info {
    // ที่อยู่ที่ควรแสดงเมื่อมีที่ให้แค่ตัวเดียว
    pub fn main_address(&self) -> Ip {
        if self.ip == Ip::ZERO { self.v6.first().copied().unwrap_or(self.ip) } else { self.ip }
    }
}

pub fn info() -> Option<Info> {
    with_stack(|s| Info {
        card: s.card,
        link: s.link,
        custom_dns: s.dns_override.is_some(),
        mac: Mac(s.mac),
        ip: s.ip,
        netmask: s.netmask,
        gateway: s.gateway,
        dns: s.dns_server(),
        v6: s.addresses6(),
        gateway6: s.router6(),
        rx_packets: s.rx_packets,
        tx_packets: s.tx_packets,
        rx_bytes: s.rx_bytes,
        tx_bytes: s.tx_bytes,
        sockets: s.sockets.len(),
    })
}
