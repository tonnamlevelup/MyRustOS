// vm.rs — หน่วยความจำของโปรแกรม แบบเดียวกับ Linux (virtual memory)
//
// แนวคิด OS:
// - โปรแกรมเห็นที่อยู่ของตัวเองกว้าง 64 TB แต่ที่อยู่ไม่ใช่ RAM: "ตารางหน้า" (page table) บอก CPU ว่าหน้าไหน (4 KB)
//   อยู่ที่ RAM ตรงไหน หน้าที่ยังไม่มีในตาราง แตะแล้ว CPU หยุดคำสั่งนั้นแล้วเรียกเคอร์เนล = page fault
// - เราจด "ช่วง" (Region) ไว้ว่าโปรแกรมขออะไรไว้ตรงไหน สิทธิ์อะไร แต่ยังไม่ให้ RAM
//   พอแตะจริงเกิด page fault ค่อยหา RAM มาใส่ (demand paging) โปรแกรมที่จอง 1 GB แต่ใช้ 5 MB จึงกิน RAM 5 MB
// - หน้าเดียวกันอยู่ในหลายโปรแกรมได้:
//     หลัง fork แม่กับลูกใช้หน้าเดียวกันแบบห้ามเขียน ใครเขียนก่อนเกิด fault แล้วได้สำเนา (copy-on-write)
//     ไฟล์ที่ mmap (รวมถึงตัวโปรแกรมและไลบรารี) ใช้ชิ้นเดียวกับ page cache ของ fs.rs เปิด Python สิบตัวมีโค้ดชุดเดียว
// - RAM ใกล้หมด: ทิ้งของที่อ่านใหม่จากไฟล์ได้ก่อน แล้วย้ายหน้าที่ไม่ได้ใช้นานลงดิสก์ (swap.rs) ไม่พออีกปิดโปรแกรมที่ใหญ่สุด (OOM)
//   CPU ติดบิต A (accessed) ให้ทุกหน้าที่ถูกแตะ เราไล่ล้างบิตนี้เป็นรอบ ๆ หน้าไหนยังว่างอยู่รอบหน้า = ไม่ได้ใช้
//
// กฎกุญแจ: กุญแจ memory ของโปรแกรม → HEAP/ดิสก์ (swap) ได้ แต่ห้ามขอกุญแจ FS ขณะถือ memory
// และห้ามแตะหน่วยความจำของโปรแกรม (ผ่านที่อยู่ของมัน) ขณะถือ FS หรือปิด interrupt: อาจเกิด page fault

use crate::fs::{FsError, Handle, Pin};
use crate::spin::SpinLock;
use crate::tasks;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

pub const PAGE: u64 = 4096;
pub const USER_BASE: u64 = 0x4000_0000_0000; // ช่องที่ 128 ของ P4 ขึ้นไปเป็นของโปรแกรม (ต่ำกว่านี้ของเคอร์เนลและอุปกรณ์)
pub const USER_END: u64 = 0x7FFF_FFFF_F000; // เท่า Linux

// ---------- ช่วงล่างของที่อยู่ ----------
// โปรแกรม Linux รุ่นเก่า (และ Python ของ Debian, โปรแกรม Go) ถูกลิงก์ให้อยู่ที่ 0x400000 ตายตัว ย้ายไม่ได้ แต่ที่อยู่ต่ำ ๆ
// เป็นของเคอร์เนลเรา (ที่อยู่ = ที่อยู่จริงใน RAM) โปรแกรมแบบนี้จึงมีตารางหน้าสองชุด: ชุดของเคอร์เนล กับชุดที่ช่วงล่างเป็นของมัน
// (`low`) ซึ่งใช้เฉพาะตอนมันทำงาน สลับกันตอนเข้า/ออกเคอร์เนล (interrupts.rs) โปรแกรมทั่วไปไม่ต้องสลับ จึงไม่ช้าลง
pub const LOW_START: u64 = 0x1_0000; // ต่ำกว่านี้ห้ามใช้เสมอ: pointer ว่างต้องพัง
pub const LOW_END: u64 = 1 << 39;    // ช่องแรกของ P4 ทั้งช่อง
pub const MIRROR: u64 = 0xFFFF_8000_0000_0000; // หน่วยความจำของเคอร์เนลเห็นได้ที่นี่ด้วย ในตารางหน้าทุกชุด (paging::mirror)
// มีโปรแกรมที่ใช้ช่วงล่างเองอยู่กี่ตัว (interrupts.rs อ่านใน assembly) ต้องไม่เป็น 0 ตราบใดที่ตารางหน้าของมันยังอยู่
#[no_mangle]
#[allow(non_upper_case_globals)]
static low_programs: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const LOW_VIEW: u64 = MIRROR + LOW_END; // ช่องถัดไป: เคอร์เนลมองช่วงล่างของโปรแกรมที่กำลังรันผ่านตรงนี้

// ที่อยู่ของโปรแกรม → ที่อยู่ที่เคอร์เนลใช้แตะ
fn view(address: u64) -> u64 {
    if address < LOW_END { LOW_VIEW + address } else { address }
}

// กลับกัน (จาก page fault ในเคอร์เนล) None = ไม่ใช่หน่วยความจำของโปรแกรม
pub fn seen_by_program(address: u64) -> Option<u64> {
    match address {
        LOW_VIEW.. => Some(address - LOW_VIEW).filter(|&a| a < LOW_END),
        USER_BASE.. => Some(address),
        _ => None,
    }
}
const CHUNK: u64 = crate::fs::CHUNK as u64;
const MOST_STACK: u64 = 8 << 20; // stack โตเองได้ถึง 8 MiB
const GUARD: u64 = 64 * PAGE; // ช่องว่างใต้ stack ที่ห้ามมีอะไร: ล้นแล้วต้องพังทันที ไม่ใช่เขียนทับของอื่น
const RESERVE: usize = 24 << 20; // RAM ที่โปรแกรมแตะไม่ได้ เก็บให้เคอร์เนล
const SWAP_AHEAD: u64 = 32; // อ่านกลับจาก swap: เอาหน้าถัดไปที่อยู่ติดกันบนดิสก์มาด้วยไม่เกินกี่หน้า
const AHEAD: u64 = 16; // เขียนหน้าเรียงกันมา: ให้ล่วงหน้าทีละกี่หน้า

pub const READ: u8 = 1;
pub const WRITE: u8 = 2;
pub const EXEC: u8 = 4;

// บิตในตารางหน้า
const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const ACCESSED: u64 = 1 << 5; // CPU ติดให้เมื่อถูกแตะ
const DIRTY: u64 = 1 << 6; // CPU ติดให้เมื่อถูกเขียน
const CACHED: u64 = 1 << 9; // (บิต 9-11 CPU ไม่สนใจ) หน้านี้เป็นชิ้นของ page cache
const PARKED: u64 = 1 << 10; // PROT_NONE: เนื้อยังอยู่ แต่ห้ามแตะ (PRESENT = 0)
const SWAPPED: u64 = 1 << 11; // อยู่ใน swap: เลขช่องอยู่ตรงที่ปกติเป็นที่อยู่ (PRESENT = 0)
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

#[repr(C, align(4096))]
struct Page([u8; 4096]);
static ZERO: Page = Page([0; 4096]); // หน้าศูนย์หน้าเดียว ทุกคนที่อ่านหน่วยความจำที่ยังไม่เคยเขียนใช้ร่วมกัน
static mut SINK: Page = Page([0; 4096]); // หน้าทิ้ง (ดู sink)

fn zero_page() -> u64 {
    &raw const ZERO as u64
}

fn sink_page() -> u64 {
    &raw const SINK as u64
}

// ---------- ช่วง ----------

#[derive(Clone)]
pub struct Region {
    pub end: u64,
    pub allowed: u8, // READ | WRITE | EXEC
    pub kind: Kind,
    pub shared: bool, // MAP_SHARED: เขียนแล้วคนอื่นเห็น
    pub stack: bool,  // โตลงล่างเองได้
}

#[derive(Clone)]
pub enum Kind {
    Memory, // หน่วยความจำเปล่า เริ่มเป็นศูนย์
    File { handle: Arc<Handle>, offset: u64, name: Arc<str> },
    Shared { object: Arc<SharedMemory>, offset: u64 }, // MAP_SHARED ที่ไม่มีไฟล์: แม่กับลูกใช้ร่วมกัน
}

// หน้าของ MAP_SHARED แบบไม่มีไฟล์ ลำดับหน้า → RAM หรือช่องใน swap (SWAPPED) แบบเดียวกับในตารางหน้า
#[derive(Default)]
pub struct SharedMemory {
    pages: SpinLock<BTreeMap<u64, u64>>,
    hand: AtomicU64, // swap_out ไล่ถึงลำดับไหนแล้ว
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        core::mem::take(&mut *self.pages.lock()).into_values().for_each(|v| {
            if v & SWAPPED != 0 { crate::swap::release((v & ADDRESS) >> 12) } else { crate::heap::drop_frame(v) }
        });
    }
}

static SHARED: SpinLock<Vec<Weak<SharedMemory>>> = SpinLock::new(Vec::new());

impl SharedMemory {
    pub fn new() -> Arc<SharedMemory> {
        let object = Arc::new(SharedMemory::default());
        let mut list = SHARED.lock();
        list.retain(|s| s.strong_count() > 0);
        list.push(Arc::downgrade(&object));
        object
    }

