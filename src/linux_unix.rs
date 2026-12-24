// linux_unix.rs — unix socket: ช่องคุยระหว่างโปรแกรมในเครื่องเดียวกัน (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - หน้าตาเหมือน socket ของเน็ต (bind, listen, accept, connect) แต่ข้อมูลไม่ออกไปไหน แค่ย้ายจากโปรแกรมหนึ่ง
//   ไปวางในกล่องรับของอีกโปรแกรม ชื่อที่ใช้โทรหาเป็น "ไฟล์" (/run/x.sock สิทธิ์ของไฟล์ = ใครโทรได้) หรือชื่อลอย ๆ
//   ที่ขึ้นต้นด้วย \0 (abstract: ไม่มีไฟล์ หายเมื่อเจ้าของปิด)
// - สามแบบ: STREAM = สายน้ำเหมือน TCP, DGRAM = ทีละก้อนเหมือน UDP แต่ไม่หาย, SEQPACKET = มีสายและรักษาขอบของก้อน
// - สิ่งที่เน็ตทำไม่ได้: ส่ง "fd" ให้อีกโปรแกรม (SCM_RIGHTS) ผู้รับได้ไฟล์/หน่วยความจำก้อนเดียวกันมาใช้ และถามได้ว่า
//   คนที่คุยด้วยคือใคร (SO_PEERCRED) เคอร์เนลเป็นคนตอบ ปลอมไม่ได้ เบราว์เซอร์ที่แยกเป็นหลายโปรแกรมใช้ทั้งสองอย่าง
//
// แนวคิด Rust:
// - สองปลายของสายรู้จักกัน ถ้าต่างคนต่างถือ Arc ของกันจะไม่มีวันถูกคืน จึงจำอีกฝั่งด้วย Weak (ชี้ได้ แต่ไม่นับว่าถือ)
// - ล็อกทีละปลายเสมอ (ไม่ถือสองกุญแจพร้อมกัน) จึงค้างกันเองไม่ได้

use super::socket::{nonblocking, until_ready, FAILED, HANG_UP, IN, OUT, PEER_ENDED};
use super::*;
use alloc::collections::VecDeque;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const EDESTADDRREQ: i64 = 89;
const EMSGSIZE: i64 = 90;
const EPROTOTYPE: i64 = 91;
const EOPNOTSUPP: i64 = 95;
const EADDRINUSE: i64 = 98;
const ECONNRESET: i64 = 104;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ECONNREFUSED: i64 = 111;
const ETOOMANYREFS: i64 = 109;

pub const ROOM: usize = 212_992; // กล่องรับของแต่ละปลาย (เท่าค่าเริ่มของ Linux)
const MOST_MESSAGES: usize = 1024;
pub const MOST_FDS: usize = 253; // ต่อหนึ่งข้อความ (เท่า Linux)

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Stream = 1,
    Datagram = 2,
    Packet = 5,
}

// ใครเป็นคนคุย: เคอร์เนลจดให้ตอนต่อสาย/ส่ง
#[derive(Clone, Copy)]
pub struct Who {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

impl Who {
    pub fn me() -> Who {
        let cred = tasks::cred();
        Who { pid: tasks::current_process(), uid: cred.uid, gid: cred.gid }
    }

