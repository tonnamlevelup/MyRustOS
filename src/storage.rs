// storage.rs — ที่เก็บไฟล์บนดิสก์: หาว่าใช้ดิสก์ไหน เปิด/สร้าง ext4 บนนั้น และเขียนสิ่งที่เปลี่ยนลงไป
//
// แนวคิด:
// - ไฟล์นี้อยู่ระหว่าง fs.rs (ต้นไม้ของไฟล์ใน RAM) กับ ext4.rs (รูปแบบบนดิสก์)
//   ถึงเวลาบันทึก fs.rs ส่งรายการสิ่งที่เปลี่ยนมา (Changes) ที่นี่เขียนลงดิสก์แล้ว commit ทีเดียว
//   ไฟดับกลางทาง = ได้สภาพก่อนหน้าทั้งชุด ไม่มีครึ่ง ๆ (journal ของ ext4)
// - "ที่เก็บ" เป็นได้สองแบบ:
//     ดิสก์ทั้งลูกที่ว่างเปล่า หรือที่ OS เรา format ไว้เอง (ใช้ใน QEMU กับ disk.img)
//     พาร์ทิชันของเราบนดิสก์ที่มีตารางพาร์ทิชัน: MBR ประเภท 0x7F หรือ GPT ชนิด PART_GUID ด้านล่าง
//     (แผ่น USB ที่สร้างจาก build.ps1 มีพาร์ทิชันนี้ ส่วนพาร์ทิชันอื่นบนดิสก์นั้น เช่น Windows ไม่ถูกแตะ)
//   ext4 ของ Linux เครื่องอื่นเราก็ไม่แตะ (ดูชื่อดิสก์ใน superblock ต้องเป็น "MyRustOS")
// - ดิสก์แบบเดิมของรุ่นก่อน ("MYRUSTFS": ทั้งระบบไฟล์เป็นก้อนเดียว เก็บสองชุดคนละครึ่งดิสก์) เปลี่ยนเป็น ext4 ให้เอง
//   โดยเหลือชุดล่าสุดไว้ในครึ่งหลัง สร้าง ext4 ในครึ่งแรก ตรวจว่าไฟล์ตรงกันทุกไบต์แล้วค่อยเลิกใช้ของเดิม

use crate::disk::{self, Disk, DiskError, SECTOR_SIZE};
use crate::ext4::{self, Attr, Device, Error, Extent, Volume};
use crate::fs::{Changes, Work, CHUNK};
use crate::luks::{Head, Xts, HEAD_SECTORS, PAYLOAD};
use crate::spin::SpinLock;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MOST: usize = 1024 * 1024; // อ่าน/เขียนดิสก์ครั้งละไม่เกิน 1 MB: ระหว่างก้อนงานอื่นแทรกอ่านดิสก์ได้

// ช่วงของดิสก์ที่เป็นของเรา sector นับจากต้นช่วง ล้นออกไปพาร์ทิชันอื่นไม่ได้
#[derive(Clone)]
pub struct Part {
    disk: Arc<Disk>,
    start: u64,
    sectors: u64,
    keep: u64, // ระหว่างแปลงดิสก์แบบเดิม: ตั้งแต่ sector นี้ไปคือไฟล์ชุดเดิม ห้ามเขียนเด็ดขาด (0 = ไม่มี)
    lock: Arc<SpinLock<Layer>>, // ชั้นเข้ารหัส ทุกสำเนาของ Part ใช้ร่วมกัน
}

// ดิสก์เข้ารหัสแบบ LUKS: sector s ของระบบไฟล์อยู่ที่ s + PAYLOAD บนดิสก์ และเข้ารหัสไว้
// ระหว่างที่กำลังเปลี่ยนทั้งดิสก์ (งานเบื้องหลัง ไล่จากท้ายมาต้น) ส่วนที่ต่ำกว่า edge ยังเป็นแบบไม่เข้ารหัสที่เดิม
#[derive(Default)]
struct Layer {
    key: Option<Arc<Xts>>, // None = ดิสก์นี้ไม่ได้เข้ารหัส
    edge: u64,
}

impl Part {
    fn new(disk: Arc<Disk>, start: u64, sectors: u64) -> Part {
        Part { disk, start, sectors, keep: 0, lock: Arc::default() }
    }

    fn place(&self, sector: u64, bytes: usize) -> Result<u32, Error> {
        if sector + (bytes / SECTOR_SIZE) as u64 > self.sectors {
            return Err(Error::Io);
        }
        u32::try_from(self.start + sector).map_err(|_| Error::Io)
    }

    // อ่าน/เขียนที่ sector ของดิสก์จริง ไม่ผ่านชั้นเข้ารหัส
    fn raw_read(&self, sector: u64, data: &mut [u8]) -> Result<(), Error> {
        let at = self.place(sector, data.len())?;
        for (i, part) in data.chunks_mut(MOST).enumerate() {
            self.disk.read_sectors(at + (i * MOST / SECTOR_SIZE) as u32, part).map_err(failed)?;
        }
        Ok(())
    }

    fn raw_write(&self, sector: u64, data: &[u8]) -> Result<(), Error> {
        let at = self.place(sector, data.len())?;
        // ด่านสุดท้าย ไม่ว่าโค้ดข้างบนจะมีบั๊กอะไร: ของเดิมและหัวของมันต้องรอดจนกว่าจะตรวจของใหม่เสร็จ
        if self.keep != 0 && (sector + (data.len() / SECTOR_SIZE) as u64 > self.keep || sector == 0 && !data.starts_with(OLD_MAGIC)) {
            serial_println!("disk: stopped a write into the old files (sector {})", sector);
            return Err(Error::Io);
        }
        for (i, part) in data.chunks(MOST).enumerate() {
            self.disk.write_sectors(at + (i * MOST / SECTOR_SIZE) as u32, part).map_err(failed)?;
        }
        Ok(())
    }

    // แบ่งช่วง [sector, +bytes) ตรงรอยต่อ: ส่วนแรก (ก่อน edge) กี่ไบต์
    fn plain_bytes(edge: u64, sector: u64, bytes: usize) -> usize {
        (edge.saturating_sub(sector) as usize).saturating_mul(SECTOR_SIZE).min(bytes)
    }
}

fn failed(e: DiskError) -> Error {
    serial_println!("disk: {}", e.message());
    Error::Io
}

impl Device for Part {
    fn read(&self, sector: u64, data: &mut [u8]) -> Result<(), Error> {
        for (i, part) in data.chunks_mut(MOST).enumerate() {
            let at = sector + (i * MOST / SECTOR_SIZE) as u64;
            // ถือกุญแจระหว่างอ่าน: งานที่กำลังเลื่อน edge ย้ายของที่เรากำลังอ่านอยู่ไม่ได้ (ถอดรหัสทำหลังปล่อย)
            let (key, plain) = {
                let layer = self.lock.lock();
                let Some(key) = layer.key.clone() else {
                    drop(layer);
                    self.raw_read(at, part)?;
                    continue;
                };
                let plain = Part::plain_bytes(layer.edge, at, part.len());
                let (a, b) = part.split_at_mut(plain);
                if !a.is_empty() {
                    self.raw_read(at, a)?;
                }
                if !b.is_empty() {
                    self.raw_read(at + (plain / SECTOR_SIZE) as u64 + PAYLOAD, b)?;
                }
                (key, plain)
            };
            crate::crypt::run(&key, at + (plain / SECTOR_SIZE) as u64, &mut part[plain..], false);
        }
        Ok(())
    }