    // ย้ายหน้าที่ไม่มีโปรแกรมไหนวางไว้แล้ว (evict ถอดออกเพราะไม่ได้ใช้) ลง swap คืนจำนวน
    fn swap_out(&self) -> usize {
        let mut pages = self.pages.lock(); // ถือไว้ตลอด: ใครแตะหน้าเหล่านี้ต้องรอจนเขียนเสร็จ
        let most = crate::swap::free().min(64);
        let find = |from: u64| -> Vec<(u64, u64)> { pages.range(from..).filter(|(_, &v)| v & SWAPPED == 0 && crate::heap::frame_users(v) == 1).take(most).map(|(&i, &v)| (i, v)).collect() };
        // ไล่ต่อจากครั้งก่อน: ไม่ต้องข้ามของเดิมทุกครั้ง และไม่หยิบหน้าที่เพิ่งอ่านล่วงหน้ามา
        let hand = self.hand.load(Ordering::Relaxed);
        let mut idle = find(hand);
        if idle.is_empty() && hand > 0 {
            idle = find(0);
        }
        self.hand.store(idle.last().map_or(0, |l| l.0 + 1), Ordering::Relaxed);
        if idle.is_empty() {
            return 0;
        }
        let Some(places) = crate::swap::take(idle.len()) else { return 0 };
        let list: Vec<(u64, u64)> = places.iter().zip(&idle).map(|(&place, &(_, frame))| (place, frame)).collect();
        if !crate::swap::write(&list) {
            places.into_iter().for_each(crate::swap::release);
            return 0;
        }
        for (&(index, frame), place) in idle.iter().zip(places) {
            pages.insert(index, place << 12 | SWAPPED);
            crate::heap::drop_frame(frame);
        }
        idle.len()
    }

    // หน้านี้ใน RAM (อ่านกลับจาก swap ถ้าอยู่ที่นั่น) None = RAM ไม่พอ
    fn frame(&self, index: u64) -> Result<Option<u64>, Fault> {
        let mut pages = self.pages.lock();
        let value = pages.get(&index).copied();
        if let Some(frame) = value.filter(|v| v & SWAPPED == 0) {
            crate::heap::share_frame(frame);
            return Ok(Some(frame));
        }
        let Some(frame) = crate::heap::take_frame(RESERVE) else { return Ok(None) };
        match value {
            Some(v) => {
                let place = (v & ADDRESS) >> 12;
                let frames = with_more(frame, |i| pages.get(&(index + i)).copied() == Some((place + i) << 12 | SWAPPED));
                let n = crate::swap::read(place, &frames);
                frames[n..].iter().for_each(|&f| crate::heap::drop_frame(f));
                if n == 0 {
                    return Err(Fault::Bus);
                }
                for (i, &f) in frames[..n].iter().enumerate() {
                    pages.insert(index + i as u64, f);
                    crate::swap::release(place + i as u64);
                }
            }
            None => unsafe { core::ptr::write_bytes(frame as *mut u8, 0, PAGE as usize) },
        }
        pages.insert(index, frame);
        crate::heap::share_frame(frame);
        Ok(Some(frame))
    }
}

// หน้าที่จะอ่านจาก swap ลงไป: หน้าแรกที่ต้องใช้ กับหน้าถัด ๆ ไปที่ follows บอกว่าอยู่ช่องติดกัน (เฉพาะตอน RAM ยังพอมี)
fn with_more(first: u64, follows: impl Fn(u64) -> bool) -> Vec<u64> {
    let mut frames = alloc::vec![first];
    while (frames.len() as u64) < SWAP_AHEAD && follows(frames.len() as u64) {
        let Some(frame) = crate::heap::take_frame(RESERVE + RESERVE / 4) else { break };
        frames.push(frame);
    }
    frames
}

fn swap_out_shared(goal: usize) {
    let list: Vec<Arc<SharedMemory>> = SHARED.lock().iter().filter_map(|s| s.upgrade()).collect();
    for object in list {
        while crate::heap::free_bytes() < goal && object.swap_out() > 0 {}
    }
}

// ---------- หน้าที่หลายโปรแกรมใช้ร่วมกันหลัง fork และมีสำเนาใน swap แล้ว (swap cache ของ Linux) ----------
// โปรแกรมหนึ่งยกหน้านี้ลง swap แล้ว แต่อีกโปรแกรมยังใช้หน้าเดิมใน RAM: จำคู่ (หน้า, ช่อง) ไว้
// - ตัวถัดไปที่ยกลง ใช้ช่องเดิม ไม่ต้องเขียนซ้ำ คนสุดท้ายยกลง = RAM คืนจริง
// - ตัวแรกแตะอีก ได้หน้าเดิมใน RAM กลับไป ไม่ต้องอ่านดิสก์และไม่กลายเป็นสองสำเนา
// ใช้ได้ตราบที่เนื้อไม่เปลี่ยน (ทุกคนวางไว้แบบห้ามเขียน) ใครจะเขียนต้องผ่าน is_only_ours ซึ่งเลิกจำให้ก่อน
// รายการนี้ถือช่อง swap ไว้หนึ่งสิทธิ์ ช่องจึงไม่ถูกเอาไปใช้ใหม่ทั้งที่ยังจำอยู่
struct Twins {
    slots: BTreeMap<u64, u64>,  // หน้า → ช่อง
    frames: BTreeMap<u64, u64>, // ช่อง → หน้า
}

static TWINS: SpinLock<Twins> = SpinLock::new(Twins { slots: BTreeMap::new(), frames: BTreeMap::new() });
static TWIN_COUNT: AtomicUsize = AtomicUsize::new(0); // 0 = ไม่ต้องหยิบกุญแจ (เกือบตลอดเวลา)

impl Twins {
    fn remember(&mut self, frame: u64, slot: u64) {
        if self.frames.contains_key(&slot) || self.slots.contains_key(&frame) {
            return; // สองโปรแกรมอ่านช่องเดียวกันพร้อมกัน: คนหลังได้สำเนาของตัวเอง
        }
        crate::swap::share(slot);
        self.slots.insert(frame, slot);
        self.frames.insert(slot, frame);
        TWIN_COUNT.store(self.slots.len(), Ordering::SeqCst);
    }

    fn forget(&mut self, frame: u64) {
        if let Some(slot) = self.slots.remove(&frame) {
            self.frames.remove(&slot);
            crate::swap::release(slot);
            TWIN_COUNT.store(self.slots.len(), Ordering::SeqCst);
        }
    }
}

fn has_twin(slot: u64) -> bool {
    TWIN_COUNT.load(Ordering::SeqCst) > 0 && TWINS.lock().frames.contains_key(&slot)
}

// swap ใกล้เต็ม: คืนช่องที่ไม่มีโปรแกรมไหนชี้แล้ว (เนื้ออยู่ใน RAM ครบ) ยกลงครั้งหน้าค่อยเขียนใหม่
fn trim_twins() {
    if TWIN_COUNT.load(Ordering::SeqCst) == 0 || crate::swap::free() > 2048 {
        return;
    }
    let mut twins = TWINS.lock();
    let idle: Vec<u64> = twins.slots.iter().filter(|(_, &slot)| crate::swap::is_ours(slot)).map(|(&frame, _)| frame).take(8192).collect();
    idle.into_iter().for_each(|frame| twins.forget(frame));
}

// มีเราใช้หน้านี้คนเดียว จึงเขียนในที่เดิมได้
fn is_only_ours(frame: u64) -> bool {
    if TWIN_COUNT.load(Ordering::SeqCst) == 0 {
        return crate::heap::frame_users(frame) == 1;
    }
    let mut twins = TWINS.lock(); // ถือไว้ระหว่างนับ: ไม่มีใครได้หน้านี้จาก twin_of แทรกเข้ามา
    let ours = crate::heap::frame_users(frame) == 1;
    if ours {
        twins.forget(frame);
    }
    ours
}

// เลิกใช้หน้านี้ (คนสุดท้าย = เลิกจำคู่ด้วย)
fn drop_page(frame: u64) {
    // ทางลัดเฉพาะเมื่อเราเป็นคนเดียว: ถ้ามีคนอื่นถืออยู่ เขาอาจกำลังจดคู่ของหน้านี้พอดี ต้องเข้าคิวกุญแจ
    if crate::heap::frame_users(frame) == 1 && TWIN_COUNT.load(Ordering::SeqCst) == 0 {
        return crate::heap::drop_frame(frame);
    }
    let mut twins = TWINS.lock();
    if crate::heap::frame_users(frame) == 1 {
        twins.forget(frame);
    }
    crate::heap::drop_frame(frame);
}

// เนื้อของช่องนี้ยังอยู่ใน RAM ที่หน้าไหน (นับเราเป็นผู้ใช้ให้แล้ว)
fn twin_of(slot: u64) -> Option<u64> {
    if TWIN_COUNT.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let twins = TWINS.lock();
    let frame = twins.frames.get(&slot).copied()?;
    crate::heap::share_frame(frame);
    Some(frame)
}

impl Region {
    pub fn memory(end: u64, allowed: u8) -> Region {
        Region { end, allowed, kind: Kind::Memory, shared: false, stack: false }
    }

