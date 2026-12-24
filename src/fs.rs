// fs.rs — ระบบไฟล์: ต้นไม้ของโฟลเดอร์และไฟล์ แบบเดียวกับ Linux
//
// แนวคิด OS:
// - ของทุกชิ้น (ไฟล์ โฟลเดอร์ ทางลัด) คือ "inode": เจ้าของ สิทธิ์ เวลา และเนื้อหา แต่ไม่มีชื่อ
//   ชื่ออยู่ในโฟลเดอร์ ซึ่งเป็นแค่ตาราง (ชื่อ → inode) สองชื่อชี้ inode เดียวกันได้ (hard link)
// - บนดิสก์เป็น ext4 ของ Linux (ext4.rs + storage.rs) ใน RAM เก็บโครงสร้างทั้งหมดไว้ (เล็ก: ไม่กี่ร้อยไบต์ต่อไฟล์)
//   ls, stat, ค้นหา จึงไม่ต้องรอดิสก์เลย ส่วนเนื้อไฟล์อ่านเข้า RAM เมื่อมีคนเปิด (page cache ของ Linux)
//   ใช้นาน ๆ RAM ไม่พอก็ทิ้งไฟล์ที่ไม่ได้ใช้นานที่สุดออกจาก RAM ก่อน บนดิสก์ยังมีอยู่
// - เขียนไฟล์ = แก้ใน RAM แล้วกลับทันที งาน disksync เก็บสิ่งที่เปลี่ยนไปลงดิสก์ทุก 0.2 วินาที (write-back)
//   ลงเฉพาะส่วนที่เปลี่ยน: ไฟล์ 100 MB ที่แก้ตัวเดียว เขียนจริงแค่ 64 KB
// - เนื้อไฟล์ใน RAM เป็นชิ้น (chunk) ละ 64 KB โหลดเฉพาะชิ้นที่มีคนอ่าน ไฟล์จึงใหญ่กว่า RAM ได้
//   ทุกโปรแกรมที่เปิดไฟล์เดียวกัน (Handle) อ่าน/เขียนชิ้นเดียวกัน จึงเห็นของกันทันที
//
// - เจ้าของและสิทธิ์ (แบบ Unix): mode คือบิต 9 ตัว rwxrwxrwx (เจ้าของ / กลุ่ม / คนอื่น) เขียนเป็นเลขฐานแปดเช่น 644 = rw-r--r--
//   ทุกฟังก์ชันสาธารณะของ RamFs ตรวจสิทธิ์จาก Cred ของงานที่เรียก (tasks::cred) ผู้เรียกไม่ต้องตรวจเอง
//   สร้าง/ลบ/เปลี่ยนชื่อ = แก้ "โฟลเดอร์แม่" จึงต้องเขียนโฟลเดอร์แม่ได้ ไม่เกี่ยวกับสิทธิ์ของตัวไฟล์เอง
// - path ในเคอร์เนลเป็น path เต็มไม่มี / นำหน้า เช่น "docs/notes.txt" ("" = ราก)

use crate::ext4::{self, Attr, Extent, Volume};
use crate::spin::{SleepLock, SpinLock};
use crate::storage::Part;
use crate::users::Cred;
// alloc = ส่วนของไลบรารี Rust ที่ต้องใช้ heap (ไม่อยู่ใน core) ใช้ได้เพราะเรามี #[global_allocator] แล้ว
use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const MAX_NAME: usize = 255; // ชื่อแต่ละท่อน (เท่า Linux)
pub const MAX_PATH: usize = 1024; // path เต็ม
pub const CHUNK: usize = 64 * 1024; // ขนาดชิ้นของเนื้อไฟล์ใน RAM และหน่วยเล็กสุดที่เขียนลงดิสก์ของไฟล์ใหญ่

// เจ้าของและสิทธิ์
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub uid: u32,
    pub gid: u32,
    pub mode: u16, // 0o1000 = sticky (ใช้กับ /tmp: ทุกคนสร้างได้ แต่ลบของคนอื่นไม่ได้)
}

pub const R: u16 = 4; // อ่าน (โฟลเดอร์ = ดูรายชื่อ)
pub const W: u16 = 2; // เขียน (โฟลเดอร์ = เพิ่ม/ลบ/เปลี่ยนชื่อของข้างใน)
pub const X: u16 = 1; // รัน (โฟลเดอร์ = เดินผ่านเข้าไปข้างใน)

impl Meta {
    const DIR: Meta = Meta { uid: 0, gid: 0, mode: 0o755 };
    const FILE: Meta = Meta { uid: 0, gid: 0, mode: 0o644 };

    // ของใหม่: เจ้าของ = คนสร้าง
    fn new(cred: &Cred, mode: u16) -> Meta {
        Meta { uid: cred.uid, gid: cred.gid, mode }
    }

    // คนนี้ทำสิ่งที่ขอ (R/W/X รวมกันได้) ได้ไหม ดูแค่ชุดแรกที่ตรง: เจ้าของ → กลุ่ม → คนอื่น (กติกาของ Unix)
    pub fn allows(&self, cred: &Cred, want: u16) -> bool {
        if cred.uid == 0 {
            // root ผ่านทุกอย่าง ยกเว้นรันไฟล์ที่ไม่มีใครรันได้เลย
            return want & X == 0 || self.mode & 0o111 != 0;
        }
        let shift = if self.uid == cred.uid { 6 } else if cred.in_group(self.gid) { 3 } else { 0 };
        (self.mode >> shift) & want == want
    }

    // "rwxr-xr-x" (ตัวสุดท้ายเป็น t ถ้ามี sticky)
    pub fn text(&self) -> String {
        let mut out: String = (0..9).map(|i| if self.mode & (0o400 >> i) != 0 { b"rwx"[i % 3] as char } else { '-' }).collect();
        if self.mode & 0o1000 != 0 {
            out.pop();
            out.push(if self.mode & 1 != 0 { 't' } else { 'T' });
        }
        out
    }
}

// สิ่งที่ผิดพลาดได้ (enum ไม่มีข้อมูลข้างใน ใช้เป็น "รหัส error")
#[derive(Clone, Copy, Debug)]
pub enum FsError {
    NotFound,
    InvalidName,
    Exists,   // ชื่อนี้มีอยู่แล้ว
    NoFolder, // โฟลเดอร์ที่จะใส่ไม่มี
    IsFolder, // เป็นโฟลเดอร์ ใช้แบบไฟล์ไม่ได้
    NotEmpty, // ลบโฟลเดอร์ที่ยังมีของข้างใน
    ReadOnly, // ดิสก์/ไฟล์อ่านอย่างเดียว
    DiskFull,
    Quota,    // ผู้ใช้คนนี้ใช้ครบโควตาแล้ว
    DiskIo,   // อ่าน/เขียนดิสก์ไม่สำเร็จ
    Damaged,  // โครงสร้างบนดิสก์เพี้ยน
    TooBig,
    Stopped,  // ผู้ใช้สั่งหยุดกลางคัน
    Denied,    // ไม่มีสิทธิ์
    Loop,      // ทางลัดชี้วนกันเอง หรือปลายทางไม่ใช่ไฟล์
    Special,   // device ฯลฯ ของ Linux
    Busy,      // กำลังถูกรันอยู่ เขียนทับไม่ได้
    CrossDisk, // ย้ายข้ามดิสก์ด้วยการเปลี่ยนชื่อไม่ได้
}

// Display = วิธีแสดงผลด้วย {} ใน format เช่น writeln!(t, "error: {}", e)
impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let text = match self {
            FsError::NotFound => "No such file",
            FsError::InvalidName => "Invalid name (1-255 bytes, no /)",
            FsError::Exists => "That name is already used",
            FsError::NoFolder => "No such folder",
            FsError::IsFolder => "Is a folder",
            FsError::NotEmpty => "Folder is not empty",
            FsError::ReadOnly => "Read-only (use: mount -w NAME)",
            FsError::Quota => "Your disk quota is used up",
            FsError::DiskFull => "Disk is full",
            FsError::DiskIo => "Disk read/write failed",
            FsError::Damaged => "File system on the disk looks damaged",
            FsError::TooBig => "File is too big",
            FsError::Stopped => "Stopped",
            FsError::Denied => "Permission denied",
            FsError::Loop => "Too many links in a circle",
            FsError::Special => "Not a normal file",
            FsError::Busy => "This program is running, close it first",
            FsError::CrossDisk => "Can't rename across disks (copy it instead)",
        };
        f.write_str(text)
    }
}

// มีดิสก์ให้บันทึกไหม (ใช้บอกผู้ใช้ในแอป Files)
pub fn on_disk() -> bool {
    crate::storage::info().is_some()
}

// ---------- path ----------

// โฟลเดอร์แม่: "docs/a.txt" → "docs", "a.txt" → "" (ราก)
pub fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

// ชื่อท่อนสุดท้าย: "docs/a.txt" → "a.txt"
pub fn base_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

// ต่อชื่อเข้ากับโฟลเดอร์
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { String::from(name) } else { alloc::format!("{}/{}", dir, name) }
}

// โฟลเดอร์ที่รากแยก (chroot) ใช้ร่วมกับระบบจริง: บ้านของผู้ใช้, ดิสก์ USB, ที่ชั่วคราว (ที่วาง socket คุยกัน) และของที่เคอร์เนลแต่งขึ้น
pub fn is_shared(path: &str) -> bool {
    match path.split('/').next().unwrap_or("") {
        "proc" | "dev" | "sys" | "home" | "tmp" => true,
        "mnt" => !crate::fat::names().is_empty(), // ไม่มีดิสก์เสียบอยู่ = ใช้โฟลเดอร์ว่างของห้องนั้นเอง
        _ => false,
    }
}

// แปลงสิ่งที่ผู้ใช้พิมพ์เป็น path เต็ม: "/" นำหน้า = เริ่มจากราก ไม่งั้นเริ่มจาก cwd
// "." = ที่เดิม, ".." = ขึ้นไปหนึ่งชั้น (ที่รากแล้วก็อยู่ที่ราก แบบ Unix)
pub fn resolve(cwd: &str, input: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !input.starts_with('/') {
        parts.extend(cwd.split('/').filter(|p| !p.is_empty()));
    }
    for part in input.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

// ซ่อนจาก desktop/แอป Files/ls: ไฟล์ตั้งค่า (.cfg) และชื่อที่ขึ้นต้นด้วยจุด (แบบ Unix เช่น .trash)
pub fn is_hidden(name: &str) -> bool {
    name.ends_with(".cfg") || name.starts_with('.')
}

// ถังขยะ: โฟลเดอร์ซ่อน ".trash" ในบ้านของแต่ละคน ของที่ลบถูกย้ายมาไว้ที่นี่ (กู้คืนได้)
// ที่มาเดิมจดไว้ในไฟล์ ".trash/.origins" บรรทัดละ "ชื่อในถัง<Tab>path เดิม" (users::trash_dir บอก path เต็ม)
pub const TRASH: &str = ".trash";
const ORIGINS: &str = ".origins";
const RESERVE: usize = 16 * 1024 * 1024; // RAM ที่กันไว้ให้เคอร์เนล

pub fn in_trash(path: &str) -> bool {
    path.split('/').any(|part| part == TRASH)
}

// ชื่อ "a.txt" → "a-2.txt" (ส่วนขยายอยู่ท้ายเหมือนเดิม) ตัดให้ไม่เกิน MAX_NAME
fn numbered(name: &str, n: usize) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let tail = alloc::format!("-{}{}", n, ext);
    let mut stem = String::from(stem);
    while stem.len() + tail.len() > MAX_NAME && !stem.is_empty() {
        stem.pop(); // pop ตัดทีละตัวอักษร (ไม่ตัดกลางตัวไทย)
    }
    alloc::format!("{}{}", stem, tail)
}

// หนึ่งรายการในโฟลเดอร์ (ใช้แสดงผล)
#[derive(Clone)]
pub struct Entry {
    pub name: String, // ชื่อท่อนสุดท้าย
    pub is_dir: bool,
    pub size: usize, // ไฟล์ = ขนาด, โฟลเดอร์ = จำนวนของข้างใน
    pub meta: Meta,
    pub atime: u32, // เวลาเป็นวินาทีนับจาก 1970 (0 = ไม่รู้)
    pub mtime: u32, // แก้เนื้อหาล่าสุด
    pub ctime: u32, // แก้ข้อมูลของไฟล์ (สิทธิ์ ชื่อ) ล่าสุด
    pub id: u64,    // เลขประจำตัว (inode) 0 = ไม่มี (ดิสก์ FAT)
    pub links: u32, // มีกี่ชื่อชี้มา
    pub room: u64,  // กินที่บนดิสก์กี่ไบต์
    pub link: Option<String>, // เป็นทางลัดไปที่ไหน (is_dir และ size เป็นของปลายทาง)
    pub special: u16, // ท่อมีชื่อ, socket, device: ชนิดแบบ Unix (0 = ไฟล์/โฟลเดอร์/ทางลัดธรรมดา)
}

pub const FIFO_FILE: u16 = 0x1000;
pub const SOCKET_FILE: u16 = 0xC000;

impl Entry {
    // ของบนดิสก์ FAT: ระบบไฟล์นี้ไม่มีที่เก็บเจ้าของ แสดงเป็นของ root ที่ทุกคนอ่านได้
    pub fn on_fat(name: String, is_dir: bool, size: usize) -> Entry {
        Entry { name, is_dir, size, meta: if is_dir { Meta::DIR } else { Meta::FILE }, atime: 0, mtime: 0, ctime: 0, id: 0, links: 1, room: size as u64, link: None, special: 0 }
    }
}

fn cred() -> Cred {
    crate::tasks::cred()
}

pub type Data = Arc<Vec<u8>>;
type Id = u64; // เลขประจำตัวใน RAM: ของที่โหลดมาจากดิสก์ใช้เลข inode ของมันเอง ของใหม่นับต่อจาก 2^32
const TOP: Id = crate::ext4::ROOT as Id;

// หนึ่งชิ้นในระบบไฟล์ (inode) ไม่มีชื่อของตัวเอง: ชื่ออยู่ในโฟลเดอร์ที่ชี้มา
struct Node {
    ino: u32, // เลขบนดิสก์ (0 = ยังไม่เคยบันทึก)
    meta: Meta,
    names: u32, // มีกี่ชื่อชี้มา (hard link) เหลือ 0 = ลบจริง
    running: u32, // มีกี่โปรแกรมที่กำลังรันจากไฟล์นี้: ห้ามเขียนทับ (ETXTBSY) ลบ/เปลี่ยนชื่อได้
    opens: u32, // มีกี่ Handle เปิดอยู่: ลบชื่อแล้วเนื้อยังอยู่จนคนสุดท้ายปิด (กติกาของ Unix)
    atime: u32,
    mtime: u32, // เนื้อหาเปลี่ยนล่าสุด (วินาทีนับจาก 1970)
    ctime: u32, // ข้อมูลใน inode เปลี่ยนล่าสุด
    body: Body,
}

enum Body {
    File(Content),
    Dir(BTreeMap<String, Id>), // เรียงตามชื่อให้เอง และหาเร็วแม้มีหลายพันชื่อ
    Link(String),              // symlink: ข้อความที่เป็น path ปลายทาง
    Other(u16),                // device, pipe ฯลฯ บนดิสก์ที่ Linux เขียน: เห็นชื่อได้ เปิดไม่ได้
}

struct Content {
    size: usize,
    // ชิ้นที่อยู่ใน RAM (ไม่มีในนี้ = อยู่บนดิสก์ หรือเป็นรูที่อ่านได้ศูนย์) RefCell = เติมได้แม้ถือแค่ &self
    chunks: RefCell<BTreeMap<u32, Chunk>>,
    extents: Arc<Vec<Extent>>,
    valid: usize, // ของบนดิสก์ใช้ได้ถึงไบต์ไหน (ไฟล์ถูกตัดให้สั้นลง: เลยจากนี้เป็นของเก่า ต้องอ่านเป็นศูนย์)
    cut: usize,   // ถูกตัดสั้นสุดเหลือเท่าไรตั้งแต่เริ่มบันทึกรอบล่าสุด
    dirty: bool,  // มีอะไรต้องบันทึก (ชิ้นที่แก้ หรือขนาด)
    room: u64,    // กินที่บนดิสก์จริงกี่ไบต์ (ไฟล์มีรูกินน้อยกว่าขนาด) ใช้คิดโควตาและให้ du
}

struct Chunk {
    data: Data, // สั้นกว่า 64 KB ได้: ที่เหลือเป็นศูนย์
    dirty: bool, // ใหม่กว่าบนดิสก์: ห้ามทิ้ง
    stamp: u32,  // เพิ่มทุกครั้งที่ถูกแก้: บันทึกเสร็จแล้วเลขยังเท่าเดิม = ไม่มีใครแก้ระหว่างนั้น
    pin: Option<Arc<Pin>>, // มีโปรแกรมเอาชิ้นนี้ไปวางในหน่วยความจำตัวเอง (mmap)
    used: Cell<u64>, // ใช้ล่าสุดเมื่อไร (ไว้เลือกว่าจะทิ้งชิ้นไหนจาก RAM ก่อน)
}

// ชิ้นของไฟล์ที่ถูก mmap: RAM ก้อนเดียวกันอยู่ทั้งใน page cache และในหน่วยความจำของโปรแกรม
// ตราบใดที่มีโปรแกรมถือ Pin อยู่ ก้อนนี้ห้ามย้ายที่และห้ามทิ้ง การแก้ต้องแก้ในที่เดิม (Arc::make_mut จะก๊อปไปที่ใหม่ ใช้ไม่ได้)
pub struct Pin {
    data: Data, // ยาว 64 KB เต็มเสมอ และเริ่มต้นหน้า (4 KB) พอดี
    id: Id,
    index: u32,
}

impl Pin {
    pub fn physical(&self) -> u64 {
        self.data.as_ptr() as u64 // เคอร์เนล map RAM ตรงตัว: ที่อยู่ = ที่อยู่จริง
    }
}

// ชิ้นที่โปรแกรมเขียนผ่าน mmap ไปแล้ว (vm.rs เห็นจากบิต dirty ของ CPU) save() จะมาจดว่าต้องบันทึก
// ใส่ในนี้ได้แม้ถือกุญแจอื่นอยู่ และตัวชี้ในรายการนี้เองกันไม่ให้ชิ้นถูกทิ้งก่อน
static WRITTEN: SpinLock<Vec<Arc<Pin>>> = SpinLock::new(Vec::new());

