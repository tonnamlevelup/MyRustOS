// linux_socket.rs — socket และการรอหลายอย่างพร้อมกัน (poll/select/epoll) ของโปรแกรม Linux (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - socket คือ "ปลายสาย" ที่โปรแกรมถือเป็น fd ธรรมดา อ่าน/เขียนได้เหมือนไฟล์ ข้างหลังเป็น TCP/UDP ใน net.rs
// - ฝั่ง server: socket → bind (จองพอร์ต) → listen (เริ่มฟัง) → accept (รับสาย ได้ fd ใหม่ต่อหนึ่งคนที่โทรเข้ามา)
//   ฝั่ง client: socket → connect
// - โปรแกรมเดียวดูแลหลายสายด้วย poll/epoll: "fd ไหนมีอะไรให้ทำบ้าง ถ้าไม่มีปลุกฉันตอนมี"
// - พอร์ตต่ำกว่า 1024 ใช้ได้เฉพาะผู้ดูแล (แบบ Linux) กันโปรแกรมทั่วไปแอบเป็นบริการของระบบ
//
// - socket แบบ IPv6 (AF_INET6) ที่ผูกกับ :: รับทั้ง IPv6 และ IPv4 (เห็นเป็น ::ffff:1.2.3.4) เว้นแต่ตั้ง IPV6_V6ONLY
//
// - unix socket (คุยกันในเครื่อง ส่ง fd ข้ามโปรแกรมได้) อยู่ใน linux_unix.rs ไฟล์นี้แค่ส่งต่อให้
//
// ยังไม่มี: เข้ากลุ่ม multicast, raw socket

use super::*;
use alloc::sync::Weak;
use super::unix::{self, Local};
use core::sync::atomic::AtomicBool;
use crate::net::{self, Audience, Ip, Listener, TcpStream, UdpSocket};

const EACCES: i64 = 13;
const EDESTADDRREQ: i64 = 89;
const EMSGSIZE: i64 = 90;
const EPROTONOSUPPORT: i64 = 93;
const EOPNOTSUPP: i64 = 95;
const EAFNOSUPPORT: i64 = 97;
const EADDRINUSE: i64 = 98;
const EADDRNOTAVAIL: i64 = 99;
const ENETUNREACH: i64 = 101;
const ECONNRESET: i64 = 104;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ECONNREFUSED: i64 = 111;
const EALREADY: i64 = 114;
const EINPROGRESS: i64 = 115;
const ENOTSOCK: i64 = 88;
const ENOPROTOOPT: i64 = 92;
const ESOCKTNOSUPPORT: i64 = 94;

enum Link {
    New,
    Listening(Listener),
    Tcp(TcpStream),
    Udp(UdpSocket),
}

pub struct Socket {
    datagram: bool,
    six: bool,         // AF_INET6
    only_six: AtomicBool, // IPV6_V6ONLY
    link: SpinLock<Link>,
    local: SpinLock<Option<(Ip, u16)>>, // จาก bind
    peer: SpinLock<Option<(Ip, u16)>>,  // UDP ที่ connect ไว้
    timeouts: SpinLock<[u64; 2]>,       // รับ, ส่ง (tick) 0 = รอไม่จำกัด
    pub opens: AtomicU32,               // มีกี่ fd ถืออยู่ (ดู Held)
    full: AtomicU32,                    // เขียนแล้วเต็มกี่ครั้ง (epoll แบบ edge)
}

fn error_number(text: &str) -> i64 {
    if text.contains("refused") {
        ECONNREFUSED
    } else if text.contains("timed out") {
        ETIMEDOUT
    } else if text.contains("reset") {
        ECONNRESET
    } else if text == net::IN_USE {
        EADDRINUSE
    } else if text.contains("closed") {
        EPIPE
    } else {
        ENETUNREACH
    }
}

fn socket_of(fd: u64) -> Result<Arc<Socket>, i64> {
    match object(fd) {
        Some(Object::Socket(s)) => Ok(s),
        Some(_) => Err(-ENOTSOCK),
        None => Err(-EBADF),
    }
}

// socket ของ fd นี้: ของเน็ต หรือของในเครื่อง
enum Any {
    Net(Arc<Socket>),
    Unix(Arc<Local>),
}

fn any_of(fd: u64) -> Result<Any, i64> {
    match object(fd) {
        Some(Object::Socket(s)) => Ok(Any::Net(s)),
        Some(Object::Unix(s)) => Ok(Any::Unix(s)),
        Some(_) => Err(-ENOTSOCK),
        None => Err(-EBADF),
    }
}

pub fn nonblocking(fd: u64) -> bool {
    is_nonblocking(fd)
}

// ลองทำซ้ำจนได้คำตอบ ระหว่างนั้นหลับรอเหตุการณ์จากเน็ต
// bells = กระดิ่งที่จะดังเมื่อควรลองใหม่ (NET = ถามการ์ดเน็ตเองด้วย)
pub fn until_ready(wait_ok: bool, limit: u64, bells: tasks::Bells, mut attempt: impl FnMut() -> Option<i64>) -> i64 {
    let end = if limit == 0 { u64::MAX } else { ticks().saturating_add(limit) };
    loop {
        let seen = tasks::event_count();
        if let Some(result) = attempt() {
            return result;
        }
        if bells == tasks::NET {
            net::poll();
            if let Some(result) = attempt() {
                return result;
            }
        }
        if !wait_ok || ticks() >= end {
            return -EAGAIN;
        }
        if let Err(e) = wait_on(seen, end, bells) {
            return e;
        }
    }
}

// ---------- ที่อยู่ (struct sockaddr_in: ชนิด 2, พอร์ต (big endian), IP) ----------

// sockaddr_in6: ชนิด 10, พอร์ต, flow (4), IP (16), เลขการ์ด (4)
fn read_address(socket: &Socket, address: u64, length: u64) -> Result<(Ip, u16), i64> {
    if length < 2 {
        return Err(-EINVAL);
    }
    let b = user_slice(address, length.min(28)).ok_or(-EFAULT)?;
    match u16_at(&b, 0) {
        Some(10) if socket.six && b.len() >= 24 => Ok((Ip::from_v6(b[8..24].try_into().unwrap()), u16::from_be_bytes([b[2], b[3]]))),
        Some(10) if socket.six => Err(-EINVAL),
        Some(2) if socket.six => Err(-EINVAL),
        Some(2) if b.len() >= 8 => Ok((Ip::V4([b[4], b[5], b[6], b[7]]), u16::from_be_bytes([b[2], b[3]]))),
        Some(2) => Err(-EINVAL),
        _ => Err(-EAFNOSUPPORT),
    }
}

// ปลายทางของ connect/sendto: UDP แบบ IPv6 รับที่อยู่แบบ IPv4 ตรง ๆ ได้ด้วย (glibc ใช้ลองว่าไปถึงที่อยู่ไหนบ้างก่อนเลือก)
fn read_peer(socket: &Socket, address: u64, length: u64) -> Result<(Ip, u16), i64> {
    if socket.six && socket.datagram && length >= 8 {
        let b = user_slice(address, 8).ok_or(-EFAULT)?;
        if u16_at(&b, 0) == Some(2) {
            return Ok((Ip::V4([b[4], b[5], b[6], b[7]]), u16::from_be_bytes([b[2], b[3]])));
        }
    }
    read_address(socket, address, length)
}