    fn write(&self, sector: u64, data: &[u8]) -> Result<(), Error> {
        for (i, part) in data.chunks(MOST).enumerate() {
            let at = sector + (i * MOST / SECTOR_SIZE) as u64;
            let layer = self.lock.lock();
            let Some(key) = layer.key.clone() else {
                drop(layer);
                self.raw_write(at, part)?;
                continue;
            };
            let (a, b) = part.split_at(Part::plain_bytes(layer.edge, at, part.len()));
            if !a.is_empty() {
                self.raw_write(at, a)?;
            }
            if !b.is_empty() {
                let at = at + (a.len() / SECTOR_SIZE) as u64;
                let mut secret = b.to_vec();
                crate::crypt::run(&key, at, &mut secret, true);
                self.raw_write(at + PAYLOAD, &secret)?;
            }
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), Error> {
        self.disk.flush().map_err(failed)
    }
}

// ดิสก์เข้ารหัสไหม (ระหว่างเปลี่ยน: ทำไปแล้วกี่ %)
#[derive(Clone, Copy, PartialEq)]
pub enum Encrypted {
    No,
    Yes,
    Working { on: bool, percent: u8 },
}

// ข้อมูลสรุปสำหรับคำสั่ง df
#[derive(Clone)]
pub struct Info {
    pub disk_bytes: u64,
    pub place: String,
    pub capacity: usize,
    pub used: usize,
    pub encrypted: Encrypted,
    pub generation: u64, // บันทึกไปแล้วกี่ครั้งตั้งแต่เปิดเครื่อง
}

static VOLUME: SpinLock<Option<Volume<Part>>> = SpinLock::new(None); // ถือตลอดที่กำลังเขียน
// ทางอ่านเนื้อไฟล์: แยกจาก VOLUME อ่านได้แม้กำลังบันทึกอยู่ (ดิสก์, ขนาด block)
static READER: SpinLock<Option<(Part, usize)>> = SpinLock::new(None);
// สำเนาของข้อมูลสรุป: desktop (df, Files, Settings) ถามได้ทันทีแม้กำลังเขียนดิสก์อยู่ ไม่งั้นจอค้างจนเขียนเสร็จ
static INFO: SpinLock<Option<Info>> = SpinLock::new(None);
static FREE: AtomicU64 = AtomicU64::new(u64::MAX); // ไบต์ว่าง (MAX = ไม่มีดิสก์)
static READY: AtomicBool = AtomicBool::new(false); // บันทึกลงดิสก์ได้

// ดิสก์เกือบเต็ม: คืนที่เหลือ (ไบต์) เมื่อต่ำกว่า 5% ของดิสก์ (ไม่เกิน 200 MB)
// โปรแกรมใหญ่ ๆ (เบราว์เซอร์ Discord) เขียนไฟล์ตลอดเวลา เขียนไม่ได้ = มันปิดตัวเองทันทีโดยไม่บอกเหตุผล เราจึงต้องบอกแทน
pub fn almost_full() -> Option<usize> {
    let free = FREE.load(Ordering::Relaxed);
    let whole = INFO.lock().as_ref()?.capacity as u64;
    (free < (whole / 20).min(200 << 20)).then_some(free as usize)
}
static CLOSED: AtomicBool = AtomicBool::new(true); // บนดิสก์จดว่าปิดเรียบร้อยแล้ว
static PROBLEM: SpinLock<Option<&'static str>> = SpinLock::new(None);

// ท้ายดิสก์ที่ระบบไฟล์ไม่ใช้ (4 MB): เข้ารหัสทีหลังต้องเลื่อนทุกอย่างไป 2 MB และมีที่จดว่าทำถึงไหน
const TAIL: u64 = 8192;

// ระบบไฟล์ใช้ได้กี่ sector ของดิสก์ขนาดนี้
fn usable(sectors: u64) -> u64 {
    if sectors >= 64 << 11 { (sectors - TAIL) / PAYLOAD * PAYLOAD } else { sectors }
}

pub fn block_size() -> usize {
    READER.lock().as_ref().map_or(4096, |(_, bs)| *bs)
}

pub fn ready() -> bool {
    READY.load(Ordering::Relaxed)
}

pub fn free() -> Option<u64> {
    Some(FREE.load(Ordering::Relaxed)).filter(|&n| n != u64::MAX)
}

pub fn info() -> Option<Info> {
    INFO.lock().clone()
}

// ไฟล์ของเราอยู่บนแฟลชไดรฟ์อันนี้ไหม
pub fn is_on(drive: u32) -> bool {
    READER.lock().as_ref().is_some_and(|(part, _)| part.disk.is_usb(drive))
}

// มีดิสก์แต่ใช้ไม่ได้ เพราะอะไร (ให้คำสั่ง df และ Settings บอกผู้ใช้)
pub fn problem() -> Option<&'static str> {
    *PROBLEM.lock()
}

// เลิกใช้ดิสก์นี้: ไฟล์อยู่ใน RAM อย่างเดียว ไม่เขียนอะไรลงดิสก์อีก
pub fn give_up(why: &'static str) {
    READY.store(false, Ordering::Relaxed);
    FREE.store(u64::MAX, Ordering::Relaxed);
    *INFO.lock() = None;
    *VOLUME.lock() = None;
    *PROBLEM.lock() = Some(why);
}

pub fn with_volume<R>(work: impl FnOnce(&mut Volume<Part>) -> R) -> Option<R> {
    let mut guard = VOLUME.lock();
    let v = guard.as_mut()?;
    refresh(v).ok()?;
    Some(work(v))
}

// ---------- หลังบันทึกไม่สำเร็จ ----------
// ไม่รู้แน่ว่าดิสก์อยู่สภาพไหน: อาจไม่มีอะไรเกิดเลย หรือชุดนั้นลงไปแล้วทั้งชุดแต่คำตอบหายระหว่างทาง (ไดรฟ์ USB ถูกดึง)
// กติกา: ทิ้งทุกอย่างที่จำไว้ เปิดจากดิสก์ใหม่ (STALE) แล้วครั้งถัดไปถามดิสก์ว่าของแต่ละไฟล์อยู่ไหนจริง (Doubt)
// ห้ามใช้ที่อยู่ที่ RAM จำ: ถ้าดิสก์เปลี่ยนไปแล้ว การ "คืนที่เดิม" จะเป็นการคืนซ้ำ ซึ่งอาจไปโดนที่ของไฟล์อื่น

static STALE: AtomicBool = AtomicBool::new(false); // เปิดใหม่ยังไม่สำเร็จ (ไดรฟ์ยังไม่กลับมา)
static DOUBT: SpinLock<Option<BTreeMap<u64, u32>>> = SpinLock::new(None); // เลข inode ที่จองไปในครั้งที่ล้มเหลว อาจมีจริงบนดิสก์แล้ว

fn refresh(v: &mut Volume<Part>) -> Result<(), Error> {
    if STALE.load(Ordering::Relaxed) {
        let part = v.dev.clone();
        let sectors = part.sectors;
        *v = Volume::mount(part, sectors)?;
        STALE.store(false, Ordering::Relaxed);
    }
    Ok(())
}

// แก้ชุดที่จะบันทึกให้ตรงกับที่อยู่บนดิสก์จริง (ต้องทำก่อนจองอะไรใหม่)
fn reconcile(v: &mut Volume<Part>, changes: &mut Changes, tried: &BTreeMap<u64, u32>) -> Result<(), Error> {
    let mut left = tried.clone();
    for c in changes.nodes.iter_mut() {
        let maybe = left.remove(&c.id);
        if c.ino == 0 {
            // ไฟล์ใหม่ที่จองเลขไว้ครั้งก่อน: ถ้าดิสก์รู้จักเลขนั้นแล้ว ใช้ต่อ ไม่สร้างซ้ำ
            if let Some(ino) = maybe {
                if v.attr(ino)?.mode != 0 {
                    c.ino = ino;
                }
            }
        }
        if c.ino != 0 {
            if let Work::File { extents, valid, .. } = &mut c.work {
                *extents = Arc::new(v.extents(c.ino)?);
                // ไม่เกินที่ RAM เชื่อว่าใช้ได้ (ไฟล์ที่ถูกตัดแล้วขยาย ส่วนหลังจุดตัดต้องเป็นศูนย์ ไม่ใช่ของเก่า)
                *valid = (*valid).min(v.attr(c.ino)?.size as usize);
            }
        }
    }
    // ที่ลบไปแล้วบนดิสก์จริง ไม่ต้องลบอีก (เลขนั้นอาจกำลังจะเป็นของไฟล์ใหม่)
    let mut dead = Vec::new();
    for ino in core::mem::take(&mut changes.dead).into_iter().chain(left.into_values()) {
        if v.attr(ino)?.mode != 0 && !dead.contains(&ino) {
            dead.push(ino);
        }
    }
    changes.dead = dead;
    Ok(())
}

// เปิดดิสก์เดิมใหม่จากศูนย์ (ไม่ใช้อะไรที่จำไว้) เพื่ออ่านกลับมาตรวจ
pub fn with_volume_again<R>(work: impl FnOnce(&mut Volume<Part>) -> R) -> Option<R> {
    let part = READER.lock().as_ref()?.0.clone();
    let sectors = part.sectors;
    Volume::mount(part, sectors).ok().as_mut().map(work)
}

// อ่านเนื้อไฟล์ตามที่อยู่บนดิสก์
pub fn read(extents: &[Extent], from: u64, out: &mut [u8]) -> Result<(), Error> {
    if extents.is_empty() {
        out.fill(0);
        return Ok(());
    }
    let (part, bs) = READER.lock().clone().ok_or(Error::Io)?;
    Volume::read_extents(&part, bs, extents, from, out)
}