    // ส่วนที่เริ่มถัดจากต้นไป by ไบต์
    fn moved(&self, by: u64) -> Region {
        let mut r = self.clone();
        match &mut r.kind {
            Kind::File { offset, .. } | Kind::Shared { offset, .. } => *offset += by,
            Kind::Memory => {}
        }
        r
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    Segment, // ไม่ได้ขอไว้ หรือไม่มีสิทธิ์ (SIGSEGV)
    Bus,     // เลยท้ายไฟล์ หรืออ่านดิสก์ไม่ได้ (SIGBUS)
    Memory,  // RAM หมดจริง ๆ
    Stopped,
}

// ---------- ที่อยู่ (address space) ของโปรแกรม ----------

pub struct AddressSpace {
    top: Box<Page>,
    low: Option<Box<Page>>, // P4 อีกแผ่นสำหรับตอนโปรแกรมทำงาน (โปรแกรมแบบที่อยู่ตายตัว)
    tables: Vec<Box<Page>>, // ตารางชั้นล่าง ๆ ที่สร้างเพิ่ม
    pub regions: BTreeMap<u64, Region>, // ต้นช่วง → ช่วง ไม่ซ้อนกัน
    // ชิ้นของ page cache ที่วางไว้ (ที่อยู่จริงของต้นชิ้น → ชิ้น, ใช้อยู่กี่หน้า)
    pins: BTreeMap<u64, (Arc<Pin>, u32)>,
    pub base: u64, // mmap เริ่มหาที่ว่างจากตรงนี้
    pub resident: usize, // กี่หน้าที่อยู่ใน RAM
    pub swapped: usize,
    hand: u64, // ตัวไล่หาหน้าที่ไม่ได้ใช้ (reclaim) ถึงไหนแล้ว
}

// หน่วยความจำของโปรแกรมที่ทุก thread ใช้ร่วมกัน (อยู่ใน Arc: thread สุดท้ายถูกล้างเมื่อไร หน่วยความจำคืนเมื่อนั้น)
// cr3 แยกออกมานอกกุญแจ เพราะ scheduler อ่านใน interrupt (ห้ามรอกุญแจ) และค่านี้ไม่เปลี่ยน
pub struct Space {
    pub cr3: u64,
    pub low: u64, // ตารางหน้าตอนโปรแกรมทำงาน ถ้าคนละชุดกับ cr3 (0 = ชุดเดียวกัน)
    pub linux: bool,
    memory: SpinLock<AddressSpace>,
    pub pages: AtomicUsize,   // หน้าใน RAM (อ่านได้โดยไม่ต้องถือกุญแจ)
    pub swapped: AtomicUsize, // หน้าใน swap
}

static SPACES: SpinLock<Vec<Weak<Space>>> = SpinLock::new(Vec::new());
static WRITABLE_FILES: AtomicUsize = AtomicUsize::new(0); // มีช่วงแบบ "ไฟล์ร่วม เขียนได้" กี่ช่วง (0 = ไม่ต้องไล่ดูบิต dirty)

fn spaces() -> Vec<Arc<Space>> {
    let mut list = SPACES.lock();
    list.retain(|s| s.strong_count() > 0);
    list.iter().filter_map(|s| s.upgrade()).collect()
}

impl Space {
    pub fn new(memory: AddressSpace, linux: bool) -> Arc<Space> {
        let space = Arc::new(Space { cr3: memory.top.0.as_ptr() as u64, low: memory.low.as_ref().map_or(0, |t| t.0.as_ptr() as u64), linux, pages: memory.resident.into(), swapped: memory.swapped.into(), memory: SpinLock::new(memory) });
        SPACES.lock().push(Arc::downgrade(&space));
        space
    }

    pub fn with<R>(&self, work: impl FnOnce(&mut AddressSpace) -> R) -> R {
        let mut m = self.memory.lock();
        let result = work(&mut m);
        self.pages.store(m.resident, Ordering::Relaxed);
        self.swapped.store(m.swapped, Ordering::Relaxed);
        result
    }

    // เขียนลงหน่วยความจำของโปรแกรมนี้ (ใช้ตอนเตรียมโปรแกรม: ยังไม่ใช่โปรแกรมที่กำลังรัน) data แล้วตามด้วยศูนย์
    pub fn write(&self, mut address: u64, mut data: &[u8], mut zeros: usize) -> Result<(), Fault> {
        while !data.is_empty() || zeros > 0 {
            self.resolve(address, true, false, true)?;
            let room = (PAGE - address % PAGE) as usize;
            // ก๊อปขณะถือกุญแจ: หน้านี้ถูกย้ายลง swap ระหว่างนี้ไม่ได้
            let n = self.with(|m| {
                let value = m.entry(address).map_or(0, |e| unsafe { e.read_volatile() });
                if value & (PRESENT | WRITABLE) != PRESENT | WRITABLE {
                    return 0;
                }
                let at = ((value & ADDRESS) + address % PAGE) as *mut u8;
                if data.is_empty() {
                    let n = zeros.min(room);
                    unsafe { core::ptr::write_bytes(at, 0, n) };
                    n
                } else {
                    let n = data.len().min(room);
                    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), at, n) };
                    n
                }
            });
            if data.is_empty() { zeros -= n } else { data = &data[n..] }
            address += n as u64;
        }
        Ok(())
    }

    // แตะที่อยู่นี้แล้วพลาด: ทำให้มันใช้ได้ หรือบอกว่าทำไมไม่ได้  force = เคอร์เนลเตรียมโปรแกรมอยู่ ไม่ดูสิทธิ์
    pub fn resolve(&self, address: u64, write: bool, exec: bool, force: bool) -> Result<(), Fault> {
        let page = address & !(PAGE - 1);
        let mut offer: Option<Offer> = None;
        let mut hungry = 0;
        loop {
            match self.with(|m| m.touch(page, write, exec, force, offer.as_ref()))? {
                Step::Done => return Ok(()),
                Step::Need { handle, index, write } => {
                    // อ่านไฟล์โดยไม่ถือกุญแจ แล้ววนกลับไปวาง (ระหว่างนั้น thread อื่นอาจเปลี่ยนทุกอย่างไปแล้ว)
                    match handle.pin(index, write) {
                        Ok((pin, length)) => offer = Some(Offer { handle, index, pin, length: length as u64, write }),
                        Err(FsError::TooBig) => {
                            if tasks::should_stop() {
                                return Err(Fault::Stopped);
                            }
                            hungry += 1;
                            reclaim(hungry.min(8) * (8 << 20));
                            if hungry % 8 == 0 && !end_biggest() {
                                return Err(Fault::Memory);
                            }
                        }
                        // ที่บนดิสก์ไม่พอ: ที่ของไฟล์ที่เพิ่งลบ/เขียนทับจะคืนมาหลังบันทึก ลองอีกครั้ง ยังไม่พอจริง = SIGBUS
                        Err(FsError::DiskFull) if hungry < 2 => {
                            hungry = if crate::fs::save_pending() { hungry + 1 } else { 2 };
                        }
                        Err(FsError::Stopped) => return Err(Fault::Stopped),
                        Err(_) => return Err(Fault::Bus),
                    }
                }
                Step::Hungry => {
                    if tasks::should_stop() {
                        return Err(Fault::Stopped);
                    }
                    hungry += 1;
                    // เก็บคืนไม่ได้เลยติดกันหลายครั้ง = RAM กับ swap เต็มจริง แม้แต่ละครั้งจะรอดไปได้ทีละหน้า
                    // เครื่องก็เอาแต่ย้ายของไปมา: ปิดโปรแกรมหนึ่งตัวดีกว่าช้าทั้งเครื่องไม่จบ
                    let failed = if reclaim(16 << 20) { 0 } else { FAILED.fetch_add(1, Ordering::Relaxed) + 1 };
                    if failed == 0 || failed > 24 {
                        FAILED.store(0, Ordering::Relaxed);
                    }
                    if failed > 0 && (hungry > 2 || failed > 24) && !end_biggest() {
                        return Err(Fault::Memory);
                    }
                }
            }
        }
    }
}

struct Offer {
    handle: Arc<Handle>,
    index: u32,
    pin: Arc<Pin>,
    length: u64, // เนื้อไฟล์จริงในชิ้นนี้
    write: bool, // จองที่บนดิสก์ให้แล้ว เขียนได้
}

enum Step {
    Done,
    Need { handle: Arc<Handle>, index: u32, write: bool },
    Hungry, // RAM ไม่พอ
}

impl AddressSpace {
    pub fn new(base: u64) -> AddressSpace {
        let mut top: Box<Page> = crate::ahci::zeroed_box();
        // ก๊อปช่องของเคอร์เนลทั้งหมด (ครึ่งบนของที่อยู่ของโปรแกรมว่างไว้)
        let kernel = tasks::kernel_cr3() as *const u64;
        let entries = top.0.as_mut_ptr() as *mut u64;
        for i in (0..512).filter(|&i| !(USER_BASE >> 39..=USER_END >> 39).contains(&i)) {
            unsafe { *entries.add(i as usize) = *kernel.add(i as usize) };
        }
        AddressSpace { top, low: None, tables: Vec::new(), regions: BTreeMap::new(), pins: BTreeMap::new(), base, resident: 0, swapped: 0, hand: 0 }
    }

    // แบบที่โปรแกรมใช้ช่วงล่างของที่อยู่ได้ด้วย
    pub fn with_low(base: u64) -> AddressSpace {
        let mut space = AddressSpace::new(base);
        let mut low: Box<Page> = crate::ahci::zeroed_box();
        // ในชุดนี้มีเคอร์เนลแค่ฝั่ง MIRROR ช่องของโปรแกรมเติมพร้อมกับอีกชุดใน entry_or_new
        let mirror = (MIRROR >> 39) as usize & 0x1FF;
        unsafe { *(low.0.as_mut_ptr() as *mut u64).add(mirror) = *(space.top.0.as_ptr() as *const u64).add(mirror) };
        space.low = Some(low);
        low_programs.fetch_add(1, Ordering::SeqCst);
        space
    }

    pub fn has_low(&self) -> bool {
        self.low.is_some()
    }

    fn cr3(&self) -> u64 {
        self.top.0.as_ptr() as u64
    }

    // ---------- ตารางหน้า ----------

    // ช่องของหน้านี้ในตารางชั้นล่างสุด (None = ยังไม่มีตาราง จึงยังไม่มีอะไรแน่ ๆ)
    fn entry(&self, address: u64) -> Option<*mut u64> {
        let address = view(address);
        let mut table = self.top.0.as_ptr() as *mut u64;
        for shift in [39, 30, 21] {
            let value = unsafe { table.add((address >> shift & 0x1FF) as usize).read_volatile() };
            if value & PRESENT == 0 {
                return None;
            }
            table = (value & ADDRESS) as *mut u64;
        }
        Some(unsafe { table.add((address >> 12 & 0x1FF) as usize) })
    }

    fn entry_or_new(&mut self, address: u64) -> *mut u64 {
        let address = view(address);
        let mut table = self.top.0.as_mut_ptr() as *mut u64;
        for shift in [39, 30, 21] {
            let slot = unsafe { table.add((address >> shift & 0x1FF) as usize) };
            let mut value = unsafe { slot.read_volatile() };
            if value & PRESENT == 0 {
                let mut new: Box<Page> = crate::ahci::zeroed_box();
                // สิทธิ์จริงดูที่ชั้นล่างสุด ชั้นบนเปิดหมด
                value = new.0.as_mut_ptr() as u64 | PRESENT | WRITABLE | USER;
                unsafe { slot.write_volatile(value) };
                self.tables.push(new);
                if let (39, Some(low)) = (shift, &mut self.low) {
                    // ช่องใหม่ในแผ่นบนสุด: อีกชุดต้องเห็นด้วย (ช่วงล่างอยู่ช่องแรกของชุดนั้น)
                    let at = if address >= LOW_VIEW { 0 } else { (address >> 39 & 0x1FF) as usize };
                    unsafe { (low.0.as_mut_ptr() as *mut u64).add(at).write_volatile(value) };
                }
            }
            table = (value & ADDRESS) as *mut u64;
        }
        unsafe { table.add((address >> 12 & 0x1FF) as usize) }
    }