fn address_bytes(six: bool, (ip, port): (Ip, u16)) -> Vec<u8> {
    let mut b = alloc::vec![0u8; if six { 28 } else { 16 }];
    b[0] = if six { 10 } else { 2 };
    b[2..4].copy_from_slice(&port.to_be_bytes());
    match ip {
        _ if six => {
            // 0.0.0.0 ของ socket แบบนี้ = ::
            let bytes = if ip.is_zero() { [0; 16] } else { ip.as_v6() };
            b[8..24].copy_from_slice(&bytes);
            b[24] = if bytes[0] == 0xFE && bytes[1] & 0xC0 == 0x80 { 2 } else { 0 }; // fe80::: อยู่ที่การ์ดหมายเลข 2 (eth0)
        }
        Ip::V4(v4) => b[4..8].copy_from_slice(&v4),
        Ip::V6(_) => {}
    }
    b
}

// ตัดตามที่โปรแกรมเตรียมไว้ แล้วบอกความยาวจริงกลับไป
fn write_bytes_out(address: u64, length_at: u64, b: &[u8]) -> i64 {
    if address == 0 {
        return 0;
    }
    let Some(room) = user_slice(length_at, 4).and_then(|b| u32_at(&b, 0)) else { return -EFAULT };
    if put(address, &b[..(room as usize).min(b.len())]) < 0 { -EFAULT } else { put(length_at, &(b.len() as u32).to_le_bytes()) }
}

fn write_address(six: bool, address: u64, length_at: u64, name: (Ip, u16)) -> i64 {
    write_bytes_out(address, length_at, &address_bytes(six, name))
}

// 0.0.0.0 ในฐานะปลายทาง = เครื่องนี้
fn destination(ip: Ip) -> Ip {
    match ip {
        Ip::ZERO => Ip::LOCAL,
        Ip::ZERO6 => Ip::LOCAL6,
        ip => ip,
    }
}

// ---------- คำสั่งของ socket ----------

fn new_socket(datagram: bool, six: bool, link: Link) -> Object {
    Object::Socket(Arc::new(Socket {
        datagram,
        six,
        only_six: AtomicBool::new(false),
        link: SpinLock::new(link),
        local: SpinLock::new(None),
        peer: SpinLock::new(None),
        timeouts: SpinLock::new([0; 2]),
        opens: AtomicU32::new(0),
        full: AtomicU32::new(0),
    }))
}

fn open_socket(family: u64, kind: u64, protocol: u64) -> i64 {
    if family == 1 {
        return match unix::kind_of(kind & 0xF) {
            Some(k) => add_fd(Object::Unix(Local::new(k)), kind & 0x80800 | 2, 0),
            None => -ESOCKTNOSUPPORT,
        };
    }
    if !matches!(family, 2 | 10) {
        return -EAFNOSUPPORT;
    }
    if state(|s| s.cage.net) != 0 {
        return -101; // ENETUNREACH: กรงนี้ไม่มีเน็ต
    }
    let datagram = match (kind & 0xF, protocol) {
        (1, 0 | 6) => false,
        (2, 0 | 17) => true,
        (3, _) => return -EPERM,
        _ => return -EPROTONOSUPPORT,
    };
    add_fd(new_socket(datagram, family == 10, Link::New), kind & 0x80800 | 2, 0)
}

fn bind(fd: u64, address: u64, length: u64) -> Result<i64, i64> {
    if let Any::Unix(s) = any_of(fd)? {
        return s.bind(unix::read_name(address, length)?).map(|_| 0);
    }
    let socket = socket_of(fd)?;
    let (ip, port) = read_address(&socket, address, length)?;
    if port != 0 && port < 1024 && tasks::cred().uid != 0 {
        return Err(-EACCES);
    }
    if !ip.is_local() && !ip.is_zero() && !net::is_ours(ip) {
        return Err(-EADDRNOTAVAIL);
    }
    let mut local = socket.local.lock();
    if local.is_some() {
        return Err(-EINVAL);
    }
    let mut port = port;
    if socket.datagram {
        let udp = UdpSocket::open(port, socket.audience(ip)).map_err(|e| -error_number(e))?;
        port = udp.port();
        *socket.link.lock() = Link::Udp(udp);
    } else if port == 0 {
        port = net::free_port();
    } else if net::port_in_use(port, socket.audience(ip)) {
        return Err(-EADDRINUSE);
    }
    *local = Some((ip, port));
    Ok(0)
}

fn listen(fd: u64, backlog: u64) -> Result<i64, i64> {
    if let Any::Unix(s) = any_of(fd)? {
        return s.listen((backlog as i32).max(1) as usize).map(|_| 0);
    }
    let socket = socket_of(fd)?;
    if socket.datagram {
        return Err(-EOPNOTSUPP);
    }
    let mut local = socket.local.lock();
    let mut link = socket.link.lock();
    match &*link {
        Link::New => {}
        Link::Listening(_) => return Ok(0),
        _ => return Err(-EINVAL),
    }
    let (ip, port) = local.unwrap_or((if socket.six { Ip::ZERO6 } else { Ip::ZERO }, 0));
    let listener = net::listen(port, socket.audience(ip), (backlog as i32).max(1) as usize).map_err(|e| -error_number(e))?;
    *local = Some((ip, listener.port()));
    *link = Link::Listening(listener);
    Ok(0)
}

fn accept(fd: u64, address: u64, length_at: u64, flags: u64) -> Result<i64, i64> {
    if let Any::Unix(s) = any_of(fd)? {
        let new = s.accept(fd)?;
        let name = new.name(true).ok().flatten();
        let fd = add_fd(Object::Unix(new), flags & 0x80800 | 2, 0);
        write_bytes_out(address, length_at, &unix::name_bytes(name.as_deref()));
        return Ok(fd);
    }
    let socket = socket_of(fd)?;
    let mut stream = None;
    let limit = socket.timeouts.lock()[0];
    let r = until_ready(!nonblocking(fd), limit, tasks::NET, || match &*socket.link.lock() {
        Link::Listening(l) => {
            stream = l.accept();
            stream.as_ref().map(|_| 0)
        }
        _ => Some(-EINVAL),
    });
    let Some(stream) = stream else { return Err(r) };
    let peer = stream.names().map_or((Ip::ZERO, 0), |n| n.1);
    if write_address(socket.six, address, length_at, peer) < 0 {
        return Err(-EFAULT);
    }
    Ok(add_fd(new_socket(false, socket.six, Link::Tcp(stream)), flags & 0x80800 | 2, 0))
}