pub fn written_by_map(pin: Arc<Pin>) {
    WRITTEN.lock().push(pin);
}

// เลขรุ่นของเนื้อ ไม่ซ้ำกันทั้งระบบ: บันทึกเสร็จแล้วเลขยังเท่าเดิม = ไม่มีใครแก้ระหว่างนั้น
// ห้ามนับแยกต่อชิ้น: ไฟล์ที่ถูกเขียนใหม่ทั้งไฟล์ระหว่างบันทึกได้ชิ้นใหม่ ถ้าเริ่มนับใหม่จะได้เลขซ้ำของเก่า
// แล้วของใหม่ถูกเข้าใจว่าบันทึกแล้ว (เคยทำข้อมูลหายเงียบ ๆ)
fn next_stamp() -> u32 {
    static LAST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    LAST.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

impl Chunk {
    fn new(data: Data, dirty: bool, used: u64) -> Chunk {
        Chunk { data, dirty, stamp: if dirty { next_stamp() } else { 0 }, pin: None, used: Cell::new(used) }
    }

    fn is_pinned(&self) -> bool {
        self.pin.as_ref().is_some_and(|p| Arc::strong_count(p) > 1)
    }

    // เนื้อที่จะไม่เปลี่ยนใต้มือคนที่เอาไป (ชิ้นที่ถูก mmap แก้ได้ตลอดเวลา จึงต้องก๊อป)
    fn stable(&self) -> Data {
        if self.is_pinned() { Arc::new(self.data.to_vec()) } else { self.data.clone() }
    }

    // แก้เนื้อ: work ได้ทั้งชิ้น ยาวอย่างน้อย len
    fn edit(&mut self, len: usize, work: impl FnOnce(&mut Vec<u8>)) {
        self.stamp = next_stamp();
        if self.is_pinned() {
            // SAFETY: ถือกุญแจ FS อยู่ (เคอร์เนลแก้ทีละคน) ความยาวไม่เปลี่ยน (เต็ม 64 KB แล้ว) จึงไม่มีการย้ายที่
            // โปรแกรมที่ mmap ไว้อาจอ่าน/เขียนพร้อมกันได้ ซึ่งเป็นความหมายของ MAP_SHARED อยู่แล้ว
            let mut view = unsafe { Vec::from_raw_parts(self.data.as_ptr() as *mut u8, CHUNK, CHUNK) };
            work(&mut view);
            assert!(view.len() == CHUNK && view.as_ptr() == self.data.as_ptr());
            core::mem::forget(view);
            return;
        }
        self.pin = None;
        // make_mut: ถ้ากำลังบันทึกชิ้นนี้อยู่ ได้สำเนา 64 KB มาแก้แทน ของที่กำลังลงดิสก์ไม่เพี้ยน
        let data = Arc::make_mut(&mut self.data);
        if data.len() < len {
            data.resize(len, 0);
        }
        work(data);
    }
}

impl Content {
    fn new() -> Content {
        Content { size: 0, chunks: RefCell::new(BTreeMap::new()), extents: Arc::new(Vec::new()), valid: 0, cut: usize::MAX, dirty: true, room: 0 }
    }

    // ชิ้นที่ i บนดิสก์มีเนื้อกี่ไบต์ (0 = ไม่ต้องอ่านดิสก์ เป็นศูนย์ล้วน)
    fn on_disk(&self, i: u32) -> usize {
        if self.extents.is_empty() { 0 } else { self.valid.saturating_sub(i as usize * CHUNK).min(CHUNK) }
    }
}

// ชิ้นหนึ่งกินที่บนดิสก์เท่าไร
fn on_disk_size(bytes: usize) -> u64 {
    bytes.next_multiple_of(4096) as u64
}

// โควตา: ที่ดิสก์และจำนวนไฟล์ของผู้ใช้คนหนึ่ง (นับตามเจ้าของไฟล์ แบบ Linux)
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
}

pub struct RamFs {
    nodes: BTreeMap<Id, Node>,
    next: Id,
    roots: Vec<String>, // รากแยก (chroot) ที่เคยเปิดใช้ เช่น "debian": ลิงก์ข้างในที่ขึ้นต้นด้วย / หมายถึงรากนี้
    links: usize, // มี symlink กี่อัน (0 = ไม่ต้องเสียเวลาหาลิงก์ใน path)
    // สิ่งที่ยังไม่ได้บันทึกลงดิสก์
    dirty: BTreeSet<Id>,
    names: BTreeSet<(Id, String)>, // ชื่อนี้ในโฟลเดอร์นี้เปลี่ยน (เพิ่ม ลบ หรือชี้ไปที่อื่น)
    dead: Vec<u32>,                // inode บนดิสก์ที่ลบแล้ว
    pending: u64,                  // ไบต์ที่รอเขียน
    saving: u64,                   // ไบต์ที่กำลังเขียนอยู่ตอนนี้
    loaded: Cell<bool>,            // มีไฟล์ถูกอ่านเข้า RAM ตั้งแต่ตรวจครั้งก่อน
    clock: Cell<u64>,
    usage: BTreeMap<u32, Usage>, // uid → ใช้ไปเท่าไร
    limits: BTreeMap<u32, Usage>, // uid → ใช้ได้ไม่เกินเท่าไร (0 = ไม่จำกัด)
    // เลขรุ่น: เพิ่มทุกครั้งที่ไฟล์เปลี่ยน (desktop ดูเลขนี้ว่าต้องวาดไอคอนใหม่ไหม ไม่ต้องเทียบรายชื่อทุกรอบ)
    version: u64,
}

pub static FS: SpinLock<RamFs> = SpinLock::new(RamFs::empty());

// ---------- บันทึกลงดิสก์ ----------

// ของที่เปลี่ยนหนึ่งชุด: ถ่ายจาก RAM ตอนถือกุญแจ FS (สั้นมาก) แล้ว storage.rs เขียนลงดิสก์โดยไม่ถือกุญแจ
pub struct Changes {
    pub nodes: Vec<Change>,
    pub names: Vec<Name>,
    pub dead: Vec<u32>,
    pub inos: BTreeMap<u64, u32>, // เลขใน RAM → เลขบนดิสก์ ของทุกตัวที่ถูกอ้างถึง
    bytes: u64,
}

pub struct Change {
    pub id: u64,
    pub ino: u32,
    pub attr: Attr,
    pub work: Work,
}

pub enum Work {
    Attr, // เปลี่ยนแค่เจ้าของ สิทธิ์ เวลา
    Dir,
    Link(String),
    // ชิ้นที่แก้ (เลขชิ้น, เนื้อ) ที่อยู่เดิม และของเดิมบนดิสก์ใช้ได้ถึงไบต์ไหน
    File { chunks: Vec<(u32, Data)>, stamps: Vec<u32>, extents: Arc<Vec<Extent>>, valid: usize },
}

pub struct Name {
    pub dir: u64,
    pub name: String,
    pub child: Option<(u64, u16)>, // (ใคร, ชนิด) None = ชื่อนี้ถูกลบ
}

// ทำทีละคน: ใครเรียกระหว่างที่อีกงานกำลังบันทึก จะได้กลับมาเมื่อของทั้งหมดลงดิสก์แล้วจริง ๆ (power.rs อาศัยข้อนี้)
static SAVING: SleepLock = SleepLock::new();
static STARTED: AtomicU64 = AtomicU64::new(0); // เริ่มบันทึกไปกี่ครั้ง
static SAVED: AtomicU64 = AtomicU64::new(0); // ครั้งล่าสุดที่ลงดิสก์ครบคือครั้งที่เท่าไร
static RETRY: AtomicU64 = AtomicU64::new(0); // บันทึกไม่สำเร็จ: ลองใหม่เมื่อถึงเวลานี้

// บันทึกเฉพาะสิ่งที่เปลี่ยน (งาน disksync เรียกทุก 0.2 วินาที ไม่มีอะไรเปลี่ยนก็จบทันที)
pub fn sync() {
    if crate::pic::ticks() < RETRY.load(Ordering::Relaxed) {
        return;
    }
    // หลาย thread สั่งพร้อมกัน (ฐานข้อมูลทุกตัวใน Chromium): ใครได้คิวก่อนบันทึกให้ทุกคน
    // การบันทึกที่ "เริ่ม" หลังเราเรียกมีของของเราครบแล้ว ไม่ต้องทำซ้ำ
    let want = STARTED.load(Ordering::SeqCst) + 1;
    let _saving = SAVING.lock();
    if SAVED.load(Ordering::SeqCst) < want {
        save_held();
    }
}

// บันทึกเดี๋ยวนี้ และบอกว่าลงดิสก์จริงไหม
pub fn save_now() -> bool {
    save()
}

fn save() -> bool {
    let _saving = SAVING.lock();
    save_held()
}

// ต้องถือ SAVING แล้ว
fn save_held() -> bool {
    let number = STARTED.fetch_add(1, Ordering::SeqCst) + 1;
    crate::vm::collect_written(); // สิ่งที่โปรแกรมเขียนผ่าน mmap ตั้งแต่ครั้งก่อน
    settle();
    let changes = FS.lock().snapshot();
    let mut good = true;
    if let Some(mut changes) = changes {
        let start = crate::pic::ticks();
        let result = crate::storage::save(&mut changes); // ช้า: ไม่ถือกุญแจ FS จึงไม่มีใครต้องรอ
        good = result.is_ok();
        let mut fs = FS.lock();
        match result {
            Ok((written, extents)) => {
                if !changes.nodes.is_empty() || !changes.names.is_empty() {
                    serial_println!("disk: saved {} files, {} names, {} KB in {} ms", changes.nodes.len(), changes.names.len(), written / 1024, (crate::pic::ticks() - start) * 1000 / crate::pic::TIMER_HZ);
                }
                fs.saved(changes, extents);
            }
            Err(e) => {
                serial_println!("disk: save failed: {:?}, trying again soon", e);
                fs.not_saved(changes);
                RETRY.store(crate::pic::ticks() + 5 * crate::pic::TIMER_HZ, Ordering::Relaxed);
            }
        }
    }
    FS.lock().trim();
    if good {
        SAVED.store(number, Ordering::SeqCst);
    }
    good
}

// จัดการของที่คนอื่นฝากไว้ตอนไม่ว่างถือกุญแจ FS: Handle ที่ปิด และชิ้นที่ถูกเขียนผ่าน mmap
fn settle() {
    let (closed, written) = (core::mem::take(&mut *CLOSED.lock()), core::mem::take(&mut *WRITTEN.lock()));
    let mut fs = FS.lock();
    written.iter().for_each(|pin| fs.mark_written(pin));
    closed.into_iter().for_each(|(id, text)| {
        if let Some(n) = fs.nodes.get_mut(&id).filter(|_| text) {
            n.running = n.running.saturating_sub(1);
        }
        fs.closed(id);
    });
}

// ทิ้งเนื้อไฟล์ที่ไม่ได้ใช้นานจน RAM ว่างถึง goal ไบต์ (vm.rs เรียกตอน RAM ใกล้หมด) คืน true = ถึง
pub fn shrink(goal: usize) -> bool {
    settle();
    FS.lock().forget(|_| crate::heap::free_bytes() >= goal);
    crate::heap::free_bytes() >= goal
}

// มีเนื้อไฟล์ที่แก้แล้วรอลงดิสก์ (ทิ้งจาก RAM ไม่ได้จนกว่าจะบันทึก): บันทึกเดี๋ยวนี้ คืน false = ไม่มี หรือบันทึกไม่ได้
pub fn save_pending() -> bool {
    crate::storage::ready() && FS.lock().pending > 0 && save()
}

// ก่อนปิดเครื่อง: บันทึกให้หมด แล้วจดบนดิสก์ว่าปิดเรียบร้อย คืน false = ยังมีของที่บันทึกไม่ได้
pub fn close() -> bool {
    FS.lock().drop_nameless();
    let good = save();
    let _saving = SAVING.lock();
    good && crate::storage::close()
}

impl RamFs {
    const fn empty() -> RamFs {
        RamFs {
            nodes: BTreeMap::new(),
            next: 1 << 32,
            links: 0,
            roots: Vec::new(),
            dirty: BTreeSet::new(),
            names: BTreeSet::new(),
            dead: Vec::new(),
            pending: 0,
            saving: 0,
            loaded: Cell::new(false),
            clock: Cell::new(0),
            usage: BTreeMap::new(),
            limits: BTreeMap::new(),
            version: 0,
        }
    }

    // ---------- โควตา ----------

    fn charge(&mut self, uid: u32, bytes: i64, files: i64) {
        let u = self.usage.entry(uid).or_default();
        u.bytes = u.bytes.saturating_add_signed(bytes);
        u.files = u.files.saturating_add_signed(files);
    }

    // เจ้าของคนนี้ใช้เพิ่มอีกได้ไหม (root ไม่มีโควตา)
    fn check_quota(&self, uid: u32, bytes: u64, files: u64) -> Result<(), FsError> {
        let Some(limit) = self.limits.get(&uid).filter(|_| uid != 0) else { return Ok(()) };
        let now = self.usage.get(&uid).copied().unwrap_or_default();
        let over = |used: u64, more: u64, limit: u64| more > 0 && limit > 0 && used + more > limit;
        if over(now.bytes, bytes, limit.bytes) || over(now.files, files, limit.files) { Err(FsError::Quota) } else { Ok(()) }
    }

    pub fn usage_of(&self, uid: u32) -> (Usage, Usage) {
        (self.usage.get(&uid).copied().unwrap_or_default(), self.limits.get(&uid).copied().unwrap_or_default())
    }

    // ตั้งโควตา (0 = ไม่จำกัด) users.rs ตรวจสิทธิ์และจดลง /etc/quota
    pub fn set_limit(&mut self, uid: u32, limit: Usage) {
        if limit == Usage::default() { self.limits.remove(&uid); } else { self.limits.insert(uid, limit); }
    }

    fn cost(n: &Node) -> u64 {
        match &n.body {
            Body::File(c) => c.room,
            Body::Dir(_) => 4096,
            _ => 0,
        }
    }

    fn count_usage(&mut self) {
        self.usage.clear();
        let all: Vec<(u32, u64)> = self.nodes.values().map(|n| (n.meta.uid, Self::cost(n))).collect();
        for (uid, bytes) in all {
            self.charge(uid, bytes as i64, 1);
        }
    }

    // ไฟล์กินที่เปลี่ยนไปเป็น room ไบต์
    fn set_room(&mut self, id: Id, room: u64) {
        if let Some(Node { body: Body::File(c), meta, .. }) = self.nodes.get_mut(&id) {
            let (uid, change) = (meta.uid, room as i64 - c.room as i64);
            c.room = room;
            if change != 0 {
                self.charge(uid, change, 0);
            }
        }
    }

    // เริ่มใหม่ มีแค่ราก (ino = เลขของรากบนดิสก์: ดิสก์ที่เพิ่ง format มีรากอยู่แล้วเสมอ)
    pub fn reset(&mut self) {
        let version = self.version + 1;
        let limits = core::mem::take(&mut self.limits);
        *self = RamFs::empty();
        (self.version, self.limits) = (version, limits);
        let now = now();
        let root = Node { ino: crate::ext4::ROOT, meta: Meta::DIR, names: 1, opens: 0, running: 0, atime: now, mtime: now, ctime: now, body: Body::Dir(BTreeMap::new()) };
        self.nodes.insert(TOP, root);
        self.dirty.insert(TOP);
    }

    // อ่านโครงสร้างทั้งหมด (ชื่อ เจ้าของ เวลา ที่อยู่ข้อมูล) จากดิสก์ ตัวเนื้อไฟล์ยังไม่อ่านจนกว่าจะมีคนเปิด
    pub fn attach(&mut self, v: &mut Volume<Part>) -> Result<(), crate::ext4::Error> {
        let mut found = BTreeMap::new();
        v.each_inode(|ino, attr, body| {
            if ino == crate::ext4::ROOT || ino > 10 {
                found.insert(ino, (attr, body));
            }
        })?;
        self.reset();
        self.dirty.clear();
        let mut todo = Vec::new();
        let (attr, _) = found.remove(&crate::ext4::ROOT).ok_or(crate::ext4::Error::Damaged("no root folder"))?;
        self.nodes.insert(TOP, Self::node_of(crate::ext4::ROOT, &attr, Body::Dir(BTreeMap::new())));
        todo.push(crate::ext4::ROOT);
        while let Some(dir) = todo.pop() {
            for (name, ino) in v.list(dir)? {
                let id = ino as Id;
                if let Some((attr, seen)) = found.remove(&ino) {
                    use crate::ext4::Body as Seen;
                    let body = match (attr.mode & ext4::KIND, seen) {
                        (ext4::DIR, _) => {
                            todo.push(ino);
                            Body::Dir(BTreeMap::new())
                        }
                        (ext4::LINK, Seen::Link(target)) => Body::Link(target),
                        (ext4::LINK, _) => Body::Link(String::from_utf8_lossy(&v.read_file(ino)?).into_owned()),
                        (ext4::FILE, seen) => {
                            let extents = match seen {
                                Seen::Extents(list) => list,
                                _ => v.extents(ino)?,
                            };
                            let room = extents.iter().map(|e| e.len as u64).sum::<u64>() * v.block_size() as u64;
                            Body::File(Content { size: attr.size as usize, valid: attr.size as usize, extents: Arc::new(extents), dirty: false, room, ..Content::new() })
                        }
                        (kind, _) => Body::Other(kind),
                    };
                    self.links += matches!(body, Body::Link(_)) as usize;
                    self.nodes.insert(id, Self::node_of(ino, &attr, body));
                } else {
                    // เจอแล้วจากชื่ออื่น = hard link (โฟลเดอร์มีได้ชื่อเดียว) หรือชื่อที่ไม่มีเจ้าของ (ดิสก์เสีย)
                    match self.nodes.get_mut(&id) {
                        Some(n) if !matches!(n.body, Body::Dir(_)) => n.names += 1,
                        _ => {
                            serial_println!("disk: \"{}\" points to nothing, skipped", name);
                            continue;
                        }
                    }
                }
                if let Some(Node { body: Body::Dir(list), .. }) = self.nodes.get_mut(&(dir as Id)) {
                    list.insert(name, id);
                }
            }
        }
        // inode ที่ไม่มีชื่อไหนชี้ถึง: ไฟดับระหว่างบันทึกก้อนใหญ่ คืนที่ให้ดิสก์
        if !v.is_read_only() && !found.is_empty() {
            serial_println!("disk: {} files without a name, their space is free again", found.len());
            self.dead.extend(found.keys());
        }
        self.count_usage();
        Ok(())
    }