    // ทุกช่องที่มีของในช่วงนี้ (ข้ามตารางที่ไม่มีทั้งแผ่น: ช่วงกว้างหลาย TB ก็เร็ว)
    fn filled(&self, start: u64, end: u64) -> Vec<(u64, *mut u64)> {
        let mut out = Vec::new();
        self.visit(start, end, |at, slot| {
            out.push((at, slot));
            true
        });
        out
    }

    // work คืน false = พอแล้ว คืนที่อยู่ที่หยุด
    fn visit(&self, start: u64, end: u64, mut work: impl FnMut(u64, *mut u64) -> bool) -> u64 {
        let mut at = start.max(LOW_START) & !(PAGE - 1);
        'next: while at < end {
            if (LOW_END..USER_BASE).contains(&at) {
                at = USER_BASE; // ระหว่างนั้นเป็นตารางของเคอร์เนล ห้ามแตะ
                continue;
            }
            let mut table = self.top.0.as_ptr() as *mut u64;
            for shift in [39, 30, 21] {
                let value = unsafe { table.add((view(at) >> shift & 0x1FF) as usize).read_volatile() };
                if value & PRESENT == 0 {
                    at = ((at >> shift) + 1) << shift;
                    continue 'next;
                }
                table = (value & ADDRESS) as *mut u64;
            }
            // ทั้งตารางล่างสุดรวดเดียว
            loop {
                let slot = unsafe { table.add((at >> 12 & 0x1FF) as usize) };
                if unsafe { slot.read_volatile() } != 0 && !work(at, slot) {
                    return at + PAGE;
                }
                at += PAGE;
                if at >= end || at >> 12 & 0x1FF == 0 {
                    break;
                }
            }
        }
        end
    }

    fn bits(region: &Region) -> u64 {
        PRESENT | USER | if region.allowed & EXEC == 0 && can_forbid_execute() { NO_EXECUTE } else { 0 }
    }

    // วางชิ้นของ page cache: จดว่ามีอีกหน้าใช้ชิ้นนี้
    fn use_pin(&mut self, pin: &Arc<Pin>) {
        self.pins.entry(pin.physical()).or_insert_with(|| (pin.clone(), 0)).1 += 1;
        self.resident += 1;
    }

    fn pin_at(&self, frame: u64) -> Option<(u64, Arc<Pin>)> {
        self.pins.range(..=frame).next_back().filter(|(&at, _)| frame < at + CHUNK).map(|(&at, (pin, _))| (at, pin.clone()))
    }

    // เลิกใช้สิ่งที่ช่องนี้เคยชี้ (ช่องต้องถูกล้าง และทุกคอร์ลืมแล้ว)
    fn release(&mut self, value: u64) {
        if value & SWAPPED != 0 && value & PRESENT == 0 {
            self.swapped -= 1;
            crate::swap::release((value & ADDRESS) >> 12);
            return;
        }
        let frame = value & ADDRESS;
        if frame == zero_page() || frame == sink_page() {
            return;
        }
        self.resident -= 1;
        if value & CACHED == 0 {
            drop_page(frame);
            return;
        }
        if let Some((at, pin)) = self.pin_at(frame) {
            if value & DIRTY != 0 {
                crate::fs::written_by_map(pin);
            }
            if let Some(used) = self.pins.get_mut(&at) {
                used.1 -= 1;
                if used.1 == 0 {
                    self.pins.remove(&at);
                }
            }
        }
    }

    // ---------- ช่วง ----------

    pub fn region_at(&self, address: u64) -> Option<(u64, &Region)> {
        self.regions.range(..=address).next_back().filter(|(_, r)| address < r.end).map(|(&s, r)| (s, r))
    }

    // ตัดช่วงให้มีรอยต่อตรงนี้พอดี
    fn split(&mut self, at: u64) {
        let Some((start, _)) = self.region_at(at).filter(|(s, _)| *s < at) else { return };
        if let Some(region) = self.regions.get_mut(&start) {
            let second = region.moved(at - start);
            region.end = at;
            count_writable(&second, 1);
            self.regions.insert(at, second);
        }
    }

    pub fn insert(&mut self, start: u64, region: Region) {
        // ต่อท้ายช่วงเดิมที่เหมือนกัน (malloc ขอทีละนิดติด ๆ กัน) จะได้ไม่มีช่วงเป็นหมื่น
        if let Kind::Memory = region.kind {
            if let Some((_, before)) = self.regions.range_mut(..start).next_back() {
                if before.end == start && matches!(before.kind, Kind::Memory) && !before.stack && !region.stack && before.allowed == region.allowed {
                    before.end = region.end;
                    return;
                }
            }
        }
        count_writable(&region, 1);
        self.regions.insert(start, region);
    }

    pub fn is_free(&self, start: u64, length: u64) -> bool {
        let end = start + length;
        let before = self.regions.range(..end).next_back().map_or(true, |(_, r)| r.end <= start);
        // stack ที่อยู่เหนือขึ้นไปต้องยังโตได้
        before && self.regions.range(end..).next().map_or(true, |(&s, r)| !r.stack || end <= s.min(r.end - MOST_STACK) - GUARD)
    }

    // ที่ว่างยาว length สำหรับ mmap
    pub fn find_gap(&self, length: u64) -> Option<u64> {
        let mut at = self.base;
        for (&s, r) in self.regions.range(self.base..) {
            let room = if r.stack { s.min(r.end - MOST_STACK) - GUARD } else { s };
            if room >= at && room - at >= length {
                return Some(at);
            }
            at = at.max(r.end);
        }
        (at.checked_add(length)? <= USER_END).then_some(at)
    }

    // ถอดทุกอย่างในช่วงนี้ออก (munmap) แล้วคืน RAM
    // แต่ละคอร์จำตารางหน้าที่เคยอ่านไว้เอง (TLB): ต้องให้ทุกคอร์ที่รัน thread ของโปรแกรมนี้ลืมก่อน
    // ไม่งั้น thread อื่นยังเขียนลง RAM ที่เราเอาไปให้คนอื่นแล้วได้
    pub fn unmap(&mut self, start: u64, end: u64) {
        self.split(start);
        self.split(end);
        let gone: Vec<u64> = self.regions.range(start..end).map(|(&s, _)| s).collect();
        for s in gone {
            if let Some(r) = self.regions.remove(&s) {
                count_writable(&r, -1);
            }
        }
        self.forget(start, end);
    }

    // ทิ้งเนื้อของช่วงนี้ (ช่วงยังอยู่: แตะใหม่ได้ศูนย์หรือเนื้อจากไฟล์) = MADV_DONTNEED
    pub fn forget(&mut self, start: u64, end: u64) {
        let list = self.filled(start, end);
        if list.is_empty() {
            return;
        }
        let values: Vec<u64> = list.into_iter().map(|(_, slot)| swap_entry(slot, 0)).collect();
        tasks::flush_everywhere(self.cr3());
        values.into_iter().for_each(|v| self.release(v));
    }

    // เปลี่ยนสิทธิ์ (mprotect) คืน false = มีส่วนที่ไม่ได้ขอไว้
    pub fn protect(&mut self, start: u64, end: u64, allowed: u8) -> bool {
        let mut at = start;
        while at < end {
            let Some((_, r)) = self.region_at(at) else { return false };
            if allowed & WRITE != 0 && r.shared && matches!(&r.kind, Kind::File { handle, .. } if !handle.can_share()) {
                return false;
            }
            at = r.end;
        }
        self.split(start);
        self.split(end);
        for (_, r) in self.regions.range_mut(start..end) {
            count_writable(r, -1);
            r.allowed = allowed;
            count_writable(r, 1);
        }
        let list = self.filled(start, end);
        for (_, slot) in &list {
            let value = unsafe { slot.read_volatile() };
            if value & SWAPPED != 0 && value & PRESENT == 0 {
                continue;
            }
            let mut new = value & !(PRESENT | PARKED | NO_EXECUTE) | if allowed == 0 { PARKED } else { PRESENT };
            if allowed & EXEC == 0 && can_forbid_execute() {
                new |= NO_EXECUTE;
            }
            if allowed & WRITE == 0 {
                new &= !WRITABLE; // ได้สิทธิ์เขียนเพิ่ม: ไม่เปิดตรงนี้ ให้ fault ตัดสินว่าต้องก๊อปก่อนไหม
            }
            // CPU อาจติดบิต DIRTY ระหว่างที่เราคิดอยู่: เปลี่ยนเฉพาะเมื่อค่ายังเดิม
            let mut old = value;
            while let Err(now) = atomic(*slot).compare_exchange(old, new | old & (DIRTY | ACCESSED), Ordering::SeqCst, Ordering::SeqCst) {
                old = now;
            }
        }
        if !list.is_empty() {
            tasks::flush_everywhere(self.cr3());
        }
        true
    }

    // ย้ายช่วง [from, from+length) ไปที่ to (ว่างอยู่) โดยไม่ก๊อปเนื้อ: ย้ายแค่ช่องในตาราง (mremap)
    pub fn relocate(&mut self, from: u64, length: u64, to: u64) {
        self.split(from);
        self.split(from + length);
        let moving: Vec<u64> = self.regions.range(from..from + length).map(|(&s, _)| s).collect();
        for s in moving {
            if let Some(mut r) = self.regions.remove(&s) {
                r.end = r.end - from + to;
                r.stack = false;
                self.regions.insert(s - from + to, r);
            }
        }
        let list: Vec<(u64, u64)> = self.filled(from, from + length).into_iter().map(|(at, slot)| (at, swap_entry(slot, 0))).collect();
        for &(at, value) in &list {
            let slot = self.entry_or_new(at - from + to);
            unsafe { slot.write_volatile(value) };
        }
        if !list.is_empty() {
            tasks::flush_everywhere(self.cr3());
        }
    }

    // ---------- page fault ----------

    // stack: แตะต่ำกว่าที่มี ให้ช่วงยืดลงมา
    fn grow_stack(&mut self, page: u64) -> bool {
        let Some((&start, region)) = self.regions.range(page..).next() else { return false };
        let below = self.regions.range(..page).next_back().map_or(USER_BASE, |(_, r)| r.end);
        if !region.stack || region.end - page > MOST_STACK || page < below + GUARD {
            return false;
        }
        if let Some(region) = self.regions.remove(&start) {
            self.regions.insert(page, region);
        }
        true
    }

    fn touch(&mut self, page: u64, write: bool, exec: bool, force: bool, offer: Option<&Offer>) -> Result<Step, Fault> {
        if self.region_at(page).is_none() && !self.grow_stack(page) {
            return Err(Fault::Segment);
        }
        let Some((start, region)) = self.region_at(page).map(|(s, r)| (s, r.clone())) else { return Err(Fault::Segment) };
        let wanted = if write { WRITE } else if exec { EXEC } else { READ | WRITE | EXEC }; // อ่าน: CPU ไม่มี "เขียนได้แต่อ่านไม่ได้"
        if region.allowed & wanted == 0 && !force {
            return Err(Fault::Segment);
        }
        let slot = self.entry_or_new(page);
        let value = unsafe { slot.read_volatile() };
        let bits = Self::bits(&region);
        let may_write = if region.allowed & WRITE != 0 || force { WRITABLE } else { 0 };
        if value == 0 {
            return self.first_touch(page, start, &region, slot, bits, may_write, write, offer);
        }
        if value & PRESENT == 0 && value & SWAPPED != 0 {
            // เคยถูกย้ายลงดิสก์: อ่านกลับมา (หรือยังอยู่ใน RAM เพราะแม่/ลูกใช้อยู่: ใช้ร่วมต่อ ห้ามเขียน)
            if let Some(frame) = twin_of((value & ADDRESS) >> 12) {
                unsafe { slot.write_volatile(frame | bits | ACCESSED) };
                self.swapped -= 1;
                self.resident += 1;
                crate::swap::release((value & ADDRESS) >> 12);
                return if write { self.touch(page, write, exec, force, offer) } else { Ok(Step::Done) };
            }
            let Some(frame) = crate::heap::take_frame(RESERVE) else { return Ok(Step::Hungry) };
            let number = (value & ADDRESS) >> 12;
            let end = region.end;
            let next = |i: u64| self.entry(page + i * PAGE).filter(|_| page + i * PAGE < end);
            let frames = with_more(frame, |i| !has_twin(number + i) && next(i).is_some_and(|e| unsafe { e.read_volatile() } & (PRESENT | SWAPPED | ADDRESS) == (number + i) << 12 | SWAPPED));
            let n = crate::swap::read(number, &frames);
            frames[n..].iter().for_each(|&f| crate::heap::drop_frame(f));
            if n == 0 {
                return Err(Fault::Bus);
            }
            for (i, &f) in frames[..n].iter().enumerate() {
                let i = i as u64;
                // หน้าที่เอามาเผื่อไม่ติด ACCESSED: ถ้าไม่มีใครแตะ รอบหน้าถูกเอาออกก่อน
                // ช่องที่แม่/ลูกยังชี้อยู่ด้วย: จดคู่ไว้ให้เขาใช้หน้านี้ร่วม และยังห้ามเขียน
                let shared = !crate::swap::is_ours(number + i);
                if let Some(slot) = next(i) {
                    unsafe { slot.write_volatile(f | bits | if shared { 0 } else { may_write } | if i == 0 { ACCESSED } else { 0 }) };
                }
                if shared {
                    TWINS.lock().remember(f, number + i);
                }
                crate::swap::release(number + i);
            }
            self.swapped -= n;
            self.resident += n;
            if write {
                return self.touch(page, write, exec, force, offer); // ถ้ายังห้ามเขียน: ก๊อปหรือเปิดให้เขียน
            }
            return Ok(Step::Done);
        }
        if value & PARKED != 0 {
            return Err(Fault::Segment); // ช่วงเป็น PROT_NONE (force ไม่ใช้กับช่วงแบบนี้)
        }
        if !write || value & WRITABLE != 0 {
            return Ok(Step::Done); // thread อื่นจัดการให้แล้ว
        }
        // เขียนหน้าที่วางไว้แบบห้ามเขียน
        let frame = value & ADDRESS;
        let cached = value & CACHED != 0;
        if let Kind::File { handle, offset, .. } = &region.kind {
            if region.shared && cached {
                // เขียนไฟล์ร่วมครั้งแรก: fs.rs ต้องจองที่บนดิสก์ก่อน แล้วเปิดให้เขียนทั้งชิ้น
                let at = offset + (page - start);
                let (index, inside) = ((at / CHUNK) as u32, at % CHUNK);
                let Some(_) = offer.filter(|o| o.write && o.index == index && Arc::ptr_eq(&o.handle, handle)) else {
                    return Ok(Step::Need { handle: handle.clone(), index, write: true });
                };
                let first = page - inside.min(page - start);
                for at in (first..(page - inside + CHUNK).min(region.end)).step_by(PAGE as usize) {
                    if let Some(slot) = self.entry(at) {
                        if unsafe { slot.read_volatile() } & (PRESENT | CACHED) == PRESENT | CACHED {
                            atomic(slot).fetch_or(WRITABLE, Ordering::SeqCst);
                        }
                    }
                }
                return Ok(Step::Done);
            }
        }
        if region.shared || !cached && frame != zero_page() && frame != sink_page() && is_only_ours(frame) {
            // เป็นของเราคนเดียวแล้ว (หรือตั้งใจใช้ร่วม): เปิดให้เขียนได้เลย
            unsafe { slot.write_volatile(value | WRITABLE) };
            return Ok(Step::Done);
        }
        // copy-on-write
        let Some(new) = crate::heap::take_frame(RESERVE) else { return Ok(Step::Hungry) };
        unsafe { core::ptr::copy_nonoverlapping(frame as *const u8, new as *mut u8, PAGE as usize) };
        let old = swap_entry(slot, new | bits | WRITABLE | ACCESSED);
        tasks::flush_everywhere(self.cr3()); // thread อื่นอาจยังอ่านหน้าเก่าอยู่
        self.resident += 1;
        self.release(old);
        Ok(Step::Done)
    }

    #[allow(clippy::too_many_arguments)]
    fn first_touch(&mut self, page: u64, start: u64, region: &Region, slot: *mut u64, bits: u64, may_write: u64, write: bool, offer: Option<&Offer>) -> Result<Step, Fault> {
        match &region.kind {
            Kind::Memory if !write => {
                // อ่านก่อนเขียน: ใช้หน้าศูนย์ร่วมไปก่อน ไม่เสีย RAM
                unsafe { slot.write_volatile(zero_page() | bits) };
            }
            Kind::Memory => {
                // เขียนไล่มาเรียงกัน = ให้ล่วงหน้าเลย จะได้ไม่ fault ทุกหน้า
                let runs = page > start && self.entry(page - PAGE).is_some_and(|e| unsafe { e.read_volatile() } & (PRESENT | WRITABLE) == PRESENT | WRITABLE);
                let count = if runs && crate::heap::free_bytes() > 8 * RESERVE { AHEAD } else { 1 };
                for i in 0..count {
                    let at = page + i * PAGE;
                    let slot = if i == 0 { slot } else if at < region.end { self.entry_or_new(at) } else { break };
                    if i > 0 && unsafe { slot.read_volatile() } != 0 {
                        break;
                    }
                    let Some(frame) = crate::heap::take_frame(RESERVE) else {
                        if i == 0 { return Ok(Step::Hungry) } else { break }
                    };
                    unsafe { core::ptr::write_bytes(frame as *mut u8, 0, PAGE as usize) };
                    unsafe { slot.write_volatile(frame | bits | may_write | if i == 0 { ACCESSED } else { 0 }) };
                    self.resident += 1;
                }
            }
            Kind::Shared { object, offset } => {
                let index = (offset + (page - start)) / PAGE;
                let Some(frame) = object.frame(index)? else { return Ok(Step::Hungry) };
                unsafe { slot.write_volatile(frame | bits | may_write | ACCESSED) };
                self.resident += 1;
            }
            Kind::File { handle, offset, .. } => {
                let at = offset + (page - start);
                let (index, inside) = ((at / CHUNK) as u32, at % CHUNK);
                let Some(offer) = offer.filter(|o| o.index == index && Arc::ptr_eq(&o.handle, handle)) else {
                    return Ok(Step::Need { handle: handle.clone(), index, write: write && region.shared });
                };
                if inside >= offer.length.next_multiple_of(PAGE) {
                    return Err(Fault::Bus);
                }
                let frame = offer.pin.physical() + inside;
                if write && !region.shared {
                    // MAP_PRIVATE: เขียนแล้วเป็นของเราคนเดียว ไฟล์ไม่เปลี่ยน
                    let Some(new) = crate::heap::take_frame(RESERVE) else { return Ok(Step::Hungry) };
                    unsafe { core::ptr::copy_nonoverlapping(frame as *const u8, new as *mut u8, PAGE as usize) };
                    unsafe { slot.write_volatile(new | bits | WRITABLE | ACCESSED) };
                    self.resident += 1;
                    return Ok(Step::Done);
                }
                // ชิ้นนี้อยู่ใน RAM แล้วทั้งชิ้น: วางหน้าข้าง ๆ ให้ด้วย (fault-around)
                let bits = bits | CACHED | if region.shared && offer.write { may_write } else { 0 };
                let first = page - inside.min(page - start);
                let last = (page - inside + offer.length.next_multiple_of(PAGE)).min(region.end);
                for at in (first..last).step_by(PAGE as usize) {
                    let slot = self.entry_or_new(at);
                    if unsafe { slot.read_volatile() } == 0 {
                        let frame = offer.pin.physical() + inside - page + at;
                        unsafe { slot.write_volatile(frame | bits | if at == page { ACCESSED } else { 0 }) };
                        self.use_pin(&offer.pin);
                    }
                }
            }
        }
        Ok(Step::Done)
    }

    // เคอร์เนลกำลังใช้หน้านี้แทนโปรแกรมอยู่แต่มันใช้ไม่ได้จริง (thread อื่นเพิ่ง munmap ไป หรือโปรแกรมให้ที่ที่ห้ามเขียนมา)
    // เอาหน้าทิ้งมาวางให้ทำต่อจนจบ เพราะเคอร์เนลอาจถือกุญแจอยู่ ตายตรงนี้ไม่ได้ ไม่ใส่บิต USER: โปรแกรมเองแตะแล้วยังผิดเหมือนเดิม
    fn sink(&mut self, page: u64) {
        let slot = self.entry_or_new(page);
        let old = swap_entry(slot, sink_page() | PRESENT | WRITABLE);
        tasks::flush_everywhere(self.cr3());
        if old != 0 {
            self.release(old);
        }
    }

    // ---------- fork ----------

    // หน่วยความจำของลูก: ใช้หน้าเดียวกับแม่ทั้งหมด ห้ามเขียนทั้งคู่ ใครเขียนก่อนได้สำเนาตอนนั้น
    pub fn duplicate(&mut self) -> AddressSpace {
        let mut child = if self.has_low() { AddressSpace::with_low(self.base) } else { AddressSpace::new(self.base) };
        child.regions = self.regions.clone();
        child.regions.values().for_each(|r| count_writable(r, 1));
        let list = self.filled(LOW_START, USER_END);
        for &(at, slot) in &list {
            let mut value = unsafe { slot.read_volatile() };
            let frame = value & ADDRESS;
            if value & PRESENT == 0 && value & SWAPPED != 0 {
                crate::swap::share(frame >> 12);
                child.swapped += 1;
            } else if frame == sink_page() {
                continue;
            } else if value & CACHED != 0 {
                if let Some((_, pin)) = self.pin_at(frame) {
                    child.use_pin(&pin);
                }
            } else if frame != zero_page() {
                let shared = self.region_at(at).is_some_and(|(_, r)| r.shared);
                if !shared && value & WRITABLE != 0 {
                    // CPU ของ thread อื่นอาจติดบิตอื่นอยู่พร้อมกัน จึงล้างเฉพาะบิตเดียวในจังหวะเดียว
                    value = atomic(slot).fetch_and(!WRITABLE, Ordering::SeqCst) & !WRITABLE;
                }
                crate::heap::share_frame(frame);
                child.resident += 1;
            }
            // บิต DIRTY ของไฟล์ร่วมเป็นหน้าที่ของแม่ที่จะรายงาน
            unsafe { child.entry_or_new(at).write_volatile(value & !DIRTY) };
        }
        tasks::flush_everywhere(self.cr3());
        child
    }

    // ---------- RAM ใกล้หมด ----------

    // หาหน้าที่ไม่ได้ใช้แล้วเอาออกจาก RAM คืนจำนวนที่เอาออกได้ ไล่ต่อจากครั้งก่อนไปไม่เกิน look หน้า
    fn evict(&mut self, most: usize, look: usize) -> usize {
        let from = self.hand.max(LOW_START);
        let (mut files, mut memory) = (Vec::new(), Vec::new());
        let mut left = look;
        let swap = crate::swap::usage().1 > 0;
        self.hand = self.visit(from, USER_END, |at, slot| {
            left -= 1;
            let value = unsafe { slot.read_volatile() };
            let frame = value & ADDRESS;
            if value & PRESENT != 0 && frame != zero_page() && frame != sink_page() {
                if value & ACCESSED != 0 {
                    atomic(slot).fetch_and(!ACCESSED, Ordering::SeqCst); // ให้โอกาสอีกรอบ
                } else if value & CACHED != 0 || self.region_at(at).is_some_and(|(_, r)| r.shared) {
                    files.push(slot); // หน้าร่วม: ถอดออกจากโปรแกรมนี้ก่อน ตัวเนื้อ swap_out_shared จัดการต่อ
                } else if swap && memory.len() < 64 {
                    memory.push((slot, frame));
                }
            }
            left > 0 && files.len() + memory.len() < most
        });
        if self.hand >= USER_END {
            self.hand = 0;
        }
        let mut done = files.len();
        // หน้าของไฟล์: แค่ถอดออก เนื้ออยู่ใน page cache (fs.rs ทิ้งต่อได้) หรือบนดิสก์
        let values: Vec<u64> = files.into_iter().map(|slot| swap_entry(slot, 0)).collect();
        // หน่วยความจำ: ชี้ไปช่องใน swap ก่อน ให้ทุกคอร์ลืม แล้วค่อยเขียนลงดิสก์ (ตอนนี้ไม่มีใครแก้เนื้อได้แล้ว)
        let mut moved = Vec::new(); // (ช่องในตาราง, ช่อง swap, ค่าเดิม)
        let mut again = Vec::new(); // มีสำเนาใน swap อยู่แล้ว ไม่ต้องเขียน
        if TWIN_COUNT.load(Ordering::SeqCst) > 0 {
            let twins = TWINS.lock();
            memory.retain(|&(slot, frame)| {
                let Some(&place) = twins.slots.get(&frame) else { return true };
                crate::swap::share(place);
                again.push(swap_entry(slot, place << 12 | SWAPPED));
                false
            });
        }
        memory.truncate(crate::swap::free());
        let places = if memory.is_empty() { None } else { crate::swap::take(memory.len()) };
        if let Some(places) = places {
            for ((slot, _), place) in memory.into_iter().zip(places) {
                moved.push((slot, place, swap_entry(slot, place << 12 | SWAPPED)));
            }
        }
        if values.is_empty() && moved.is_empty() && again.is_empty() {
            return 0;
        }
        tasks::flush_everywhere(self.cr3());
        values.into_iter().for_each(|v| self.release(v));
        done += again.len();
        self.resident -= again.len();
        self.swapped += again.len();
        again.into_iter().for_each(|old| drop_page(old & ADDRESS));
        if !moved.is_empty() {
            let pages: Vec<(u64, u64)> = moved.iter().map(|(_, place, old)| (*place, old & ADDRESS)).collect();
            if crate::swap::write(&pages) {
                done += moved.len();
                for (_, place, old) in moved {
                    let frame = old & ADDRESS;
                    if crate::heap::frame_users(frame) > 1 {
                        TWINS.lock().remember(frame, place);
                    }
                    drop_page(frame); // หลังจำเสมอ: ถ้าคนอื่นเลิกใช้ไปพอดี เราเป็นคนสุดท้ายที่เลิกจำให้
                    self.resident -= 1;
                    self.swapped += 1;
                }
            } else {
                // เขียนดิสก์ไม่ได้: คืนที่เดิม
                for (slot, place, old) in moved {
                    unsafe { slot.write_volatile(old) };
                    crate::swap::release(place);
                }
            }
        }
        done
    }

    // หน้าของไฟล์ร่วมที่โปรแกรมเขียนไปแล้ว: บอก fs.rs ว่าต้องบันทึก
    fn report_written(&mut self) {
        let ranges: Vec<(u64, u64)> = self.regions.iter().filter(|(_, r)| is_writable_file(r)).map(|(&s, r)| (s, r.end)).collect();
        let mut chunks: BTreeMap<u64, Arc<Pin>> = BTreeMap::new();
        let mut closed = false;
        for (start, end) in ranges {
            // ปิดสิทธิ์เขียนไปด้วย: เขียนครั้งต่อไปจะ fault มาจองที่บนดิสก์ใหม่ (touch)
            for (_, slot) in self.filled(start, end) {
                let value = unsafe { slot.read_volatile() };
                if value & CACHED != 0 && value & (WRITABLE | DIRTY) != 0 {
                    closed = true;
                    let value = atomic(slot).fetch_and(!(DIRTY | WRITABLE), Ordering::SeqCst);
                    if value & DIRTY != 0 {
                        chunks.extend(self.pin_at(value & ADDRESS));
                    }
                }
            }
        }
        if closed {
            // ให้ทุกคอร์ลืมว่าหน้านี้เคยเขียนได้และ dirty อยู่แล้ว ไม่งั้นการเขียนครั้งต่อไปจะไม่มีใครเห็น
            tasks::flush_everywhere(self.cr3());
            chunks.into_values().for_each(crate::fs::written_by_map);
        }
    }

    // ทั้งช่วงนี้ขอไว้แล้วไหม (ไม่มีช่องว่างตรงกลาง)
    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        while at < end {
            match self.region_at(at) {
                Some((_, r)) => at = r.end,
                None => return false,
            }
        }
        true
    }

    // mincore: หน้าไหนอยู่ใน RAM ตอนนี้ (1 = อยู่) None = มีช่วงที่ไม่ได้ขอไว้
    pub fn resident(&self, start: u64, end: u64) -> Option<Vec<u8>> {
        if !self.covers(start, end) {
            return None;
        }
        let mut out = alloc::vec![0u8; ((end - start) / 4096) as usize];
        for (page, slot) in self.filled(start, end) {
            // หน้าที่ปิดสิทธิ์ไว้ (PARKED) ยังอยู่ใน RAM ที่ไปอยู่ใน swap แล้วไม่นับ
            let value = atomic(slot).load(Ordering::Relaxed);
            out[((page - start) / 4096) as usize] = (value & PRESENT != 0 || value & SWAPPED == 0) as u8;
        }
        Some(out)
    }

    // ข้อความแบบ /proc/self/maps
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for (start, r) in &self.regions {
            let has = |bit, c| if r.allowed & bit != 0 { c } else { '-' };
            let (offset, name) = match &r.kind {
                Kind::File { offset, name, .. } => (*offset, alloc::format!("/{}", name)),
                Kind::Memory if r.stack => (0, String::from("[stack]")),
                _ => (0, String::new()),
            };
            out.push_str(&alloc::format!("{:x}-{:x} {}{}{}{} {:08x} 00:00 0 {}\n", start, r.end, has(READ, 'r'), has(WRITE, 'w'), has(EXEC, 'x'), if r.shared { 's' } else { 'p' }, offset, name));
        }
        out
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        // ไม่มีคอร์ไหนใช้ตารางนี้แล้ว (thread สุดท้ายจบและสลับออกไปแล้ว)
        for (_, slot) in self.filled(LOW_START, USER_END) {
            self.release(swap_entry(slot, 0));
        }
        self.regions.values().for_each(|r| count_writable(r, -1));
        if self.low.is_some() {
            low_programs.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn atomic(slot: *mut u64) -> &'static AtomicU64 {
    // SAFETY: ช่องในตารางหน้าที่ผู้เรียกถือกุญแจ memory อยู่ CPU แก้บิต A/D พร้อมกันได้ จึงต้อง atomic
    unsafe { AtomicU64::from_ptr(slot) }
}