fn connect(fd: u64, address: u64, length: u64) -> Result<i64, i64> {
    if let Any::Unix(s) = any_of(fd)? {
        if s.kind == unix::Kind::Datagram && user_slice(address, 2).and_then(|b| u16_at(&b, 0)) == Some(0) {
            s.disconnect();
            return Ok(0);
        }
        return s.connect(fd, &unix::read_name(address, length)?).map(|_| 0);
    }
    let socket = socket_of(fd)?;
    if socket.datagram && user_slice(address, 2).and_then(|b| u16_at(&b, 0)) == Some(0) {
        *socket.peer.lock() = None; // AF_UNSPEC = เลิกผูกกับปลายทาง
        return Ok(0);
    }
    let (ip, port) = read_peer(&socket, address, length)?;
    let ip = destination(ip);
    if socket.six && !ip.is_v6() && socket.only_six.load(Ordering::Relaxed) {
        return Err(-ENETUNREACH);
    }
    net::check_route(ip).map_err(|_| -ENETUNREACH)?;
    if socket.datagram {
        datagram_port(&socket)?;
        *socket.peer.lock() = Some((ip, port));
        return Ok(0);
    }
    {
        let mut link = socket.link.lock();
        match &*link {
            Link::New => {
                if port == 0 {
                    return Err(-ECONNREFUSED);
                }
                let local = socket.local.lock().map(|l| l.1);
                *link = Link::Tcp(net::connect_start(ip, port, local).map_err(|e| -error_number(e))?);
            }
            Link::Tcp(t) => {
                let r = t.ready();
                return Err(if r.connecting { -EALREADY } else { -EISCONN });
            }
            _ => return Err(-EINVAL),
        }
    }
    let r = until_ready(!nonblocking(fd), 0, tasks::NET, || match &*socket.link.lock() {
        Link::Tcp(t) => {
            let r = t.ready();
            match r.error {
                Some(e) => Some(-error_number(e)),
                None => (!r.connecting).then_some(0),
            }
        }
        _ => Some(-EINVAL),
    });
    match r {
        0 => Ok(0),
        e if e == -EAGAIN => Err(-EINPROGRESS),
        e if e == -EINTR => Err(e),
        e => {
            *socket.link.lock() = Link::New; // ลองใหม่ด้วย socket เดิมได้
            Err(e)
        }
    }
}

// UDP ที่ยังไม่ได้ bind: จองพอร์ตให้ตอนใช้ครั้งแรก
fn datagram_port(socket: &Socket) -> Result<(), i64> {
    let mut local = socket.local.lock();
    let mut link = socket.link.lock();
    if let Link::New = &*link {
        let any = if socket.six { Ip::ZERO6 } else { Ip::ZERO };
        let udp = UdpSocket::open(0, socket.audience(any)).map_err(|e| -error_number(e))?;
        *local = Some((any, udp.port()));
        *link = Link::Udp(udp);
    }
    Ok(())
}

// ส่งข้อมูล (ก๊อปออกจากโปรแกรมมาแล้ว) flags: 0x40 = ไม่รอ, 0x4000 = ไม่ต้องส่ง SIGPIPE
pub fn send_bytes(fd: u64, socket: &Socket, data: &[u8], flags: u64, to: Option<(Ip, u16)>) -> i64 {
    if socket.datagram {
        let Some((ip, port)) = to.or(*socket.peer.lock()) else { return -EDESTADDRREQ };
        if data.len() > net::max_datagram(destination(ip)) {
            return -EMSGSIZE;
        }
        if let Err(e) = datagram_port(socket) {
            return e;
        }
        let r = match &*socket.link.lock() {
            Link::Udp(u) => u.send(destination(ip), port, data).map_or_else(|e| -error_number(e), |_| data.len() as i64),
            _ => -EINVAL,
        };
        net::poll();
        return r;
    }
    let block = flags & 0x40 == 0 && !nonblocking(fd);
    let limit = socket.timeouts.lock()[1];
    let mut sent = 0;
    loop {
        let r = until_ready(block, limit, tasks::NET, || match &*socket.link.lock() {
            Link::Tcp(t) => t.try_write(&data[sent..]).map(|r| r.map_or_else(|e| -error_number(e), |n| n as i64)),
            _ => Some(-ENOTCONN),
        });
        if r == -EAGAIN {
            socket.full.fetch_add(1, Ordering::Relaxed);
        }
        if r < 0 {
            if sent > 0 {
                return sent as i64;
            }
            if r == -EPIPE && flags & 0x4000 == 0 {
                kill(tasks::current_process() as i32, 13);
            }
            return r;
        }
        sent += r as usize;
        if sent >= data.len() || !block {
            net::poll(); // ส่งหาเครื่องตัวเอง: ให้ถึงเดี๋ยวนี้
            return sent as i64;
        }
    }
}

// รับข้อมูล flags: 2 = ดูเฉย ๆ, 0x40 = ไม่รอ, 0x100 = รอจนครบ, 0x20 = บอกขนาดจริงของก้อน UDP
pub fn receive_bytes(fd: u64, socket: &Socket, most: usize, flags: u64) -> Result<(Vec<u8>, i64, Option<(Ip, u16)>), i64> {
    let peek = flags & 2 != 0;
    let block = flags & 0x40 == 0 && !nonblocking(fd);
    let limit = socket.timeouts.lock()[0];
    let mut data = Vec::new();
    let mut from = None;
    if socket.datagram {
        datagram_port(socket)?;
        let mut length = 0;
        let r = until_ready(block, limit, tasks::NET, || match &*socket.link.lock() {
            Link::Udp(u) => {
                // ผูกกับปลายทางไว้ = ไม่รับของคนอื่น
                let peer = *socket.peer.lock();
                while let Some((ip, port, bytes)) = u.receive(peek) {
                    if peer.is_some_and(|p| p != (ip, port)) {
                        if peek {
                            u.receive(false);
                        }
                        continue;
                    }
                    (length, from, data) = (bytes.len(), Some((ip, port)), bytes);
                    return Some(0);
                }
                None
            }
            _ => Some(-EINVAL),
        });
        if r < 0 {
            return Err(r);
        }
        data.truncate(most);
        let n = if flags & 0x20 != 0 { length } else { data.len() };
        return Ok((data, n as i64, from));
    }
    loop {
        let room = most - data.len();
        let mut part = Vec::new();
        let r = until_ready(block, limit, tasks::NET, || match &*socket.link.lock() {
            Link::Tcp(t) => match t.try_read(room, peek)? {
                Ok(bytes) => {
                    part = bytes;
                    Some(part.len() as i64)
                }
                Err(e) => Some(-error_number(e)),
            },
            _ => Some(-ENOTCONN),
        });
        if r < 0 && data.is_empty() {
            return Err(r);
        }
        data.extend(part);
        if r <= 0 || peek || flags & 0x100 == 0 || data.len() >= most {
            let n = data.len() as i64;
            return Ok((data, n, None));
        }
    }
}

fn send(fd: u64, address: u64, length: u64, flags: u64, to: u64, to_length: u64) -> Result<i64, i64> {
    let socket = match any_of(fd)? {
        Any::Unix(s) => {
            let to = if to == 0 { None } else { Some(unix::read_name(to, to_length)?) };
            let data = user_slice(address, length.min(16 << 20)).ok_or(-EFAULT)?;
            return Ok(s.send(fd, &data, Vec::new(), flags, to, unix::Who::me()));
        }
        Any::Net(s) => s,
    };
    let data = user_slice(address, length.min(1 << 20)).ok_or(-EFAULT)?.to_vec();
    let to = if to == 0 { None } else { Some(read_peer(&socket, to, to_length)?) };
    Ok(send_bytes(fd, &socket, &data, flags, to))
}

fn receive(fd: u64, address: u64, length: u64, flags: u64, from: u64, from_length: u64) -> Result<i64, i64> {
    let socket = match any_of(fd)? {
        Any::Unix(s) => {
            let length = length.min(1 << 20);
            user_room(address, length).ok_or(-EFAULT)?;
            let got = s.receive(fd, length as usize, flags)?;
            close_all(got.fds.into_iter().map(Some).collect());
            if put(address, &got.data) < 0 {
                return Err(-EFAULT);
            }
            write_bytes_out(from, from_length, &unix::name_bytes(got.from.as_deref()));
            return Ok(if flags & 0x20 != 0 { got.length } else { got.data.len() } as i64);
        }
        Any::Net(s) => s,
    };
    let length = length.min(1 << 20);
    user_slice(address, length).ok_or(-EFAULT)?;
    let (data, n, name) = receive_bytes(fd, &socket, length as usize, flags)?;
    if put(address, &data) < 0 {
        return Err(-EFAULT);
    }
    if let Some(name) = name {
        write_address(socket.six, from, from_length, name);
    }
    Ok(n)
}