    pub fn bytes(&self) -> [u8; 12] {
        let mut b = [0; 12];
        for (i, v) in [cage::shown(self.pid), self.uid, self.gid].into_iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

struct Message {
    data: Vec<u8>,
    taken: usize, // อ่านไปแล้วกี่ไบต์ (STREAM อ่านทีละส่วนได้)
    fds: Vec<Fd>,
    who: Who,
    from: Option<Arc<[u8]>>,
}

enum Link {
    New,
    Listening { waiting: VecDeque<Arc<Local>>, most: usize },
    Connected,
}

struct Inner {
    link: Link,
    name: Option<Arc<[u8]>>, // ชื่อแบบที่โปรแกรมให้มา (ขึ้นต้น \0 = abstract)
    peer: Option<Weak<Local>>,
    inbox: VecDeque<Message>,
    bytes: usize,
    ended: bool, // จะไม่มีข้อมูลเข้ามาอีกแล้ว
    mute: bool,  // ส่งไม่ได้แล้ว
    closed: bool,
    reset: bool, // อีกฝั่งปิดไปทั้งที่ยังอ่านของเราไม่หมด
    crowded: bool, // มีคนส่งเข้ากล่องนี้ไม่ได้เพราะเต็ม: ตักออกเมื่อไรต้องสั่นกระดิ่งบอก
    me: Who,
    them: Option<Who>,
}

pub struct Local {
    pub kind: Kind,
    pub opens: AtomicU32,    // มีกี่ fd ถืออยู่ (ดู Held)
    pub wants_who: AtomicBool, // SO_PASSCRED
    pub arrived: AtomicU32,  // นับทุกครั้งที่มีอะไรเข้ามา และทุกครั้งที่เขียนแล้วเต็ม: epoll แบบ edge ใช้ดูว่ามีข่าวใหม่ไหม
    pub full: AtomicU32,
    pub timeouts: SpinLock<[u64; 2]>,
    door: bool, // คนรับสายคือเคอร์เนลเอง (หน้าต่างของโปรแกรม Linux ดู linux_wayland.rs)
    inner: SpinLock<Inner>,
}

#[derive(PartialEq)]
enum Key {
    File(u64), // เลขประจำไฟล์ของ socket บนดิสก์
    Abstract(u64, Vec<u8>), // ชื่อที่ไม่มีไฟล์: แยกตามกรงเน็ต (คนในกรงโทรหาคนข้างนอกไม่ได้)
}

static NAMES: SpinLock<Vec<(Key, Weak<Local>)>> = SpinLock::new(Vec::new());
// socket ที่เคยถูกส่งข้ามโปรแกรม: อาจส่งวนกลับเข้ากล่องของตัวเองแล้วไม่มีใครเข้าถึงได้อีก (ดู collect)
static PASSED: SpinLock<Vec<Weak<Local>>> = SpinLock::new(Vec::new());

pub struct Got {
    pub data: Vec<u8>,
    pub length: usize, // ความยาวจริงของก้อน (มากกว่า data ได้เมื่อที่รับไม่พอ)
    pub fds: Vec<Fd>,
    pub who: Option<Who>,
    pub from: Option<Arc<[u8]>>,
}

pub fn kind_of(number: u64) -> Option<Kind> {
    match number {
        1 => Some(Kind::Stream),
        2 | 3 => Some(Kind::Datagram), // SOCK_RAW ของ unix = DGRAM (กติกาของ Linux)
        5 => Some(Kind::Packet),
        _ => None,
    }
}

// struct sockaddr_un: ชนิด 1 (2 ไบต์) แล้วตามด้วยชื่อ
pub fn read_name(address: u64, length: u64) -> Result<Vec<u8>, i64> {
    if !(2..=110).contains(&length) {
        return Err(-EINVAL);
    }
    let b = user_slice(address, length).ok_or(-EFAULT)?;
    if u16_at(&b, 0) != Some(1) {
        return Err(-EINVAL);
    }
    let name = &b[2..];
    // ชื่อที่เป็นไฟล์จบที่ \0 ตัวแรก, ชื่อ abstract ใช้ทุกไบต์
    let end = if name.first() == Some(&0) { name.len() } else { name.iter().position(|&c| c == 0).unwrap_or(name.len()) };
    Ok(name[..end].to_vec())
}

pub fn name_bytes(name: Option<&[u8]>) -> Vec<u8> {
    let mut b = alloc::vec![1u8, 0];
    if let Some(name) = name {
        b.extend_from_slice(name);
        if name.first() != Some(&0) {
            b.push(0);
        }
    }
    b
}

// หาเจ้าของชื่อ: ไฟล์ต้องมีสิทธิ์เขียนจึงโทรได้
fn find(name: &[u8]) -> Result<Arc<Local>, i64> {
    let key = match name.first() {
        None => return Err(-EINVAL),
        Some(0) => Key::Abstract(state(|s| s.cage.net), name.to_vec()),
        _ => {
            let path = path_of(HERE, core::str::from_utf8(name).map_err(|_| -EINVAL)?)?;
            let fs = FS.lock();
            let entry = fs.stat(&path).map_err(errno)?;
            fs.check(&path, fs::W).map_err(errno)?;
            if entry.special != SOCKET_FILE {
                return Err(-ECONNREFUSED);
            }
            Key::File(entry.id)
        }
    };
    let found = NAMES.lock().iter().find(|(k, _)| *k == key).and_then(|(_, s)| s.upgrade());
    found.filter(|s| !s.inner.lock().closed).ok_or(-ECONNREFUSED)
}

impl Local {
    pub fn new(kind: Kind) -> Arc<Local> {
        Arc::new(Local {
            kind,
            opens: AtomicU32::new(0),
            wants_who: AtomicBool::new(false),
            arrived: AtomicU32::new(0),
            full: AtomicU32::new(0),
            timeouts: SpinLock::new([0; 2]),
            door: false,
            inner: SpinLock::new(Inner { link: Link::New, name: None, peer: None, inbox: VecDeque::new(), bytes: 0, ended: false, mute: false, closed: false, reset: false, crowded: false, me: Who::me(), them: None }),
        })
    }

    // socketpair: สองปลายที่ต่อกันแล้วตั้งแต่เกิด
    pub fn pair(kind: Kind) -> [Arc<Local>; 2] {
        let ends = [Local::new(kind), Local::new(kind)];
        for (one, other) in [(0, 1), (1, 0)] {
            let mut inner = ends[one].inner.lock();
            inner.peer = Some(Arc::downgrade(&ends[other]));
            inner.link = Link::Connected;
            inner.them = Some(inner.me);
        }
        ends
    }

    pub fn bind(self: &Arc<Self>, name: Vec<u8>) -> Result<(), i64> {
        if self.inner.lock().name.is_some() {
            return Err(-EINVAL);
        }
        let name = if name.is_empty() {
            // ไม่บอกชื่อ = ขอชื่อ abstract ที่ยังว่าง
            alloc::format!("\0{:05x}", crate::random::u32() & 0xF_FFFF).into_bytes()
        } else {
            name
        };
        let key = if name[0] == 0 {
            Key::Abstract(state(|s| s.cage.net), name.clone())
        } else {
            let path = path_of(HERE, core::str::from_utf8(&name).map_err(|_| -EINVAL)?)?;
            let mode = 0o777 & !state(|s| s.umask);
            let made = FS.lock().make_special(&path, SOCKET_FILE, mode);
            Key::File(made.map_err(|e| if matches!(e, FsError::Exists) { -EADDRINUSE } else { errno(e) })?)
        };
        let mut names = NAMES.lock();
        names.retain(|(_, s)| s.upgrade().is_some_and(|s| !s.inner.lock().closed));
        if names.iter().any(|(k, _)| *k == key) {
            return Err(-EADDRINUSE);
        }
        names.push((key, Arc::downgrade(self)));
        drop(names);
        self.inner.lock().name = Some(Arc::from(name));
        Ok(())
    }

    pub fn listen(&self, most: usize) -> Result<(), i64> {
        if self.kind == Kind::Datagram {
            return Err(-EOPNOTSUPP);
        }
        let mut inner = self.inner.lock();
        if inner.name.is_none() {
            return Err(-EINVAL);
        }
        inner.me = Who::me();
        match &mut inner.link {
            Link::New => inner.link = Link::Listening { waiting: VecDeque::new(), most: most.clamp(1, 4096) },
            Link::Listening { most: old, .. } => *old = most.clamp(1, 4096),
            Link::Connected => return Err(-EINVAL),
        }
        Ok(())
    }

    pub fn accept(&self, fd: u64) -> Result<Arc<Local>, i64> {
        let mut found = None;
        let limit = self.timeouts.lock()[0];
        let r = until_ready(!nonblocking(fd), limit, self.came(), || match &mut self.inner.lock().link {
            Link::Listening { waiting, .. } => {
                found = waiting.pop_front();
                found.as_ref().map(|_| 0)
            }
            _ => Some(-EINVAL),
        });
        if let Some(s) = found {
            tasks::ring(self.room()); // คนที่รอคิวเต็มอยู่
            return Ok(s);
        }
        Err(r)
    }

    pub fn connect(self: &Arc<Self>, fd: u64, name: &[u8]) -> Result<(), i64> {
        let target = find(name)?;
        if target.kind != self.kind {
            return Err(-EPROTOTYPE);
        }
        if self.kind == Kind::Datagram {
            self.inner.lock().peer = Some(Arc::downgrade(&target));
            return Ok(());
        }
        if !matches!(self.inner.lock().link, Link::New) {
            return Err(-EISCONN);
        }
        let server = Local::new(self.kind);
        let me = Who::me();
        let limit = self.timeouts.lock()[1];
        let r = until_ready(!nonblocking(fd), limit, target.room(), || {
            let mut there = target.inner.lock();
            let (name, owner, closed) = (there.name.clone(), there.me, there.closed);
            match &mut there.link {
                Link::Listening { waiting, most } if !closed => {
                    if waiting.len() >= *most {
                        return None;
                    }
                    {
                        let mut s = server.inner.lock(); // ยังไม่มีใครเห็นตัวนี้: ล็อกซ้อนได้
                        (s.name, s.me, s.them, s.link) = (name, owner, Some(me), Link::Connected);
                        s.peer = Some(Arc::downgrade(self));
                    }
                    waiting.push_back(server.clone());
                }
                _ => return Some(-ECONNREFUSED),
            }
            target.arrived.fetch_add(1, Ordering::Relaxed);
            drop(there);
            let mut inner = self.inner.lock();
            (inner.link, inner.peer, inner.them) = (Link::Connected, Some(Arc::downgrade(&server)), Some(owner));
            Some(0)
        });
        if r < 0 {
            return Err(r);
        }
        if target.door {
            wayland::wake();
        }
        tasks::ring(target.came());
        Ok(())
    }

    // ---------- ฝั่งเคอร์เนล (งานของเคอร์เนลเป็นปลายหนึ่งของสาย): ไม่มีวันรอ ----------

    // socket ที่เคอร์เนลฟังอยู่ ผูกกับไฟล์เลขนี้ คนโทรมา = wayland::wake
    pub fn doorway(file: u64) -> Arc<Local> {
        let mut door = Local::new(Kind::Stream);
        if let Some(d) = Arc::get_mut(&mut door) {
            d.door = true;
            d.inner.lock().link = Link::Listening { waiting: VecDeque::new(), most: 64 };
        }
        let mut names = NAMES.lock();
        names.retain(|(_, s)| s.strong_count() > 0);
        names.push((Key::File(file), Arc::downgrade(&door)));
        door
    }

    pub fn has_visitor(&self) -> bool {
        matches!(&self.inner.lock().link, Link::Listening { waiting, .. } if !waiting.is_empty())
    }

    pub fn visitor(&self) -> Option<(Arc<Local>, Who)> {
        let s = match &mut self.inner.lock().link {
            Link::Listening { waiting, .. } => waiting.pop_front()?,
            _ => return None,
        };
        let who = s.inner.lock().them?;
        Some((s, who))
    }

    // ทุกอย่างที่มาถึงแล้ว กับ "อีกฝั่งวางสายแล้วหรือยัง"
    pub fn take_all(&self) -> (Vec<u8>, Vec<Fd>, bool) {
        let (inbox, ended) = {
            let mut i = self.inner.lock();
            i.bytes = 0;
            if core::mem::take(&mut i.crowded) {
                tasks::ring(self.room()); // มีที่ว่างให้ส่งต่อแล้ว
            }
            (core::mem::take(&mut i.inbox), i.ended)
        };
        let (mut data, mut fds) = (Vec::new(), Vec::new());
        for m in inbox {
            data.extend_from_slice(&m.data[m.taken..]);
            fds.extend(m.fds);
        }
        (data, fds, ended)
    }

    // วางลงกล่องของอีกฝั่งเลย ใส่เกินขนาดปกติได้ (เคอร์เนลรอไม่ได้) false = ไม่มีใครรับแล้ว หรือไม่ยอมอ่านจนค้างเกิน 4 MB
    pub fn give(&self, data: Vec<u8>, fds: Vec<Fd>) -> bool {
        let peer = { let i = self.inner.lock(); i.peer.clone().filter(|_| !i.mute) }.and_then(|p| p.upgrade());
        let mut left = Some((data, fds));
        if let Some(peer) = &peer {
            let mut i = peer.inner.lock();
            if !i.closed && !i.ended && i.bytes < 4 << 20 {
                if let Some((data, fds)) = left.take() {
                    i.bytes += data.len();
                    let who = i.them.unwrap_or(i.me);
                    i.inbox.push_back(Message { data, taken: 0, fds, who, from: None });
                    peer.arrived.fetch_add(1, Ordering::Relaxed);
                }
            }
            drop(i);
            tasks::ring(peer.came());
        }
        match left {
            None => true,
            Some((_, fds)) => {
                close_all(fds.into_iter().map(Some).collect());
                false
            }
        }
    }

    // เลิกผูกกับปลายทาง (DGRAM connect ด้วย AF_UNSPEC)
    pub fn disconnect(&self) {
        self.inner.lock().peer = None;
    }

    // ส่ง: ข้อมูลไปวางในกล่องของปลายทางเลย fds ไปกับไบต์แรก
    pub fn send(&self, fd: u64, data: &[u8], mut fds: Vec<Fd>, flags: u64, to: Option<Vec<u8>>, who: Who) -> i64 {
        let (peer, my_name, mute, connected) = {
            let i = self.inner.lock();
            (i.peer.clone(), i.name.clone(), i.mute, matches!(i.link, Link::Connected))
        };
        let stream = self.kind != Kind::Datagram;
        let gone = || {
            if stream && flags & 0x4000 == 0 {
                kill(tasks::current_process() as i32, 13); // SIGPIPE
            }
            if stream { -EPIPE } else { -ECONNREFUSED }
        };
        let target = match (to, peer) {
            (Some(_), _) if stream => return if connected { -EISCONN } else { -EOPNOTSUPP },
            (Some(name), _) => match find(&name) {
                Ok(t) if t.kind == Kind::Datagram => t,
                Ok(_) => return -EPROTOTYPE,
                Err(e) => return e,
            },
            (None, None) => return if stream { -ENOTCONN } else { -EDESTADDRREQ },
            (None, Some(peer)) => match peer.upgrade() {
                Some(t) if !mute => t,
                _ => return gone(),
            },
        };
        if self.kind != Kind::Stream && data.len() > ROOM {
            return -EMSGSIZE;
        }
        if self.kind == Kind::Stream && data.is_empty() {
            return 0;
        }
        for f in &fds {
            if let Object::Unix(s) = &f.object.0 {
                PASSED.lock().push(Arc::downgrade(s));
            }
        }
        let block = flags & 0x40 == 0 && !nonblocking(fd);
        let limit = self.timeouts.lock()[1];
        let mut sent = 0;
        loop {
            let r = until_ready(block, limit, target.room(), || {
                let mut there = target.inner.lock();
                if there.closed || there.ended {
                    return Some(-EPIPE);
                }
                let room = ROOM.saturating_sub(there.bytes);
                let (n, fits) = match self.kind {
                    Kind::Stream => ((data.len() - sent).min(room), room > 0),
                    // ก้อนเดียวต้องเข้าได้ทั้งก้อน กล่องว่างรับได้เสมอ
                    _ => (data.len(), data.len() <= room || there.inbox.is_empty()),
                };
                if !fits || there.inbox.len() >= MOST_MESSAGES {
                    self.full.fetch_add(1, Ordering::Relaxed);
                    there.crowded = true;
                    return None;
                }
                let part = &data[sent..sent + n];
                there.bytes += n;
                // สายน้ำที่ไม่มีอะไรแนบมา: ต่อท้ายก้อนก่อนหน้า ไม่ต้องมีหลายพันก้อนเล็ก ๆ
                let join = self.kind == Kind::Stream && fds.is_empty();
                match there.inbox.back_mut().filter(|m| join && m.fds.is_empty() && m.who.pid == who.pid && m.data.len() + n <= 65536) {
                    Some(last) => last.data.extend_from_slice(part),
                    None => there.inbox.push_back(Message { data: part.to_vec(), taken: 0, fds: core::mem::take(&mut fds), who, from: my_name.clone() }),
                }
                target.arrived.fetch_add(1, Ordering::Relaxed);
                Some(n as i64)
            });
            if r < 0 {
                close_all(fds.into_iter().map(Some).collect());
                return match r {
                    _ if sent > 0 => sent as i64,
                    r if r == -EPIPE => gone(),
                    r => r,
                };
            }
            tasks::ring(target.came());
            sent += r as usize;
            if sent >= data.len() || !block {
                return sent as i64;
            }
        }
    }

    // รับ flags: 2 = ดูเฉย ๆ, 0x40 = ไม่รอ, 0x100 = รอจนครบ
    pub fn receive(&self, fd: u64, most: usize, flags: u64) -> Result<Got, i64> {
        let peek = flags & 2 != 0;
        let block = flags & 0x40 == 0 && !nonblocking(fd);
        let limit = self.timeouts.lock()[0];
        let stream = self.kind == Kind::Stream;
        let mut got = Got { data: Vec::new(), length: 0, fds: Vec::new(), who: None, from: None };
        loop {
            let (mut from_somebody, mut waited_for) = (false, false);
            let r = until_ready(block, limit, self.came(), || {
                let mut guard = self.inner.lock();
                let inner = &mut *guard;
                if inner.inbox.is_empty() {
                    if core::mem::take(&mut inner.reset) {
                        return Some(-ECONNRESET);
                    }
                    if inner.ended {
                        return Some(0);
                    }
                    return match (&inner.link, self.kind) {
                        (Link::Connected, _) | (_, Kind::Datagram) => None,
                        _ => Some(-EINVAL),
                    };
                }
                from_somebody = true;
                let mut index = 0; // peek: ดูไปทีละก้อนโดยไม่เอาออก
                while let Some(m) = inner.inbox.get_mut(index) {
                    // fd เป็นของไบต์ที่มันมาด้วย: ห้ามรวมกับก้อนที่คนละชุด
                    if got.length > 0 && (!m.fds.is_empty() || !got.fds.is_empty() || got.who.is_some_and(|w| w.pid != m.who.pid)) {
                        break;
                    }
                    let rest = &m.data[m.taken..];
                    let n = rest.len().min(most - got.data.len());
                    got.data.extend_from_slice(&rest[..n]);
                    got.length += if stream { n } else { rest.len() };
                    got.fds.append(&mut if peek { m.fds.clone() } else { core::mem::take(&mut m.fds) });
                    (got.who, got.from) = (Some(m.who), m.from.clone());
                    if peek {
                        index += 1;
                    } else {
                        let gone = if stream { n } else { rest.len() };
                        m.taken += gone;
                        inner.bytes -= gone;
                        if m.taken >= m.data.len() {
                            inner.inbox.pop_front();
                        }
                    }
                    if !stream || got.data.len() >= most {
                        break;
                    }
                }
                waited_for = !peek && core::mem::take(&mut inner.crowded);
                Some(0)
            });
            if waited_for {
                tasks::ring(self.room()); // มีที่ว่างให้คนส่งแล้ว
            }
            if r < 0 && got.length == 0 {
                return Err(r);
            }
            if r < 0 || !from_somebody || !stream || peek || flags & 0x100 == 0 || got.data.len() >= most || !got.fds.is_empty() {
                return Ok(got);
            }
        }
    }

    // how: 0 = ไม่รับแล้ว, 1 = ไม่ส่งแล้ว, 2 = ทั้งคู่
    pub fn shutdown(&self, how: u64) -> Result<(), i64> {
        let peer = {
            let mut i = self.inner.lock();
            if !matches!(i.link, Link::Connected) && self.kind != Kind::Datagram {
                return Err(-ENOTCONN);
            }
            i.ended |= how != 1;
            i.mute |= how != 0;
            i.peer.as_ref().and_then(|p| p.upgrade())
        };
        self.arrived.fetch_add(1, Ordering::Relaxed);
        tasks::ring(tasks::both(self.came(), self.room()));
        if let Some(peer) = peer.filter(|_| self.kind != Kind::Datagram) {
            let mut i = peer.inner.lock();
            i.ended |= how != 0;
            i.mute |= how != 1;
            drop(i);
            peer.arrived.fetch_add(1, Ordering::Relaxed);
            tasks::ring(tasks::both(peer.came(), peer.room()));
        }
        Ok(())
    }

    // fd สุดท้ายถูกปิด
    pub fn close(&self) {
        let (link, inbox, peer) = {
            let mut i = self.inner.lock();
            if core::mem::replace(&mut i.closed, true) {
                return;
            }
            i.bytes = 0;
            (core::mem::replace(&mut i.link, Link::New), core::mem::take(&mut i.inbox), i.peer.take())
        };
        tasks::ring(tasks::both(self.came(), self.room()));
        if let Some(peer) = peer.and_then(|p| p.upgrade()).filter(|_| self.kind != Kind::Datagram) {
            let mut i = peer.inner.lock();
            (i.ended, i.mute) = (true, true);
            i.reset |= !inbox.is_empty();
            drop(i);
            peer.arrived.fetch_add(1, Ordering::Relaxed);
            tasks::ring(tasks::both(peer.came(), peer.room()));
        }
        if let Link::Listening { waiting, .. } = link {
            waiting.iter().for_each(|s| s.close()); // โทรเข้ามาแล้วแต่ไม่มีใครรับ
        }
        close_all(inbox.into_iter().flat_map(|m| m.fds).map(Some).collect());
    }

    pub fn waiting_bytes(&self) -> usize {
        let i = self.inner.lock();
        if self.kind == Kind::Stream { i.bytes } else { i.inbox.front().map_or(0, |m| m.data.len()) }
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.inner.lock().link, Link::Listening { .. })
    }

    pub fn peer_who(&self) -> Option<Who> {
        self.inner.lock().them
    }

    pub fn name(&self, peer: bool) -> Result<Option<Arc<[u8]>>, i64> {
        let (name, other) = { let i = self.inner.lock(); (i.name.clone(), i.peer.clone()) };
        if !peer {
            return Ok(name);
        }
        let other = other.ok_or(-ENOTCONN)?.upgrade();
        Ok(other.and_then(|o| o.inner.lock().name.clone()))
    }

    // กระดิ่งของกล่องรับนี้: มีของมาถึง (หรือวางสาย) กับมีที่ว่าง (คนส่งรอใบนี้)
    pub fn came(&self) -> tasks::Bells {
        tasks::bell(self, 0)
    }

    pub fn room(&self) -> tasks::Bells {
        tasks::bell(self, 1)
    }

    // ทุกอย่างที่ทำให้ events เปลี่ยน: ของเข้ากล่องเรา หรือกล่องของอีกฝั่งว่างลง
    pub fn bells(&self) -> tasks::Bells {
        let peer = self.inner.lock().peer.clone().and_then(|p| p.upgrade());
        tasks::both(self.came(), peer.map_or([0; 4], |p| p.room()))
    }

    pub fn events(&self) -> u16 {
        let (mut e, peer) = {
            let i = self.inner.lock();
            let e = match &i.link {
                Link::Listening { waiting, .. } => return if waiting.is_empty() { 0 } else { IN },
                Link::New if self.kind != Kind::Datagram => return OUT | HANG_UP,
                _ => (if !i.inbox.is_empty() || i.ended { IN } else { 0 }) | (if i.ended { PEER_ENDED } else { 0 }) | (if i.ended && i.mute { HANG_UP } else { 0 }) | (if i.reset { FAILED } else { 0 }),
            };
            if i.mute {
                return e | OUT; // เขียนแล้วรู้ผลทันที (EPIPE)
            }
            (e, i.peer.clone())
        };
        e |= match peer.and_then(|p| p.upgrade()) {
            Some(p) => {
                let mut i = p.inner.lock();
                let free = i.closed || i.bytes < ROOM / 2 && i.inbox.len() < MOST_MESSAGES;
                i.crowded |= !free;
                if free { OUT } else { 0 }
            }
            None => OUT,
        };
        e
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        self.close();
    }
}

// socket ที่ถูกส่งเข้ากล่องของกันเองเป็นวง: fd หมดทุกโปรแกรมแล้วแต่ตัวนับไม่เหลือ 0 ไม่มีใครเข้าถึงได้อีก
// หาแบบเดียวกับตัวเก็บขยะ: เริ่มจากตัวที่ยังมีคนถือนอกกล่อง ไล่ไปทุกตัวที่อยู่ในกล่องของมัน ที่ไปไม่ถึงคือขยะ
// เรียกหลังปิด fd (ดู close_fd) ปิดขยะหนึ่งตัวอาจปิดตัวอื่นต่อ ๆ กันไป: ทำทีละคน ไม่ซ้อนกัน
pub fn collect() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if PASSED.lock().is_empty() || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    while collect_once() {}
    BUSY.store(false, Ordering::SeqCst);
}

// true = เจอขยะ (ดูใหม่อีกรอบ)
fn collect_once() -> bool {
    let all: Vec<Arc<Local>> = {
        let mut passed = PASSED.lock();
        passed.retain(|s| s.strong_count() > 0);
        let mut all: Vec<Arc<Local>> = Vec::new();
        for s in passed.iter().filter_map(|s| s.upgrade()) {
            if !all.iter().any(|a| Arc::ptr_eq(a, &s)) {
                all.push(s);
            }
        }
        *passed = all.iter().map(Arc::downgrade).collect();
        all
    };
    // ในกล่องของตัวที่ i มีตัวไหนบ้าง
    let inside: Vec<Vec<usize>> = all.iter().map(|s| {
        let i = s.inner.lock();
        i.inbox.iter().flat_map(|m| &m.fds).filter_map(|f| match &f.object.0 {
            Object::Unix(o) => all.iter().position(|a| Arc::ptr_eq(a, o)),
            _ => None,
        }).collect()
    }).collect();
    let mut held = alloc::vec![0u32; all.len()];
    inside.iter().flatten().for_each(|&i| held[i] += 1);
    let mut reached: Vec<bool> = all.iter().zip(&held).map(|(s, &h)| s.opens.load(Ordering::SeqCst) > h).collect();
    let mut todo: Vec<usize> = (0..all.len()).filter(|&i| reached[i]).collect();
    while let Some(i) = todo.pop() {
        for &next in &inside[i] {
            if !core::mem::replace(&mut reached[next], true) {
                todo.push(next);
            }
        }
    }
    let mut found = false;
    for (s, _) in all.iter().zip(&reached).filter(|(s, &r)| !r && !s.inner.lock().closed) {
        s.close();
        found = true;
    }
    found
}

// ---------- ข้อมูลที่แนบไปกับข้อความ (control message) ----------

// อ่านส่วนแนบของ sendmsg: SCM_RIGHTS (1) = รายการ fd, SCM_CREDENTIALS (2) = บอกว่าฉันเป็นใคร
pub fn read_control(address: u64, length: u64) -> Result<(Vec<Fd>, Who), i64> {
    let (mut fds, mut who) = (Vec::new(), Who::me());
    if length == 0 {
        return Ok((fds, who));
    }
    if length > 65536 {
        return Err(-EINVAL);
    }
    let b = user_slice(address, length).ok_or(-EFAULT)?.to_vec();
    let mut at = 0;
    while at + 16 <= b.len() {
        let size = u64_at(&b, at).unwrap_or(0) as usize; // รวมหัว 16 ไบต์
        if size < 16 || size > b.len() - at {
            return Err(-EINVAL);
        }
        let (level, kind, data) = (u32_at(&b, at + 8).unwrap_or(0), u32_at(&b, at + 12).unwrap_or(0), &b[at + 16..at + size]);
        match (level, kind) {
            (1, 1) => {
                for f in data.chunks_exact(4) {
                    let number = u32_at(f, 0).unwrap_or(0) as usize;
                    fds.push(state(|s| s.fds.get(number).cloned().flatten()).ok_or(-EBADF)?);
                }
            }
            (1, 2) if data.len() == 12 => {
                let v = |i: usize| match (u32_at(data, i * 4).unwrap_or(0), i) {
                    (pid, 0) => cage::real(pid).unwrap_or(0),
                    (id, _) => id,
                };
                // บอกว่าเป็นคนอื่นได้เฉพาะ root ไม่งั้นการถามว่า "ใคร" ไม่มีความหมาย
                if !tasks::cred().is_root() && (v(0) != who.pid || v(1) != who.uid || v(2) != who.gid) {
                    return Err(-EPERM);
                }
                who = Who { pid: v(0), uid: v(1), gid: v(2) };
            }
            (1, _) => return Err(-EINVAL),
            _ => {}
        }
        at += size.div_ceil(8) * 8;
    }
    if fds.len() > MOST_FDS {
        return Err(-ETOOMANYREFS);
    }
    Ok((fds, who))
}

// เขียนส่วนแนบให้ recvmsg: fd ได้เลขใหม่ในโปรแกรมที่รับ คืน (ใช้ไปกี่ไบต์, ธง) ธง 8 = ที่ไม่พอ บางส่วนถูกทิ้ง
pub fn write_control(address: u64, room: u64, mut fds: Vec<Fd>, who: Option<Who>, cloexec: bool) -> Result<(u64, u32), i64> {
    let (mut out, mut flags) = (Vec::new(), 0);
    let mut add = |kind: u32, data: &[u8]| {
        let start = out.len();
        out.extend_from_slice(&(16 + data.len() as u64).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(data);
        let full = (start + 16 + data.len()).div_ceil(8) * 8;
        out.resize(full.min(room as usize).max(start + 16 + data.len()), 0);
    };
    let mut left = room as usize;
    if let Some(who) = who {
        if left >= 28 {
            add(2, &who.bytes());
            left -= left.min(32);
        } else {
            flags |= 8;
        }
    }
    if !fds.is_empty() {
        let fit = left.saturating_sub(16) / 4;
        if fit < fds.len() {
            flags |= 8;
            close_all(fds.split_off(fit).into_iter().map(Some).collect());
        }
        let mut numbers = Vec::new();
        for f in fds {
            let n = install(Fd { cloexec, ..f }, 0);
            if n < 0 {
                flags |= 8;
                break;
            }
            numbers.extend_from_slice(&(n as u32).to_le_bytes());
        }
        if !numbers.is_empty() {
            add(1, &numbers);
        }
    }
    if !out.is_empty() && put(address, &out) < 0 {
        return Err(-EFAULT);
    }
    Ok((out.len() as u64, flags))
}