    fn node_of(ino: u32, a: &Attr, body: Body) -> Node {
        Node { ino, meta: Meta { uid: a.uid, gid: a.gid, mode: a.mode & 0o7777 }, names: 1, opens: 0, running: 0, atime: a.atime, mtime: a.mtime, ctime: a.ctime, body }
    }

    // ถ่ายสิ่งที่เปลี่ยนตั้งแต่ครั้งก่อน เนื้อไฟล์เป็นแค่ตัวชี้ (Arc) จึงเร็วไม่ว่าไฟล์จะใหญ่แค่ไหน
    fn snapshot(&mut self) -> Option<Changes> {
        if !crate::storage::ready() {
            // ไม่มีดิสก์: ไม่ต้องจำว่าอะไรเปลี่ยน (เนื้อไฟล์ยัง dirty อยู่ จึงไม่ถูกทิ้งจาก RAM)
            self.dirty.clear();
            self.names.clear();
            self.dead.clear();
            self.pending = 0;
            return None;
        }
        if self.dirty.is_empty() && self.names.is_empty() && self.dead.is_empty() {
            return None;
        }
        let mut out = Changes { nodes: Vec::new(), names: Vec::new(), dead: core::mem::take(&mut self.dead), inos: BTreeMap::new(), bytes: core::mem::take(&mut self.pending) };
        self.saving = out.bytes;
        for id in core::mem::take(&mut self.dirty) {
            if let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&id) {
                c.cut = usize::MAX;
            }
            let Some(n) = self.nodes.get(&id) else { continue };
            let (kind, size, links) = match &n.body {
                Body::File(c) => (ext4::FILE, c.size, n.names),
                Body::Link(target) => (ext4::LINK, target.len(), n.names),
                // โฟลเดอร์มีชื่อชี้มา 2 + จำนวนโฟลเดอร์ย่อย (ตัวมันเอง ".", และ ".." ของลูกทุกตัว)
                Body::Dir(list) => (ext4::DIR, 0, 2 + list.values().filter(|c| self.is_folder(**c)).count() as u32),
                Body::Other(kind) => (*kind, 0, n.names),
            };
            let attr = Attr { mode: kind | n.meta.mode, uid: n.meta.uid, gid: n.meta.gid, size: size as u64, links: links.min(65000) as u16, atime: n.atime, mtime: n.mtime, ctime: n.ctime };
            let work = match &n.body {
                Body::File(c) if c.dirty => {
                    let chunks = c.chunks.borrow();
                    // ไฟล์แตกเป็นหลายท่อนบนดิสก์มาก และทั้งไฟล์อยู่ใน RAM พอดี: เขียนใหม่ให้ติดกัน จะได้อ่านเร็ว
                    let whole = c.extents.len() > 8 + c.size / (4 * CHUNK) && chunks.len() == c.size.div_ceil(CHUNK) && crate::storage::free().is_some_and(|f| f > 4 * c.size as u64 + (64 << 20));
                    let chunks = chunks.iter().filter(|(_, chunk)| chunk.dirty || whole).collect::<Vec<_>>();
                    let stamps = chunks.iter().map(|(_, chunk)| chunk.stamp).collect();
                    let chunks = chunks.into_iter().map(|(i, chunk)| {
                        // โปรแกรมเขียนเลยท้ายไฟล์ในหน้าสุดท้ายได้: บนดิสก์ต้องเป็นศูนย์
                        let len = c.size.saturating_sub(*i as usize * CHUNK).min(CHUNK);
                        if chunk.is_pinned() && len < CHUNK {
                            return (*i, Arc::new(chunk.data[..len].to_vec()));
                        }
                        // ชิ้นที่ mmap ไว้ไม่ก๊อป (อาจมีเป็นร้อย MB ตอน RAM ใกล้หมดพอดี) โปรแกรมเขียนเพิ่มระหว่างที่กำลังลงดิสก์ได้
                        // แต่ CPU จะติดบิต dirty ให้ใหม่ (collect_written ล้างไปก่อนหน้านี้แล้ว) รอบหน้าจึงถูกบันทึกอีกครั้ง
                        (*i, chunk.data.clone())
                    }).collect();
                    Work::File { chunks, stamps, extents: c.extents.clone(), valid: c.valid }
                }
                Body::Link(target) if n.ino == 0 => Work::Link(target.clone()),
                Body::Dir(_) => Work::Dir,
                _ => Work::Attr,
            };
            if n.ino != 0 {
                out.inos.insert(id, n.ino);
            }
            out.nodes.push(Change { id, ino: n.ino, attr, work });
        }
        for (dir, name) in core::mem::take(&mut self.names) {
            let Some(Node { body: Body::Dir(list), ino, .. }) = self.nodes.get(&dir) else { continue }; // โฟลเดอร์ถูกลบไปทั้งใบ
            if *ino != 0 {
                out.inos.insert(dir, *ino);
            }
            let child = list.get(&name).and_then(|id| self.nodes.get(id).map(|n| (*id, n)));
            let child = child.map(|(id, n)| {
                if n.ino != 0 {
                    out.inos.insert(id, n.ino);
                }
                (id, match &n.body {
                    Body::File(_) => ext4::FILE,
                    Body::Dir(_) => ext4::DIR,
                    Body::Link(_) => ext4::LINK,
                    Body::Other(kind) => *kind,
                })
            });
            out.names.push(Name { dir, name, child });
        }
        Some(out)
    }

    // ชุดนั้นลงดิสก์แล้ว: จดเลข inode และที่อยู่ใหม่ (extents ตรงกับ changes.nodes ตัวต่อตัว)
    fn saved(&mut self, changes: Changes, extents: Vec<Option<Vec<Extent>>>) {
        self.saving = 0;
        for (change, extents) in changes.nodes.into_iter().zip(extents) {
            let Some(n) = self.nodes.get_mut(&change.id) else {
                // ถูกลบระหว่างที่กำลังบันทึก: รอบหน้าลบบนดิสก์ด้วย (ถ้ามีเลขอยู่ก่อนแล้ว คนลบจดไว้ให้แล้ว)
                if !changes.inos.contains_key(&change.id) {
                    self.dead.push(change.ino);
                }
                continue;
            };
            n.ino = change.ino;
            let size = change.attr.size as usize;
            let (Body::File(c), Work::File { chunks, stamps, .. }, Some(extents)) = (&mut n.body, change.work, extents) else { continue };
            c.extents = Arc::new(extents);
            c.valid = size.min(c.cut);
            let mut held = c.chunks.borrow_mut();
            for ((i, _), stamp) in chunks.into_iter().zip(stamps) {
                // เลขเดิม = ไม่มีใครแก้ระหว่างที่บันทึก
                if let Some(chunk) = held.get_mut(&i).filter(|chunk| chunk.stamp == stamp) {
                    chunk.dirty = false;
                }
            }
            c.dirty = c.size != size || c.cut != usize::MAX || held.values().any(|chunk| chunk.dirty);
            drop(held);
            if !c.dirty {
                // ตัวเลขจริงจากดิสก์แทนที่ประมาณไว้
                let room = c.extents.iter().map(|e| e.len as u64).sum::<u64>() * crate::storage::block_size() as u64;
                self.set_room(change.id, room);
            }
            self.loaded.set(true);
        }
    }

    fn not_saved(&mut self, changes: Changes) {
        self.saving = 0;
        self.pending += changes.bytes;
        self.dirty.extend(changes.nodes.iter().map(|c| c.id).filter(|id| self.nodes.contains_key(id)));
        self.names.extend(changes.names.into_iter().map(|n| (n.dir, n.name)));
        self.dead.extend(changes.dead);
        for change in &changes.nodes {
            if let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&change.id) {
                c.dirty |= matches!(change.work, Work::File { .. });
            }
        }
    }

    // Handle หนึ่งถูกปิด: ไฟล์ที่ไม่มีชื่อเหลือแล้วหายไปจริงตอนนี้
    fn closed(&mut self, id: Id) {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.opens = n.opens.saturating_sub(1);
            if n.names == 0 {
                self.let_go(id);
            }
        }
    }

    // ก่อนปิดเครื่อง: ไฟล์ที่ถูกลบแล้วแต่ยังมีคนเปิดค้าง ไม่ต้องรอเขาปิด
    fn drop_nameless(&mut self) {
        let list: Vec<Id> = self.nodes.iter().filter(|(_, n)| n.names == 0).map(|(id, _)| *id).collect();
        for id in list {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.opens = 0;
            }
            self.let_go(id);
        }
    }

    // ---------- เนื้อไฟล์: RAM กับดิสก์ ----------

    // ชิ้นที่ i ถ้าอยู่ใน RAM แล้ว (หรือไม่ต้องอ่านดิสก์)
    fn cached(&self, c: &Content, i: u32) -> Option<Data> {
        if let Some(chunk) = c.chunks.borrow().get(&i) {
            self.clock.set(self.clock.get() + 1);
            chunk.used.set(self.clock.get());
            return Some(chunk.stable());
        }
        (c.on_disk(i) == 0).then(Data::default)
    }

    // ชิ้นที่ i อ่านจากดิสก์ตรงนี้เลยถ้ายังไม่มี (ถือกุญแจ FS อยู่ ใช้กับไฟล์เล็ก) ไฟล์ใหญ่ใช้ page_in
    fn chunk(&self, id: Id, i: u32) -> Result<Data, FsError> {
        let c = self.file(id)?;
        if let Some(data) = self.cached(c, i) {
            return Ok(data);
        }
        if !self.make_room(CHUNK) {
            return Err(FsError::TooBig);
        }
        let mut data = alloc::vec![0u8; c.on_disk(i)];
        crate::storage::read(&c.extents, i as u64 * CHUNK as u64, &mut data).map_err(|_| FsError::DiskIo)?;
        let data = Arc::new(data);
        self.keep(c, i, &data);
        Ok(data)
    }

    // จำชิ้นที่เพิ่งอ่านมาจากดิสก์
    fn keep(&self, c: &Content, i: u32, data: &Data) {
        self.clock.set(self.clock.get() + 1);
        c.chunks.borrow_mut().entry(i).or_insert_with(|| Chunk::new(data.clone(), false, self.clock.get()));
        self.loaded.set(true);
    }

    // เนื้อทั้งไฟล์เป็นก้อนเดียว (ไฟล์ชิ้นเดียวได้ตัวชี้ร่วม ไม่ก๊อป)
    fn content(&self, id: Id) -> Result<Data, FsError> {
        let size = self.file(id)?.size;
        if size <= CHUNK {
            let data = self.chunk(id, 0)?;
            if data.len() == size {
                return Ok(data);
            }
        }
        if !self.make_room(size) {
            return Err(FsError::TooBig);
        }
        let mut out = alloc::vec![0u8; size];
        for (i, part) in out.chunks_mut(CHUNK).enumerate() {
            let data = self.chunk(id, i as u32)?;
            let n = data.len().min(part.len());
            part[..n].copy_from_slice(&data[..n]);
        }
        Ok(Arc::new(out))
    }

    fn file(&self, id: Id) -> Result<&Content, FsError> {
        match self.nodes.get(&id).map(|n| &n.body) {
            Some(Body::File(c)) => Ok(c),
            Some(Body::Dir(_)) => Err(FsError::IsFolder),
            Some(Body::Link(_)) => Err(FsError::Loop),
            Some(Body::Other(_)) => Err(FsError::Special),
            None => Err(FsError::NotFound),
        }
    }

    // ทำให้ RAM ว่างพอสำหรับ need ไบต์ โดยทิ้งเนื้อไฟล์ที่มีบนดิสก์อยู่แล้ว (นานไม่ใช้ทิ้งก่อน)
    fn make_room(&self, need: usize) -> bool {
        let goal = need.saturating_add(RESERVE);
        // ว่างรวมพอยังไม่พอ ต้องมีก้อนที่ติดกันด้วย ไม่งั้นเนื้อไฟล์จะไปกินก้อนสำรองของเคอร์เนล (heap.rs)
        let enough = |goal: usize| {
            let (free, largest) = crate::heap::room();
            free > goal && largest >= need.saturating_sub(CHUNK).clamp(need.min(CHUNK), 1 << 20) // ผู้เรียกขอเผื่อไว้หนึ่งชิ้นเสมอ
        };
        if !enough(goal) {
            self.forget(|_| enough(goal + 4 * RESERVE));
        }
        enough(goal)
    }

    fn forget(&self, enough: impl Fn(usize) -> bool) {
        let mut list: Vec<(u64, &Content, u32)> = Vec::new();
        let mut held = 0;
        for n in self.nodes.values() {
            if let Body::File(c) = &n.body {
                for (i, chunk) in c.chunks.borrow().iter().filter(|(_, chunk)| !chunk.dirty && !chunk.is_pinned()) {
                    held += chunk.data.len();
                    list.push((chunk.used.get(), c, *i));
                }
            }
        }
        if enough(held) {
            return;
        }
        list.sort_unstable_by_key(|(used, ..)| *used);
        for (_, c, i) in list {
            if let Some(chunk) = c.chunks.borrow_mut().remove(&i) {
                held -= chunk.data.len();
            }
            if enough(held) {
                break;
            }
        }
    }

    // ไฟล์ที่จำไว้ใน RAM รวมกันไม่เกินหนึ่งในสี่ของ RAM และเหลือ RAM ว่างให้โปรแกรมอย่างน้อยหนึ่งในสี่เสมอ
    fn trim(&mut self) {
        let part = crate::heap::size() / 4;
        let short = || crate::heap::free_bytes() < part;
        if crate::storage::ready() && (self.loaded.replace(false) || short()) {
            let most = part.max(64 << 20);
            self.forget(|held| held <= most && !short());
        }
    }

    // เปลี่ยนเนื้อทั้งไฟล์ ชิ้นที่เหมือนเดิมไม่ต้องเขียนลงดิสก์ซ้ำ
    fn put_content(&mut self, id: Id, data: Data) {
        let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&id) else { return };
        let old = core::mem::take(c.chunks.get_mut());
        let mut added = 0;
        for i in 0..data.len().div_ceil(CHUNK) {
            let part = &data[i * CHUNK..(i * CHUNK + CHUNK).min(data.len())];
            let chunk = match old.get(&(i as u32)) {
                Some(chunk) if chunk.data.as_slice() == part => Chunk { stamp: chunk.stamp, ..Chunk::new(chunk.stable(), chunk.dirty, chunk.used.get()) },
                _ => {
                    added += on_disk_size(part.len());
                    { let stamp = next_stamp(); Chunk { stamp, ..Chunk::new(if part.len() == data.len() { data.clone() } else { Arc::new(part.to_vec()) }, true, self.clock.get()) } }
                }
            };
            c.chunks.get_mut().insert(i as u32, chunk);
        }
        c.size = data.len();
        c.valid = c.valid.min(data.len());
        c.cut = c.cut.min(data.len());
        c.dirty = true;
        self.pending += added;
        self.set_room(id, on_disk_size(data.len()));
        self.written(id);
    }

    // เนื้อเปลี่ยน: เวลาแก้ไขเป็นตอนนี้
    fn written(&mut self, id: Id) {
        let now = now();
        if let Some(n) = self.nodes.get_mut(&id) {
            (n.mtime, n.ctime) = (now, now);
        }
        self.changed(id);
    }

    // เขียนลงชิ้นเดียว ตั้งแต่ไบต์ at ของไฟล์ (bytes ต้องไม่ข้ามชิ้น) คืน false = ต้องอ่านชิ้นนี้จากดิสก์ก่อน (page_in) แล้วเรียกใหม่
    fn poke(&mut self, id: Id, at: usize, bytes: &[u8]) -> Result<bool, FsError> {
        if self.nodes.get(&id).is_some_and(|n| n.running & SWAPPING != 0) {
            return Err(FsError::Busy);
        }
        let (i, from) = ((at / CHUNK) as u32, at % CHUNK);
        let end = from + bytes.len();
        // ต้องมาก่อนดูว่าชิ้นนี้อยู่ใน RAM ไหม: การหาที่ว่างอาจทิ้งชิ้นนี้เอง แล้วเราจะเขียนลงชิ้นเปล่า (ที่เหลือของชิ้นหาย)
        if !self.make_room(2 * CHUNK) {
            return Err(FsError::TooBig);
        }
        let c = self.file(id)?;
        let on_disk = c.on_disk(i);
        let here = c.chunks.borrow().contains_key(&i);
        if !here && on_disk > 0 && (from > 0 || end < on_disk) {
            return Ok(false); // แก้แค่บางส่วน ที่เหลือของชิ้นอยู่บนดิสก์
        }
        let (was, dirty) = c.chunks.borrow().get(&i).map_or((0, false), |chunk| (chunk.data.len(), chunk.dirty));
        let new = on_disk_size(was.max(end)) - if dirty { on_disk_size(was) } else { 0 };
        if new > 0 && !self.disk_room(new as usize) {
            return Err(FsError::DiskFull);
        }
        // กินที่เพิ่มจากเดิมเท่าไร (เขียนทับของเดิม = 0)
        let old = was.max(on_disk);
        let more = on_disk_size(old.max(end)) - on_disk_size(old);
        let room = c.room + more;
        if more > 0 {
            self.check_quota(self.nodes[&id].meta.uid, more, 0)?;
        }
        self.clock.set(self.clock.get() + 1);
        let tick = self.clock.get();
        let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&id) else { return Err(FsError::NotFound) };
        let chunk = c.chunks.get_mut().entry(i).or_insert_with(|| Chunk::new(Data::default(), false, tick));
        chunk.edit(from, |data| {
            if from == data.len() {
                data.extend_from_slice(bytes);
            } else {
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[from..end].copy_from_slice(bytes);
            }
        });
        chunk.dirty = true;
        chunk.used.set(tick);
        c.size = c.size.max(at + bytes.len());
        c.dirty = true;
        self.pending += new;
        self.set_room(id, room);
        self.written(id);
        Ok(true)
    }

    // วางชิ้นนี้ในหน่วยความจำของโปรแกรม (ชิ้นต้องอยู่ใน RAM แล้ว ดู Handle::pin) คืน (ชิ้น, เนื้อไฟล์จริงกี่ไบต์)
    // None = ชิ้นนี้อยู่บนดิสก์แต่ยังไม่อยู่ใน RAM ต้อง page_in ก่อน (ห้ามสร้างชิ้นเปล่าแทน: โปรแกรมจะเห็นศูนย์แทนเนื้อไฟล์)
    fn pin(&mut self, id: Id, i: u32, write: bool) -> Result<Option<(Arc<Pin>, usize)>, FsError> {
        // อาจต้องได้ RAM ก้อนใหม่ เช็คก่อนดูว่าชิ้นอยู่ไหม เพราะการหาที่ว่างอาจทิ้งชิ้นนี้เอง
        let pinned = self.file(id)?.chunks.borrow().get(&i).is_some_and(|c| c.is_pinned());
        if !pinned && !self.make_room(2 * CHUNK) {
            return Err(FsError::TooBig);
        }
        let tick = self.clock.get();
        let c = self.file(id)?;
        let len = c.size.checked_sub(i as usize * CHUNK).filter(|&n| n > 0).ok_or(FsError::NotFound)?.min(CHUNK);
        if c.on_disk(i) > 0 && !c.chunks.borrow().contains_key(&i) {
            return Ok(None);
        }
        // โปรแกรมจะเขียนชิ้นนี้: จองที่บนดิสก์ตั้งแต่ตอนนี้ (ตอนบันทึกค่อยรู้ว่าเต็ม = สายไป โปรแกรมเขียนไปแล้ว)
        // เขียนทับของเดิมก็ต้องจอง: ของใหม่ลงที่ใหม่ก่อน ค่อยคืนที่เดิม
        let reserve = write && !c.chunks.borrow().get(&i).is_some_and(|chunk| chunk.dirty);
        if reserve {
            self.check_quota(self.nodes[&id].meta.uid, CHUNK as u64, 0)?;
            if !self.disk_room(CHUNK) {
                return Err(FsError::DiskFull);
            }
        }
        let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&id) else { return Err(FsError::NotFound) };
        let chunk = c.chunks.get_mut().entry(i).or_insert_with(|| Chunk::new(Data::default(), false, tick));
        if !chunk.is_pinned() {
            chunk.pin = None;
            // ต้องเป็นก้อนของเราคนเดียว เต็ม 64 KB (ก้อนใหญ่ขนาดนี้ได้ที่ต้นหน้าเสมอ ดู buddy.rs)
            if chunk.data.len() != CHUNK || Arc::get_mut(&mut chunk.data).is_none() {
                let Some(mut full) = crate::heap::block(CHUNK) else {
                    if chunk.data.is_empty() && !chunk.dirty {
                        c.chunks.get_mut().remove(&i); // เพิ่งใส่ไว้เมื่อกี้ อย่าทิ้งชิ้นเปล่าค้าง
                    }
                    return Err(FsError::TooBig);
                };
                full[..chunk.data.len()].copy_from_slice(&chunk.data);
                chunk.data = Arc::new(full);
            }
            chunk.pin = Some(Arc::new(Pin { data: chunk.data.clone(), id, index: i }));
        }
        self.loaded.set(true);
        chunk.used.set(tick);
        let pin = chunk.pin.clone();
        if let Some(pin) = pin.as_ref().filter(|_| reserve) {
            self.mark_written(pin);
        }
        Ok(pin.map(|pin| (pin, len)))
    }

    // โปรแกรมเขียนชิ้นนี้ผ่าน mmap แล้ว
    fn mark_written(&mut self, pin: &Arc<Pin>) {
        let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&pin.id) else { return };
        let hole = c.on_disk(pin.index) == 0;
        let Some(chunk) = c.chunks.get_mut().get_mut(&pin.index).filter(|chunk| chunk.pin.as_ref().is_some_and(|p| Arc::ptr_eq(p, pin))) else { return };
        chunk.stamp = next_stamp();
        let new = !core::mem::replace(&mut chunk.dirty, true);
        c.dirty = true;
        let room = c.room + if hole && new { CHUNK as u64 } else { 0 };
        if new {
            self.pending += CHUNK as u64;
        }
        self.set_room(pin.id, room);
        self.written(pin.id);
    }

    // ตัดหรือขยายไฟล์ คืน false = ต้องอ่านชิ้นท้ายจากดิสก์ก่อน (page_in)
    fn set_size(&mut self, id: Id, size: usize) -> Result<bool, FsError> {
        if self.nodes.get(&id).is_some_and(|n| n.running & SWAPPING != 0) {
            return Err(FsError::Busy);
        }
        let c = self.file(id)?;
        let last = (size / CHUNK) as u32;
        let rest = size % CHUNK;
        if size < c.size && rest > 0 && rest < c.on_disk(last) && !c.chunks.borrow().contains_key(&last) {
            return Ok(false);
        }
        let mut new = 0;
        let Some(Node { body: Body::File(c), .. }) = self.nodes.get_mut(&id) else { return Err(FsError::NotFound) };
        if size < c.size {
            let chunks = c.chunks.get_mut();
            chunks.retain(|i, _| *i < last || *i == last && rest > 0);
            // ชิ้นท้ายที่เหลือบางส่วนต้องเขียนใหม่ ให้ท้าย block บนดิสก์เป็นศูนย์จริง
            if let Some(chunk) = chunks.get_mut(&last).filter(|chunk| chunk.data.len() > rest) {
                let pinned = chunk.is_pinned();
                chunk.edit(rest, |data| if pinned { data[rest..].fill(0) } else { data.truncate(rest) });
                new = if chunk.dirty { 0 } else { on_disk_size(rest) };
                chunk.dirty = true;
            }
            c.valid = c.valid.min(size);
            c.cut = c.cut.min(size);
        }
        c.size = size;
        c.dirty = true;
        let room = c.room.min(on_disk_size(size));
        self.pending += new;
        self.set_room(id, room);
        self.written(id);
        Ok(true)
    }

    // สำเนาที่ใช้ชิ้นเดียวกันใน RAM จนกว่าจะมีใครแก้
    fn duplicate(&self, id: Id) -> Result<Content, FsError> {
        let size = self.file(id)?.size;
        let mut new = Content { size, room: self.file(id)?.room, ..Content::new() };
        for i in 0..size.div_ceil(CHUNK) as u32 {
            let data = self.chunk(id, i)?;
            if !data.is_empty() {
                new.chunks.get_mut().insert(i, Chunk::new(data, true, self.clock.get()));
            }
        }
        Ok(new)
    }

    // ---------- เดินตาม path ----------

    fn child(&self, dir: Id, name: &str) -> Option<Id> {
        match self.nodes.get(&dir).map(|n| &n.body) {
            Some(Body::Dir(list)) => list.get(name).copied(),
            _ => None,
        }
    }

    // path นี้คือชิ้นไหน (path ที่ไม่มีลิงก์ระหว่างทาง ดู real) ไม่ดูสิทธิ์
    fn find(&self, path: &str) -> Option<Id> {
        path.split('/').filter(|p| !p.is_empty()).try_fold(TOP, |dir, part| self.child(dir, part))
    }

    fn is_folder(&self, id: Id) -> bool {
        matches!(self.nodes.get(&id).map(|n| &n.body), Some(Body::Dir(_)))
    }

    // แทน symlink ใน path ด้วยปลายทางจริง last = ตามท่อนสุดท้ายด้วยไหม (ลบ/เปลี่ยนชื่อ = ไม่ตาม ทำกับตัวลิงก์เอง)
    pub fn real<'a>(&self, path: &'a str, last: bool) -> Cow<'a, str> {
        if self.links == 0 {
            return Cow::Borrowed(path);
        }
        let root = self.root_of(path);
        let mut done = String::new();
        let mut todo: Vec<String> = path.split('/').rev().filter(|p| !p.is_empty()).map(String::from).collect();
        let mut left = 40; // ลิงก์ชี้วนกันเอง: เลิกตาม
        while let Some(part) = todo.pop() {
            if part == ".." {
                // ขึ้นไปได้ไม่เกินรากของตัวเอง ของที่ใช้ร่วมกับข้างนอก (/home) อยู่ใต้รากของคนที่ดูอยู่
                if done != root {
                    done.truncate(parent(&done).len());
                }
                if done.is_empty() {
                    done.push_str(root);
                }
                continue;
            }
            let next = join(&done, &part);
            if left > 0 && (last || !todo.is_empty()) {
                if let Some(Body::Link(target)) = self.find(&next).and_then(|id| self.nodes.get(&id)).map(|n| &n.body) {
                    if self.reachable(&next, &cred()) {
                        left -= 1;
                        if target.starts_with('/') {
                            done.clear();
                            if !is_shared(target.trim_start_matches('/')) {
                                done.push_str(root);
                            }
                        }
                        todo.extend(target.split('/').rev().filter(|p| !p.is_empty() && *p != ".").map(String::from));
                        continue;
                    }
                }
            }
            done = next;
        }
        Cow::Owned(done)
    }

    // path นี้อยู่ใต้รากไหน: ของในโฟลเดอร์ debian ใช้ราก debian ไม่ว่าใครเป็นคนดู นอกนั้นใช้รากของคนที่ดู
    fn root_of(&self, path: &str) -> &str {
        if self.roots.is_empty() {
            return "";
        }
        let inside = self.roots.iter().find(|r| path.strip_prefix(r.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
        inside.map_or_else(|| self.root_name(cred().root), |r| r)
    }

    pub fn root_name(&self, number: u8) -> &str {
        (number as usize).checked_sub(1).and_then(|i| self.roots.get(i)).map_or("", |r| r)
    }

    // ใช้โฟลเดอร์นี้เป็นรากแยก คืนหมายเลข (0 = รากจริง) None = เต็ม
    pub fn add_root(&mut self, path: &str) -> Option<u8> {
        if path.is_empty() {
            return Some(0);
        }
        let at = self.roots.iter().position(|r| r == path).or_else(|| {
            (self.roots.len() < 200).then(|| {
                self.roots.push(String::from(path));
                self.roots.len() - 1
            })
        })?;
        Some(at as u8 + 1)
    }

    fn has_dir(&self, path: &str) -> bool {
        self.find(path).is_some_and(|id| self.is_folder(id))
    }

    fn meta(&self, path: &str) -> Option<Meta> {
        self.find(path).and_then(|id| self.nodes.get(&id)).map(|n| n.meta)
    }

    // เดินไปถึงของชิ้นนี้ได้ไหม: ทุกโฟลเดอร์ระหว่างทางต้องให้เดินผ่าน (X)
    // เช่นบ้านคนอื่นเป็น 700 → ของทุกอย่างข้างในเหมือนไม่มีอยู่ แม้ไฟล์ข้างในจะเป็น 644
    fn reachable(&self, path: &str, cred: &Cred) -> bool {
        let mut dir = TOP;
        for part in parent(path).split('/').filter(|p| !p.is_empty()) {
            if !self.nodes.get(&dir).is_none_or(|n| n.meta.allows(cred, X)) {
                return false;
            }
            match self.child(dir, part) {
                Some(next) => dir = next,
                None => return true, // ไม่มีอยู่แล้ว: ให้คนเรียกบอกว่า "ไม่พบ"
            }
        }
        self.nodes.get(&dir).is_none_or(|n| n.meta.allows(cred, X))
    }

    // ---------- สิทธิ์ ----------

    // งานที่เรียกอยู่ทำสิ่งนี้กับ path ได้ไหม (path บนดิสก์ FAT: อ่านได้ทุกคน เขียนดูที่ mount -w)
    pub fn check(&self, path: &str, want: u16) -> Result<(), FsError> {
        let path = &*self.real(path, true);
        if mounted(path).is_some() {
            return Ok(());
        }
        let cred = cred();
        if !self.reachable(path, &cred) {
            return Err(FsError::Denied);
        }
        let meta = self.meta(path).ok_or(FsError::NotFound)?;
        if meta.allows(&cred, want) { Ok(()) } else { Err(FsError::Denied) }
    }

    // ใส่ของใหม่ในโฟลเดอร์แม่ของ path ได้ไหม
    fn check_parent(&self, path: &str) -> Result<(), FsError> {
        self.check(parent(path), W | X)
    }

    // เอา path ออกจากโฟลเดอร์แม่ (ลบ/ย้าย) ได้ไหม โฟลเดอร์แม่ที่เป็น sticky ให้เฉพาะเจ้าของของชิ้นนั้น
    fn check_unlink(&self, path: &str) -> Result<(), FsError> {
        self.check_parent(path)?;
        let (cred, dir) = (cred(), self.meta(parent(path)).unwrap_or(Meta::DIR));
        let owner = self.meta(path).ok_or(FsError::NotFound)?.uid;
        if self.find(path).and_then(|id| self.nodes.get(&id)).is_some_and(|n| n.running & SWAPPING != 0) {
            return Err(FsError::Busy);
        }
        if dir.mode & 0o1000 != 0 && cred.uid != 0 && cred.uid != owner && cred.uid != dir.uid {
            return Err(FsError::Denied);
        }
        Ok(())
    }

    // ชื่อที่ใช้ได้: 1-255 ไบต์ ห้ามมี / และตัวควบคุม (ขึ้นบรรทัดใหม่ ฯลฯ ทำให้รายชื่อเพี้ยน)
    fn check_name(name: &str) -> Result<(), FsError> {
        let bad = name.is_empty() || name == "." || name == ".." || name.len() > MAX_NAME || name.chars().any(|c| c == '/' || c.is_control());
        if bad { Err(FsError::InvalidName) } else { Ok(()) }
    }

    // path ใช้ได้ไหม: ทุกท่อนผ่านกติกาชื่อ, ไม่ยาวเกิน, และโฟลเดอร์แม่ต้องมีอยู่
    fn check_path(&self, path: &str) -> Result<(), FsError> {
        if path.is_empty() || path.len() > MAX_PATH {
            return Err(FsError::InvalidName);
        }
        for part in path.split('/') {
            Self::check_name(part)?;
        }
        if self.has_dir(parent(path)) { Ok(()) } else { Err(FsError::NoFolder) }
    }

    fn owned(&self, path: &str) -> Result<Id, FsError> {
        if mounted(path).is_some() {
            return Err(FsError::ReadOnly); // FAT ไม่มีที่เก็บสิทธิ์
        }
        let cred = cred();
        if !self.reachable(path, &cred) {
            return Err(FsError::Denied);
        }
        let id = self.find(path).ok_or(FsError::NotFound)?;
        if cred.uid == 0 || self.nodes.get(&id).is_some_and(|n| n.meta.uid == cred.uid) { Ok(id) } else { Err(FsError::Denied) }
    }

    // แก้เจ้าของ/สิทธิ์/เวลาในชิ้นนี้ (ไม่แตะเนื้อหา)
    fn edit(&mut self, id: Id, change: impl FnOnce(&mut Node)) {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.ctime = now();
            change(n);
            self.changed(id);
        }
    }

    // เปลี่ยนสิทธิ์: เจ้าของหรือ root เท่านั้น
    pub fn chmod(&mut self, path: &str, mode: u16) -> Result<(), FsError> {
        let path = self.real(path, true);
        let id = self.owned(&path)?;
        if self.nodes.get(&id).is_some_and(|n| n.meta.mode != mode & 0o1777) {
            self.edit(id, |n| n.meta.mode = mode & 0o1777);
        }
        Ok(())
    }

    // เปลี่ยนเจ้าของ: root เท่านั้น (ยกให้คนอื่นเองได้ = หลบโควตา/ใส่ร้ายได้) เจ้าของเปลี่ยนได้แค่กลุ่ม เป็นกลุ่มที่ตัวเองอยู่
    pub fn chown(&mut self, path: &str, uid: u32, gid: u32) -> Result<(), FsError> {
        let path = self.real(path, true);
        let id = self.owned(&path)?;
        let old = self.nodes.get(&id).map_or(Meta::DIR, |n| n.meta);
        let cred = cred();
        if cred.uid != 0 && (uid != old.uid || !(gid == old.gid || cred.in_group(gid))) {
            return Err(FsError::Denied);
        }
        if (old.uid, old.gid) != (uid, gid) {
            let bytes = Self::cost(&self.nodes[&id]) as i64;
            self.charge(old.uid, -bytes, -1);
            self.charge(uid, bytes, 1);
            self.edit(id, |n| (n.meta.uid, n.meta.gid) = (uid, gid));
        }
        Ok(())
    }

    // ตั้งเวลาแก้ไข/เข้าถึง (touch, tar, cp -p) None = ไม่เปลี่ยน follow = ตามลิงก์ท่อนสุดท้าย
    pub fn set_times(&mut self, path: &str, atime: Option<u32>, mtime: Option<u32>, follow: bool) -> Result<(), FsError> {
        let path = self.real(path, follow);
        let id = match self.owned(&path) {
            // ไม่ใช่เจ้าของแต่เขียนได้: ตั้งเป็น "ตอนนี้" ได้ (กติกาของ Unix)
            Err(FsError::Denied) if mtime.is_none_or(|t| t.abs_diff(now()) < 2) => {
                self.check(&path, W)?;
                self.find(&path).ok_or(FsError::NotFound)?
            }
            other => other?,
        };
        self.edit(id, |n| {
            n.atime = atime.unwrap_or(n.atime);
            n.mtime = mtime.unwrap_or(n.mtime);
        });
        Ok(())
    }

    // ---------- ถามข้อมูล ----------

    fn entry(&self, path: &str, id: Id) -> Option<Entry> {
        let n = self.nodes.get(&id)?;
        let mut e = Entry { name: String::from(base_name(path)), is_dir: false, size: 0, meta: n.meta, atime: n.atime, mtime: n.mtime, ctime: n.ctime, id, links: n.names, room: Self::cost(n), link: None, special: 0 };
        match &n.body {
            Body::File(c) => e.size = c.size,
            Body::Dir(list) => {
                e.is_dir = true;
                e.links = 2 + list.values().filter(|c| self.is_folder(**c)).count() as u32;
                // ขนาดของโฟลเดอร์ = จำนวนของข้างในที่มองเห็น (ไม่นับไฟล์ซ่อน) โฟลเดอร์ที่เราดูไม่ได้ = 0
                if n.meta.allows(&cred(), R) {
                    e.size = list.keys().filter(|n| !is_hidden(n)).count();
                }
            }
            Body::Link(target) => {
                // ลิงก์ไปโฟลเดอร์เปิดได้เหมือนโฟลเดอร์
                let there = self.real(path, true);
                e.is_dir = self.is_dir(&there);
                e.size = self.find(&there).and_then(|id| self.file(id).ok()).map_or(0, |c| c.size);
                e.link = Some(target.clone());
            }
            Body::Other(kind) => e.special = *kind,
        }
        Some(e)
    }

    // ข้อมูลของของชิ้นนี้ (stat ของ Unix) ถ้าเป็นลิงก์ได้ของที่ปลายทาง
    pub fn stat(&self, path: &str) -> Result<Entry, FsError> {
        self.look(path, true)
    }

    // เหมือน stat แต่ได้ตัวลิงก์เอง
    pub fn lstat(&self, path: &str) -> Result<Entry, FsError> {
        self.look(path, false)
    }

    fn look(&self, path: &str, follow: bool) -> Result<Entry, FsError> {
        let path = &*self.real(path, follow);
        if mounted(path).is_some() {
            let name = base_name(path);
            if parent(path).is_empty() {
                return Ok(Entry::on_fat(String::from(name), true, 0));
            }
            return self.list_dir(parent(path)).into_iter().find(|e| e.name == name).ok_or(FsError::NotFound);
        }
        if !self.reachable(path, &cred()) {
            return Err(FsError::Denied);
        }
        let e = self.find(path).and_then(|id| self.entry(path, id)).ok_or(FsError::NotFound)?;
        if follow && e.link.is_some() { Err(FsError::Loop) } else { Ok(e) }
    }

    pub fn read_link(&self, path: &str) -> Result<String, FsError> {
        self.lstat(path)?.link.ok_or(FsError::InvalidName)
    }

    // path นี้ และทุกอย่างข้างใน แม่มาก่อนลูกเสมอ ไม่ตามลิงก์ (ใช้กับ chmod -R / chown -R / ก๊อปโฟลเดอร์)
    pub fn tree(&self, path: &str) -> Vec<String> {
        let mut out = alloc::vec![String::from(path)];
        let mut at = 0;
        while at < out.len() {
            if let Some(Body::Dir(list)) = self.find(&out[at]).and_then(|id| self.nodes.get(&id)).map(|n| &n.body) {
                let inside: Vec<String> = list.keys().map(|name| join(&out[at], name)).collect();
                out.extend(inside);
            }
            at += 1;
        }
        out
    }

    pub fn is_dir(&self, path: &str) -> bool {
        let path = &*self.real(path, true);
        match mounted(path) {
            Some(Mount::List) => return true,
            Some(Mount::In(v, inner)) => return crate::fat::with(v, |vol| Ok(vol.is_dir(&inner))).unwrap_or(false),
            None => {}
        }
        self.has_dir(path) && self.reachable(path, &cred())
    }

    // เป็นโฟลเดอร์จริง ไม่ใช่ลิงก์ที่ชี้ไปโฟลเดอร์ (ลบลิงก์ต้องไม่ลบของที่ปลายทาง)
    pub fn is_real_dir(&self, path: &str) -> bool {
        self.is_dir(path) && (self.links == 0 || self.lstat(path).is_ok_and(|e| e.link.is_none()))
    }

    // มีไฟล์หรือโฟลเดอร์ชื่อนี้ไหม (ลิงก์ที่ปลายทางหายไปแล้วก็นับว่ามีชื่อนี้)
    pub fn exists(&self, name: &str) -> bool {
        let name = &*self.real(name, false);
        if let Some(Mount::In(v, inner)) = mounted(name) {
            return crate::fat::with(v, |vol| vol.list(crate::fs::parent(&inner)))
                .map_or(false, |list| list.iter().any(|e| e.name.eq_ignore_ascii_case(base_name(&inner))));
        }
        !name.is_empty() && self.find(name).is_some() && self.reachable(name, &cred())
    }

    // ของในโฟลเดอร์นี้ (ชั้นเดียว) โฟลเดอร์ก่อน แล้วเรียงตามชื่อ
    pub fn list_dir(&self, dir: &str) -> Vec<Entry> {
        let dir = &*self.real(dir, true);
        let mut out: Vec<Entry> = Vec::new();
        match mounted(dir) {
            Some(Mount::List) => {
                return crate::fat::names().into_iter().map(|name| Entry::on_fat(name, true, 0)).collect();
            }
            Some(Mount::In(v, inner)) => return crate::fat::with(v, |vol| vol.list(&inner)).unwrap_or_default(),
            None => {}
        }
        if self.check(dir, R | X).is_err() {
            return out; // ดูไม่ได้ (อยากรู้ว่าว่างจริงหรือถูกห้าม ถาม check ก่อน)
        }
        // ดิสก์ FAT ที่เจอ (USB stick ฯลฯ) อยู่ในโฟลเดอร์ mnt ที่รากเสมอ
        if dir.is_empty() && !crate::fat::names().is_empty() && !self.has_dir(MOUNT_DIR) {
            out.push(Entry::on_fat(String::from(MOUNT_DIR), true, crate::fat::names().len()));
        }
        if let Some(Body::Dir(list)) = self.find(dir).and_then(|id| self.nodes.get(&id)).map(|n| &n.body) {
            // lost+found ที่ราก: ที่ของ e2fsck บนดิสก์ ext4 ทุกแผ่น ว่างอยู่ก็ไม่ต้องให้เห็น
            let shown = |name: &str, id: Id| !(dir.is_empty() && name == "lost+found" && self.is_empty_dir(id));
            out.extend(list.iter().filter(|(name, id)| shown(name, **id)).filter_map(|(name, id)| self.entry(&join(dir, name), *id)));
        }
        // sort_by: เทียบ (ไม่ใช่โฟลเดอร์, ชื่อ) โฟลเดอร์ (false) มาก่อนไฟล์ (true)
        out.sort_by(|a, b| (!a.is_dir, &a.name).cmp(&(!b.is_dir, &b.name)));
        out
    }

    fn is_empty_dir(&self, id: Id) -> bool {
        matches!(self.nodes.get(&id).map(|n| &n.body), Some(Body::Dir(list)) if list.is_empty())
    }

    pub fn count_in(&self, dir: &str) -> usize {
        match self.find(&self.real(dir, true)).and_then(|id| self.nodes.get(&id)).map(|n| &n.body) {
            Some(Body::Dir(list)) => list.len(),
            _ => 0,
        }
    }

    // ไฟล์/โฟลเดอร์ใต้ dir ที่ชื่อมีคำนี้ (ไม่สนตัวใหญ่เล็ก ไม่เอาของที่ซ่อน) คืน (path, เป็นโฟลเดอร์ไหม) ไม่เกิน most
    pub fn search(&self, dir: &str, word: &str, most: usize) -> Vec<(String, bool)> {
        let word = word.to_lowercase();
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        let mut todo = alloc::vec![String::from(dir)];
        while let Some(at) = todo.pop() {
            if self.check(&at, R | X).is_err() {
                continue;
            }
            let Some(Body::Dir(list)) = self.find(&at).and_then(|id| self.nodes.get(&id)).map(|n| &n.body) else { continue };
            for (name, id) in list.iter().filter(|(name, _)| !is_hidden(name)) {
                let path = join(&at, name);
                let is_dir = self.is_folder(*id);
                if name.to_lowercase().contains(&word) {
                    if is_dir { &mut dirs } else { &mut files }.push((path.clone(), is_dir));
                }
                if is_dir {
                    todo.push(path);
                }
            }
            if dirs.len() >= most {
                break;
            }
        }
        dirs.extend(files);
        dirs.truncate(most);
        dirs
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn count(&self) -> usize {
        self.nodes.values().filter(|n| matches!(n.body, Body::File(_))).count()
    }

    // ขนาดรวมของทุกไฟล์
    pub fn total_bytes(&self) -> usize {
        self.nodes.values().map(|n| if let Body::File(c) = &n.body { c.size } else { 0 }).sum()
    }

    // เนื้อไฟล์ที่อยู่ใน RAM ตอนนี้
    pub fn cached_bytes(&self) -> usize {
        self.nodes.values().map(|n| if let Body::File(c) = &n.body { c.chunks.borrow().values().map(|chunk| chunk.data.len()).sum() } else { 0 }).sum()
    }

    // ---------- แก้ไข ----------

    // บอก desktop/Files ว่ามีอะไรเปลี่ยน (เช่นเขียนไฟล์ลง USB) โดยไม่ต้องบันทึกอะไรลงดิสก์
    pub fn touch(&mut self) {
        self.version += 1;
    }

    // จดว่าชิ้นนี้เปลี่ยน: ต้องบันทึกลงดิสก์ + เลขรุ่นเพิ่ม
    fn changed(&mut self, id: Id) {
        self.dirty.insert(id);
        self.version += 1;
    }

    fn add_node(&mut self, meta: Meta, body: Body) -> Id {
        let (id, now) = (self.next, now());
        self.next += 1;
        self.links += matches!(body, Body::Link(_)) as usize;
        self.pending += 1024; // inode + ชื่อ
        let node = Node { ino: 0, meta, names: 0, opens: 0, running: 0, atime: now, mtime: now, ctime: now, body };
        self.charge(meta.uid, Self::cost(&node) as i64, 1);
        self.nodes.insert(id, node);
        self.changed(id);
        id
    }

    // ให้ path (ที่ตรวจแล้วว่าแม่มีอยู่) ชี้ไปที่ id
    fn put_name(&mut self, path: &str, id: Id) {
        let Some(dir) = self.find(parent(path)) else { return };
        let now = now();
        if let Some(Node { body: Body::Dir(list), mtime, ctime, .. }) = self.nodes.get_mut(&dir) {
            list.insert(String::from(base_name(path)), id);
            (*mtime, *ctime) = (now, now);
        }
        self.names.insert((dir, String::from(base_name(path))));
        self.changed(dir);
        self.edit(id, |n| n.names += 1);
    }

    // เอาชื่อออก คืนชิ้นที่ชื่อนั้นชี้อยู่ (ยังไม่ลบตัวมัน ดู let_go)
    fn take_name(&mut self, path: &str) -> Option<Id> {
        let dir = self.find(parent(path))?;
        let now = now();
        let mut taken = None;
        if let Some(Node { body: Body::Dir(list), mtime, ctime, .. }) = self.nodes.get_mut(&dir) {
            taken = list.remove(base_name(path));
            (*mtime, *ctime) = (now, now);
        }
        self.names.insert((dir, String::from(base_name(path))));
        self.changed(dir);
        self.edit(taken?, |n| n.names = n.names.saturating_sub(1));
        taken
    }

    // ไม่มีชื่อไหนชี้มาแล้ว = ลบ พร้อมทุกอย่างข้างในถ้าเป็นโฟลเดอร์ (ไฟล์ข้างในที่มีชื่ออื่นอยู่ข้างนอกยังอยู่)
    fn let_go(&mut self, id: Id) {
        let mut todo = alloc::vec![id];
        while let Some(id) = todo.pop() {
            if self.nodes.get(&id).is_none_or(|n| n.names > 0 || n.opens > 0) {
                continue;
            }
            let Some(n) = self.nodes.remove(&id) else { continue };
            self.charge(n.meta.uid, -(Self::cost(&n) as i64), -1);
            self.dirty.remove(&id);
            if n.ino != 0 {
                self.dead.push(n.ino);
            }
            match n.body {
                Body::Dir(list) => {
                    for child in list.into_values() {
                        self.edit(child, |n| n.names = n.names.saturating_sub(1));
                        todo.push(child);
                    }
                }
                Body::Link(_) => self.links -= 1,
                _ => {}
            }
        }
        self.version += 1;
    }

    // สร้างไฟล์ว่าง (ถ้ามีอยู่แล้วไม่ทำอะไร)
    // Result<T, E> = สำเร็จได้ Ok(ค่า) หรือผิดพลาดได้ Err(error)
    pub fn create(&mut self, name: &str) -> Result<(), FsError> {
        self.open(name).map(|_| ())
    }

    // ไฟล์ชื่อนี้ สร้างให้ถ้ายังไม่มี
    fn open(&mut self, name: &str) -> Result<Id, FsError> {
        let name = &*self.real(name, true);
        if !self.reachable(name, &cred()) {
            return Err(FsError::Denied);
        }
        if let Some(id) = self.find(name) {
            return self.file(id).map(|_| id);
        }
        self.check_path(name)?; // ? = ถ้าเป็น Err ให้คืน Err นั้นออกจากฟังก์ชันทันที
        self.check_parent(name)?;
        if !self.has_room(0) {
            return Err(FsError::DiskFull);
        }
        self.check_quota(cred().uid, 0, 1)?;
        let id = self.add_node(Meta::new(&cred(), 0o644), Body::File(Content::new()));
        self.put_name(name, id);
        Ok(id)
    }

    // เขียนเพิ่มอีก extra ไบต์ได้ไหม: RAM ต้องพอ (ระหว่างเขียนมีสำเนาชั่วคราว) และดิสก์ต้องพอ
    // (ไฟล์อยู่ใน RAM ก่อนก็จริง แต่ถ้าเกินดิสก์จะบันทึกไม่ได้ ปิดเครื่องแล้วหาย)
    pub fn has_room(&self, extra: usize) -> bool {
        self.make_room(extra.saturating_mul(2)) && self.disk_room(extra)
    }

    fn disk_room(&self, extra: usize) -> bool {
        crate::storage::free().is_none_or(|free| self.pending + self.saving + extra as u64 + 8192 <= free)
    }

    // เขียนข้อมูลลงไฟล์ (สร้างให้ถ้ายังไม่มี) append = true ต่อท้าย, false เขียนทับ
    pub fn write(&mut self, name: &str, data: &[u8], append: bool) -> Result<(), FsError> {
        if !self.has_room(data.len()) {
            return Err(FsError::DiskFull);
        }
        if !append {
            return self.store(name, Arc::new(data.to_vec()));
        }
        let id = self.writable(name)?;
        let mut rest = data;
        while !rest.is_empty() {
            let at = self.file(id)?.size;
            let (part, next) = rest.split_at(rest.len().min(CHUNK - at % CHUNK));
            if self.poke(id, at, part)? {
                rest = next;
            } else {
                self.chunk(id, (at / CHUNK) as u32)?;
            }
        }
        Ok(())
    }

    // เหมือน write ทับทั้งไฟล์ แต่รับข้อมูลที่อยู่ใน RAM อยู่แล้ว ไม่ต้องก๊อป
    pub fn store(&mut self, name: &str, data: Data) -> Result<(), FsError> {
        if !self.disk_room(data.len()) {
            return Err(FsError::DiskFull);
        }
        let id = self.writable(name)?;
        let (uid, room) = (self.nodes[&id].meta.uid, self.file(id)?.room);
        self.check_quota(uid, on_disk_size(data.len()).saturating_sub(room), 0)?;
        self.put_content(id, data);
        Ok(())
    }

    fn writable(&mut self, name: &str) -> Result<Id, FsError> {
        let id = self.open(name)?;
        if self.nodes.get(&id).is_some_and(|n| n.running > 0) {
            return Err(FsError::Busy);
        }
        if self.nodes.get(&id).is_some_and(|n| n.meta.allows(&cred(), W)) { Ok(id) } else { Err(FsError::Denied) }
    }

    // เนื้อทั้งไฟล์ ใช้กับไฟล์เล็ก (ตั้งค่า ฯลฯ) เพราะถือกุญแจ FS อยู่ระหว่างอ่านดิสก์ ไฟล์ทั่วไปใช้ open_any/read_any
    pub fn read(&self, name: &str) -> Result<Data, FsError> {
        self.check(name, R)?;
        let id = self.find(&self.real(name, true)).ok_or(FsError::NotFound)?;
        self.content(id)
    }

    pub fn remove(&mut self, name: &str) -> Result<(), FsError> {
        let name = &*self.real(name, false);
        let id = self.find(name).filter(|_| self.reachable(name, &cred())).ok_or(FsError::NotFound)?;
        if self.is_folder(id) {
            return Err(FsError::IsFolder);
        }
        self.check_unlink(name)?;
        self.take_name(name);
        self.let_go(id);
        Ok(())
    }

    // ชื่อที่ยังว่างในโฟลเดอร์นี้: ชื่อเดิม ถ้ามีแล้วเป็น name-2, name-3 ... คืน path เต็ม
    pub fn free_name(&self, dir: &str, name: &str) -> String {
        let first = join(dir, name);
        if !self.exists(&first) {
            return first;
        }
        (2..).map(|n| join(dir, &numbered(name, n))).find(|p| !self.exists(p)).unwrap_or(first)
    }

    // ลบทั้งก้อน (แบบ rm -r): ไฟล์ = ลบ, โฟลเดอร์ = ลบทุกอย่างข้างในด้วย, ลิงก์ = ลบแค่ลิงก์
    pub fn remove_tree(&mut self, path: &str) -> Result<(), FsError> {
        let path = &*self.real(path, false);
        if path.is_empty() || !self.is_real_dir(path) {
            return self.remove(path);
        }
        // ต้องแก้ได้ทุกโฟลเดอร์ข้างใน (ไม่งั้นลบไปครึ่งหนึ่งแล้วติด): ตรวจให้ครบก่อนเริ่มลบ
        self.check_unlink(path)?;
        let me = cred();
        for inside in self.tree(path) {
            let Some(n) = self.find(&inside).and_then(|id| self.nodes.get(&id)) else { continue };
            if matches!(&n.body, Body::Dir(list) if !list.is_empty()) && !n.meta.allows(&me, R | W | X) {
                return Err(FsError::Denied);
            }
        }
        if let Some(id) = self.take_name(path) {
            self.let_go(id);
        }
        Ok(())
    }

    // คัดลอก (ไฟล์ หรือโฟลเดอร์ทั้งก้อน) ไปเป็นชื่อใหม่ ปลายทางต้องยังไม่มี เรียก warm ก่อนถ้าอาจเป็นของใหญ่
    pub fn copy(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        if self.exists(to) {
            return Err(FsError::Exists);
        }
        let from = &*self.real(from, true);
        let to = &*self.real(to, false);
        if from.is_empty() || !self.exists(from) {
            return Err(FsError::NotFound);
        }
        self.check_path(to)?;
        self.check_parent(to)?;
        if to.starts_with(&alloc::format!("{}/", from)) {
            return Err(FsError::InvalidName); // ก๊อปโฟลเดอร์ลงในตัวเองไม่ได้ (จะวนไม่จบ)
        }
        // อ่านได้ครบทุกอย่างข้างในไหม และที่พอไหม (ตรวจก่อนเริ่ม จะได้ไม่ค้างครึ่งทาง)
        let all = self.tree(from);
        let mut need = 0;
        for path in &all {
            let id = self.find(path).ok_or(FsError::NotFound)?;
            match &self.nodes[&id].body {
                Body::Link(_) => {}
                Body::Dir(_) => self.check(path, R | X)?,
                _ => self.check(path, R)?,
            }
            need += self.file(id).map_or(1024, |c| c.size + 4096 + 1024);
        }
        if all.iter().any(|p| p.len() - from.len() + to.len() > MAX_PATH) {
            return Err(FsError::InvalidName);
        }
        // เนื้อไฟล์ใช้ก้อนเดียวกันใน RAM จนกว่าจะมีใครแก้ (Arc) จึงนับแค่ที่บนดิสก์
        if !self.disk_room(need) {
            return Err(FsError::DiskFull);
        }
        self.check_quota(cred().uid, need as u64, all.len() as u64)?;
        let me = cred();
        for path in all {
            let id = self.find(&path).ok_or(FsError::NotFound)?;
            let mode = self.nodes[&id].meta.mode & 0o755; // สำเนาเป็นของคนก๊อป สิทธิ์ตามต้นฉบับ (แต่ไม่ให้คนอื่นเขียน)
            let body = match &self.nodes[&id].body {
                Body::Dir(_) => Body::Dir(BTreeMap::new()),
                Body::Link(target) => Body::Link(target.clone()),
                Body::File(_) => Body::File(self.duplicate(id)?),
                Body::Other(_) => continue,
            };
            if let Body::File(c) = &body {
                self.pending += c.size as u64 + 4096;
            }
            let new = self.add_node(Meta::new(&me, mode), body);
            self.put_name(&alloc::format!("{}{}", to, &path[from.len()..]), new);
        }
        Ok(())
    }

    // ชื่อใหม่ของไฟล์เดิม (hard link): สองชื่อ ข้อมูลก้อนเดียว ลบชื่อหนึ่งอีกชื่อยังใช้ได้
    pub fn link(&mut self, old: &str, new: &str) -> Result<(), FsError> {
        let (old, new) = (&*self.real(old, false), &*self.real(new, false));
        if mounted(old).is_some() || mounted(new).is_some() {
            return Err(FsError::CrossDisk);
        }
        if !self.exists(old) {
            return Err(FsError::NotFound);
        }
        if self.exists(new) {
            return Err(FsError::Exists);
        }
        self.check_path(new)?;
        self.check_parent(new)?;
        let id = self.find(old).ok_or(FsError::NotFound)?;
        if self.is_folder(id) {
            return Err(FsError::IsFolder); // โฟลเดอร์มีสองแม่ = ต้นไม้กลายเป็นวง
        }
        self.put_name(new, id);
        Ok(())
    }

    // ทางลัด (symlink): ไฟล์ที่ข้างในเป็นแค่ path ปลายทาง (ปลายทางยังไม่มีก็สร้างได้)
    pub fn symlink(&mut self, target: &str, new: &str) -> Result<(), FsError> {
        let new = &*self.real(new, false);
        if mounted(new).is_some() {
            return Err(FsError::ReadOnly); // FAT ไม่มีลิงก์
        }
        if target.is_empty() || target.len() > MAX_PATH || target.contains('\0') {
            return Err(FsError::InvalidName);
        }
        if self.exists(new) {
            return Err(FsError::Exists);
        }
        self.check_path(new)?;
        self.check_parent(new)?;
        self.check_quota(cred().uid, 0, 1)?;
        let id = self.add_node(Meta::new(&cred(), 0o777), Body::Link(String::from(target)));
        self.put_name(new, id);
        Ok(())
    }

    // ท่อมีชื่อ (FIFO) หรือ socket: บนดิสก์เป็นแค่ชื่อกับสิทธิ์ ของจริงอยู่ใน linux.rs คืนเลขประจำตัว
    pub fn make_special(&mut self, new: &str, kind: u16, mode: u16) -> Result<u64, FsError> {
        let new = &*self.real(new, false);
        if mounted(new).is_some() {
            return Err(FsError::Denied);
        }
        if self.exists(new) {
            return Err(FsError::Exists);
        }
        self.check_path(new)?;
        self.check_parent(new)?;
        self.check_quota(cred().uid, 0, 1)?;
        let id = self.add_node(Meta::new(&cred(), mode & 0o777), Body::Other(kind));
        self.put_name(new, id);
        Ok(id)
    }

    // ย้ายไปถังขยะ (bin = users::trash_dir ของคนที่ลบ) คืนชื่อในถัง
    pub fn trash(&mut self, path: &str, bin: &str) -> Result<String, FsError> {
        if path.is_empty() || in_trash(path) || bin.starts_with(&alloc::format!("{}/", path)) {
            return Err(FsError::InvalidName);
        }
        if !self.exists(path) {
            return Err(FsError::NotFound);
        }
        if !self.has_dir(bin) {
            self.mkdir(bin)?;
            self.chmod(bin, 0o700)?;
        }
        let dest = self.free_name(bin, base_name(path));
        self.rename(path, &dest)?;
        let line = alloc::format!("{}\t{}\n", base_name(&dest), path);
        self.write(&join(bin, ORIGINS), line.as_bytes(), true)?;
        Ok(String::from(base_name(&dest)))
    }

    // ที่มาเดิมของของในถัง (ไม่รู้ = None)
    fn origin_of(&self, name: &str, bin: &str) -> Option<String> {
        let data = self.read(&join(bin, ORIGINS)).ok()?;
        let text = core::str::from_utf8(&data).ok()?;
        // rev() = ไล่จากท้าย เอาบันทึกล่าสุดของชื่อนี้
        text.lines().rev().filter_map(|l| l.split_once('\t')).find(|(n, _)| *n == name).map(|(_, o)| String::from(o))
    }

    // กู้คืนจากถัง: กลับที่เดิม (ถ้าโฟลเดอร์เดิมหายไปหรือเขียนไม่ได้แล้ว กลับไปที่บ้าน) ชื่อชนกันได้ชื่อ -2 คืน path ใหม่
    pub fn restore(&mut self, name: &str, bin: &str) -> Result<String, FsError> {
        let from = join(bin, name);
        if !self.exists(&from) {
            return Err(FsError::NotFound);
        }
        let origin = self.origin_of(name, bin).unwrap_or_else(|| String::from(name));
        let usable = self.is_dir(parent(&origin)) && !in_trash(&origin) && self.check_parent(&origin).is_ok();
        let dir = if usable { parent(&origin) } else { parent(bin) };
        let dest = self.free_name(dir, base_name(&origin));
        self.rename(&from, &dest)?;
        // เอาบรรทัดของชื่อนี้ออกจากบันทึก
        let origins = join(bin, ORIGINS);
        if let Ok(data) = self.read(&origins) {
            let text = String::from_utf8_lossy(&data).into_owned();
            let kept: String = text
                .lines()
                .filter(|l| l.split_once('\t').map_or(true, |(n, _)| n != name))
                .map(|l| alloc::format!("{}\n", l))
                .collect();
            let _ = self.write(&origins, kept.as_bytes(), false);
        }
        Ok(dest)
    }

    pub fn empty_trash(&mut self, bin: &str) {
        let _ = self.remove_tree(bin);
    }

    // สร้างโฟลเดอร์ (แม่ต้องมีอยู่แล้ว แบบ mkdir ของ Unix)
    pub fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        let path = &*self.real(path, false);
        if !self.reachable(path, &cred()) {
            return Err(FsError::Denied);
        }
        if path.is_empty() || self.exists(path) {
            return Err(FsError::Exists);
        }
        self.check_path(path)?;
        self.check_parent(path)?;
        if !self.has_room(0) {
            return Err(FsError::DiskFull);
        }
        self.check_quota(cred().uid, 0, 1)?;
        self.pending += 4096;
        let id = self.add_node(Meta::new(&cred(), 0o755), Body::Dir(BTreeMap::new()));
        self.put_name(path, id);
        Ok(())
    }

    // ลบโฟลเดอร์ว่าง (มีของข้างในลบไม่ได้ กันลบทีเดียวหายหมด)
    pub fn rmdir(&mut self, path: &str) -> Result<(), FsError> {
        let path = &*self.real(path, false);
        if path.is_empty() || !self.is_real_dir(path) {
            return Err(FsError::NotFound);
        }
        self.check_unlink(path)?;
        if self.count_in(path) > 0 {
            return Err(FsError::NotEmpty);
        }
        if let Some(id) = self.take_name(path) {
            self.let_go(id);
        }
        Ok(())
    }

    // เปลี่ยนชื่อหรือย้าย (ไฟล์หรือโฟลเดอร์) ปลายทางต้องยังไม่มี
    // ย้ายโฟลเดอร์ใหญ่แค่ไหนก็เร็วเท่ากัน: เปลี่ยนแค่ชื่อเดียวในโฟลเดอร์แม่
    pub fn rename(&mut self, old: &str, new: &str) -> Result<(), FsError> {
        if self.real(old, false) != self.real(new, false) && self.exists(new) {
            return Err(FsError::Exists);
        }
        self.replace(old, new)
    }

    // rename แบบของ Unix: ถ้าปลายทางมีอยู่แล้ว แทนที่ทันทีในจังหวะเดียว (คนอ่านเห็นไฟล์เก่าหรือไฟล์ใหม่ ไม่มีช่วงที่หายไป)
    pub fn replace(&mut self, old: &str, new: &str) -> Result<(), FsError> {
        let (old, new) = (&*self.real(old, false), &*self.real(new, false));
        if old.is_empty() || !self.exists(old) {
            return Err(FsError::NotFound);
        }
        if old == new {
            return Ok(());
        }
        let id = self.find(old).ok_or(FsError::NotFound)?;
        let there = self.find(new);
        if there == Some(id) {
            return Ok(()); // สองชื่อของไฟล์เดียวกัน
        }
        self.check_path(new)?;
        self.check_unlink(old)?; // ออกจากที่เดิม
        self.check_parent(new)?; // เข้าที่ใหม่
        if self.is_folder(id) {
            if new.starts_with(&alloc::format!("{}/", old)) {
                return Err(FsError::InvalidName); // ย้ายโฟลเดอร์เข้าไปในตัวเองไม่ได้
            }
            if parent(old) != parent(new) {
                self.check(old, W)?; // ย้ายโฟลเดอร์ไปอยู่ที่อื่น = แก้ตัวโฟลเดอร์ด้วย (กติกาของ Unix)
            }
        }
        if let Some(there) = there {
            self.check_unlink(new)?;
            match (self.is_folder(id), self.is_folder(there)) {
                (false, true) => return Err(FsError::IsFolder),
                (true, false) => return Err(FsError::Exists),
                (true, true) if !self.is_empty_dir(there) => return Err(FsError::NotEmpty),
                _ => {}
            }
            self.take_name(new);
            self.let_go(there);
        }
        self.take_name(old);
        self.put_name(new, id);
        Ok(())
    }

    // ดิสก์จากรุ่นที่ยังไม่มีผู้ใช้: ไฟล์ทุกอย่างอยู่ที่ราก ย้ายเข้าบ้านของบัญชีแรกและให้เป็นเจ้าของ
    // (เรียกโดย root) คืนจำนวนของที่ย้ายไม่ได้
    pub fn adopt(&mut self, home: &str, uid: u32, gid: u32) -> usize {
        const SYSTEM: [&str; 7] = ["etc", "home", "root", "tmp", MOUNT_DIR, "network.cfg", "lost+found"];
        let old: Vec<String> = match self.nodes.get(&TOP).map(|n| &n.body) {
            Some(Body::Dir(list)) => list.keys().filter(|n| !SYSTEM.contains(&n.as_str())).cloned().collect(),
            _ => Vec::new(),
        };
        let mut kept = 0;
        for name in old {
            let new = join(home, &name);
            if self.rename(&name, &new).is_err() {
                kept += 1;
                continue;
            }
            for path in self.tree(&new) {
                let program = self.read(&path).is_ok_and(|data| data.starts_with(b"\x7fELF"));
                let _ = self.chown(&path, uid, gid);
                if program {
                    let _ = self.chmod(&path, 0o755); // รุ่นเก่ารันไฟล์ไหนก็ได้ ให้ยังรันได้เหมือนเดิม
                }
            }
        }
        // ถังขยะจำที่มาเดิมเป็น path เก่า: เติมบ้านนำหน้า ให้กู้คืนได้ถูกที่
        let origins = join(&join(home, TRASH), ORIGINS);
        if let Ok(data) = self.read(&origins) {
            let text = String::from_utf8_lossy(&data).into_owned();
            let fixed: String = text.lines().filter_map(|l| l.split_once('\t')).map(|(n, o)| alloc::format!("{}\t{}\n", n, join(home, o))).collect();
            let _ = self.write(&origins, fixed.as_bytes(), false);
        }
        kept
    }

    // ใส่ไฟล์ตัวอย่าง (ใช้ตอนไม่มีดิสก์ หรือดิสก์ใหม่) ต้องเรียกหลังเปิด heap แล้ว
    pub fn seed(&mut self) {
        self.reset();
        let _ = self.mkdir("docs");
        let _ = self.write("docs/folders.txt", b"Folders work like on Unix:\n  cd docs, cd .., mkdir NAME, mv FILE FOLDER\n", false);
        let _ = self.write(
            "readme.txt",
            b"Welcome to My Rust OS!\n\
              Files are saved on the disk (ext4, the file system of Linux), so they stay after a restart.\n\
              Try: ls -l, cat todo.txt, echo hello > note.txt, edit note.txt, df\n",
            false,
        );
        let _ = self.write(
            "todo.txt",
            b"Ideas for this OS:\n- user programs in their own memory space\n- folders\n\
              - networking\n- sound\n",
            false,
        );
    }

    // ---------- ดิสก์แบบเดิมของ OS รุ่นก่อน (ทั้งระบบไฟล์เป็นก้อนเดียว) ----------
    // [จำนวน 4 ไบต์] แล้วต่อด้วยแต่ละไฟล์: [ความยาวชื่อ 1 ไบต์][path][ความยาวข้อมูล 4 ไบต์][ข้อมูล]
    // โฟลเดอร์ชื่อลงท้ายด้วย / และไฟล์ .perms จดสิทธิ์ของทุกอย่าง บรรทัดละ "mode uid gid path"
    // take(n) = ขอ n ไบต์ถัดไปจากดิสก์ ข้อมูลไม่พอได้ None คืน false = รูปแบบไม่ถูกต้อง
    pub fn load_old(&mut self, mut take: impl FnMut(usize) -> Option<Vec<u8>>) -> bool {
        self.reset();
        let mut dirs: Vec<String> = Vec::new();
        let mut files: Vec<(String, Data)> = Vec::new();
        let mut perms = Vec::new();
        // บล็อกที่คืน Option: ใช้ ? ข้างในได้ (ถ้าข้อมูลขาดตรงไหน ทั้งบล็อกได้ None)
        let parsed = (|| -> Option<()> {
            let count = u32::from_le_bytes(take(4)?.try_into().ok()?);
            for _ in 0..count {
                let name_len = take(1)?[0] as usize;
                let name = String::from_utf8(take(name_len)?).ok()?;
                let size = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
                let data = take(size)?;
                match name.strip_suffix('/') {
                    Some(dir) => dirs.push(String::from(dir)),
                    None if name == ".perms" => perms = data,
                    None => files.push((name, Arc::new(data))),
                }
            }
            Some(())
        })();
        if parsed.is_none() {
            return false;
        }
        // ของที่ไม่มีในรายการสิทธิ์ (ดิสก์รุ่นเก่ามาก) เป็นของ root แบบทุกคนอ่านได้
        let text = String::from_utf8_lossy(&perms);
        let mut saved: BTreeMap<&str, Meta> = BTreeMap::new();
        for line in text.lines() {
            let mut f = line.splitn(4, ' ');
            if let (Some(mode), Some(uid), Some(gid), Some(path)) = (f.next(), f.next(), f.next(), f.next()) {
                if let (Ok(mode), Ok(uid), Ok(gid)) = (u16::from_str_radix(mode, 8), uid.parse(), gid.parse()) {
                    saved.insert(path, Meta { uid, gid, mode: mode & 0o1777 });
                }
            }
        }
        dirs.sort_by_key(|d| d.len()); // แม่ (สั้นกว่า) ก่อนลูกเสมอ
        for path in dirs {
            let id = self.add_node(saved.get(path.as_str()).copied().unwrap_or(Meta::DIR), Body::Dir(BTreeMap::new()));
            self.put_name(&path, id);
        }
        for (path, data) in files {
            let id = self.add_node(saved.get(path.as_str()).copied().unwrap_or(Meta::FILE), Body::File(Content::new()));
            self.put_content(id, data);
            self.put_name(&path, id);
        }
        let top = saved.get(".").copied().unwrap_or(Meta::DIR);
        self.edit(TOP, |n| n.meta = top);
        true
    }

    // ทุกอย่างในอีกระบบไฟล์ (ที่เพิ่งอ่านกลับจากดิสก์) ตรงกับของเราทุกไบต์ไหม
    fn same_as(&self, other: &RamFs) -> bool {
        let without = |fs: &RamFs| fs.tree("").into_iter().filter(|p| p != "lost+found").collect::<Vec<_>>();
        let (mut a, mut b) = (without(self), without(other));
        a.sort();
        b.sort();
        a == b
            && a.iter().all(|path| {
                let (Some(x), Some(y)) = (self.find(path), other.find(path)) else { return false };
                let (n, m) = (&self.nodes[&x], &other.nodes[&y]);
                n.meta == m.meta
                    && match (&n.body, &m.body) {
                        (Body::Dir(_), Body::Dir(_)) => true,
                        (Body::Link(p), Body::Link(q)) => p == q,
                        (Body::File(p), Body::File(q)) => p.size == q.size && self.content(x).is_ok_and(|have| have.chunks(1 << 20).enumerate().all(|(i, part)| {
                            let mut read = alloc::vec![0u8; part.len()];
                            crate::storage::read(&q.extents, (i as u64) << 20, &mut read).is_ok() && read == part
                        })),
                        _ => false,
                    }
            })
    }
}