fn swap_entry(slot: *mut u64, new: u64) -> u64 {
    atomic(slot).swap(new, Ordering::SeqCst)
}

fn is_writable_file(r: &Region) -> bool {
    r.shared && r.allowed & WRITE != 0 && matches!(r.kind, Kind::File { .. })
}

fn count_writable(r: &Region, change: isize) {
    if is_writable_file(r) {
        WRITABLE_FILES.fetch_add(change as usize, Ordering::Relaxed);
    }
}

// save() เรียกก่อนบันทึก: มีอะไรถูกเขียนผ่าน mmap บ้าง
pub fn collect_written() {
    if WRITABLE_FILES.load(Ordering::Relaxed) > 0 {
        spaces().into_iter().for_each(|s| s.with(|m| m.report_written()));
    }
}

// ---------- ความสามารถของ CPU ----------

static NX: AtomicBool = AtomicBool::new(false);

fn can_forbid_execute() -> bool {
    NX.load(Ordering::Relaxed)
}

// ทุกคอร์เรียก (คอร์แรกตอนบูต): เปิดสิ่งที่การแยกสิทธิ์ต้องใช้
pub fn init_cpu() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    unsafe {
        // CR0.WP: เคอร์เนลเองก็เขียนหน้าที่ห้ามเขียนไม่ได้ (ไม่งั้น copy-on-write ไม่ทำงานตอนเคอร์เนลเขียนให้โปรแกรม)
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 |= 1 << 16;
        core::arch::asm!("mov cr0, {}", in(reg) cr0, options(nostack, preserves_flags));
        // SMEP: เคอร์เนลรันโค้ดในหน้าของโปรแกรมไม่ได้ ช่องโหว่ยอดนิยมจึงใช้ไม่ได้
        if __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & 1 << 7 != 0 {
            let mut cr4: u64;
            core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
            cr4 |= 1 << 20;
            core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
        }
        // SMAP: เคอร์เนลแตะแรมของโปรแกรมไม่ได้ ยกเว้นช่วงที่ตั้งใจเปิดประตู (UserBytes)
        if __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & 1 << 20 != 0 {
            let mut cr4: u64;
            core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
            core::arch::asm!("mov cr4, {}", in(reg) cr4 | 1 << 21, options(nostack, preserves_flags));
            (&raw mut use_smap).write_volatile(1);
        }
        if __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & 1 << 20 != 0 {
            crate::apic::write_msr(0xC000_0080, crate::apic::read_msr(0xC000_0080) | 1 << 11); // EFER.NXE
            NX.store(true, Ordering::Relaxed);
        }
    }
}