// อ่าน/เขียน block ของไฟล์ swap ตรง ๆ (block ละ 4 KB) ไม่ผ่านระบบไฟล์ แต่ยังผ่านชั้นเข้ารหัส
pub fn raw_blocks(block: u64, data: &mut [u8], write: bool) -> bool {
    let Some((part, 4096)) = READER.lock().clone() else { return false };
    if write { part.write(block * 8, data) } else { part.read(block * 8, data) }.is_ok()
}

fn publish(v: &Volume<Part>) {
    // กันไว้ให้โครงสร้าง (โฟลเดอร์ ต้นไม้ของ extent) ไม่ให้ไฟล์กินจนหยดสุดท้าย
    let spare = (v.total_bytes() / 100).clamp(256 << 10, 16 << 20);
    let free = if v.free_inodes() < 64 { 0 } else { v.free_bytes().saturating_sub(spare) };
    FREE.store(free, Ordering::Relaxed);
    if let Some(info) = INFO.lock().as_mut() {
        info.capacity = v.total_bytes() as usize;
        info.used = (v.total_bytes() - v.free_bytes()) as usize;
        info.generation = v.commits;
        info.encrypted = state_of(&v.dev);
    }
}

fn now() -> u32 {
    crate::tls::unix_now() as u32
}

// ---------- บันทึก ----------

// เขียนสิ่งที่เปลี่ยนทั้งชุด คืน (ไบต์ของเนื้อไฟล์ที่เขียนจริง, ที่อยู่ใหม่ของไฟล์แต่ละตัวใน changes.nodes)
// ผิดพลาด = ทิ้งที่ทำค้างไว้ กลับไปสภาพล่าสุดบนดิสก์ คนเรียกส่งชุดเดิมมาใหม่ได้
#[allow(clippy::type_complexity)]
pub fn save(changes: &mut Changes) -> Result<(u64, Vec<Option<Vec<Extent>>>), Error> {
    let mut guard = VOLUME.lock();
    let v = guard.as_mut().ok_or(Error::Io)?;
    refresh(v)?;
    let mut doubt = DOUBT.lock();
    let result = (|| {
        if let Some(tried) = doubt.as_ref() {
            reconcile(v, changes, tried)?;
        }
        if CLOSED.load(Ordering::Relaxed) {
            v.set_in_use(true, now())?;
            CLOSED.store(false, Ordering::Relaxed);
        }
        apply(v, changes)
    })();
    match result {
        Ok(done) => {
            *doubt = None;
            publish(v);
            Ok(done)
        }
        Err(e) => {
            let tried = doubt.get_or_insert_with(BTreeMap::new);
            // เฉพาะไฟล์ใหม่ที่ RAM ยังไม่ถือว่ามีบนดิสก์: รายการนี้ใช้ลบของที่ไม่มีเจ้าของด้วย ห้ามมีไฟล์เดิมปน
            tried.extend(changes.nodes.iter().filter(|c| c.ino != 0 && !changes.inos.contains_key(&c.id)).map(|c| (c.id, c.ino)));
            changes.nodes.iter_mut().for_each(|c| if !changes.inos.contains_key(&c.id) { c.ino = 0 });
            STALE.store(true, Ordering::Relaxed);
            let _ = refresh(v); // ไดรฟ์หายไป: ครั้งหน้าลองใหม่ ระหว่างนี้ไม่มีใครใช้ของที่ทำค้าง
            Err(e)
        }
    }
}

#[allow(clippy::type_complexity)]
fn apply(v: &mut Volume<Part>, changes: &mut Changes) -> Result<(u64, Vec<Option<Vec<Extent>>>), Error> {
    let (bs, now) = (v.block_size(), now());
    let mut inos = changes.inos.clone();
    let parents: BTreeMap<u64, u64> = changes.names.iter().filter_map(|n| n.child.map(|(id, _)| (id, n.dir))).collect();
    let above = |inos: &BTreeMap<u64, u32>, id: u64| parents.get(&id).and_then(|dir| inos.get(dir)).copied().unwrap_or(ext4::ROOT);
    // 1) ของใหม่ทุกชิ้นได้เลข inode (แม่ถูกสร้างก่อนลูก เลขใน RAM จึงเรียงถูกอยู่แล้ว)
    let mut fresh = BTreeSet::new();
    inos.extend(changes.nodes.iter().filter(|c| c.ino != 0).map(|c| (c.id, c.ino)));
    for c in changes.nodes.iter_mut().filter(|c| c.ino == 0) {
        c.ino = v.new_inode(above(&inos, c.id), &c.attr)?;
        inos.insert(c.id, c.ino);
        fresh.insert(c.id);
    }
    // 2) เนื้อหา: ไฟล์ลง block ว่างก่อนเสมอ ของเดิมบนดิสก์ยังครบจนกว่าจะ commit
    let mut written = 0;
    let mut places = Vec::with_capacity(changes.nodes.len());
    let mut batch = Batch { start: 0, data: Vec::new() };
    for c in &changes.nodes {
        let mut place = None;
        match &c.work {
            Work::File { chunks, extents, valid, .. } => {
                let blocks = (c.attr.size as usize).div_ceil(bs) as u32;
                let per = (CHUNK / bs) as u32;
                // ชิ้นที่ติดกันรวมเป็นช่วงเดียว จะได้ที่ว่างติดกันบนดิสก์
                let mut changed: Vec<Range<u32>> = Vec::new();
                for (i, _) in chunks {
                    let r = i * per..((i + 1) * per).min(blocks);
                    match changed.last_mut() {
                        Some(last) if last.end == r.start => last.end = r.end,
                        _ if r.is_empty() => {}
                        _ => changed.push(r),
                    }
                }
                let (new, writes) = v.replace(extents, &changed, valid.div_ceil(bs) as u32)?;
                let mut next = chunks.iter().peekable();
                for (logical, start, len) in writes {
                    // ช่วงบนดิสก์กับขอบของชิ้นไม่จำเป็นต้องตรงกัน
                    let mut at = logical;
                    while at < logical + len {
                        while next.peek().is_some_and(|(i, _)| (i + 1) * per <= at) {
                            next.next();
                        }
                        let (i, data) = next.peek().ok_or(Error::Damaged("a chunk is missing"))?;
                        let n = ((i + 1) * per).min(logical + len) - at;
                        batch.put(&v.dev, bs, data, at - i * per, start + (at - logical) as u64, n)?;
                        at += n;
                    }
                    written += len as u64 * bs as u64;
                }
                v.set_extents(c.ino, &c.attr, &new)?;
                place = Some(new);
            }
            Work::Link(target) => v.write_link(c.ino, &c.attr, target)?,
            Work::Dir if fresh.contains(&c.id) || v.attr(c.ino)?.size == 0 => v.init_dir(c.ino, above(&inos, c.id), &c.attr)?,
            _ => {}
        }
        places.push(place);
        if v.is_large() {
            batch.flush(&v.dev, bs)?; // เนื้อต้องลงดิสก์ก่อน commit ที่ชี้มาหามันเสมอ
            v.commit(now)?;
        }
    }
    batch.flush(&v.dev, bs)?;
    // 3) ชื่อ: ใส่ก่อนลบ ถ้าต้องแบ่งเป็นหลาย commit จะไม่มีจังหวะที่ไฟล์ไม่มีชื่อเลย
    let ino_of = |id: u64| inos.get(&id).copied().ok_or(Error::Damaged("a file without a number"));
    for n in &changes.names {
        let Some((child, kind)) = n.child else { continue };
        let (dir, ino) = (ino_of(n.dir)?, ino_of(child)?);
        if !fresh.contains(&n.dir) {
            match v.lookup(dir, &n.name)? {
                Some(there) if there == ino => continue,
                Some(_) => v.remove_entry(dir, &n.name)?,
                None => {}
            }
        }
        v.add_entry(dir, &n.name, ino, kind)?;
        if kind == ext4::DIR && !fresh.contains(&child) {
            v.set_parent(ino, dir)?;
        }
        step(v, now)?;
    }
    for n in changes.names.iter().filter(|n| n.child.is_none() && !fresh.contains(&n.dir)) {
        let dir = ino_of(n.dir)?;
        if v.lookup(dir, &n.name)?.is_some() {
            v.remove_entry(dir, &n.name)?;
        }
        step(v, now)?;
    }
    // 4) ของที่ลบ คืนที่ให้ดิสก์
    for &ino in &changes.dead {
        if v.attr(ino)?.mode != 0 {
            v.free_inode(ino, now)?;
        }
        step(v, now)?;
    }
    // 5) เจ้าของ สิทธิ์ เวลา จำนวนชื่อ
    for c in &changes.nodes {
        match c.work {
            Work::Dir => {
                let size = v.attr(c.ino)?.size; // โฟลเดอร์: ขนาดคือจำนวน block ของรายชื่อ ซึ่งขั้น 3 เพิ่งแก้
                v.set_attr(c.ino, &Attr { size, ..c.attr })?;
            }
            Work::Attr => v.set_attr(c.ino, &c.attr)?,
            _ => {}
        }
    }
    v.commit(now)?;
    Ok((written, places))
}