// เปิดดิสก์ตอนบูต: มีข้อมูลเดิมก็โหลดโครงสร้างกลับมา ไม่มี (ดิสก์ใหม่) ก็ใส่ไฟล์ตัวอย่างแล้วบันทึก
pub fn open_disk() {
    use crate::storage::Mounted;
    match crate::storage::mount() {
        Mounted::Loaded => {
            let start = crate::pic::ticks();
            let loaded = crate::storage::with_volume(|v| FS.lock().attach(v));
            match loaded {
                Some(Ok(())) => serial_println!("disk: {} files, {} MB used ({} ms)", FS.lock().count(), crate::storage::info().map_or(0, |d| d.used >> 20), (crate::pic::ticks() - start) * 1000 / crate::pic::TIMER_HZ),
                other => {
                    serial_println!("disk: can't read the files: {:?} - not touching the disk, files live in RAM only", other);
                    crate::storage::give_up("the disk is damaged, run e2fsck on it in Linux");
                    FS.lock().seed();
                }
            }
        }
        Mounted::Old(mut data, conversion) => {
            if !FS.lock().load_old(|n| data.take(n)) {
                serial_println!("disk: the old files are damaged, not touching the disk");
                crate::storage::give_up("the old files on the disk are damaged");
                FS.lock().seed();
                return;
            }
            drop(data);
            convert(conversion);
        }
        Mounted::Fresh => {
            serial_println!("disk: new disk, creating sample files");
            FS.lock().seed();
            add_lost_found();
        }
        Mounted::Locked => {
            serial_println!("disk: encrypted, waiting for the password");
            if let Some(key) = crate::takeover::take_secret() {
                if crate::storage::unlock_with(key).is_ok() && matches!(crate::storage::with_volume(|v| FS.lock().attach(v)), Some(Ok(()))) {
                    return;
                }
            }
            FS.lock().reset(); // ว่างเปล่าไปก่อน หน้าล็อกอินถามรหัสดิสก์แล้วเรียก open_locked
        }
        Mounted::Unusable(why) => {
            serial_println!("disk: {} - files live in RAM only", why);
            FS.lock().seed();
        }
    }
}