// ก่อนส่งเครื่องให้เคอร์เนลรุ่นอื่น (takeover.rs): รุ่นเก่าไม่รู้จักประตู จะแตะแรมของโปรแกรมไม่ได้เลย
pub fn smap_off() {
    unsafe {
        (&raw mut use_smap).write_volatile(0);
        let mut cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mov cr4, {}", in(reg) cr4 & !(1 << 21), options(nostack, preserves_flags));
    }
}

// ---------- เคอร์เนลใช้หน่วยความจำของโปรแกรม ----------

#[no_mangle]
#[allow(non_upper_case_globals)]
static mut use_smap: u8 = 0; // interrupts.rs อ่านใน assembly

pub fn smap() -> bool {
    unsafe { (&raw const use_smap).read_volatile() != 0 }
}

pub const DOOR: u64 = 1 << 18; // บิต AC ใน rflags: 1 = ประตูเปิด (คำสั่ง stac/clac เปิด/ปิด)

// แรมของโปรแกรมที่เคอร์เนลกำลังใช้: ใช้เหมือน &mut [u8] ธรรมดา
// แนวคิด: ประตูเปิดตั้งแต่ได้ค่านี้มาจนตัวแปรหมดอายุ (Drop) โค้ดส่วนอื่นที่แตะแรมของโปรแกรมโดยไม่ได้ขอ = page fault ทันที
// ประตูเป็นบิตใน rflags ซึ่งเก็บแยกทุกงาน งานอื่นที่ได้ CPU ระหว่างนี้จึงยังปิดอยู่
// ถือพร้อมกันได้หลายก้อน จึงต้องนับ (ช่องนับอยู่ท้าย stack ของงาน ดู tasks::stack_word)
pub struct UserBytes {
    at: *mut u8,
    len: usize,
}