// รวมไฟล์เล็กที่ได้ block ต่อกันเป็นการเขียนครั้งเดียว (ดิสก์ช้าที่จำนวนครั้ง ไม่ใช่จำนวนไบต์)
struct Batch {
    start: u64, // block แรกบนดิสก์
    data: Vec<u8>,
}

impl Batch {
    // block ที่ logical ของชิ้นนี้ไป len block ลงดิสก์ที่ start (เลยท้ายเนื้อ = ศูนย์)
    fn put(&mut self, dev: &Part, bs: usize, chunk: &[u8], logical: u32, start: u64, len: u32) -> Result<(), Error> {
        let bytes = len as usize * bs;
        if start != self.start + (self.data.len() / bs) as u64 || self.data.len() + bytes > MOST {
            self.flush(dev, bs)?;
        }
        if self.data.is_empty() {
            self.start = start;
        }
        let from = (logical as usize * bs).min(chunk.len());
        let end = self.data.len() + bytes;
        self.data.extend_from_slice(&chunk[from..(from + bytes).min(chunk.len())]);
        self.data.resize(end, 0);
        Ok(())
    }

    fn flush(&mut self, dev: &Part, bs: usize) -> Result<(), Error> {
        if !self.data.is_empty() {
            if self.start == 0 {
                return Err(Error::Damaged("a file in block 0")); // block 0 เป็นของโครงสร้างเสมอ
            }
            dev.write(self.start * (bs / SECTOR_SIZE) as u64, &self.data)?;
            self.data.clear();
        }
        Ok(())
    }
}

// ชุดใหญ่มาก (เช่นลงแอปหลายหมื่นไฟล์): commit เป็นช่วง ๆ ก่อนล้น journal
fn step(v: &mut Volume<Part>, now: u32) -> Result<(), Error> {
    if v.is_large() { v.commit(now) } else { Ok(()) }
}

// ก่อนปิดเครื่อง: จดบนดิสก์ว่าปิดเรียบร้อย (Linux เปิดต่อได้เลยไม่ต้องกู้)
pub fn close() -> bool {
    match VOLUME.lock().as_mut() {
        Some(v) if READY.load(Ordering::Relaxed) && !CLOSED.load(Ordering::Relaxed) => {
            let good = refresh(v).is_ok() && v.set_in_use(false, now()).is_ok();
            CLOSED.store(good, Ordering::Relaxed);
            good
        }
        _ => true,
    }
}

// ---------- เปิดดิสก์ตอนบูต ----------

pub enum Mounted {
    Fresh,                    // ดิสก์ใหม่ เพิ่ง format: ต้องสร้างไฟล์ตัวอย่าง
    Loaded,                   // ext4 ของเรา (with_volume อ่านต่อได้)
    Old(Reader, Conversion),  // แบบเดิมของรุ่นก่อน: อ่านไฟล์แล้วแปลง
    Locked,                   // เข้ารหัสไว้: รอรหัสผ่าน (unlock)
    Unusable(&'static str),   // ใช้ดิสก์ไม่ได้ (ไม่มี หรือเป็นของระบบอื่น) ไฟล์อยู่ใน RAM
}

// อ่านตัวเลข 4 ไบต์แบบ little endian จาก slice
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

// MBR ประเภท 0x7F = "Alternative OS Development" (สงวนไว้ให้ OS ทดลองแบบเรา)
const MBR_TYPE: u8 = 0x7F;
// GPT ชนิดพาร์ทิชันของเรา (GUID สุ่มขึ้นมาเอง เขียนแบบไบต์ตามที่อยู่บนดิสก์)
// = 5259534D-4F59-5253-8000-4D59525553544F ("MYRUSTOS" ปน)
pub const PART_GUID: [u8; 16] = [0x4D, 0x53, 0x59, 0x52, 0x59, 0x4F, 0x53, 0x52, 0x80, 0x00, 0x4D, 0x59, 0x52, 0x55, 0x53, 0x54];

// หาที่เก็บบนดิสก์ลูกหนึ่ง: คืน (sector เริ่ม, ขนาด, ชื่อพาร์ทิชัน) None = ทั้งลูก
fn find_partition(disk: &Disk) -> Option<(u32, u32, u32)> {
    let mut mbr = [0u8; SECTOR_SIZE];
    disk.read_sectors(0, &mut mbr).ok()?;
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return None;
    }
    // ตาราง MBR: 4 รายการ x 16 ไบต์ ที่ไบต์ 446 (ไบต์ 4 = ประเภท, 8 = sector เริ่ม, 12 = จำนวน)
    let mut gpt = false;
    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + (i + 1) * 16];
        if e[4] == 0xEE {
            gpt = true; // MBR ป้องกันของ GPT: ตารางจริงอยู่ที่ sector 1
        }
        if e[4] == MBR_TYPE {
            return Some((u32_at(e, 8), u32_at(e, 12), i as u32 + 1));
        }
    }
    if !gpt {
        return None;
    }
    // หัว GPT (sector 1): "EFI PART", ไบต์ 72 = sector เริ่มของตาราง, 80 = จำนวนรายการ, 84 = ขนาดแต่ละรายการ
    let mut header = [0u8; SECTOR_SIZE];
    disk.read_sectors(1, &mut header).ok()?;
    if &header[0..8] != b"EFI PART" {
        return None;
    }
    let table = u32_at(&header, 72);
    let count = u32_at(&header, 80).min(128) as usize;
    let size = u32_at(&header, 84) as usize;
    if size < 128 || size > SECTOR_SIZE || SECTOR_SIZE % size != 0 {
        return None;
    }
    let per_sector = SECTOR_SIZE / size;
    let mut sector = [0u8; SECTOR_SIZE];
    for i in 0..count {
        if i % per_sector == 0 {
            disk.read_sectors(table + (i / per_sector) as u32, &mut sector).ok()?;
        }
        let e = &sector[(i % per_sector) * size..(i % per_sector + 1) * size];
        if e[0..16] == PART_GUID {
            // ไบต์ 32 = sector แรก, 40 = sector สุดท้าย (64 บิต เราใช้แค่ 32 บิตล่าง)
            let first = u32_at(e, 32);
            let last = u32_at(e, 40);
            return Some((first, last.saturating_sub(first) + 1, i as u32 + 1));
        }
    }
    None
}

// ไล่ดิสก์ทุกลูก ใช้ลูกแรกที่เป็นของเรา (ext4 ของเรา, แบบเดิม หรือมีพาร์ทิชันของเรา) ไม่มีเลยค่อยใช้ลูกที่ว่างเปล่า
// ต้องสองรอบ: บูตจาก USB ของเราบนเครื่องที่มี SSD ว่างอยู่ข้างใน ต้องใช้ USB ไม่ใช่ไป format SSD นั้น
pub fn mount() -> Mounted {
    let disks = disk::detect_all();
    if disks.is_empty() {
        return Mounted::Unusable("no disk found");
    }
    for (disk, may_format) in disks.iter().map(|d| (d, false)).chain(disks.iter().map(|d| (d, true))) {
        let disk = disk.clone();
        let name = disk.name();
        let (start, sectors, place, own) = match find_partition(&disk) {
            Some((start, sectors, n)) => (start, sectors, alloc::format!("{}, partition {}", name, n), true),
            None => (0, disk.sectors(), name, false),
        };
        if start as u64 + sectors as u64 > disk.sectors() as u64 {
            continue; // ตารางพาร์ทิชันเพี้ยน
        }
        let part = Part::new(disk, start as u64, sectors as u64);
        if let Some(result) = open_part(part, own, may_format, &place) {
            if !matches!(result, Mounted::Unusable(_)) {
                serial_println!("disk: using {}", place);
            }
            return result;
        }
    }
    let why = "the disk belongs to another system (e.g. Windows), so it is left untouched"; // ไม่มีลูกไหนเป็นของเรา
    *PROBLEM.lock() = Some(why);
    Mounted::Unusable(why)
}