// ปลดล็อกดิสก์ที่เข้ารหัสไว้ แล้วโหลดไฟล์ (ช้า เรียกจากงานเบื้องหลัง)
pub fn open_locked(password: &str) -> Result<[u8; 64], &'static str> {
    let key = crate::storage::unlock(password)?;
    let _saving = SAVING.lock();
    match crate::storage::with_volume(|v| FS.lock().attach(v)) {
        Some(Ok(())) => Ok(key),
        other => {
            serial_println!("disk: can't read the files: {:?}", other);
            crate::storage::give_up("the disk is damaged, run e2fsck on it in Linux");
            Err("the files on the disk are damaged")
        }
    }
}

// ดิสก์แบบเดิม → ext4 ในที่เดิม: ไฟล์เดิมยังอยู่ครบในครึ่งหลังของดิสก์จนกว่าจะอ่านของใหม่กลับมาแล้วตรงทุกไบต์
// ไฟดับตอนไหนก็ได้ เปิดใหม่จะเริ่มแปลงใหม่จากของเดิม
fn convert(conversion: crate::storage::Conversion) {
    let (files, need) = { let fs = FS.lock(); (fs.count(), fs.pending) };
    serial_println!("disk: changing {} files to ext4...", files);
    let problem = match conversion.begin(need) {
        Err(why) => Some(why),
        Ok(()) => {
            add_lost_found();
            let mut check = RamFs::empty();
            let good = save() && crate::storage::with_volume_again(|v| check.attach(v)).is_some_and(|r| r.is_ok()) && FS.lock().same_as(&check);
            if good && conversion.finish() { None } else { Some("could not change the disk to ext4") }
        }
    };
    match problem {
        None => serial_println!("disk: now ext4, all {} files are the same as before", files),
        Some(why) => {
            serial_println!("disk: {} - the old files on the disk are untouched, new changes stay in RAM only", why);
            crate::storage::give_up(why);
        }
    }
}