impl UserBytes {
    pub fn empty() -> UserBytes {
        // SAFETY: ยาว 0 ไม่มีไบต์ให้แตะ (pointer ต้องไม่เป็น null ตามกฎของ slice)
        unsafe { UserBytes::new(1, 0) }
    }

    // SAFETY: คนเรียกตรวจแล้วว่าทั้งช่วงเป็นของโปรแกรมที่กำลังรัน
    pub unsafe fn new(address: u64, length: u64) -> UserBytes {
        *tasks::stack_word() += 1;
        if smap() {
            core::arch::asm!("stac", options(nostack));
        }
        UserBytes { at: view(address) as *mut u8, len: length as usize }
    }
}

// เริ่มงานใหม่จากโปรแกรม: ครั้งก่อนอาจจบกลางทาง (exec, exit) โดยตัวนับยังไม่กลับเป็น 0
pub fn shut_door() {
    unsafe { *tasks::stack_word() = 0 }; // บิต AC ปิดมาแล้วจาก rflags ที่ process.rs ตั้ง
}

impl Drop for UserBytes {
    fn drop(&mut self) {
        unsafe {
            let count = tasks::stack_word();
            *count -= 1;
            if *count == 0 && smap() {
                core::arch::asm!("clac", options(nostack));
            }
        }
    }
}

// Deref = ให้ค่านี้ใช้แทน [u8] ได้เลย เช่น bytes.len(), &bytes[..4]
impl core::ops::Deref for UserBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.at, self.len) }
    }
}

impl core::ops::DerefMut for UserBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.at, self.len) }
    }
}

// ช่วงที่อยู่นี้อยู่ในพื้นที่ของโปรแกรมไหม (ไม่ได้เช็กว่ามีของจริง)
pub fn in_user(address: u64, length: u64) -> bool {
    address.checked_add(length).is_some_and(|end| address >= USER_BASE && end <= USER_END || address >= LOW_START && end <= LOW_END)
}

// ช่องในตารางหน้าของ address ตามที่ CPU เห็นตอนนี้ (อ่านจาก cr3 ตรง ๆ ไม่ใช้กุญแจ)
fn live_entry(address: u64) -> u64 {
    let address = view(address);
    let cr3: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)) };
    let mut table = (cr3 & ADDRESS) as *const u64;
    for shift in [39, 30, 21] {
        let value = unsafe { table.add((address >> shift & 0x1FF) as usize).read_volatile() };
        if value & PRESENT == 0 {
            return 0;
        }
        table = (value & ADDRESS) as *const u64;
    }
    unsafe { table.add((address >> 12 & 0x1FF) as usize).read_volatile() }
}

// ให้ทุกหน้าในช่วงนี้พร้อมใช้ (ของโปรแกรมที่กำลังรัน) ผิด = โปรแกรมส่งที่อยู่ที่ใช้ไม่ได้มา
pub fn fault_in(address: u64, length: u64, write: bool) -> Result<(), Fault> {
    if length == 0 {
        return Ok(());
    }
    if !in_user(address, length) {
        return Err(Fault::Segment);
    }
    let mut space = None;
    let wanted = PRESENT | USER | if write { WRITABLE } else { 0 };
    for page in (address & !(PAGE - 1)..address + length).step_by(PAGE as usize) {
        if live_entry(page) & wanted != wanted {
            if space.is_none() {
                space = tasks::current_space();
            }
            space.as_ref().ok_or(Fault::Segment)?.resolve(page, write, false, false)?;
        }
    }
    Ok(())
}

// อ่านเลข 4 ไบต์ของโปรแกรมที่กำลังรันโดยไม่มีทาง page fault (ใช้ตอนปิด interrupt) None = หน้านั้นไม่อยู่ใน RAM ตอนนี้
// ปลอดภัยเพราะใครจะเอาหน้านี้ไปต้องรอให้คอร์เรารับ interrupt "ลืมตารางเก่า" ก่อน ซึ่งเราปิดรับอยู่
pub fn peek(address: u64) -> Option<u32> {
    let value = live_entry(address);
    (value & (PRESENT | USER) == PRESENT | USER).then(|| unsafe { (((value & ADDRESS) + address % PAGE) as *const u32).read_volatile() })
}

// เขียนเลข 4 ไบต์ลงโปรแกรมที่กำลังรัน (เลข thread, บอกว่า thread จบ) คืน false = ที่อยู่ใช้ไม่ได้
pub fn poke(address: u64, value: u32) -> bool {
    let Some(space) = tasks::current_space() else { return false };
    if address % 4 != 0 || !in_user(address, 4) {
        return false;
    }
    let Ok(_) = space.resolve(address, true, false, false) else { return false };
    loop {
        // ถือกุญแจ memory ระหว่างเขียน: หน้านี้ถูกเอาไปที่อื่นไม่ได้
        let done = space.with(|m| {
            let entry = m.entry(address).map_or(0, |e| unsafe { e.read_volatile() });
            if entry & (PRESENT | WRITABLE) != PRESENT | WRITABLE {
                return false;
            }
            unsafe { (((entry & ADDRESS) + address % PAGE) as *mut u32).write_volatile(value) };
            atomic(m.entry_or_new(address)).fetch_or(DIRTY | ACCESSED, Ordering::SeqCst);
            true
        });
        if done {
            return true;
        }
        if space.resolve(address, true, false, false).is_err() {
            return false;
        }
    }
}