// struct msghdr: ชื่อ, ยาวชื่อ, ตารางก้อน, จำนวนก้อน, ข้อมูลพิเศษ, ยาวข้อมูลพิเศษ, flags
fn message(fd: u64, address: u64, flags: u64, sending: bool) -> Result<i64, i64> {
    let header = user_slice(address, 56).ok_or(-EFAULT)?.to_vec();
    let v = |i: usize| u64_at(&header, i * 8).unwrap_or(0);
    let (name, name_length, table, count) = (v(0), v(1) as u32 as u64, v(2), v(3));
    if count > 1024 {
        return Err(-EMSGSIZE);
    }
    let parts: Vec<(u64, u64)> = user_slice(table, count * 16).ok_or(-EFAULT)?.chunks_exact(16).map(|p| (u64_at(p, 0).unwrap_or(0), u64_at(p, 8).unwrap_or(0))).collect();
    let socket = match any_of(fd)? {
        Any::Unix(s) => return unix_message(fd, &s, address, (name, name_length), &parts, (v(4), v(5)), flags, sending),
        Any::Net(s) => s,
    };
    if sending {
        let data = gather(&parts)?;
        let to = if name == 0 || name_length == 0 { None } else { Some(read_peer(&socket, name, name_length)?) };
        return Ok(send_bytes(fd, &socket, &data, flags, to));
    }
    let total: u64 = parts.iter().fold(0u64, |t, p| t.saturating_add(p.1)).min(1 << 20);
    let (data, n, from) = receive_bytes(fd, &socket, total as usize, flags)?;
    if !scatter(&parts, &data) {
        return Err(-EFAULT);
    }
    let mut length = 0u32;
    if let (Some(from), true) = (from, name != 0) {
        let b = address_bytes(socket.six, from);
        put(name, &b[..(name_length as usize).min(b.len())]);
        length = b.len() as u32;
    }
    put(address + 8, &length.to_le_bytes());
    put(address + 40, &0u64.to_le_bytes()); // ไม่มีข้อมูลพิเศษ
    put(address + 48, &0u32.to_le_bytes());
    Ok(n)
}

// sendmsg/recvmsg ของ unix socket: แนบ fd และบอกว่าใครส่งได้ control = (ที่อยู่, ยาว) ของส่วนแนบ
#[allow(clippy::too_many_arguments)]
fn unix_message(fd: u64, socket: &Arc<Local>, address: u64, name: (u64, u64), parts: &[(u64, u64)], control: (u64, u64), flags: u64, sending: bool) -> Result<i64, i64> {
    if sending {
        let (fds, who) = unix::read_control(control.0, if control.0 == 0 { 0 } else { control.1 })?;
        let to = if name.0 == 0 || name.1 == 0 { None } else { Some(unix::read_name(name.0, name.1)?) };
        return Ok(socket.send(fd, &gather(parts)?, fds, flags, to, who));
    }
    let total = parts.iter().fold(0u64, |t, p| t.saturating_add(p.1)).min(1 << 20);
    let got = socket.receive(fd, total as usize, flags)?;
    if !scatter(parts, &got.data) {
        close_all(got.fds.into_iter().map(Some).collect());
        return Err(-EFAULT);
    }
    let mut out_flags = if got.length > got.data.len() { 0x20 } else { 0u32 }; // MSG_TRUNC
    let who = got.who.filter(|_| socket.wants_who.load(Ordering::Relaxed));
    let room = if control.0 == 0 { 0 } else { control.1.min(65536) };
    let (used, more) = unix::write_control(control.0, room, got.fds, who, flags & 0x4000_0000 != 0)?;
    out_flags |= more;
    let mut length = 0u32;
    if let (Some(from), true) = (&got.from, name.0 != 0) {
        let b = unix::name_bytes(Some(from));
        put(name.0, &b[..(name.1 as usize).min(b.len())]);
        length = b.len() as u32;
    }
    put(address + 8, &length.to_le_bytes());
    put(address + 40, &used.to_le_bytes());
    put(address + 48, &out_flags.to_le_bytes());
    Ok(if flags & 0x20 != 0 { got.length } else { got.data.len() } as i64)
}

// ส่ง/รับหลายข้อความในคำสั่งเดียว (ตัวแปลงชื่อเป็น IP ของบาง libc ใช้)
fn messages(fd: u64, table: u64, count: u64, flags: u64, sending: bool) -> Result<i64, i64> {
    let mut done = 0;
    for i in 0..count.min(64) {
        let at = table + i * 64;
        // รับ: รอแค่ก้อนแรก ที่เหลือเอาเท่าที่มี
        match message(fd, at, if done > 0 && !sending { flags | 0x40 } else { flags }, sending) {
            Ok(n) if n >= 0 => {
                put(at + 56, &(n as u32).to_le_bytes());
                done += 1;
            }
            Ok(e) | Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
        }
    }
    Ok(done)
}

fn shutdown(fd: u64, how: u64) -> Result<i64, i64> {
    let socket = match any_of(fd)? {
        Any::Unix(_) if how > 2 => return Err(-EINVAL),
        Any::Unix(s) => return s.shutdown(how).map(|_| 0),
        Any::Net(s) => s,
    };
    let link = socket.link.lock();
    let Link::Tcp(t) = &*link else { return Err(-ENOTCONN) };
    if how >= 1 {
        t.finish_writing();
    }
    drop(link);
    net::poll();
    Ok(0)
}

fn name_of(fd: u64, address: u64, length_at: u64, peer: bool) -> Result<i64, i64> {
    let socket = match any_of(fd)? {
        Any::Unix(s) => {
            let name = s.name(peer)?;
            return Ok(write_bytes_out(address, length_at, &unix::name_bytes(name.as_deref())));
        }
        Any::Net(s) => s,
    };
    let names = match &*socket.link.lock() {
        Link::Tcp(t) => t.names(),
        _ => None,
    };
    let name = match (names, peer) {
        (Some(n), false) => n.0,
        (Some(n), true) => n.1,
        (None, false) => {
            let (ip, port) = socket.local.lock().unwrap_or((Ip::ZERO, 0));
            // UDP ที่ผูกปลายทางไว้: บอกที่อยู่ที่จะใช้จริง (libc เปรียบเทียบแล้วเลือกว่าจะใช้ IPv4 หรือ IPv6)
            match *socket.peer.lock() {
                Some((peer, _)) if ip.is_zero() => (net::source_for(peer), port),
                _ => (ip, port),
            }
        }
        (None, true) => socket.peer.lock().ok_or(-ENOTCONN)?,
    };
    Ok(write_address(socket.six, address, length_at, name))
}