// ใช้ที่เก็บนี้ได้ไหม (None = ของระบบอื่น) own = เป็นพาร์ทิชันชนิดของเรา
fn open_part(part: Part, own: bool, may_format: bool, place: &str) -> Option<Mounted> {
    let mut first = [0u8; 34 * SECTOR_SIZE];
    part.read(0, &mut first).ok()?; // อ่านไม่ได้ = ไม่แน่ใจ = ไม่แตะ
    let bad = |why: &'static str| {
        *PROBLEM.lock() = Some(why);
        Some(Mounted::Unusable(why))
    };
    // 0) เข้ารหัสไว้ หรือกำลังเปลี่ยนค้างอยู่ตอนไฟดับ
    if let Some(moving) = Moving::find(&part) {
        let mut head = alloc::vec![0u8; HEAD_SECTORS * SECTOR_SIZE];
        part.raw_read(part.sectors - NOTE + 1, &mut head).ok()?;
        *LOCKED.lock() = Some(Locked { part, head: Head(head), moving: Some(moving), place: String::from(place) });
        return Some(Mounted::Locked);
    }
    if Head::is_ours(&first) {
        let mut head = alloc::vec![0u8; HEAD_SECTORS * SECTOR_SIZE];
        part.raw_read(0, &mut head).ok()?;
        *LOCKED.lock() = Some(Locked { part, head: Head(head), moving: None, place: String::from(place) });
        return Some(Mounted::Locked);
    }
    // 1) แบบเดิม
    if first.starts_with(OLD_MAGIC) {
        let Some((reader, conversion)) = Conversion::find(&part, &first, place) else { return bad("all saved data on the disk is damaged") };
        if reader.left + 64 * MOST > crate::heap::free_bytes() {
            return bad("the files on the disk do not fit in the memory of this computer");
        }
        return Some(Mounted::Old(reader, conversion));
    }
    // 2) ext4: ดูชื่อดิสก์ก่อนเปิด เพราะการเปิด (เล่น journal ซ้ำ) เขียนลงดิสก์ได้
    let head = &first[1024..2048];
    if head[0x38..0x3A] == [0x53, 0xEF] && (own || &head[0x78..0x81] == b"MyRustOS\0") {
        return match open_ext4(part, place) {
            Ok(()) => Some(Mounted::Loaded),
            Err(why) => bad(why),
        };
    }
    // 3) ว่างเปล่าจริง: 34 sector แรกเป็นศูนย์ทั้งหมด (MBR, ตาราง GPT, boot sector ของระบบไฟล์ทุกแบบอยู่ในช่วงนี้)
    // บนเครื่องจริงดิสก์อาจเป็นของ Windows/Linux ถ้าเขียนทับ = ข้อมูลหายทั้งลูก
    // แล้วสุ่มดูอีก 64 จุดทั่วดิสก์กับท้ายดิสก์ (ที่เก็บตาราง GPT สำรอง): ดิสก์ที่ต้นหายแต่ข้อมูลยังอยู่ ไม่ใช่ดิสก์ว่าง
    // พาร์ทิชันชนิดของเรา (own) เป็นของเราแน่อยู่แล้ว แผ่น USB เก่าอาจมีเศษของเดิมค้าง จึงดูแค่ต้น
    if first.iter().any(|&b| b != 0) || !own && !(may_format && looks_empty(&part)?) {
        return None;
    }
    let sectors = usable(part.sectors);
    match Volume::format(part, sectors, now(), new_uuid(), None) {
        Ok(v) => {
            start_using(v, place);
            Some(Mounted::Fresh)
        }
        Err(e) => {
            serial_println!("disk: {:?}", e);
            bad("could not make a file system on the disk")
        }
    }
}

// None = อ่านไม่ได้ (ไม่แน่ใจ = ไม่แตะ)
fn looks_empty(part: &Part) -> Option<bool> {
    let mut piece = [0u8; 8 * SECTOR_SIZE];
    let end = part.sectors.checked_sub(8)?;
    for i in 0..=68 {
        let at = if i <= 64 { end / 64 * i } else { end - (i - 64) * 8 };
        part.read(at.min(end), &mut piece).ok()?;
        if piece.iter().any(|&b| b != 0) {
            return Some(false);
        }
    }
    part.read(end, &mut piece).ok()?;
    Some(piece.iter().all(|&b| b == 0))
}

fn open_ext4(part: Part, place: &str) -> Result<(), &'static str> {
    let sectors = part.sectors;
    match Volume::mount(part, sectors) {
        Ok(v) if v.is_read_only() => Err("this ext4 disk uses features we can't write"),
        Ok(v) => {
            start_using(v, place);
            Ok(())
        }
        Err(e) => {
            serial_println!("disk: {:?}", e);
            Err("the disk is damaged, run e2fsck on it in Linux")
        }
    }
}

fn new_uuid() -> [u8; 16] {
    let mut id = [0u8; 16];
    crate::random::fill(&mut id);
    id[6] = id[6] & 0x0F | 0x40; // UUID รุ่น 4 = สุ่ม
    id[8] = id[8] & 0x3F | 0x80;
    id
}

fn start_using(v: Volume<Part>, place: &str) {
    *READER.lock() = Some((v.dev.clone(), v.block_size()));
    find_reach(&v.dev);
    *INFO.lock() = Some(Info { disk_bytes: v.dev.sectors * SECTOR_SIZE as u64, place: String::from(place), capacity: 0, used: 0, generation: 0, encrypted: Encrypted::No });
    publish(&v);
    *VOLUME.lock() = Some(v);
    CLOSED.store(true, Ordering::Relaxed); // บันทึกครั้งแรกจะจดเองว่ากำลังใช้
    READY.store(true, Ordering::Relaxed);
}

// ---------- ขยาย ----------

// เพิ่มได้อีกกี่ไบต์ (0 = ไม่มี): ไฟล์ disk.img ถูกทำให้ใหญ่ขึ้น หรือเขียนแผ่น USB ลงแท่งที่ใหญ่กว่า
pub fn spare() -> u64 {
    if !ready() || info().is_some_and(|i| matches!(i.encrypted, Encrypted::Working { .. })) {
        return 0;
    }
    let sectors = REACH.load(Ordering::Relaxed);
    let have = info().map_or(0, |i| i.capacity as u64);
    Some((usable(sectors) * SECTOR_SIZE as u64).saturating_sub(have)).filter(|&n| n >= 8 << 20).unwrap_or(0)
}

// ที่เก็บของเรายาวได้ถึงกี่ sector (ดูตอนเปิดดิสก์ครั้งเดียว หน้า Settings ถามบ่อย)
static REACH: AtomicU64 = AtomicU64::new(0);

fn find_reach(part: &Part) {
    let sectors = if part.start == 0 { part.disk.sectors() as u64 } else { last_partition(part).map_or(part.sectors, |t| t.sectors) };
    REACH.store(sectors, Ordering::Relaxed);
}

// ขยายระบบไฟล์ให้เต็มดิสก์ (หรือพาร์ทิชัน) ทำได้ทั้งที่กำลังใช้อยู่ คืนขนาดใหม่
pub fn grow() -> Result<u64, &'static str> {
    if spare() == 0 {
        return Err("the disk has no unused space at its end");
    }
    let mut guard = VOLUME.lock();
    let v = guard.as_mut().ok_or("no disk")?;
    if v.dev.start != 0 {
        if let Some(table) = last_partition(&v.dev).filter(|t| t.sectors > v.dev.sectors) {
            table.write(&v.dev.disk).map_err(|_| "could not write the partition table")?;
            v.dev.sectors = table.sectors;
        }
    } else {
        v.dev.sectors = v.dev.disk.sectors() as u64;
    }
    let sectors = v.dev.sectors;
    if let Some((part, _)) = READER.lock().as_mut() {
        part.sectors = sectors;
    }
    if let Some(info) = INFO.lock().as_mut() {
        info.disk_bytes = sectors * SECTOR_SIZE as u64;
    }
    let result = v.set_in_use(true, now()).and_then(|_| v.grow(usable(sectors), now()));
    CLOSED.store(false, Ordering::Relaxed);
    if let Err(e) = result {
        serial_println!("disk: grow: {:?}", e);
        if let Ok(again) = Volume::mount(v.dev.clone(), sectors) {
            *v = again;
        }
        return Err("could not make it bigger, nothing was changed");
    }
    publish(v);
    serial_println!("disk: grown to {} MB", v.total_bytes() >> 20);
    Ok(v.total_bytes())
}