// ดิสก์ที่เพิ่ง format มีโฟลเดอร์ lost+found อยู่แล้ว: ใส่ในต้นไม้ของเราด้วย (จำนวนโฟลเดอร์ย่อยของรากจะได้ตรง)
fn add_lost_found() {
    let Some(Ok(Some((ino, attr)))) = crate::storage::with_volume(|v| Ok::<_, ext4::Error>(match v.lookup(ext4::ROOT, "lost+found")? {
        Some(ino) => Some((ino, v.attr(ino)?)),
        None => None,
    })) else { return };
    let mut fs = FS.lock();
    fs.nodes.insert(ino as Id, RamFs::node_of(ino, &attr, Body::Dir(BTreeMap::new())));
    if let Some(Node { body: Body::Dir(list), .. }) = fs.nodes.get_mut(&TOP) {
        list.insert(String::from("lost+found"), ino as Id);
    }
    fs.changed(TOP);
}

fn now() -> u32 {
    crate::tls::unix_now() as u32
}

// ---------- ดิสก์ FAT ที่ต่อไว้ใต้ /mnt (ดู fat.rs) ----------
// ทุก path ใต้ mnt/ไม่ได้อยู่ใน RAM: ไฟล์อ่าน/เขียนกับดิสก์โดยตรงทุกครั้ง
// ส่วนอื่นของ OS ใช้ฟังก์ชันด้านล่าง (read_any, write_any, ...) ซึ่งเลือกให้เองว่าไป RAM หรือดิสก์