fn set_option(fd: u64, level: u64, option: u64, value: u64, length: u64) -> Result<i64, i64> {
    let socket = any_of(fd)?;
    let number = || user_slice(value, length.min(4)).and_then(|b| u32_at(&b, 0)).ok_or(-EINVAL);
    if level == 1 && matches!(option, 20 | 21 | 66 | 67) && length >= 16 {
        // SO_RCVTIMEO / SO_SNDTIMEO: struct timeval
        let b = user_slice(value, 16).ok_or(-EFAULT)?;
        let (s, us) = (u64_at(&b, 0).unwrap_or(0), u64_at(&b, 8).unwrap_or(0));
        let t = s.saturating_mul(TIMER_HZ).saturating_add(us.saturating_mul(TIMER_HZ).div_ceil(1_000_000));
        let which = (option % 2) as usize; // 20, 66 = รับ, 21, 67 = ส่ง
        match &socket {
            Any::Net(s) => s.timeouts.lock()[which] = t,
            Any::Unix(s) => s.timeouts.lock()[which] = t,
        }
    }
    let socket = match socket {
        Any::Unix(s) => {
            if (level, option) == (1, 16) {
                s.wants_who.store(number()? != 0, Ordering::Relaxed);
            }
            return if level == 1 { Ok(0) } else { Err(-EOPNOTSUPP) };
        }
        Any::Net(s) => s,
    };
    if (level, option) == (41, 26) && socket.six {
        // IPV6_V6ONLY: ต้องตั้งก่อน bind
        if !matches!(&*socket.link.lock(), Link::New) || socket.local.lock().is_some() {
            return Err(-EINVAL);
        }
        let on = user_slice(value, length.min(4)).and_then(|b| u32_at(&b, 0)).ok_or(-EINVAL)? != 0;
        socket.only_six.store(on, Ordering::Relaxed);
    }
    Ok(0) // ที่เหลือเป็นการปรับจูน (REUSEADDR, NODELAY, KEEPALIVE...): ของเราเป็นแบบนั้นอยู่แล้ว หรือไม่มีผล
}

fn get_option(fd: u64, level: u64, option: u64, value: u64, length_at: u64) -> Result<i64, i64> {
    let socket = match any_of(fd)? {
        Any::Unix(s) => {
            let bytes: Vec<u8> = match (level, option) {
                (1, 17) => s.peer_who().ok_or(-ENOTCONN)?.bytes().to_vec(), // SO_PEERCRED
                (1, 3) => (s.kind as u32).to_le_bytes().to_vec(),
                (1, 39) => 1u32.to_le_bytes().to_vec(),
                (1, 7 | 8) => (unix::ROOM as u32).to_le_bytes().to_vec(),
                (1, 16) => (s.wants_who.load(Ordering::Relaxed) as u32).to_le_bytes().to_vec(),
                (1, 30) => (s.is_listening() as u32).to_le_bytes().to_vec(),
                (1, 2 | 4 | 6 | 9 | 38) => alloc::vec![0; 4],
                (1, 20 | 21 | 66 | 67) => {
                    let t = s.timeouts.lock()[(option % 2) as usize];
                    words(&[t / TIMER_HZ, t % TIMER_HZ * (1_000_000 / TIMER_HZ)])
                }
                (1, _) => return Err(-ENOPROTOOPT),
                _ => return Err(-EOPNOTSUPP),
            };
            let room = user_slice(length_at, 4).and_then(|b| u32_at(&b, 0)).ok_or(-EFAULT)?;
            let n = bytes.len().min(room as usize);
            return if put(value, &bytes[..n]) < 0 { Err(-EFAULT) } else { Ok(put(length_at, &(n as u32).to_le_bytes())) };
        }
        Any::Net(s) => s,
    };
    let answer: u32 = match (level, option) {
        (1, 39) => if socket.six { 10 } else { 2 }, // SO_DOMAIN: AF_INET หรือ AF_INET6
        (41, 26) => socket.only_six.load(Ordering::Relaxed) as u32,
        (1, 38) => if socket.datagram { 17 } else { 6 }, // SO_PROTOCOL
        (1, 3) => 1 + socket.datagram as u32,
        (1, 4) => socket.error() as u32,
        (1, 7 | 8) => 65536,
        (1, 2) | (6, 1) => 1,
        (1, 30) => matches!(&*socket.link.lock(), Link::Listening(_)) as u32,
        (6, 2) => 1460,
        _ => 0,
    };
    let room = user_slice(length_at, 4).and_then(|b| u32_at(&b, 0)).ok_or(-EFAULT)?;
    let n = room.min(4);
    if put(value, &answer.to_le_bytes()[..n as usize]) < 0 {
        return Err(-EFAULT);
    }
    Ok(put(length_at, &n.to_le_bytes()))
}

fn make_pair(family: u64, kind: u64, address: u64) -> i64 {
    let Some(k) = unix::kind_of(kind & 0xF).filter(|_| family == 1) else { return -EOPNOTSUPP };
    let ends = Local::pair(k).map(|s| Fd::new(Object::Unix(s), kind & 0x80800 | 2));
    let [one, two] = ends.map(|fd| install(fd, 0));
    if two < 0 {
        if let Some(fd) = state(|s| s.fds.get_mut(one.max(0) as usize).filter(|_| one >= 0).and_then(|f| f.take())) {
            close_fd(fd);
        }
        return -EMFILE;
    }
    put(address, &[(one as u32).to_le_bytes(), (two as u32).to_le_bytes()].concat())
}

impl Socket {
    // ผูกกับที่อยู่ ip แล้วรับจากใครได้บ้าง
    fn audience(&self, ip: Ip) -> Audience {
        let both = ip == Ip::ZERO6 && !self.only_six.load(Ordering::Relaxed);
        Audience { v4: !ip.is_v6() || both, v6: ip.is_v6(), local_only: ip.is_local() }
    }

    // เหตุที่ต่อไม่ติด/สายหลุด (0 = ปกติ)
    fn error(&self) -> i64 {
        match &*self.link.lock() {
            Link::Tcp(t) => t.ready().error.map_or(0, error_number),
            _ => 0,
        }
    }

    pub fn close(&self) {
        let old = core::mem::replace(&mut *self.link.lock(), Link::New); // ค่าเดิมหมดอายุ = net.rs ปิดให้
        drop(old);
    }

    pub fn waiting_bytes(&self) -> usize {
        match &*self.link.lock() {
            Link::Tcp(t) => t.waiting_bytes(),
            Link::Udp(u) => u.waiting().unwrap_or(0),
            _ => 0,
        }
    }

    fn events(&self) -> u16 {
        match &*self.link.lock() {
            Link::New if self.datagram => OUT,
            Link::New => OUT | HANG_UP,
            Link::Listening(l) => if l.ready() { IN } else { 0 },
            Link::Udp(u) => OUT | if u.waiting().is_some() { IN } else { 0 },
            Link::Tcp(t) => {
                let r = t.ready();
                let mut e = 0;
                if r.readable { e |= IN }
                if r.writable { e |= OUT }
                if r.ended { e |= PEER_ENDED }
                if r.closed { e |= HANG_UP }
                if r.error.is_some() { e |= FAILED }
                e
            }
        }
    }
}

// ---------- poll / select / epoll ----------

pub const IN: u16 = 1;
pub const OUT: u16 = 4;
pub const FAILED: u16 = 8;
pub const HANG_UP: u16 = 0x10;
const INVALID: u16 = 0x20;
pub const PEER_ENDED: u16 = 0x2000;