// ตารางพาร์ทิชัน GPT ที่แก้ให้พาร์ทิชันของเรายาวจนสุดดิสก์แล้ว
struct Table {
    sectors: u64, // ขนาดใหม่ของพาร์ทิชัน
    mbr: Vec<u8>,
    first: Vec<u8>,  // หัว (sector 1)
    second: Vec<u8>, // หัวสำรอง (sector สุดท้าย)
    entries: Vec<u8>,
    end: u64, // sector สุดท้ายของดิสก์
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ b as u32, |c, _| c >> 1 ^ if c & 1 != 0 { 0xEDB8_8320 } else { 0 }))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u32_at(b, at) as u64 | (u32_at(b, at + 4) as u64) << 32
}

// ขยายพาร์ทิชันได้เฉพาะแผ่นที่ build.ps1 สร้างเท่านั้น: มีแค่พาร์ทิชันบูต (EFI) กับของเรา และของเราอยู่ท้ายสุด
// ดิสก์ที่มีพาร์ทิชันอื่นแม้แต่อันเดียว (Windows ฯลฯ) = ไม่แตะตารางเลย
fn last_partition(part: &Part) -> Option<Table> {
    const EFI: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
    let disk = &part.disk;
    let end = disk.sectors() as u64 - 1;
    let (mut mbr, mut first, mut entries) = (alloc::vec![0u8; 512], alloc::vec![0u8; 512], alloc::vec![0u8; 128 * 128]);
    disk.read_sectors(0, &mut mbr).ok()?;
    disk.read_sectors(1, &mut first).ok()?;
    disk.read_sectors(2, &mut entries).ok()?;
    let sum = |h: &[u8]| { let mut h = h[..92].to_vec(); h[16..20].fill(0); crc32(&h) };
    let good = &first[..8] == b"EFI PART" && u32_at(&first, 12) == 92 && u32_at(&first, 16) == sum(&first) && u64_at(&first, 72) == 2 && u32_at(&first, 80) == 128 && u32_at(&first, 84) == 128 && u32_at(&first, 88) == crc32(&entries);
    if !good || mbr[446 + 4] != 0xEE {
        return None;
    }
    let mut ours = None;
    for (i, e) in entries.chunks(128).enumerate().filter(|(_, e)| e[..16] != [0; 16]) {
        match (e[..16] == PART_GUID, e[..16] == EFI) {
            (true, _) if u64_at(e, 32) == part.start && ours.is_none() => ours = Some(i),
            (_, true) if u64_at(e, 40) < part.start => {}
            _ => return None,
        }
    }
    let at = ours? * 128;
    let last = end.checked_sub(33 + 2048)?; // ตารางสำรองอยู่ 33 sector สุดท้าย เว้นไว้อีก 1 MB
    if last <= u64_at(&entries, at + 40) {
        return None;
    }
    entries[at + 40..at + 48].copy_from_slice(&last.to_le_bytes());
    let set = |b: &mut [u8], at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    let mut second = first.clone();
    for (h, own, other, table) in [(&mut first, 1, end, 2), (&mut second, end, 1, end - 32)] {
        set(h, 24, own);
        set(h, 32, other);
        set(h, 48, end - 33);
        set(h, 72, table);
        h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let c = sum(h);
        h[16..20].copy_from_slice(&c.to_le_bytes());
    }
    mbr[446 + 12..446 + 16].copy_from_slice(&(end.min(u32::MAX as u64) as u32).to_le_bytes());
    Some(Table { sectors: last - part.start + 1, mbr, first, second, entries, end })
}

impl Table {
    // ชุดสำรองท้ายดิสก์ก่อน: ไฟดับระหว่างเขียนชุดหลัก ยังมีชุดที่ครบอยู่หนึ่งชุดเสมอ
    fn write(&self, disk: &Disk) -> Result<(), DiskError> {
        disk.write_sectors(self.end as u32 - 32, &self.entries)?;
        disk.write_sectors(self.end as u32, &self.second)?;
        disk.flush()?;
        disk.write_sectors(2, &self.entries)?;
        disk.write_sectors(1, &self.first)?;
        disk.write_sectors(0, &self.mbr)?;
        disk.flush()
    }
}

// ---------- เข้ารหัสทั้งดิสก์ ----------
//
// เปลี่ยนดิสก์ที่ใช้อยู่ให้เป็น LUKS (หรือกลับ) โดยไม่ต้องหยุดใช้ ทีละ 1 MB จากท้ายมาต้น:
//   อ่านก้อน [p-1MB, p) → เข้ารหัส → เขียนที่เดิม + 2 MB ซึ่งเป็นที่ของก้อนที่ย้ายไปแล้ว → จดว่าถึง p-1MB
// ก้อนต้นทางยังอยู่ครบจนกว่าจะจดเสร็จ ไฟดับตอนไหนก็ทำก้อนนั้นซ้ำได้ ที่จดอยู่ 1 MB สุดท้ายของดิสก์พร้อมสำเนาหัว LUKS

const STEP: u64 = 2048; // ย้ายทีละ 1 MB (ต้องหาร PAYLOAD ลงตัว)
const NOTE: u64 = 2048; // ที่จดเริ่มห่างจากท้ายดิสก์กี่ sector
const NOTE_MAGIC: &[u8; 8] = b"MYCRYPT1";

#[derive(Clone, Copy)]
struct Moving {
    on: bool,  // true = กำลังเข้ารหัส, false = กำลังถอด
    edge: u64, // ต่ำกว่านี้ยังไม่เข้ารหัส
    total: u64,
}

struct Locked {
    part: Part,
    head: Head,
    moving: Option<Moving>,
    place: String,
}

static LOCKED: SpinLock<Option<Locked>> = SpinLock::new(None);
static MOVING: SpinLock<Option<Moving>> = SpinLock::new(None);

impl Moving {
    fn find(part: &Part) -> Option<Moving> {
        let mut note = [0u8; SECTOR_SIZE];
        part.raw_read(part.sectors.checked_sub(NOTE)?, &mut note).ok()?;
        let good = note.starts_with(NOTE_MAGIC) && u32_at(&note, 32) == crc32(&note[..32]);
        good.then(|| Moving { on: note[8] == 1, edge: u64_at(&note, 16), total: u64_at(&note, 24) })
    }

    fn save(&self, part: &Part) -> Result<(), Error> {
        let mut note = [0u8; SECTOR_SIZE];
        note[..8].copy_from_slice(NOTE_MAGIC);
        note[8] = self.on as u8;
        note[16..24].copy_from_slice(&self.edge.to_le_bytes());
        note[24..32].copy_from_slice(&self.total.to_le_bytes());
        let sum = crc32(&note[..32]);
        note[32..36].copy_from_slice(&sum.to_le_bytes());
        part.raw_write(part.sectors - NOTE, &note)?;
        part.flush()
    }
}

fn state_of(part: &Part) -> Encrypted {
    match *MOVING.lock() {
        Some(m) => {
            let done = if m.on { m.total - m.edge } else { m.edge };
            Encrypted::Working { on: m.on, percent: (done * 100 / m.total.max(1)) as u8 }
        }
        None if part.lock.lock().key.is_some() => Encrypted::Yes,
        None => Encrypted::No,
    }
}

pub fn is_locked() -> bool {
    LOCKED.lock().is_some()
}

// รหัสสำรองพิมพ์ตัวเล็ก/ไม่ใส่ขีดก็ได้
fn open_head(head: &Head, password: &str) -> Option<(usize, [u8; 64])> {
    let plain: String = password.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
    head.open(password.as_bytes()).or_else(|| if plain.len() == 32 { head.open(grouped(&plain).as_bytes()) } else { None })
}

fn grouped(text: &str) -> String {
    let parts: Vec<&str> = (0..text.len()).step_by(4).map(|i| &text[i..i + 4]).collect();
    parts.join("-")
}

// เปิดดิสก์ที่เข้ารหัสไว้ (ช้าโดยตั้งใจ ~1 วินาที เรียกจากงานเบื้องหลัง) แล้ว with_volume ใช้ได้
pub fn unlock(password: &str) -> Result<[u8; 64], &'static str> {
    let key = {
        let guard = LOCKED.lock();
        let locked = guard.as_ref().ok_or("the disk is not locked")?;
        open_head(&locked.head, password).ok_or("Wrong password, try again")?.1
    };
    unlock_with(key).map(|_| key)
}