pub const MOUNT_DIR: &str = "mnt";
pub const MAX_FILE: usize = 1 << 40; // ไฟล์บนดิสก์ของเรา (จริง ๆ คือเท่าที่ดิสก์ว่าง)
pub const MAX_WHOLE: usize = 1 << 30; // ไฟล์บน FAT: อ่าน/เขียนทั้งไฟล์ทีเดียว จึงต้องอยู่ใน RAM ได้

pub enum Mount {
    List,              // "mnt" เอง: รายชื่อดิสก์
    In(usize, String), // (ลำดับ volume, path ข้างในดิสก์)
}

// path นี้อยู่ในดิสก์ FAT ไหม ("mnt/usb/photos/a.jpg" → In(0, "photos/a.jpg"))
pub fn mounted(path: &str) -> Option<Mount> {
    if path == MOUNT_DIR {
        return if crate::fat::names().is_empty() { None } else { Some(Mount::List) };
    }
    let rest = path.strip_prefix("mnt/")?;
    let (name, inner) = rest.split_once('/').unwrap_or((rest, ""));
    let index = crate::fat::index_of(name)?;
    Some(Mount::In(index, String::from(inner)))
}

pub fn is_mounted(path: &str) -> bool {
    mounted(path).is_some()
}

fn notify_changed() {
    FS.lock().touch();
}

// path หลังแทนทางลัด (symlink) ด้วยของจริงแล้ว: ทางลัดอาจพาไปดิสก์อื่น จึงต้องทำก่อนเลือกดิสก์
fn real(path: &str, last: bool) -> Cow<'_, str> {
    FS.lock().real(path, last)
}

// ---------- ไฟล์ที่เปิดอยู่ ----------

static CLOSED: SpinLock<Vec<(Id, bool)>> = SpinLock::new(Vec::new()); // Handle ที่ปิดแล้ว รอ save() ไปนับ (ปิดได้แม้มีคนถือกุญแจ FS อยู่)

struct Opened(Id, AtomicBool); // จริง = โปรแกรมกำลังรันจากไฟล์นี้

impl Drop for Opened {
    fn drop(&mut self) {
        CLOSED.lock().push((self.0, self.1.load(Ordering::Relaxed)));
    }
}

// ไฟล์นี้กำลังถูกรันอยู่ไหม (เพิ่งจบไปแต่ยังไม่ได้เก็บกวาด = เก็บกวาดก่อนแล้วดูใหม่)
pub fn is_running(path: &str) -> bool {
    let look = || {
        let fs = FS.lock();
        fs.find(&fs.real(path, true)).and_then(|id| fs.nodes.get(&id)).is_some_and(|n| n.running > 0)
    };
    look() && {
        crate::tasks::reap();
        settle();
        look()
    }
}

// ---------- /swapfile ----------
const SWAP: &str = "swapfile";
const SWAPPING: u32 = 1 << 30; // ใส่ใน Node.running: ไฟล์นี้เป็น swap อยู่ ห้ามเขียนและห้ามลบ

// เริ่มใช้ /swapfile สร้างให้ถ้ายังไม่มีและดิสก์ว่างพอ (งาน keeper เรียกครั้งเดียว) คืน false = ไม่มี swap
pub fn start_swap() -> bool {
    if !crate::storage::ready() || crate::storage::block_size() != 4096 {
        return false;
    }
    let old = {
        let fs = FS.lock();
        fs.find(SWAP).and_then(|id| fs.file(id).ok().map(|c| (id, c.size, c.extents.clone())))
    };
    let (id, extents) = match old {
        // ต้องมีที่บนดิสก์ครบทุก block (ไม่มีรู)
        Some((id, size, extents)) if size >= 1 << 20 && extents.iter().map(|e| e.len as usize).sum::<usize>() * 4096 >= size => (id, extents),
        Some(_) => return false,
        None => match make_swap() {
            Some(made) => made,
            None => return false,
        },
    };
    if !crate::swap::start(extents.iter().map(|e| (e.start, e.len as u64)).collect()) {
        return false;
    }
    if let Some(n) = FS.lock().nodes.get_mut(&id) {
        n.running |= SWAPPING;
    }
    true
}

fn make_swap() -> Option<(Id, Arc<Vec<Extent>>)> {
    let free = crate::storage::free()?;
    let size = (crate::heap::size() as u64).min(free / 8).min(2 << 30) >> 20 << 20;
    if size < 64 << 20 {
        return None;
    }
    {
        let mut fs = FS.lock();
        fs.create(SWAP).and_then(|_| fs.chmod(SWAP, 0o600)).ok()?;
    }
    if !save() {
        return None;
    }
    let _saving = SAVING.lock();
    let (id, ino) = { let fs = FS.lock(); let id = fs.find(SWAP)?; (id, fs.nodes.get(&id)?.ino) };
    // จองที่บนดิสก์รวดเดียวโดยไม่เขียนเนื้อ (blank = ใครอ่านผ่านระบบไฟล์ได้ศูนย์ ไม่เห็นของเก่าบนดิสก์)
    let extents = crate::storage::with_volume(|v| -> Result<Vec<Extent>, ext4::Error> {
        let mut logical = 0;
        let extents: Vec<Extent> = v.allocate((size / 4096) as u32)?.into_iter().map(|(start, len)| { logical += len; Extent { logical: logical - len, len, start, blank: true } }).collect();
        let attr = v.attr(ino)?;
        v.set_extents(ino, &Attr { size, ..attr }, &extents)?;
        v.commit(now())?;
        Ok(extents)
    })?.ok()?;
    let extents = Arc::new(extents);
    let mut fs = FS.lock();
    if let Some(Node { body: Body::File(c), .. }) = fs.nodes.get_mut(&id) {
        (c.size, c.valid, c.extents) = (size as usize, size as usize, extents.clone());
    }
    fs.set_room(id, size);
    Some((id, extents))
}

// เลิกใช้ swap แล้ว: เขียน/ลบไฟล์ได้ตามปกติ
pub fn release_swap() {
    let mut fs = FS.lock();
    if let Some(n) = fs.find(SWAP).and_then(|id| fs.nodes.get_mut(&id)) {
        n.running &= !SWAPPING;
    }
}

// ไฟล์ชั่วคราวที่ไม่มีชื่อ (memfd_create): หายไปเมื่อคนสุดท้ายปิด
pub fn open_nameless() -> Result<Handle, FsError> {
    let mut fs = FS.lock();
    if !fs.has_room(0) {
        return Err(FsError::DiskFull);
    }
    let id = fs.add_node(Meta::new(&cred(), 0o600), Body::File(Content::new()));
    if let Some(n) = fs.nodes.get_mut(&id) {
        n.opens = 1;
    }
    Ok(Handle::Disk(DiskFile(Opened(id, AtomicBool::new(false)))))
}

// ไฟล์ที่โปรแกรมเปิดไว้ โปรแกรมไหนเปิดไฟล์เดียวกันก็ใช้เนื้อชุดเดียวกัน: เขียนแล้วอีกฝ่ายเห็นทันที
pub enum Handle {
    Disk(DiskFile),
    Whole(SpinLock<Whole>), // ไฟล์บน FAT หรือข้อความที่สร้างขึ้น (/proc): ทั้งก้อนใน RAM เขียนกลับตอน flush
}

pub struct DiskFile(Opened);

pub struct Whole {
    path: String, // ว่าง = ไม่มีที่ให้เขียนกลับ
    data: Data,
    dirty: bool,
}

// เปิดไฟล์ที่มีอยู่แล้ว (ผู้เรียกตรวจสิทธิ์อ่าน/เขียนเองตามแบบที่จะใช้)
pub fn open_handle(path: &str) -> Result<Handle, FsError> {
    let path = &*real(path, true);
    if is_mounted(path) {
        return Ok(Handle::Whole(SpinLock::new(Whole { path: String::from(path), data: open_any(path)?, dirty: false })));
    }
    let mut fs = FS.lock();
    if !fs.reachable(path, &cred()) {
        return Err(FsError::Denied);
    }
    let id = fs.find(path).ok_or(FsError::NotFound)?;
    fs.file(id)?;
    if let Some(n) = fs.nodes.get_mut(&id) {
        n.opens += 1;
    }
    Ok(Handle::Disk(DiskFile(Opened(id, AtomicBool::new(false)))))
}

impl Handle {
    // ข้อความที่อยู่ใน RAM อย่างเดียว
    pub fn text(data: Vec<u8>) -> Handle {
        Handle::Whole(SpinLock::new(Whole { path: String::new(), data: Arc::new(data), dirty: false }))
    }

    pub fn len(&self) -> usize {
        match self {
            Handle::Disk(f) => FS.lock().file(f.0 .0).map_or(0, |c| c.size),
            Handle::Whole(w) => w.lock().data.len(),
        }
    }

    // อ่านตั้งแต่ไบต์ at คืนจำนวนที่ได้ (0 = เลยท้ายไฟล์)
    pub fn read(&self, at: usize, out: &mut [u8]) -> Result<usize, FsError> {
        match self {
            Handle::Disk(f) => read_chunks(f.0 .0, at, out),
            Handle::Whole(w) => {
                let data = w.lock().data.clone();
                let from = at.min(data.len());
                let n = (data.len() - from).min(out.len());
                out[..n].copy_from_slice(&data[from..from + n]);
                Ok(n)
            }
        }
    }

    // เขียนตั้งแต่ไบต์ at (None = ต่อท้าย) คืน (เขียนได้กี่ไบต์, จบที่ไบต์ไหนของไฟล์)
    pub fn write(&self, at: Option<usize>, bytes: &[u8]) -> Result<(usize, usize), FsError> {
        match self {
            Handle::Disk(f) => write_chunks(f.0 .0, at, bytes),
            Handle::Whole(w) => {
                let mut w = w.lock();
                let from = at.unwrap_or(w.data.len());
                let end = from.saturating_add(bytes.len());
                if end > MAX_WHOLE || end > w.data.len() && !FS.lock().make_room(2 * end) {
                    return Err(FsError::TooBig);
                }
                let data = own(&mut w.data)?;
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[from..end].copy_from_slice(bytes);
                w.dirty = true;
                Ok((bytes.len(), end))
            }
        }
    }

    pub fn set_len(&self, size: usize) -> Result<(), FsError> {
        match self {
            Handle::Disk(_) if size > MAX_FILE => Err(FsError::TooBig),
            Handle::Disk(f) => loop {
                if FS.lock().set_size(f.0 .0, size)? {
                    return Ok(());
                }
                page_in(f.0 .0, (size / CHUNK) as u32)?;
            },
            Handle::Whole(w) => {
                let mut w = w.lock();
                if size > MAX_WHOLE || size > w.data.len() && !FS.lock().make_room(2 * size) {
                    return Err(FsError::TooBig);
                }
                own(&mut w.data)?.resize(size, 0);
                w.dirty = true;
                Ok(())
            }
        }
    }

    // ไฟล์บน FAT: เขียนกลับ (ไฟล์บนดิสก์ของเรา ทุกคนเห็นตั้งแต่ตอน write แล้ว)
    pub fn flush(&self) -> Result<(), FsError> {
        let Handle::Whole(w) = self else { return Ok(()) };
        let (path, data) = {
            let mut w = w.lock();
            if !core::mem::take(&mut w.dirty) || w.path.is_empty() {
                return Ok(());
            }
            (w.path.clone(), w.data.clone())
        };
        store_any(&path, data)
    }

    // ชิ้นที่ index ของไฟล์สำหรับวางในหน่วยความจำของโปรแกรม คืน (ชิ้น, เนื้อไฟล์จริงกี่ไบต์) NotFound = เลยท้ายไฟล์
    pub fn pin(&self, index: u32, write: bool) -> Result<(Arc<Pin>, usize), FsError> {
        match self {
            Handle::Disk(f) => {
                loop {
                    let found = FS.lock().pin(f.0 .0, index, write)?;
                    if let Some(found) = found {
                        return Ok(found);
                    }
                    page_in(f.0 .0, index)?; // แล้ววนไปลองใหม่: ระหว่างนั้นชิ้นอาจถูกทิ้งไปอีก (RAM ใกล้หมด)
                }
            }
            // FAT: ใช้ RAM ร่วมกันไม่ได้ ได้สำเนา (อ่านอย่างเดียว)
            Handle::Whole(w) => {
                let w = w.lock();
                let part = w.data.get(index as usize * CHUNK..).filter(|p| !p.is_empty()).ok_or(FsError::NotFound)?;
                let n = part.len().min(CHUNK);
                let mut full = alloc::vec![0u8; CHUNK];
                full[..n].copy_from_slice(&part[..n]);
                Ok((Arc::new(Pin { data: Arc::new(full), id: 0, index }), n))
            }
        }
    }

    pub fn can_share(&self) -> bool {
        matches!(self, Handle::Disk(_))
    }

    // โปรแกรมรันจากไฟล์นี้ (จนกว่า Handle นี้ถูกทิ้ง): ไม่ให้ใครเขียนทับ
    pub fn hold_as_program(&self) {
        if let Handle::Disk(f) = self {
            if !f.0 .1.swap(true, Ordering::Relaxed) {
                if let Some(n) = FS.lock().nodes.get_mut(&f.0 .0) {
                    n.running += 1;
                }
            }
        }
    }