// ของชิ้นนี้ตอนนี้ทำอะไรได้บ้าง
fn events(object: &Object) -> u16 {
    let reading = |p: &Arc<Pipe>| if !p.data.lock().is_empty() { IN } else { 0 } | if p.writers.load(Ordering::SeqCst) == 0 && p.opened[1].load(Ordering::SeqCst) + (p.opened[0].load(Ordering::SeqCst) == 0) as u32 > 0 { HANG_UP } else { 0 };
    let writing = |p: &Arc<Pipe>| {
        if p.readers.load(Ordering::SeqCst) == 0 {
            return FAILED;
        }
        let data = p.data.lock();
        if data.len() < PIPE_ROOM - 4095 {
            return OUT;
        }
        p.crowded.store(true, Ordering::SeqCst); // คนถามกำลังจะหลับรอที่ว่าง
        0
    };
    match object {
        Object::Terminal(id) => OUT | if terminal_ready(*id) { IN } else { 0 },
        Object::PipeRead(p) => reading(p),
        Object::PipeWrite(p) => writing(p),
        Object::PipeBoth(p) => reading(p) & IN | writing(p) & OUT,
        Object::Unix(s) => s.events(),
        Object::Socket(s) => s.events(),
        Object::Timer(t) => if t.lock().rings() > 0 { IN } else { 0 },
        Object::Pty(p, master) => p.events(*master),
        Object::Signals(set) => if more::signals_waiting(set.load(Ordering::SeqCst)) { IN } else { 0 },
        Object::Process(pid) => if more::ended(*pid) { IN } else { 0 },
        Object::Event(e) => OUT | if e.lock().0 > 0 { IN } else { 0 },
        Object::Sound(p) => p.events(),
        Object::SoundCard => 0, // ไม่มีใครหมุนปุ่มของการ์ด
        Object::Epoll(list) => {
            let list = list.lock().clone();
            if list.iter().any(|w| w.fresh().0 != 0) { IN } else { 0 }
        }
        _ => IN | OUT,
    }
}

// กระดิ่งที่ดังเมื่อ events ของชิ้นนี้อาจเปลี่ยน
fn bells(object: &Object) -> tasks::Bells {
    match object {
        Object::PipeRead(p) => p.came(),
        Object::PipeWrite(p) => p.room(),
        Object::PipeBoth(p) => tasks::both(p.came(), p.room()),
        Object::Unix(s) => s.bells(),
        Object::Socket(_) => tasks::NET,
        Object::Sound(_) => tasks::SOUND,
        Object::Timer(t) => tasks::bell(Arc::as_ptr(t), 0),
        Object::Event(e) => tasks::bell(Arc::as_ptr(e), 0),
        Object::Epoll(l) => watched_bells(l),
        _ => tasks::RARE,
    }
}

fn watched_bells(list: &Arc<SpinLock<Vec<Watch>>>) -> tasks::Bells {
    let watches = list.lock().clone();
    watches.iter().filter(|w| w.events & 0xFFFF != 0).filter_map(|w| w.object()).fold(tasks::bell(Arc::as_ptr(list), 0), |all, o| tasks::both(all, bells(o)))
}

// ของชิ้นนี้มี "ข่าว" ไปแล้วกี่เรื่อง: (มีของเข้ามากี่ครั้ง, เขียนแล้วเต็มกี่ครั้ง) None = ไม่ได้นับ
fn news(object: &Object) -> Option<(u32, u32)> {
    let pipe = |p: &Arc<Pipe>| Some((p.arrived.load(Ordering::Relaxed), p.full.load(Ordering::Relaxed)));
    match object {
        Object::PipeRead(p) | Object::PipeWrite(p) | Object::PipeBoth(p) => pipe(p),
        Object::Unix(s) => Some((s.arrived.load(Ordering::Relaxed), s.full.load(Ordering::Relaxed))),
        Object::Event(e) => Some((e.lock().2, 0)),
        Object::Pty(p, _) => Some((p.arrived.load(Ordering::Relaxed), p.full.load(Ordering::Relaxed))),
        Object::Timer(t) => { let t = t.lock(); Some((t.set.wrapping_add(t.rings() as u32), 0)) }
        Object::Socket(s) => match &*s.link.lock() {
            Link::Tcp(t) => Some((t.arrived(), s.full.load(Ordering::Relaxed))),
            _ => None,
        },
        _ => None,
    }
}

// รอจนมี fd ที่ตรงกับที่ขอ: รายการ (fd, สิ่งที่รอ, คำตอบ) คืนจำนวนที่พร้อม
fn wait_for_any(list: &mut [(i32, u16, u16)], end: u64) -> i64 {
    loop {
        let seen = tasks::event_count();
        sweep();
        let things: Vec<Option<Object>> = list.iter().map(|e| if e.0 < 0 { None } else { object(e.0 as u64) }).collect();
        if things.iter().flatten().any(|o| matches!(o, Object::Socket(_))) {
            net::poll(); // ถามการ์ดเน็ตแพง: เฉพาะคนที่รอเน็ต
        }
        let mut ready = 0;
        for ((fd, wanted, answer), thing) in list.iter_mut().zip(&things) {
            *answer = match thing {
                _ if *fd < 0 => 0,
                None => INVALID,
                Some(o) => events(o) & (*wanted | FAILED | HANG_UP),
            };
            ready += (*answer != 0) as i64;
        }
        if ready > 0 || ticks() >= end {
            return ready;
        }
        // นาฬิกา (timerfd) ไม่มีใครปลุก: ตื่นเองตอนมันดัง
        let alarm = things.iter().flatten().map(wake_at).min().unwrap_or(u64::MAX);
        let bells = things.iter().flatten().fold([0; 4], |all, o| tasks::both(all, bells(o)));
        if let Err(e) = wait_on(seen, end.min(alarm), bells) {
            return e;
        }
    }
}

fn wake_at(o: &Object) -> u64 {
    match o {
        Object::Epoll(list) => {
            let list = list.lock().clone();
            list.iter().filter_map(|w| w.object()).map(more::wake_at).min().unwrap_or(u64::MAX)
        }
        o => more::wake_at(o),
    }
}

fn deadline(milliseconds: i64) -> u64 {
    if milliseconds < 0 { u64::MAX } else { ticks() + (milliseconds as u64 * TIMER_HZ).div_ceil(1000) }
}

// เปลี่ยน signal mask เฉพาะช่วงที่รอ (ppoll, pselect6, epoll_pwait)
fn masked(mask: u64, work: impl FnOnce() -> i64) -> i64 {
    if mask == 0 {
        return work();
    }
    let Some(new) = user_slice(mask, 8).and_then(|b| u64_at(&b, 0)) else { return -EFAULT };
    thread(|t| t.before_suspend = Some(core::mem::replace(&mut t.blocked, new & !bit(SIGKILL))));
    let result = work();
    if result != -EINTR {
        // ไม่มี signal มา: คืน mask เอง (ถ้ามี deliver เป็นคนคืนหลังส่งให้แล้ว)
        thread(|t| t.blocked = t.before_suspend.take().unwrap_or(t.blocked));
    }
    result
}

fn poll(address: u64, count: u64, end: u64) -> i64 {
    if count > MAX_FDS as u64 {
        return -EINVAL;
    }
    let mut list: Vec<(i32, u16, u16)> = match user_slice(address, count * 8) {
        Some(t) => t.chunks_exact(8).map(|e| (u32_at(e, 0).unwrap_or(0) as i32, u16_at(e, 4).unwrap_or(0), 0)).collect(),
        None => return -EFAULT,
    };
    let ready = wait_for_any(&mut list, end);
    if ready >= 0 {
        let Some(mut table) = user_slice(address, count * 8) else { return -EFAULT };
        for (entry, item) in table.chunks_exact_mut(8).zip(&list) {
            entry[6..8].copy_from_slice(&item.2.to_le_bytes());
        }
    }
    ready
}