// ใช้กุญแจตรง ๆ (รับช่วงจากเคอร์เนลก่อนหน้าที่ผู้ใช้ปลดล็อกไปแล้ว)
pub fn unlock_with(key: [u8; 64]) -> Result<(), &'static str> {
    let mut guard = LOCKED.lock();
    let locked = guard.as_ref().ok_or("the disk is not locked")?;
    *locked.part.lock.lock() = Layer { key: Some(Arc::new(Xts::new(&key))), edge: locked.moving.map_or(0, |m| m.edge) };
    *MOVING.lock() = locked.moving;
    if let Err(why) = open_ext4(locked.part.clone(), &locked.place) {
        *PROBLEM.lock() = Some(why);
        *locked.part.lock.lock() = Layer::default();
        return Err(why);
    }
    serial_println!("disk: unlocked, using {}", locked.place);
    *guard = None;
    drop(guard);
    resume();
    Ok(())
}

// จำนวนรอบของ PBKDF2 ให้ลองรหัสหนึ่งครั้งใช้ราวครึ่งวินาทีบนเครื่องนี้
fn rounds() -> u32 {
    let mut out = [0u8; 32];
    let start = crate::pic::ticks();
    crate::luks::pbkdf2(b"speed", b"test", 100_000, &mut out);
    let ticks = (crate::pic::ticks() - start).max(1);
    (100_000 * crate::pic::TIMER_HZ / ticks / 4).clamp(100_000, 1_000_000) as u32
}

// เริ่มเข้ารหัสทั้งดิสก์ด้วยรหัสนี้ คืน "รหัสสำรอง" (ให้ผู้ใช้จดเก็บไว้ ลืมรหัสผ่านยังเปิดได้)
pub fn encrypt(password: &str) -> Result<String, &'static str> {
    if password.len() < 8 {
        return Err("use at least 8 characters for the disk password");
    }
    let io = |_| "could not write to the disk";
    let mut guard = VOLUME.lock();
    let v = guard.as_mut().filter(|_| ready()).ok_or("no disk to encrypt")?;
    if state_of(&v.dev) != Encrypted::No {
        return Err("the disk is encrypted already");
    }
    let total = v.dev.sectors.saturating_sub(TAIL) / PAYLOAD * PAYLOAD;
    if v.total_bytes() > total * SECTOR_SIZE as u64 {
        return Err("no spare room at the end of the disk: make the disk a little bigger first (grow-disk.ps1)");
    }
    let mut key = [0u8; 64];
    crate::random::fill(&mut key);
    let mut random = |b: &mut [u8]| crate::random::fill(b);
    // 32 ตัวจาก 32 แบบ = 160 บิต เดาไม่ได้ ไม่ใช้ตัวที่อ่านสับสน (0 O 1 I)
    let mut dice = [0u8; 32];
    random(&mut dice);
    let spare = grouped(&dice.iter().map(|b| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789"[*b as usize % 32] as char).collect::<String>());
    let rounds = rounds();
    let mut head = Head::new(&key, rounds, &mut random);
    head.set_slot(0, password.as_bytes(), &key, rounds, &mut random);
    head.set_slot(1, spare.as_bytes(), &key, rounds, &mut random);
    v.dev.raw_write(v.dev.sectors - NOTE + 1, &head.0).map_err(io)?;
    v.dev.flush().map_err(io)?;
    let moving = Moving { on: true, edge: total, total };
    moving.save(&v.dev).map_err(io)?;
    *v.dev.lock.lock() = Layer { key: Some(Arc::new(Xts::new(&key))), edge: total };
    *MOVING.lock() = Some(moving);
    publish(v);
    drop(guard);
    resume();
    Ok(spare)
}

// เลิกเข้ารหัส (ต้องรู้รหัส)
pub fn decrypt(password: &str) -> Result<(), &'static str> {
    let io = |_| "could not write to the disk";
    let guard = VOLUME.lock();
    let v = guard.as_ref().ok_or("no disk")?;
    if state_of(&v.dev) != Encrypted::Yes {
        return Err("the disk is not encrypted");
    }
    let mut head = alloc::vec![0u8; HEAD_SECTORS * SECTOR_SIZE];
    v.dev.raw_read(0, &mut head).map_err(io)?;
    let head = Head(head);
    open_head(&head, password).ok_or("Wrong disk password")?;
    v.dev.raw_write(v.dev.sectors - NOTE + 1, &head.0).map_err(io)?;
    v.dev.flush().map_err(io)?;
    let moving = Moving { on: false, edge: 0, total: v.dev.sectors.saturating_sub(TAIL) / PAYLOAD * PAYLOAD };
    moving.save(&v.dev).map_err(io)?;
    *MOVING.lock() = Some(moving);
    publish(v);
    drop(guard);
    resume();
    Ok(())
}

// เปลี่ยนรหัสผ่านของดิสก์: ช่องใหม่ต้องลงดิสก์ครบก่อนช่องเก่าจะถูกปิด
pub fn change_password(old: &str, new: &str) -> Result<(), &'static str> {
    if new.len() < 8 {
        return Err("use at least 8 characters for the disk password");
    }
    let io = |_| "could not write to the disk";
    let guard = VOLUME.lock();
    let v = guard.as_ref().ok_or("no disk")?;
    if state_of(&v.dev) != Encrypted::Yes {
        return Err("the disk is not encrypted, or still working on it");
    }
    let mut head = alloc::vec![0u8; HEAD_SECTORS * SECTOR_SIZE];
    v.dev.raw_read(0, &mut head).map_err(io)?;
    let mut head = Head(head);
    let (slot, key) = open_head(&head, old).ok_or("Wrong disk password")?;
    let free = head.free_slot().ok_or("no free key slot")?;
    let mut random = |b: &mut [u8]| crate::random::fill(b);
    head.set_slot(free, new.as_bytes(), &key, rounds(), &mut random);
    v.dev.raw_write(1, &head.0[SECTOR_SIZE..]).map_err(io)?;
    v.dev.flush().map_err(io)?;
    // ช่อง 1 = รหัสสำรอง: ใช้มันตั้งรหัสใหม่ได้ (ลืมรหัสเดิม) แต่ตัวมันเองยังอยู่ แล้วปิดช่องรหัสเดิมแทน
    for i in (0..4).filter(|&i| i != free && i != 1) {
        head.clear_slot(i, &mut random);
    }
    let _ = slot;
    v.dev.raw_write(0, &head.0[..SECTOR_SIZE]).map_err(io)?; // sector เดียว: เปิดช่องใหม่และปิดช่องเก่าพร้อมกัน
    v.dev.flush().map_err(io)?;
    v.dev.raw_write(1, &head.0[SECTOR_SIZE..]).map_err(io)?;
    v.dev.flush().map_err(io)
}

// งานเบื้องหลังที่เลื่อน edge จนสุด
fn resume() {
    if MOVING.lock().is_none() {
        return;
    }
    let _root = crate::tasks::AsUser::root();
    if let Some(task) = crate::tasks::spawn("encrypt", false, || {
        crate::tasks::set_nice(0, 10);
        if let Err(e) = keep_moving() {
            serial_println!("disk: encryption stopped: {:?} (it goes on after a restart)", e);
        }
        String::new()
    }) {
        crate::tasks::release(task);
    }
}