// กุญแจของ futex: หน่วยความจำส่วนตัว = (โปรแกรมนี้, ที่อยู่) หน่วยความจำร่วม = สิ่งเดียวกันไม่ว่าแต่ละโปรแกรมจะวางไว้ที่ไหน
pub fn futex_key(address: u64, private: bool) -> (u32, u64) {
    let own = (tasks::current_process(), address);
    if private {
        return own;
    }
    let Some(space) = tasks::current_space() else { return own };
    space.with(|m| match m.region_at(address) {
        Some((start, r)) if r.shared => match &r.kind {
            Kind::File { handle, offset, .. } => (0, handle.number().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (offset + address - start)),
            Kind::Shared { object, offset } => (0, Arc::as_ptr(object) as u64 ^ (offset + address - start).rotate_left(40)),
            Kind::Memory => own,
        },
        _ => own,
    })
}

// page fault ระหว่างที่เคอร์เนลใช้หน่วยความจำของโปรแกรมอยู่ (เรียกบน stack ของงานเอง interrupt เปิดแล้ว)
pub fn kernel_fault(address: u64, write: bool) {
    let Some(space) = tasks::current_space() else { return };
    if space.resolve(address, write, false, false).is_err() {
        space.with(|m| m.sink(address & !(PAGE - 1)));
        crate::linux::bad_memory(); // โปรแกรมจะถูกปิดเมื่อ system call นี้จบ
    }
}

// ---------- เก็บ RAM คืน ----------

static FAILED: AtomicUsize = AtomicUsize::new(0); // โปรแกรมขอแล้ว reclaim ไม่สำเร็จติดกันกี่ครั้ง
static RECLAIMING: SpinLock<()> = SpinLock::new(());

// ให้มี RAM ว่างเพิ่มอย่างน้อย want ไบต์ (เท่าที่ทำได้) คืน true = ได้
// ห้ามเรียกขณะถือกุญแจ FS หรือ memory
pub fn reclaim(want: usize) -> bool {
    let _one = RECLAIMING.lock();
    let goal = (crate::heap::free_bytes() + want).min(crate::heap::size() / 2);
    // 1) เนื้อไฟล์ที่ไม่มีใครวางไว้: ทิ้งได้ทันที อ่านใหม่ได้
    if crate::fs::shrink(goal) && (crate::swap::free() > 256 || crate::heap::free_bytes() > crate::heap::size() / 24 + 2 * RESERVE) {
        return true;
    }
    // 2) หน้าในโปรแกรม ไล่จากโปรแกรมใหญ่ก่อน รอบแรก ๆ ส่วนใหญ่เป็นการล้างบิต ACCESSED
    trim_twins();
    let mut list = spaces();
    list.sort_by_cached_key(|s| core::cmp::Reverse(s.pages.load(Ordering::Relaxed))); // จำค่าไว้: ตัวเลขเปลี่ยนระหว่างเรียงได้
    for _ in 0..4 {
        for space in &list {
            // หนึ่งรอบ = ดูทุกหน้าของโปรแกรมนี้หนึ่งครั้ง ทีละ 512 หน้า (ถือกุญแจไม่นาน)
            let mut left = space.pages.load(Ordering::Relaxed) + 512;
            while left > 0 && crate::heap::free_bytes() < goal {
                space.with(|m| m.evict(64, 512));
                left = left.saturating_sub(512);
            }
        }
        swap_out_shared(goal);
        if crate::fs::shrink(goal) || crate::fs::save_pending() && crate::fs::shrink(goal) {
            // swap เต็ม และที่ได้คืนมามีแต่โค้ดที่กำลังจะถูกอ่านกลับทันที: เดินต่อไม่ได้จริง (วนอ่านดิสก์ไม่จบ) ถือว่าหมด
            let left = crate::heap::free_bytes() + crate::fs::FS.lock().cached_bytes();
            return crate::swap::free() > 256 || left > crate::heap::size() / 24 + 2 * RESERVE;
        }
    }
    false
}

// ---------- RAM ไปอยู่ที่ไหน (Task Manager และคำสั่ง free) ----------

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub total: usize,
    pub programs: usize, // เนื้อของโปรแกรม
    pub files: usize,    // เนื้อไฟล์ที่จำไว้ ทิ้งได้เมื่อมีคนต้องใช้
    pub system: usize,   // เคอร์เนล หน้าจอ และที่เหลือ
    pub free: usize,
    pub swap: (usize, usize), // (ใช้, ทั้งหมด) ไบต์
    pub moved: (u64, u64),    // ไบต์ที่ (อ่านกลับ, เขียนออก) ตั้งแต่เปิดเครื่อง
}

impl Usage {
    pub fn available(&self) -> usize {
        self.free + self.files
    }

    // แรมตึงแค่ไหน 0-100: ส่วนที่คืนให้ใครไม่ได้ทันที
    pub fn pressure(&self) -> u32 {
        100 - (self.available() as u64 * 100 / self.total.max(1) as u64).min(100) as u32
    }
}

// การนับเนื้อไฟล์ต้องไล่ทุกไฟล์และถือกุญแจ FS จึงให้ keeper นับไว้ให้ คนถาม (desktop) ไม่ต้องรอใคร
static FILES: AtomicUsize = AtomicUsize::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0); // มีคนถามล่าสุดเมื่อ tick ไหน (ไม่มีใครดู = ไม่ต้องนับ)

pub fn usage() -> Usage {
    ASKED.store(crate::pic::ticks().max(1), Ordering::Relaxed);
    let heap = crate::heap::stats();
    let programs = crate::heap::frame_bytes().min(heap.used);
    let files = FILES.load(Ordering::Relaxed).min(heap.used - programs);
    let (used, total) = crate::swap::usage();
    let moved = crate::swap::moved();
    Usage {
        total: heap.size,
        programs,
        files,
        system: heap.used - programs - files,
        free: heap.size - heap.used,
        swap: (used * PAGE as usize, total * PAGE as usize),
        moved: (moved.0 * PAGE, moved.1 * PAGE),
    }
}

// ก่อนสร้างงานใหม่: ต้องมีที่ติดกันพอสำหรับ stack ของเคอร์เนล (RAM ใกล้เต็ม = เก็บคืนก่อน ไม่ใช่บอกว่า fork ไม่ได้)
pub fn room_for_task(stack: usize) {
    for _ in 0..4 {
        let (free, largest) = crate::heap::room();
        if free > RESERVE + 8 * stack && largest >= stack {
            break;
        }
        reclaim(16 << 20);
    }
}

// งานเบื้องหลัง: เก็บ RAM คืนก่อนที่ใครจะต้องรอ (kswapd ของ Linux)
pub fn keeper() -> ! {
    let mut swap_wanted = true;
    let mut counted = 0;
    loop {
        let (now, asked) = (crate::pic::ticks(), ASKED.load(Ordering::Relaxed));
        if asked != 0 && now < asked + 3 * crate::pic::TIMER_HZ && now >= counted + crate::pic::TIMER_HZ / 2 {
            counted = now;
            let bytes = crate::fs::FS.lock().cached_bytes();
            FILES.store(bytes, Ordering::Relaxed);
        }
        // ดิสก์ที่เข้ารหัสพร้อมใช้หลังใส่รหัสผ่าน จึงลองจนกว่าจะพร้อม
        if swap_wanted && crate::storage::ready() {
            swap_wanted = false;
            crate::fs::start_swap();
        }
        let size = crate::heap::size();
        let low = (size / 16).max(3 * RESERVE).min(size / 4);
        if crate::heap::free_bytes() < low {
            tasks::reap();
            reclaim(low / 2);
        }
        crate::linux::tidy();
        tasks::sleep(5);
    }
}

// เอาทุกหน้าใน swap กลับเข้า RAM (ก่อนเลิกใช้ swap)
pub fn bring_back() -> bool {
    let done = spaces().iter().all(|space| {
        let list = space.with(|m| {
            let mut list = Vec::new();
            m.visit(LOW_START, USER_END, |at, slot| {
                let value = unsafe { slot.read_volatile() };
                if value & PRESENT == 0 && value & SWAPPED != 0 {
                    list.push(at);
                }
                true
            });
            list
        });
        list.into_iter().all(|at| crate::heap::free_bytes() > 4 * RESERVE && space.resolve(at, false, false, true).is_ok())
    });
    let mut twins = TWINS.lock();
    while let Some(&frame) = twins.slots.keys().next() {
        twins.forget(frame);
    }
    done
}

pub static NOTICE: SpinLock<Option<String>> = SpinLock::new(None); // ข้อความให้ desktop แสดง

// RAM และ swap หมดทั้งคู่: ปิดโปรแกรมที่ใช้มากที่สุดหนึ่งตัว (OOM killer) คืน false = ไม่มีใครให้ปิด หรือตัวที่ต้องปิดคือเราเอง
fn end_biggest() -> bool {
    let Some((pid, name, pages)) = tasks::biggest_program() else { return false };
    serial_println!("memory: out of memory, stopping {} (pid {}, {} MB)", name, pid, pages >> 8);
    *NOTICE.lock() = Some(alloc::format!("Out of memory: {} was stopped", name));
    crate::linux::killed_for_memory(pid);
    let _ = tasks::stop(pid);
    if pid == tasks::current_process() {
        return false;
    }
    // รอให้มันจบและคืน RAM จริง
    for _ in 0..200 {
        if tasks::should_stop() {
            return true;
        }
        tasks::reap();
        if !tasks::alive(pid) {
            tasks::sleep(1);
            tasks::reap();
            break;
        }
        tasks::sleep(1);
    }
    true
}