// select: ชุดบิตสามชุด (อ่าน, เขียน, ผิดปกติ) บิตที่ n = fd n
fn select(count: u64, sets: [u64; 3], end: u64) -> i64 {
    if count > 1024 {
        return -EINVAL;
    }
    let bytes = count.div_ceil(64) * 8;
    let mut old: [Vec<u8>; 3] = Default::default();
    for (o, &set) in old.iter_mut().zip(&sets) {
        *o = match set {
            0 => alloc::vec![0; bytes as usize],
            _ => match user_slice(set, bytes) {
                Some(b) => b.to_vec(),
                None => return -EFAULT,
            },
        };
    }
    let has = |set: &[u8], fd: usize| set[fd / 8] >> (fd % 8) & 1 != 0;
    let mut list: Vec<(i32, u16, u16)> = Vec::new();
    for fd in 0..count as usize {
        let wanted = if has(&old[0], fd) { IN } else { 0 } | if has(&old[1], fd) { OUT } else { 0 };
        if wanted != 0 || has(&old[2], fd) {
            list.push((fd as i32, wanted, 0));
        }
    }
    if list.iter().any(|e| object(e.0 as u64).is_none()) {
        return -EBADF;
    }
    let ready = wait_for_any(&mut list, end);
    if ready < 0 {
        return ready;
    }
    let mut new = [(); 3].map(|_| alloc::vec![0u8; bytes as usize]);
    let mut total = 0;
    for (fd, wanted, answer) in list {
        let fd = fd as usize;
        // ปิดสาย/ผิดพลาด นับว่า "อ่านได้/เขียนได้" (ทำแล้วรู้ผลทันที)
        let hit = [wanted & IN != 0 && answer & (IN | HANG_UP | FAILED) != 0, wanted & OUT != 0 && answer & (OUT | FAILED) != 0];
        for (set, hit) in new.iter_mut().zip(hit) {
            if hit {
                set[fd / 8] |= 1 << (fd % 8);
                total += 1;
            }
        }
    }
    for (&at, set) in sets.iter().zip(&new) {
        if at != 0 && put(at, set) < 0 {
            return -EFAULT;
        }
    }
    total
}

// หนึ่ง fd ที่ epoll เฝ้าอยู่
// เฝ้า "ไฟล์ที่เปิดไว้" ไม่ใช่เลข fd: epoll ใช้ร่วมกันหลัง fork ได้ และเลขเดียวกันในโปรแกรมลูกเป็นของลูก
// (ลูกปิดของตัวเอง แม่ต้องยังเฝ้าต่อ) เลิกเฝ้าเมื่อ fd สุดท้ายของไฟล์นั้นถูกปิด แบบเดียวกับ Linux
#[derive(Clone)]
pub struct Watch {
    fd: i32,
    file: Weak<AtomicU32>, // = Fd.flags: หนึ่งก้อนต่อการเปิดหนึ่งครั้ง อยู่จน fd สุดท้ายปิด
    object: Object,
    events: u32, // บิต 30 = แจ้งครั้งเดียวแล้วพัก, บิต 31 = แบบ edge: แจ้งเฉพาะเมื่อมีอะไรใหม่
    data: u64,
    told: u16,        // แบบ edge: แจ้งอะไรไปแล้วบ้าง
    news: (u32, u32), // และตอนนั้นมีข่าวไปกี่เรื่อง
}

impl Watch {
    // None = ถูกปิดไปแล้ว
    fn object(&self) -> Option<&Object> {
        (self.file.strong_count() > 0).then_some(&self.object)
    }

    fn same(&self, other: &Watch) -> bool {
        self.fd == other.fd && self.file.ptr_eq(&other.file)
    }

    // (ควรแจ้งอะไรตอนนี้, ที่พร้อมอยู่ทั้งหมด, เลขข่าว)
    // แบบธรรมดา (level) แจ้งทุกครั้งที่ถามจนกว่าจะหมด แบบ edge แจ้งเมื่อเพิ่งพร้อม หรือพร้อมอยู่แล้วแต่มีของมาเพิ่ม
    // โปรแกรมที่ใช้ edge ขอ "เขียนได้" ทิ้งไว้ตลอด ถ้าแจ้งซ้ำเรื่อย ๆ มันจะวนไม่ได้หลับ
    fn fresh(&self) -> (u16, u16, (u32, u32)) {
        const NONE: (u16, u16, (u32, u32)) = (0, 0, (0, 0));
        if self.events & 0xFFFF == 0 {
            return NONE;
        }
        let Some(o) = self.object() else { return NONE };
        let nested = matches!(o, Object::Epoll(_));
        let count = if self.events & 1 << 31 != 0 && !nested { news(o) } else { None }; // อ่านก่อนดูสถานะ: พลาดข่าวไม่ได้ แจ้งเกินได้
        let ready = events(o) & (self.events as u16 | FAILED | HANG_UP);
        let Some(count) = count else { return (ready, ready, (0, 0)) };
        let mut fresh = ready & !self.told;
        if count.0 != self.news.0 {
            fresh |= ready & (IN | PEER_ENDED | HANG_UP | FAILED);
        }
        if count.1 != self.news.1 {
            fresh |= ready & OUT;
        }
        (if fresh != 0 { ready } else { 0 }, ready, count)
    }
}

// inner เฝ้า target อยู่ไหม (ไม่ว่ากี่ทอด) ซ้อนลึกเกิน depth ก็นับว่าใช่
fn leads_to(inner: &Arc<SpinLock<Vec<Watch>>>, target: &Arc<SpinLock<Vec<Watch>>>, depth: u32) -> bool {
    if Arc::ptr_eq(inner, target) || depth == 0 {
        return true;
    }
    let watches = inner.lock().clone();
    watches.iter().any(|w| matches!(w.object(), Some(Object::Epoll(l)) if leads_to(l, target, depth - 1)))
}

fn epoll_control(epoll: u64, operation: u64, fd: u64, event: u64) -> i64 {
    let list = match object(epoll) {
        Some(Object::Epoll(l)) => l,
        Some(_) => return -EINVAL,
        None => return -EBADF,
    };
    match object(fd) {
        None => return -EBADF,
        Some(Object::File(_) | Object::Folder { .. }) => return -EPERM,
        // epoll ที่เฝ้ากันเป็นวง: ถามไปไม่มีวันจบ
        Some(Object::Epoll(inner)) if operation == 1 && leads_to(&inner, &list, 4) => return -40, // ELOOP
        _ => {}
    }
    let Some((watched, file)) = state(|s| s.fds.get(fd as usize).and_then(|f| f.as_ref()).map(|f| (f.object.0.clone(), Arc::downgrade(&f.flags)))) else { return -EBADF };
    let mut new = Watch { fd: fd as i32, file, object: watched, events: 0, data: 0, told: 0, news: (0, 0) };
    if operation != 2 {
        // struct epoll_event บน x86-64 ยาว 12 ไบต์: events, data
        let Some(b) = user_slice(event, 12) else { return -EFAULT };
        (new.events, new.data) = (u32_at(&b, 0).unwrap_or(0), u64_at(&b, 4).unwrap_or(0));
    }
    let result = {
        let mut list = list.lock();
        list.retain(|w| w.object().is_some());
        let at = list.iter().position(|w| w.same(&new));
        match (operation, at) {
            (1, None) => {
                list.push(new);
                0
            }
            (1, Some(_)) => -EEXIST,
            (2, Some(i)) => {
                list.remove(i);
                0
            }
            (3, Some(i)) => {
                list[i] = new;
                0
            }
            (2 | 3, None) => -ENOENT,
            _ => -EINVAL,
        }
    };
    tasks::ring(tasks::bell(Arc::as_ptr(&list), 0)); // thread อื่นอาจรอ epoll นี้อยู่
    result
}