fn keep_moving() -> Result<(), Error> {
    let part = READER.lock().as_ref().ok_or(Error::Io)?.0.clone();
    let start = crate::pic::ticks();
    let mut data = alloc::vec![0u8; STEP as usize * SECTOR_SIZE];
    loop {
        let Some(mut moving) = *MOVING.lock() else { return Ok(()) };
        if moving.edge == if moving.on { 0 } else { moving.total } {
            break;
        }
        {
            // ถือกุญแจของชั้นนี้ตลอดหนึ่งก้อน: คนที่จะอ่าน/เขียนดิสก์รอไม่กี่มิลลิวินาที
            let mut layer = part.lock.lock();
            let key = layer.key.clone().ok_or(Error::Io)?;
            if moving.on {
                let from = moving.edge - STEP;
                part.raw_read(from, &mut data)?;
                crate::crypt::run(&key, from, &mut data, true);
                part.raw_write(from + PAYLOAD, &data)?;
                moving.edge = from;
            } else {
                part.raw_read(moving.edge + PAYLOAD, &mut data)?;
                crate::crypt::run(&key, moving.edge, &mut data, false);
                part.raw_write(moving.edge, &data)?;
                moving.edge += STEP;
            }
            part.flush()?;
            moving.save(&part)?;
            layer.edge = moving.edge;
        }
        *MOVING.lock() = Some(moving);
        if let Some(info) = INFO.lock().as_mut() {
            info.encrypted = state_of(&part);
        }
        crate::tasks::sleep(1); // ให้คนอื่นได้ใช้ดิสก์บ้าง
    }
    let on = MOVING.lock().is_some_and(|m| m.on);
    if on {
        // หัว LUKS ลงที่ต้นดิสก์ (ที่เดิมของก้อนสุดท้าย) ที่เหลือของ 2 MB นั้นล้างทิ้ง
        let mut head = alloc::vec![0u8; PAYLOAD as usize * SECTOR_SIZE];
        part.raw_read(part.sectors - NOTE + 1, &mut head[..HEAD_SECTORS * SECTOR_SIZE])?;
        part.raw_write(1, &head[SECTOR_SIZE..])?;
        part.raw_write(0, &head[..SECTOR_SIZE])?;
        part.flush()?;
    }
    // ลบที่จด และทุกอย่างที่ยังไม่เข้ารหัสในท้ายดิสก์ (อาจมีเศษไฟล์เก่า)
    part.raw_write(part.sectors - NOTE, &[0u8; SECTOR_SIZE])?;
    part.flush()?;
    let tail = MOVING.lock().map_or(0, |m| m.total) + PAYLOAD;
    let zero = alloc::vec![0u8; ((part.sectors - tail) as usize * SECTOR_SIZE).min(MOST)];
    for at in (tail..part.sectors).step_by(MOST / SECTOR_SIZE) {
        let n = ((part.sectors - at) as usize * SECTOR_SIZE).min(zero.len());
        part.raw_write(at, &zero[..n])?;
    }
    part.flush()?;
    if !on {
        *part.lock.lock() = Layer::default();
    }
    *MOVING.lock() = None;
    if let Some(info) = INFO.lock().as_mut() {
        info.encrypted = state_of(&part);
    }
    serial_println!("disk: {} in {} s", if on { "encrypted" } else { "no longer encrypted" }, (crate::pic::ticks() - start) / crate::pic::TIMER_HZ);
    Ok(())
}

// ---------- ดิสก์แบบเดิม ----------
// sector 0 = "MYRUSTFS", รุ่น, ครึ่งที่ใช้อยู่, นับครั้ง, แล้ว (ความยาว, checksum) ของครึ่ง A และ B
// sector 1 = ครึ่ง A, sector 1 + ครึ่งหนึ่ง = ครึ่ง B

const OLD_MAGIC: &[u8; 8] = b"MYRUSTFS";

// FNV-1a: สูตร checksum แบบง่าย ไล่ทุกไบต์ XOR แล้วคูณด้วยเลขเฉพาะ
fn checksum(mut hash: u32, data: &[u8]) -> u32 {
    for &b in data {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193); // wrapping_mul = คูณแล้วล้นได้ (ไม่ panic)
    }
    hash
}

pub struct Conversion {
    part: Part,
    place: String,
    half: u64,   // จำนวน sector ของแต่ละครึ่ง
    active: u64, // ชุดล่าสุดที่อ่านได้อยู่ครึ่งไหน
    length: usize,
    head: [u8; SECTOR_SIZE],
}

impl Conversion {
    fn find(part: &Part, first: &[u8], place: &str) -> Option<(Reader, Conversion)> {
        if u32_at(first, 8) != 2 {
            return None;
        }
        let half = part.sectors.saturating_sub(1) / 2;
        let newest = u32_at(first, 12).min(1) as usize;
        for side in [newest, 1 - newest] {
            let (length, sum) = (u32_at(first, 20 + side * 8) as usize, u32_at(first, 24 + side * 8));
            if length == 0 || length as u64 > half * SECTOR_SIZE as u64 {
                continue;
            }
            // รอบแรกอ่านผ่าน ๆ เพื่อตรวจ รอบสอง (คนเรียก) ค่อยอ่านเอาไฟล์จริง
            let reader = || Reader { part: part.clone(), next: 1 + side as u64 * half, left: length, buffer: Vec::new(), at: 0 };
            let mut check = reader();
            let mut hash = 0x811C_9DC5;
            while check.left > 0 && check.fill().is_some() {
                hash = checksum(hash, &check.buffer);
            }
            if check.left == 0 && hash == sum {
                if side != newest {
                    serial_println!("disk: latest save was damaged, using the save before it");
                }
                let head = first[..SECTOR_SIZE].try_into().ok()?;
                return Some((reader(), Conversion { part: part.clone(), place: String::from(place), half, active: side as u64, length, head }));
            }
        }
        None
    }

    // สร้าง ext4 ในครึ่งแรก (ไฟล์ทั้งหมดต้องใช้ need ไบต์) ชุดล่าสุดต้องอยู่ครึ่งหลังก่อน
    pub fn begin(&self, need: u64) -> Result<(), &'static str> {
        let io = |_| "the disk could not be written";
        let edge = 1 + self.half;
        // ประมาณโครงสร้างของ ext4: ตาราง inode + journal ราว 1 ใน 8 ของดิสก์เล็ก ดิสก์ใหญ่น้อยกว่านั้น
        let total = self.part.sectors * SECTOR_SIZE as u64;
        let overhead = (total / 64).clamp(1 << 20, 64 << 20) + total / 16 + (2 << 20);
        if need + overhead > self.half * SECTOR_SIZE as u64 {
            return Err("the disk is too full to change it to ext4, make it bigger with grow-disk.ps1");
        }
        if self.active == 0 {
            let mut copy = Reader { part: self.part.clone(), next: 1, left: self.length, buffer: Vec::new(), at: 0 };
            let mut to = edge;
            while copy.left > 0 {
                copy.fill().ok_or("the disk could not be read")?;
                copy.buffer.resize(copy.buffer.len().next_multiple_of(SECTOR_SIZE), 0);
                self.part.write(to, &copy.buffer).map_err(io)?;
                to += (copy.buffer.len() / SECTOR_SIZE) as u64;
            }
            self.part.flush().map_err(io)?;
            let mut head = self.head;
            head[12..16].copy_from_slice(&1u32.to_le_bytes());
            head.copy_within(20..28, 28); // (ความยาว, checksum) ของ A → B
            self.part.write(0, &head).map_err(io)?;
            self.part.flush().map_err(io)?;
        }
        let v = Volume::format(Part { keep: edge, ..self.part.clone() }, usable(self.part.sectors), now(), new_uuid(), Some(edge)).map_err(|e| {
            serial_println!("disk: {:?}", e);
            "could not make ext4 on the disk"
        })?;
        start_using(v, &self.place);
        Ok(())
    }

    // ตรวจแล้วว่าไฟล์ครบ: ลบหัวแบบเดิม (จากวินาทีนี้ดิสก์เป็น ext4) แล้วเปิดให้ใช้ทั้งดิสก์
    pub fn finish(&self) -> bool {
        let done = self.part.write(0, &[0u8; SECTOR_SIZE]).and_then(|_| self.part.flush());
        let good = done.is_ok() && with_volume(|v| { v.dev.keep = 0; let good = v.open_up(now()).is_ok(); publish(v); good }).unwrap_or(false);
        // บันทึกหนึ่งครั้งแล้วดูว่าหัวเก่าไม่กลับมา (superblock อยู่ block เดียวกับมัน)
        let clean = with_volume(|v| v.set_in_use(true, now()).is_ok()).unwrap_or(false);
        let mut first = [0u8; SECTOR_SIZE];
        good && clean && self.part.read(0, &mut first).is_ok() && first == [0u8; SECTOR_SIZE]
    }
}

// อ่านข้อมูลแบบเดิมทีละท่อน ไม่ต้องมีทั้งก้อนใน RAM
pub struct Reader {
    part: Part,
    next: u64,   // sector ถัดไปบนดิสก์
    left: usize, // ไบต์ที่ยังไม่ได้อ่านจากดิสก์
    buffer: Vec<u8>,
    at: usize, // ใช้ใน buffer ไปถึงไหนแล้ว
}

impl Reader {
    fn fill(&mut self) -> Option<()> {
        let n = self.left.min(MOST);
        self.buffer.resize(n.div_ceil(SECTOR_SIZE) * SECTOR_SIZE, 0);
        self.part.read(self.next, &mut self.buffer).ok()?;
        self.next += (self.buffer.len() / SECTOR_SIZE) as u64;
        self.buffer.truncate(n);
        self.left -= n;
        self.at = 0;
        Some(())
    }

    pub fn take(&mut self, n: usize) -> Option<Vec<u8>> {
        if n > self.left + self.buffer.len() - self.at {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            if self.at == self.buffer.len() {
                self.fill()?;
            }
            let part = (n - out.len()).min(self.buffer.len() - self.at);
            out.extend_from_slice(&self.buffer[self.at..self.at + part]);
            self.at += part;
        }
        Some(out)
    }
}