    // เลขประจำไฟล์ (ใช้เป็นกุญแจของ futex ที่อยู่ในไฟล์ที่ mmap ร่วมกัน)
    pub fn number(&self) -> u64 {
        if let Handle::Disk(f) = self { f.0 .0 } else { self as *const Handle as u64 }
    }

    // ข้อมูลของไฟล์นี้ แม้ชื่อเปลี่ยนหรือถูกลบไปแล้ว (fstat)
    pub fn stat(&self) -> Option<Entry> {
        let Handle::Disk(f) = self else { return None };
        FS.lock().entry("", f.0 .0)
    }

    // ไฟล์บน FAT ถูกเปลี่ยนชื่อ (หรือลบ: to ว่าง) ตอนปิดต้องเขียนกลับให้ถูกที่
    pub fn moved(&self, to: &str) {
        if let Handle::Whole(w) = self {
            w.lock().path = String::from(to);
        }
    }
}

// อ่านชิ้นที่ i จากดิสก์เข้า RAM โดยไม่ถือกุญแจ FS ระหว่างรอดิสก์ อ่านไล่กันมา = เผื่อชิ้นถัดไปด้วย (read-ahead)
fn page_in(id: Id, i: u32) -> Result<Data, FsError> {
    for n in 1..10 {
        match page_in_once(id, i) {
            // RAM ใกล้เต็ม: เก็บคืนแล้วลองใหม่ ขอมากขึ้นทุกครั้ง (ที่ว่างอาจเป็นเศษ ยิ่งคืนเยอะยิ่งต่อกันเป็นก้อน)
            Err(FsError::TooBig) if !crate::tasks::should_stop() => drop(crate::vm::reclaim(n * (8 << 20))),
            done => return done,
        }
    }
    Err(FsError::TooBig)
}

fn page_in_once(id: Id, i: u32) -> Result<Data, FsError> {
    loop {
        let (count, bytes, extents, valid) = {
            let fs = FS.lock();
            let c = fs.file(id)?;
            if let Some(data) = fs.cached(c, i) {
                return Ok(data);
            }
            // คืน chunks ก่อนเรียก make_room: มันทิ้งชิ้นเก่าออกจากรายการเดียวกันนี้ (ยืมค้างไว้ = panic ทั้งที่ถือกุญแจ FS)
            let mut count = {
                let chunks = c.chunks.borrow();
                let most = if i == 0 || chunks.contains_key(&(i - 1)) { 16 } else { 1 };
                (0..most).take_while(|k| c.on_disk(i + k) > 0 && !chunks.contains_key(&(i + k))).count()
            };
            let mut bytes = (0..count).map(|k| c.on_disk(i + k as u32)).sum::<usize>();
            if count > 1 && !fs.make_room(bytes + CHUNK) {
                (count, bytes) = (1, c.on_disk(i)); // RAM เหลือน้อย: ไม่อ่านเผื่อ
            }
            if !fs.make_room(bytes + CHUNK) {
                return Err(FsError::TooBig);
            }
            (count, bytes, c.extents.clone(), c.valid)
        };
        let mut data = crate::heap::block(bytes).ok_or(FsError::TooBig)?;
        crate::storage::read(&extents, i as u64 * CHUNK as u64, &mut data).map_err(|_| FsError::DiskIo)?;
        // แยกเป็นชิ้น: ได้ RAM กี่ชิ้นก็เก็บเท่านั้น ที่เหลือค่อยอ่านใหม่
        let mut parts: Vec<Data> = if count == 1 { alloc::vec![Arc::new(data)] } else {
            data.chunks(CHUNK).map_while(|p| {
                let mut part = crate::heap::block(p.len())?;
                part.copy_from_slice(p);
                Some(Arc::new(part))
            }).collect()
        };
        if parts.is_empty() {
            return Err(FsError::TooBig);
        }
        let fs = FS.lock();
        let c = fs.file(id)?;
        // ไฟล์ถูกบันทึกใหม่หรือถูกตัดระหว่างที่เราอ่าน: block ที่อ่านมาอาจเป็นของคนอื่นไปแล้ว อ่านใหม่
        if !Arc::ptr_eq(&c.extents, &extents) || c.valid != valid {
            continue;
        }
        parts.iter().enumerate().for_each(|(k, data)| fs.keep(c, i + k as u32, data));
        // คนอื่นอาจเขียนชิ้นนี้ไปแล้วระหว่างนั้น: ของเขาใหม่กว่า
        return Ok(fs.cached(c, i).unwrap_or_else(|| parts.swap_remove(0)));
    }
}

fn read_chunks(id: Id, at: usize, out: &mut [u8]) -> Result<usize, FsError> {
    let mut done = 0;
    while done < out.len() {
        let from = at + done;
        let (i, skip) = ((from / CHUNK) as u32, from % CHUNK);
        let (size, data) = {
            let fs = FS.lock();
            let c = fs.file(id)?;
            if from >= c.size {
                break;
            }
            (c.size, fs.cached(c, i))
        };
        let data = match data {
            Some(data) => data,
            None if crate::tasks::should_stop() => return Err(FsError::Stopped),
            None => page_in(id, i)?,
        };
        // ก๊อปหลังปล่อยกุญแจ: Arc ในมือไม่มีใครแก้ได้
        let n = (CHUNK - skip).min(out.len() - done).min(size - from);
        let have = data.len().saturating_sub(skip).min(n);
        out[done..done + have].copy_from_slice(&data[skip.min(data.len())..][..have]);
        out[done + have..done + n].fill(0);
        done += n;
    }
    Ok(done)
}

fn write_chunks(id: Id, at: Option<usize>, bytes: &[u8]) -> Result<(usize, usize), FsError> {
    if at.is_some_and(|at| at.saturating_add(bytes.len()) > MAX_FILE) {
        return Err(FsError::TooBig);
    }
    let (mut done, mut end) = (0, at.unwrap_or(0));
    let mut tried = false;
    let mut piece = Vec::with_capacity(bytes.len().min(CHUNK));
    while done < bytes.len() {
        // เขียนเร็วกว่าดิสก์: พอมีของรอเขียนเกินหนึ่งในแปดของ RAM คนเขียนต้องช่วยรอ ไม่งั้น RAM หมด
        if crate::storage::ready() && FS.lock().pending > (crate::heap::size() / 8) as u64 {
            save();
        }
        // ก๊อปมาก่อนถือกุญแจ: bytes อยู่ในหน่วยความจำของโปรแกรม แตะแล้วอาจเกิด page fault ซึ่งต้องใช้กุญแจ FS เหมือนกัน
        piece.clear();
        piece.extend_from_slice(&bytes[done..bytes.len().min(done + CHUNK)]);
        let result = {
            let mut fs = FS.lock();
            let from = match at {
                Some(at) => at + done,
                None => fs.file(id)?.size, // ต่อท้าย: ดูขนาดกับเขียนในจังหวะเดียว สองโปรแกรมต่อท้ายพร้อมกันไม่ทับกัน
            };
            let n = (CHUNK - from % CHUNK).min(piece.len());
            fs.poke(id, from, &piece[..n]).map(|ok| (ok, from, n))
        };
        match result {
            Ok((true, from, n)) => {
                done += n;
                end = from + n;
                tried = false;
            }
            Ok((false, from, _)) => drop(page_in(id, (from / CHUNK) as u32)?),
            // ที่ว่างจากไฟล์ที่เพิ่งลบ หรือ RAM ของชิ้นที่รอเขียน: บันทึกให้เสร็จก่อนแล้วลองอีกครั้ง
            Err(FsError::DiskFull | FsError::TooBig) if !tried && save() => {
                crate::vm::reclaim(4 << 20);
                tried = true;
            }
            Err(_) if done > 0 => break, // เขียนได้บางส่วน: บอกเท่าที่ได้ (กติกาของ Unix)
            Err(e) => return Err(e),
        }
    }
    Ok((done, end))
}

// เนื้อทั้งไฟล์เป็นก้อนเดียว ไม่ถือกุญแจ FS ระหว่างอ่านดิสก์: หน้าจอไม่ต้องรอ
pub fn open_any(path: &str) -> Result<Data, FsError> {
    let path = &*real(path, true);
    match mounted(path) {
        Some(Mount::List) => return Err(FsError::IsFolder),
        Some(Mount::In(v, inner)) => return crate::fat::read_file(v, &inner).map(Arc::new),
        None => {}
    }
    let size = {
        let fs = FS.lock();
        fs.check(path, R)?;
        let id = fs.find(path).ok_or(FsError::NotFound)?;
        let size = fs.file(id)?.size;
        if size <= CHUNK {
            return fs.content(id); // ชิ้นเดียว: อ่านเลยเร็วกว่า
        }
        if !fs.make_room(size) {
            return Err(FsError::TooBig);
        }
        size
    };
    let file = open_handle(path)?;
    let mut data = alloc::vec![0u8; size];
    let n = file.read(0, &mut data)?;
    data.truncate(n);
    Ok(Arc::new(data))
}

// เหมือน open_any แต่ได้สำเนาของเราเอง เอาไปแก้ต่อได้
pub fn read_any(path: &str) -> Result<Vec<u8>, FsError> {
    let data = open_any(path)?;
    // ก๊อปไฟล์ใหญ่ตอน RAM ใกล้หมด = ทั้งเครื่องล่ม ให้คนขอได้ error แทน
    if data.len() > RESERVE / 16 && !FS.lock().make_room(data.len()) {
        return Err(FsError::TooBig);
    }
    Ok(Arc::try_unwrap(data).unwrap_or_else(|shared| shared.to_vec()))
}

// ขอแก้เนื้อที่อาจมีคนอื่นถืออยู่ด้วย: ถ้ามี จะได้สำเนามาแก้แทน (ไฟล์ใหญ่ต้องมี RAM พอสำหรับสำเนา)
pub fn own(data: &mut Data) -> Result<&mut Vec<u8>, FsError> {
    if data.len() > RESERVE / 16 && Arc::strong_count(data) > 1 && !FS.lock().make_room(data.len()) {
        return Err(FsError::TooBig);
    }
    Ok(Arc::make_mut(data))
}

// ไฟล์ใต้ path รวมกันกี่ไบต์ (ของใหญ่ให้ทำในงานเบื้องหลัง หน้าจอจะได้ไม่ค้าง)
pub fn size_of(path: &str) -> usize {
    let fs = FS.lock();
    let path = &*fs.real(path, true);
    fs.tree(path).iter().filter_map(|p| fs.find(p)).filter_map(|id| fs.file(id).ok()).map(|c| c.size).sum()
}
pub const QUICK: usize = 8 << 20; // ก๊อปไม่เกินนี้ทำทันทีได้
const WARM: usize = 32 << 20; // ก๊อปไม่เกินนี้อ่านเข้า RAM ทั้งหมดก่อนแล้วทำทีเดียว

// ก๊อปไฟล์เดียวทีละ 1 MB: ใหญ่กว่า RAM ก็ได้ (ปลายทางบน FAT ยังต้องอยู่ใน RAM ทั้งไฟล์)
fn copy_file(from: &str, to: &str) -> Result<(), FsError> {
    if is_mounted(&real(from, true)) || is_mounted(&real(to, true)) {
        return store_any(to, open_any(from)?);
    }
    FS.lock().check(from, R)?;
    if *real(from, true) == *real(to, true) {
        return Ok(());
    }
    let source = open_handle(from)?;
    write_any(to, &[])?;
    let target = open_handle(to)?;
    let mode = FS.lock().stat(from)?.meta.mode & 0o755;
    let _ = FS.lock().chmod(to, mode);
    let mut buffer = alloc::vec![0u8; 1 << 20];
    let mut at = 0;
    loop {
        if crate::tasks::should_stop() {
            return Err(FsError::Stopped);
        }
        let n = source.read(at, &mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        if target.write(Some(at), &buffer[..n])?.0 < n {
            return Err(FsError::DiskFull);
        }
        at += n;
    }
}

// อ่านทุกไฟล์ใต้ path เข้า RAM ไว้ก่อน (ก่อนสั่ง RamFs::copy ซึ่งถือกุญแจ FS ตลอดที่ทำ)
pub fn warm(path: &str) {
    let all = FS.lock().tree(path);
    for path in all {
        if !crate::tasks::should_stop() && FS.lock().stat(&path).is_ok_and(|e| !e.is_dir && e.size > 0) {
            let _ = open_any(&path);
        }
    }
}

// เขียนทับทั้งไฟล์ (สร้างถ้ายังไม่มี)
pub fn write_any(path: &str, data: &[u8]) -> Result<(), FsError> {
    if let Some(result) = write_fat(path, data) {
        return result;
    }
    if !FS.lock().make_room(data.len()) {
        return Err(FsError::TooBig);
    }
    store_any(path, Arc::new(data.to_vec()))
}

// เหมือน write_any แต่รับข้อมูลที่อยู่ใน RAM อยู่แล้ว ไม่ต้องก๊อป
pub fn store_any(path: &str, data: Data) -> Result<(), FsError> {
    if let Some(result) = write_fat(path, &data) {
        return result;
    }
    let result = FS.lock().store(path, data.clone());
    match result {
        // ที่ว่างจากไฟล์ที่เพิ่งลบยังไม่ถูกคืนบนดิสก์: บันทึกให้เสร็จก่อนแล้วลองอีกครั้ง
        Err(FsError::DiskFull) if save() => FS.lock().store(path, data),
        other => other,
    }
}

fn write_fat(path: &str, data: &[u8]) -> Option<Result<(), FsError>> {
    match mounted(&real(path, true))? {
        Mount::List => Some(Err(FsError::IsFolder)),
        Mount::In(v, inner) => {
            let result = crate::fat::write_file(v, &inner, data);
            notify_changed();
            Some(result)
        }
    }
}

pub fn mkdir_any(path: &str) -> Result<(), FsError> {
    let path = &*real(path, false);
    match mounted(path) {
        Some(Mount::List) => Err(FsError::Exists),
        Some(Mount::In(v, inner)) => {
            let result = crate::fat::with(v, |vol| vol.mkdir(&inner));
            notify_changed();
            result
        }
        None => FS.lock().mkdir(path),
    }
}

// ลบไฟล์หรือโฟลเดอร์ว่าง (บนดิสก์ FAT ลบจริง ไม่มีถังขยะ)
pub fn remove_any(path: &str) -> Result<(), FsError> {
    let path = &*real(path, false);
    match mounted(path) {
        Some(Mount::List) => Err(FsError::ReadOnly),
        Some(Mount::In(v, inner)) => {
            if inner.is_empty() {
                return Err(FsError::ReadOnly);
            }
            let result = crate::fat::with(v, |vol| vol.remove(&inner));
            notify_changed();
            result
        }
        None => {
            let mut fs = FS.lock();
            if fs.is_real_dir(path) { fs.rmdir(path) } else { fs.remove(path) }
        }
    }
}

// เปลี่ยนชื่อ/ย้าย: ดิสก์เดียวกันทำตรง ๆ ข้ามดิสก์ต้องใช้ copy_any + remove_tree_any (งานเบื้องหลัง)
pub fn rename_any(old: &str, new: &str) -> Result<(), FsError> {
    let (old, new) = (&*real(old, false), &*real(new, false));
    match (mounted(old), mounted(new)) {
        (None, None) => FS.lock().rename(old, new),
        (Some(Mount::In(a, from)), Some(Mount::In(b, to))) if a == b && !from.is_empty() => {
            let result = crate::fat::with(a, |vol| vol.rename(&from, &to));
            notify_changed();
            result
        }
        _ => Err(FsError::CrossDisk),
    }
}

// สองที่นี้อยู่คนละดิสก์ไหม (ต้องก๊อปข้อมูลจริง)
pub fn cross_disk(a: &str, b: &str) -> bool {
    let disk = |p: &str| match mounted(p) {
        Some(Mount::In(v, _)) => Some(v),
        Some(Mount::List) => Some(usize::MAX),
        None => None,
    };
    disk(&real(a, false)) != disk(&real(b, false))
}

// ลบทั้งโฟลเดอร์ (ของข้างในก่อน แล้วค่อยตัวโฟลเดอร์)
pub fn remove_tree_any(path: &str) -> Result<usize, FsError> {
    let path = &*real(path, false);
    if mounted(path).is_none() {
        return FS.lock().remove_tree(path).map(|_| 1);
    }
    let mut count = 0;
    if FS.lock().is_dir(path) {
        let entries = FS.lock().list_dir(path);
        for e in entries {
            if crate::tasks::should_stop() {
                return Err(FsError::Stopped);
            }
            count += remove_tree_any(&join(path, &e.name))?;
        }
    }
    remove_any(path)?;
    Ok(count + 1)
}

// ก๊อปไฟล์/ทั้งโฟลเดอร์ ข้าม RAM ↔ ดิสก์ FAT ได้ (เรียกจากงานเบื้องหลัง เพราะอาจนาน) คืนจำนวนไฟล์
pub fn copy_any(from: &str, to: &str) -> Result<usize, FsError> {
    if crate::tasks::should_stop() {
        return Err(FsError::Stopped);
    }
    // อยู่ดิสก์ของเราทั้งคู่: ใช้เนื้อก้อนเดียวกันใน RAM ไม่ต้องก๊อปจริง
    if !is_mounted(&real(from, true)) && !is_mounted(&real(to, true)) && !FS.lock().exists(to) && size_of(from) <= WARM {
        warm(&real(from, true));
        let mut fs = FS.lock();
        let count = fs.tree(&fs.real(from, true)).len();
        return fs.copy(from, to).map(|_| count);
    }
    let is_dir = FS.lock().is_dir(from);
    if !is_dir {
        copy_file(from, to)?;
        return Ok(1);
    }
    if to == from || to.starts_with(&alloc::format!("{}/", from)) {
        return Err(FsError::InvalidName); // ก๊อปโฟลเดอร์เข้าไปในตัวเอง
    }
    if !FS.lock().is_dir(to) {
        mkdir_any(to)?;
    }
    let mut count = 0;
    let entries = FS.lock().list_dir(from);
    for e in entries {
        let (from, to) = (join(from, &e.name), join(to, &e.name));
        match &e.link {
            // ทางลัดข้างในโฟลเดอร์: ก๊อปเป็นทางลัด (ตามไปอาจวนไม่จบ) FAT ไม่มีทางลัด ก๊อปเนื้อไฟล์แทน
            Some(target) if FS.lock().symlink(target, &to).is_ok() => count += 1,
            Some(_) if e.is_dir => {}
            _ => count += copy_any(&from, &to)?,
        }
    }
    Ok(count)
}