fn epoll_wait(epoll: u64, out: u64, most: u64, end: u64) -> i64 {
    let list = match object(epoll) {
        Some(Object::Epoll(l)) => l,
        Some(_) => return -EINVAL,
        None => return -EBADF,
    };
    if most == 0 || most > 4096 {
        return -EINVAL;
    }
    loop {
        let seen = tasks::event_count();
        sweep();
        let watches = {
            let mut list = list.lock();
            list.retain(|w| w.object().is_some());
            list.clone()
        };
        if watches.iter().any(|w| matches!(w.object(), Some(Object::Socket(_)))) {
            net::poll();
        }
        let mut bytes = Vec::new();
        let mut hits = Vec::new();
        let mut alarm = u64::MAX;
        let mut quiet = Vec::new(); // แบบ edge ที่เลิกพร้อมแล้ว: ครั้งหน้าที่พร้อมถือว่าใหม่
        for w in &watches {
            let (e, ready, count) = w.fresh();
            if e != 0 && hits.len() < most as usize {
                bytes.extend_from_slice(&(e as u32).to_le_bytes());
                bytes.extend_from_slice(&w.data.to_le_bytes());
                hits.push((w, e, count));
            } else if w.told & !ready != 0 {
                quiet.push((w, ready));
            }
            if e == 0 {
                alarm = alarm.min(w.object().map_or(u64::MAX, wake_at));
            }
        }
        if !quiet.is_empty() {
            for w in list.lock().iter_mut() {
                if let Some((_, ready)) = quiet.iter().find(|q| q.0.same(w)) {
                    w.told &= ready;
                }
            }
        }
        if !hits.is_empty() {
            let mut list = list.lock();
            // หมุนตัวที่แจ้งแล้วไปท้ายแถว: fd ที่พร้อมตลอดไม่บังตัวอื่น
            let (told, mut rest): (Vec<Watch>, Vec<Watch>) = list.drain(..).partition(|w| hits.iter().any(|h| h.0.same(w)));
            rest.extend(told.into_iter().map(|mut w| {
                if let Some(&(_, e, count)) = hits.iter().find(|h| h.0.same(&w)) {
                    (w.told, w.news) = (e, count);
                }
                if w.events & 1 << 30 != 0 {
                    w.events &= !0xFFFF;
                }
                w
            }));
            *list = rest;
            drop(list);
            return if put(out, &bytes) < 0 { -EFAULT } else { hits.len() as i64 };
        }
        if ticks() >= end {
            return 0;
        }
        if let Err(e) = wait_on(seen, end.min(alarm), watched_bells(&list)) {
            return e;
        }
    }
}

// กำลังจะปิด fd นี้ และเป็นตัวสุดท้ายของไฟล์: epoll ของโปรแกรมนี้ปล่อยของชิ้นนั้นเลย (ของโปรแกรมอื่นปล่อยเองตอนรอครั้งหน้า)
pub fn forget(closing: &super::Fd) {
    if Arc::strong_count(&closing.flags) > 1 {
        return;
    }
    let lists: Vec<_> = state(|s| {
        s.fds.iter().flatten().filter_map(|f| if let Object::Epoll(l) = &f.object.0 { Some(l.clone()) } else { None }).collect()
    });
    for list in lists {
        list.lock().retain(|w| w.file.as_ptr() != Arc::as_ptr(&closing.flags));
    }
}

// eventfd: ตัวนับที่ปลุกคนรอได้ (ค่า, แบบลดทีละหนึ่ง)
pub fn event_read(fd: u64, event: &SpinLock<(u64, bool, u32)>) -> Result<u64, i64> {
    let mut value = 0;
    let r = until_ready(!nonblocking(fd), 0, tasks::bell(event, 0), || {
        let mut e = event.lock();
        if e.0 == 0 {
            return None;
        }
        value = if e.1 { 1 } else { e.0 };
        e.0 -= value;
        Some(0)
    });
    if r < 0 { Err(r) } else { Ok(value) }
}

// ---------- ตารางเลข ----------

// None = ไม่ใช่เลขของไฟล์นี้
pub fn handle(number: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> Option<i64> {
    let flat = |r: Result<i64, i64>| r.unwrap_or_else(|e| e);
    // struct timespec / timeval → จุดเวลาที่เลิกรอ
    let until = |at: u64, unit: u64| -> Result<u64, i64> {
        if at == 0 {
            return Ok(u64::MAX);
        }
        let b = user_slice(at, 16).ok_or(-EFAULT)?;
        let (s, part) = (u64_at(&b, 0).unwrap_or(0), u64_at(&b, 8).unwrap_or(0));
        Ok(ticks().saturating_add(s.saturating_mul(TIMER_HZ)).saturating_add(part.saturating_mul(TIMER_HZ).div_ceil(unit)))
    };
    Some(match number {
        7 => poll(a, b, deadline(c as i32 as i64)),
        271 => match until(c, 1_000_000_000) {
            Ok(end) => masked(d, || poll(a, b, end)),
            Err(e) => e,
        },
        23 => until(e, 1_000_000).map_or_else(|e| e, |end| select(a, [b, c, d], end)),
        270 => match (until(e, 1_000_000_000), f) {
            (Ok(end), 0) => select(a, [b, c, d], end),
            (Ok(end), pair) => match user_slice(pair, 8).and_then(|p| u64_at(&p, 0)) {
                Some(mask) => masked(mask, || select(a, [b, c, d], end)),
                None => -EFAULT,
            },
            (Err(e), _) => e,
        },
        291 if a & !0x80000 != 0 => -EINVAL,
        213 | 291 => add_fd(Object::Epoll(Default::default()), if number == 291 { a & 0x80000 } else { 0 } | 2, 0),
        233 => epoll_control(a, b, c, d),
        232 => epoll_wait(a, b, c, deadline(d as i32 as i64)),
        281 => masked(e, || epoll_wait(a, b, c, deadline(d as i32 as i64))),
        441 => match until(d, 1_000_000_000) {
            Ok(end) => masked(e, || epoll_wait(a, b, c, end)),
            Err(e) => e,
        },
        290 if b & !0x80801 != 0 => -EINVAL,
        284 | 290 => {
            let flags = if number == 290 { b } else { 0 };
            add_fd(Object::Event(Arc::new(SpinLock::new((a as u32 as u64, flags & 1 != 0, 0)))), flags & 0x80800 | 2, 0)
        }
        41 => open_socket(a, b, c),
        42 => flat(connect(a, b, c)),
        43 => flat(accept(a, b, c, 0)),
        288 => flat(accept(a, b, c, d)),
        44 => flat(send(a, b, c, d, e, f)),
        45 => flat(receive(a, b, c, d, e, f)),
        46 => flat(message(a, b, c, true)),
        47 => flat(message(a, b, c, false)),
        307 => flat(messages(a, b, c, d, true)),
        299 => flat(messages(a, b, c, d, false)),
        48 => flat(shutdown(a, b)),
        49 => flat(bind(a, b, c)),
        50 => flat(listen(a, b)),
        51 => flat(name_of(a, b, c, false)),
        52 => flat(name_of(a, b, c, true)),
        53 => make_pair(a, b, d),
        54 => flat(set_option(a, b, c, d, e)),
        55 => flat(get_option(a, b, c, d, e)),
        _ => return None,
    })
}
