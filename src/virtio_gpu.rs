// virtio_gpu.rs — ไดรเวอร์การ์ดจอ virtio (การ์ดจอของเครื่องเสมือน เช่น QEMU)
//
// แนวคิด OS:
// - การ์ดจอแบบเก่า (VBE) ให้หน่วยความจำจอมาก้อนหนึ่ง OS เขียนสีลงไปทีละจุด การ์ดไม่รู้ว่าเราวาดถึงไหนแล้ว
//   ภาพจึงขึ้นจอทั้งที่วาดไม่เสร็จได้ (tearing) และเครื่องเสมือนต้องคอยแอบดูว่าส่วนไหนเปลี่ยน
// - การ์ดจอสมัยใหม่รับ "คำสั่ง" ผ่านคิว (virtio.rs):
//     สร้างภาพ (resource) ในการ์ด → บอกว่าต้นฉบับอยู่ที่ RAM ตรงไหน (backing)
//     → "ดึงส่วนนี้ไป" (transfer) → "ขึ้นจอได้" (flush)
//   ต้นฉบับคือ back buffer ที่เราวาดอยู่แล้ว CPU ของเราจึงไม่ต้องก๊อปขึ้นจอเอง และจอเปลี่ยนเมื่อสั่งเท่านั้น
// - จอแต่ละใบ (scanout) เลือกแสดงส่วนไหนของภาพก็ได้: ภาพกว้างใบเดียวแบ่งให้สองจอ = หลายจอ
// - ลูกศรเมาส์เป็นภาพเล็กอีกชั้นที่การ์ดวาดทับให้เอง (hardware cursor) ขยับโดยไม่ต้องวาดฉากใหม่
// - สั่งแล้วไม่รอ: การ์ดทำไปขณะที่ CPU ทำอย่างอื่น แต่ก่อนวาดเฟรมถัดไปต้องแน่ใจว่าการ์ดอ่านของเก่าเสร็จแล้ว (settle)
// - เลิกใช้จอที่สองบนการ์ด 3D ห้ามสั่ง "จอนี้ไม่แสดงอะไร": QEMU ล้มทั้งตัว (มันทิ้งหน้าต่างก่อน แล้วยังวาดลงหน้าต่างนั้นอีก:
//   "surface_gl_create_texture: assertion failed") เราจึงให้จอนั้นแสดงป้ายเล็ก ๆ แทน แล้ว run.ps1 ซ่อนหน้าต่างขนาดเท่าป้าย
// - การ์ดไม่ตอบ: รีเซ็ตมัน แล้วกลับไปใช้หน่วยความจำจอแบบเดิมที่ได้ตอนบูต (virtio-vga มีทั้งสองแบบในตัว)
//
// สเปก: OASIS VIRTIO 1.2 หัวข้อ "GPU Device"

use crate::gfx::Rect;
use crate::spin::SpinLock;
use crate::virtio::{Piece, Queue, Virtio, VENDOR};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const DEVICE: u16 = 0x1050; // 0x1040 + ชนิด 16
const FEATURE_3D: u64 = 1 << 0;

// คำสั่ง
const GET_DISPLAY_INFO: u32 = 0x100;
const CREATE_2D: u32 = 0x101;
const UNREF: u32 = 0x102;
const SET_SCANOUT: u32 = 0x103;
const FLUSH: u32 = 0x104;
const TRANSFER_2D: u32 = 0x105;
const ATTACH_BACKING: u32 = 0x106;
const DETACH_BACKING: u32 = 0x107;
const UPDATE_CURSOR: u32 = 0x300;
const MOVE_CURSOR: u32 = 0x301;
const FIRST_ERROR: u32 = 0x1200;

// การเรียงสีในหน่วยความจำ: น้ำเงิน เขียว แดง (= 0x00RRGGBB เมื่ออ่านเป็นเลข 32 บิต)
const BGRA: u32 = 1;
const BGRX: u32 = 2;

pub const POINTER_SIZE: usize = 64; // ลูกศรของการ์ดเป็นภาพ 64 x 64 เสมอ
const MOST_OUTPUTS: usize = 16;

const NOTHING: Rect = Rect::new(0, 0, 0, 0);

const SLOTS: usize = 24;
const REQUEST: usize = 128;

#[repr(C, align(64))]
struct Slot {
    request: [u8; REQUEST],
    reply: [u8; 64],
}

struct Gpu {
    virtio: Virtio,
    control: Queue,
    cursor: Queue,
    slots: Box<[Slot; SLOTS]>,
    free: u32,             // บิตละช่อง 1 = ว่าง
    owner: [u8; 64],       // หัวโซ่ → ช่อง (0xFF = คำสั่งที่คนเรียกยืนรอเอง)
    moving: u32,           // บิตละช่อง: คำสั่ง transfer ที่การ์ดยังอ่าน RAM อยู่
    answered: Option<u16>, // หัวโซ่ของคำสั่งแบบยืนรอที่เพิ่งเสร็จ
    pointers: Box<[[u8; 56]; 16]>,
    outputs: usize,
    last_resource: u32,
    shown: u32,         // ภาพที่เป็นฉาก (0 = ยังไม่มี)
    old: Option<u32>,   // เพิ่งสร้างฉากใหม่: ฉากก่อนหน้าที่จอยังแสดงอยู่ รอภาพแรกครบก่อนค่อยสลับ
    places: Vec<Rect>,  // จอแต่ละใบแสดงส่วนไหนของฉาก
    changed: Rect,      // ส่วนที่ส่งไปแล้วรอสั่งขึ้นจอ
    pointer: Option<(u32, Vec<u32>)>, // ภาพลูกศร
    used: u32,                        // บิตละจอ: เคยแสดงฉากแล้ว
    note: Option<(u32, Vec<u32>)>,    // ป้าย "ไม่ได้ใช้จอนี้"
    errors: u32,
}

// ขนาดของป้าย: run.ps1 รู้จักหน้าต่างที่ต้องซ่อนจากสัดส่วน 4:1 นี้ เปลี่ยนต้องเปลี่ยนทั้งสองที่
const NOTE: Rect = Rect::new(0, 0, 480, 120);
static PARKED: AtomicBool = AtomicBool::new(false); // จอที่สองกำลังแสดงป้ายอยู่

static GPU: SpinLock<Option<Gpu>> = SpinLock::new(None);
static ALIVE: AtomicBool = AtomicBool::new(false);
static STATUS_AT: AtomicUsize = AtomicUsize::new(0); // ให้ทางฉุกเฉินรีเซ็ตได้โดยไม่ต้องใช้กุญแจ
static FRAMES: AtomicU64 = AtomicU64::new(0);
static COMMANDS: AtomicU64 = AtomicU64::new(0);
static WAITED: AtomicU64 = AtomicU64::new(0); // เวลารวมที่รอการ์ดก่อนวาดเฟรมถัดไป (รอบของ TSC)
static WORST: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU32 = AtomicU32::new(0);

// ประกอบคำสั่ง: หัว 24 ไบต์ (ชนิดอยู่ช่องแรก) แล้วตามด้วยเลข 32 บิตเรียงกัน
fn command(kind: u32, words: &[u32]) -> ([u8; REQUEST], usize) {
    let mut out = [0; REQUEST];
    out[..4].copy_from_slice(&kind.to_le_bytes());
    for (i, w) in words.iter().enumerate() {
        out[24 + i * 4..28 + i * 4].copy_from_slice(&w.to_le_bytes());
    }
    (out, 24 + words.len() * 4)
}

// คำสั่งที่การ์ดต้องอ่าน RAM ของเราเพิ่ม (นอกจากตัวคำสั่งเอง)
const TRANSFER_3D: u32 = 0x205;
const SUBMIT_3D: u32 = 0x207;
pub const CONTEXT: u32 = 1; // context 3D ของเคอร์เนล (มีอันเดียว)

fn rect_words(r: Rect) -> [u32; 4] {
    [r.x as u32, r.y as u32, r.w as u32, r.h as u32]
}

fn word(reply: &[u8], at: usize) -> u32 {
    reply.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

// การ์ดเงียบเกิน 3 วินาที
#[derive(Debug)]
pub struct Silent;

impl Gpu {
    fn open() -> Option<Gpu> {
        let device = crate::pci::find(VENDOR, DEVICE)?;
        let virtio = Virtio::open(&device, FEATURE_3D)?;
        STATUS_AT.store(virtio.status_address(), Ordering::Release);
        let (Some(control), Some(cursor)) = (virtio.queue(0), virtio.queue(1)) else {
            virtio.reset();
            return None;
        };
        virtio.start();
        let outputs = (virtio.config32(8) as usize).clamp(1, MOST_OUTPUTS);
        Some(Gpu {
            virtio,
            control,
            cursor,
            slots: crate::ahci::zeroed_box(),
            free: (1 << SLOTS) - 1,
            owner: [0xFF; 64],
            moving: 0,
            answered: None,
            pointers: crate::ahci::zeroed_box(),
            outputs,
            last_resource: 0,
            shown: 0,
            old: None,
            places: Vec::new(),
            changed: NOTHING,
            pointer: None,
            used: 0,
            note: None,
            errors: 0,
        })
    }

    // เก็บคำสั่งที่เสร็จแล้ว
    fn collect(&mut self) {
        while let Some((head, _)) = self.control.take() {
            let slot = core::mem::replace(&mut self.owner[head as usize], 0xFF) as usize;
            if slot >= SLOTS {
                self.answered = Some(head);
                continue;
            }
            let answer = unsafe { core::ptr::read_volatile(self.slots[slot].reply.as_ptr() as *const u32) };
            if answer >= FIRST_ERROR {
                self.errors += 1;
                ERRORS.store(self.errors, Ordering::Relaxed);
                if self.errors <= 5 {
                    serial_println!("virtio-gpu: command {:#x} failed: {:#x}", word(&self.slots[slot].request, 0), answer);
                }
            }
            self.free |= 1 << slot;
            self.moving &= !(1 << slot);
        }
    }

    // รอจนเงื่อนไขเป็นจริง: ปกติไม่กี่สิบไมโครวินาที จึงวนดูก่อน นานกว่านั้นยก CPU ให้งานอื่น
    fn wait(&mut self, mut done: impl FnMut(&mut Gpu) -> bool) -> Result<(), Silent> {
        let start = crate::pic::ticks();
        for i in 0u64.. {
            self.collect();
            if done(self) {
                return Ok(());
            }
            if i > 5000 {
                crate::tasks::relax();
            } else {
                core::hint::spin_loop();
            }
            let passed = crate::pic::ticks() - start;
            // ตอนบูตนาฬิกายังไม่เดิน: นับรอบแทน
            if passed > 3 * crate::pic::TIMER_HZ || passed == 0 && i > 100_000_000 {
                break;
            }
        }
        Err(Silent)
    }

    // สั่งแล้วไม่รอ (ยังไม่กดกริ่งด้วย: รวมหลายคำสั่งแล้วกดทีเดียว)
    fn post(&mut self, kind: u32, words: &[u32]) -> Result<(), Silent> {
        self.post_with(kind, words, None)
    }

    // payload = ข้อมูลก้อนใหญ่ที่ตามหลังคำสั่ง: คนเรียกห้ามแก้หรือคืนจนกว่า settle จะบอกว่าเสร็จ
    fn post_with(&mut self, kind: u32, words: &[u32], payload: Option<(u64, u32)>) -> Result<(), Silent> {
        if self.free == 0 || self.control.size() < SLOTS * 2 {
            self.control.ring();
            self.wait(|g| g.free != 0)?;
        }
        let i = self.free.trailing_zeros() as usize;
        let (mut request, length) = command(kind, words);
        if kind >= 0x200 {
            request[16..20].copy_from_slice(&CONTEXT.to_le_bytes());
        }
        let slot = &mut self.slots[i];
        slot.request = request;
        slot.reply = [0; 64];
        let first = Piece { address: slot.request.as_ptr() as u64, length: length as u32, reply: false };
        let last = Piece { address: slot.reply.as_ptr() as u64, length: 24, reply: true };
        let (address, size) = payload.unwrap_or((0, 0));
        let three = [first, Piece { address, length: size, reply: false }, last];
        let two = [first, last];
        let pieces: &[Piece] = if payload.is_some() { &three } else { &two };
        let mut head = self.control.put(pieces);
        if head.is_none() {
            // คิวของการ์ดเล็กกว่าจำนวนช่องของเรา: รอให้มีที่
            self.control.ring();
            self.wait(|g| {
                head = g.control.put(pieces);
                head.is_some()
            })?;
        }
        self.owner[head.unwrap() as usize] = i as u8;
        self.free &= !(1 << i);
        if matches!(kind, TRANSFER_2D | TRANSFER_3D | SUBMIT_3D) {
            self.moving |= 1 << i;
        }
        COMMANDS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    // สั่งแล้วรอคำตอบ (ตอนตั้งค่า ไม่ใช่ตอนวาด)
    fn call(&mut self, request: &[u8], payload: Option<(u64, u32)>, reply_length: usize) -> Result<Vec<u8>, Silent> {
        let mut reply = alloc::vec![0u8; reply_length.max(24)];
        let request = request.to_vec(); // ต้องอยู่ที่เดิมจนการ์ดอ่านเสร็จ
        let mut pieces = alloc::vec![Piece { address: request.as_ptr() as u64, length: request.len() as u32, reply: false }];
        if let Some((address, length)) = payload {
            pieces.push(Piece { address, length, reply: false });
        }
        pieces.push(Piece { address: reply.as_mut_ptr() as u64, length: reply.len() as u32, reply: true });
        let mut head = None;
        self.wait(|g| {
            head = g.control.put(&pieces);
            head.is_some()
        })?;
        self.owner[head.unwrap() as usize] = 0xFF;
        self.answered = None;
        self.control.ring();
        COMMANDS.fetch_add(1, Ordering::Relaxed);
        if self.wait(|g| g.answered == head).is_err() {
            // การ์ดยังอาจเขียนลงก้อนเหล่านี้: ห้ามคืนหน่วยความจำจนกว่าจะรีเซ็ตมันแล้ว
            self.virtio.reset();
            return Err(Silent);
        }
        Ok(reply)
    }

    // คำสั่งสั้นที่ตอบแค่ "สำเร็จ/ไม่สำเร็จ"
    fn ask(&mut self, kind: u32, words: &[u32]) -> Result<bool, Silent> {
        let (request, length) = command(kind, words);
        Ok(word(&self.call(&request[..length], None, 24)?, 0) < FIRST_ERROR)
    }

    // สร้างภาพในการ์ดที่ใช้ RAM ช่วงนี้เป็นต้นฉบับ
    fn create(&mut self, format: u32, width: usize, height: usize, base: u64, bytes: usize) -> Result<Option<u32>, Silent> {
        self.last_resource += 1;
        let id = self.last_resource;
        if !self.ask(CREATE_2D, &[id, format, width as u32, height as u32])? {
            return Ok(None);
        }
        // ก้อนต้นฉบับ: RAM ของเคอร์เนลติดกันอยู่แล้ว บอกช่วงเดียวจบ
        if !self.ask(ATTACH_BACKING, &[id, 1, base as u32, (base >> 32) as u32, bytes as u32, 0])? {
            self.ask(UNREF, &[id, 0])?;
            return Ok(None);
        }
        Ok(Some(id))
    }

    fn displays(&mut self) -> Result<Vec<Option<(usize, usize)>>, Silent> {
        let (request, length) = command(GET_DISPLAY_INFO, &[]);
        let reply = self.call(&request[..length], None, 24 + 24 * MOST_OUTPUTS)?;
        Ok((0..self.outputs)
            .map(|i| {
                let at = 24 + 24 * i;
                let (w, h, on) = (word(&reply, at + 8), word(&reply, at + 12), word(&reply, at + 16));
                (on != 0 && w > 0 && h > 0).then_some((w as usize, h as usize))
            })
            .collect())
    }

    // จอที่เคยใช้กำลังจะไม่ได้ใช้: เตรียมป้ายไว้ให้มัน (ทำครั้งเดียว ใช้ภาพเดิมตลอดไป)
    fn prepare_note(&mut self, places: usize) -> Result<(), Silent> {
        let leaving = self.used >> places != 0;
        if !leaving || self.note.is_some() || self.virtio.features & FEATURE_3D == 0 {
            return Ok(());
        }
        let mut pixels = alloc::vec![0u32; (NOTE.w * NOTE.h) as usize];
        let format = crate::gfx::PixelFormat { red_shift: 16, green_shift: 8, blue_shift: 0 };
        let mut c = crate::gfx::Canvas::part(&mut pixels, NOTE, NOTE.w as usize, format);
        c.fill_rect(NOTE, crate::gfx::Rgb(30, 30, 34));
        c.draw_text(24, 34, "My Rust OS is not using this display.", crate::gfx::Rgb(236, 236, 240));
        c.draw_text(24, 62, "Minimize this window. Closing it turns the computer off.", crate::gfx::Rgb(160, 160, 168));
        let bytes = pixels.len() * 4;
        if let Some(id) = self.create(BGRX, NOTE.w as usize, NOTE.h as usize, pixels.as_ptr() as u64, bytes)? {
            // ask ไม่ใช่ post: คำสั่งที่วางไว้โดยไม่กดกริ่ง ทำให้คนถัดไปที่รอ moving == 0 รอไม่จบ
            self.ask(TRANSFER_2D, &[0, 0, NOTE.w as u32, NOTE.h as u32, 0, 0, id, 0])?;
            self.note = Some((id, pixels)); // การ์ดยังอ้างถึงก้อนนี้: ห้ามคืน
        }
        Ok(())
    }

    fn set_scene(&mut self, base: u64, bytes: usize, width: usize, height: usize, places: &[Rect]) -> Result<bool, Silent> {
        self.wait(|g| g.moving == 0)?;
        self.prepare_note(places.len())?;
        let Some(id) = self.create(BGRX, width, height, base, bytes)? else { return Ok(false) };
        if self.shown != 0 {
            // จอยังแสดงฉากเดิมจากสำเนาในการ์ดได้ แต่ต้นฉบับใน RAM กำลังจะถูกคืน
            self.ask(DETACH_BACKING, &[self.shown, 0])?;
        }
        if let Some(older) = self.old.take() {
            // เปลี่ยนซ้อนก่อนได้วาด: ตัวกลางไม่เคยขึ้นจอ
            if self.shown != 0 {
                self.ask(UNREF, &[self.shown, 0])?;
            }
            self.old = Some(older);
        } else {
            self.old = Some(self.shown);
        }
        self.shown = id;
        self.places = places.to_vec();
        self.changed = NOTHING;
        Ok(true)
    }

    // ฉากที่การ์ดวาดเอง (compose.rs) ขึ้นจอแทนฉากเดิมตั้งแต่ flush ครั้งหน้า ภาพเก่าถูกทิ้งให้หลังสลับแล้ว
    fn set_picture(&mut self, id: u32, places: &[Rect]) -> Result<(), Silent> {
        self.prepare_note(places.len())?;
        if self.old.is_none() {
            self.old = Some(self.shown);
        } else if self.shown != 0 {
            let _ = self.post(UNREF, &[self.shown, 0]); // ตัวกลางไม่เคยขึ้นจอ
        }
        self.shown = id;
        self.places = places.to_vec();
        Ok(())
    }

    // บอกการ์ดให้ดึงส่วน r ของฉาก จากต้นฉบับที่เริ่มตรงไบต์ offset
    fn transfer(&mut self, r: Rect, offset: u64) -> Result<(), Silent> {
        let [x, y, w, h] = rect_words(r);
        self.post(TRANSFER_2D, &[x, y, w, h, offset as u32, (offset >> 32) as u32, self.shown, 0])?;
        self.changed = self.changed.union(r);
        Ok(())
    }

    // ทุกอย่างที่ส่งไปแล้วขึ้นจอพร้อมกัน
    fn flush(&mut self) -> Result<(), Silent> {
        if self.changed.is_empty() {
            return Ok(());
        }
        if let Some(old) = self.old.take() {
            let mut parked = false;
            for i in 0..self.outputs {
                let (place, source) = match (self.places.get(i), &self.note) {
                    (Some(place), _) => (*place, self.shown),
                    (None, Some((note, _))) if self.used & 1 << i != 0 => (NOTE, *note),
                    // ทำป้ายไม่ได้ (การ์ดไม่มีที่): แสดงภาพเดียวกับจอหลักต่อไป ยังดีกว่าล้ม
                    (None, None) if self.used & 1 << i != 0 && self.virtio.features & FEATURE_3D != 0 => (self.places[0], self.shown),
                    _ => (Rect::new(0, 0, 0, 0), 0), // 0 = ปิดจอนี้
                };
                let [x, y, w, h] = rect_words(place);
                self.post(SET_SCANOUT, &[x, y, w, h, i as u32, source])?;
                if self.places.get(i).is_some() {
                    self.used |= 1 << i;
                } else if source != 0 && source != self.shown {
                    self.post(FLUSH, &[x, y, w, h, source, 0])?;
                    parked = true;
                }
            }
            PARKED.store(parked, Ordering::Relaxed);
            if old != 0 {
                self.post(UNREF, &[old, 0])?;
            }
        }
        // สั่งครั้งเดียวต่อเฟรมแม้เปลี่ยนหลายที่: QEMU ส่งภาพให้ Windows ใหม่ทั้งหน้าต่างทุกครั้งที่สั่ง (ราว 4 ms)
        let [x, y, w, h] = rect_words(core::mem::replace(&mut self.changed, NOTHING));
        self.post(FLUSH, &[x, y, w, h, self.shown, 0])?;
        self.control.ring();
        FRAMES.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    // คำสั่งของลูกศรมีคิวของตัวเอง จึงแซงงานวาดได้
    fn send_pointer(&mut self, kind: u32, output: u32, x: i32, y: i32, picture: u32, hot: (u32, u32)) {
        while self.cursor.take().is_some() {}
        // งานของคิวนี้ทำตามลำดับ จึงใช้ที่วางวนไปเรื่อย ๆ ได้ตราบที่ค้างไม่เกินจำนวนที่วาง
        let Some(i) = self.cursor.next_place(self.pointers.len()) else { return }; // คิวเต็ม: ข้ามไป เดี๋ยวก็มีตำแหน่งใหม่กว่ามา
        let (request, _) = command(kind, &[output, x as u32, y as u32, 0, picture, hot.0, hot.1, 0]);
        self.pointers[i].copy_from_slice(&request[..56]);
        let piece = Piece { address: self.pointers[i].as_ptr() as u64, length: 56, reply: false };
        if self.cursor.put(&[piece]).is_some() {
            self.cursor.ring();
        }
    }
}

// ทำงานกับการ์ด: เงียบเกินไป = เลิกใช้การ์ดนี้ แล้วกลับไปใช้จอแบบเดิม
fn with<R>(work: impl FnOnce(&mut Gpu) -> Result<R, Silent>) -> Option<R> {
    if !alive() {
        return None;
    }
    let mut guard = GPU.lock();
    match work(guard.as_mut()?) {
        Ok(result) => Some(result),
        Err(Silent) => {
            serial_println!("virtio-gpu: the card does not answer, going back to the simple screen");
            ALIVE.store(false, Ordering::Release);
            let gpu = guard.take();
            if let Some(g) = &gpu {
                for slot in (0..SLOTS).filter(|i| g.free & 1 << i == 0) {
                    serial_println!("virtio-gpu: waiting for {:x?}", g.slots[slot].request[..52].chunks_exact(4).map(|w| word(w, 0)).collect::<Vec<u32>>());
                }
            }
            if !gpu.as_ref().is_some_and(|g| g.virtio.reset()) {
                // รีเซ็ตไม่ได้ = การ์ดยังอาจเขียน RAM ของเรา ทิ้งหน่วยความจำก้อนนี้ไว้อย่างนั้นปลอดภัยกว่าคืน
                core::mem::forget(gpu);
            }
            None
        }
    }
}

pub fn alive() -> bool {
    ALIVE.load(Ordering::Acquire)
}

// หาการ์ดและเริ่มใช้ (ก่อนเริ่ม desktop)
pub fn init() -> bool {
    let Some(gpu) = Gpu::open() else { return false };
    serial_println!("virtio-gpu: {} output(s), 3D {}", gpu.outputs, if gpu.virtio.features & FEATURE_3D != 0 { "offered" } else { "not offered" });
    *GPU.lock() = Some(gpu);
    crate::anim::micros(0); // เริ่มเทียบเวลาตั้งแต่ตอนนี้
    ALIVE.store(true, Ordering::Release);
    true
}

// ขนาดที่จอแต่ละใบอยากได้ (None = ไม่ได้เสียบ)
// จอที่สองที่เล็กเท่าป้าย: เป็นขนาดที่เราสั่งเอง ไม่ใช่ความต้องการของผู้ใช้
pub fn displays() -> Vec<Option<(usize, usize)>> {
    let mut sizes = with(|g| g.displays()).unwrap_or_default();
    for size in sizes.iter_mut().skip(1) {
        *size = size.filter(|s| s.0 > NOTE.w as usize);
    }
    sizes
}

// จอที่สองแสดงป้ายว่าไม่ได้ใช้อยู่ (เมาส์ในหน้าต่างนั้นไม่ใช่เมาส์ของ desktop)
pub fn parked() -> bool {
    PARKED.load(Ordering::Relaxed)
}

pub fn set_scene(buffer: &[u32], width: usize, height: usize, places: &[Rect]) -> bool {
    with(|g| g.set_scene(buffer.as_ptr() as u64, buffer.len() * 4, width, height, places)).unwrap_or(false)
}

pub fn transfer(r: Rect, offset: usize) {
    if !r.is_empty() {
        with(|g| g.transfer(r, offset as u64 * 4));
    }
}

pub fn flush() {
    with(|g| g.flush());
}

// ---------- สำหรับฉากที่การ์ดประกอบเอง (compose.rs) ----------

pub fn set_picture(id: u32, places: &[Rect]) {
    with(|g| g.set_picture(id, places));
}

// ทั้งภาพเปลี่ยน ขึ้นจอได้
pub fn show_all(width: i32, height: i32) {
    with(|g| {
        g.changed = Rect::new(0, 0, width, height);
        g.flush()
    });
}

pub fn post(kind: u32, words: &[u32], payload: Option<(u64, u32)>) {
    with(|g| g.post_with(kind, words, payload));
}

pub fn errors() -> u32 {
    ERRORS.load(Ordering::Relaxed)
}

// รอจนเฟรมก่อนขึ้นจอแล้ว (มีเฟรมค้างในคิวได้ทีละเฟรมเดียว: ภาพที่เห็นจึงสดเสมอ ไม่ใช่ของเก่าที่ต่อคิวอยู่)
pub fn begin_frame() {
    let start = crate::anim::cycles();
    with(|g| {
        if g.free == (1 << SLOTS) - 1 {
            return Ok(());
        }
        g.control.ring();
        g.wait(|g| g.free == (1 << SLOTS) - 1)
    });
    let time = crate::anim::cycles() - start;
    WAITED.fetch_add(time, Ordering::Relaxed);
    WORST.fetch_max(time, Ordering::Relaxed);
}

// รอให้การ์ดอ่านต้นฉบับเสร็จ เรียกก่อนแก้ back buffer ทุกครั้ง
pub fn settle() {
    let start = crate::anim::cycles();
    with(|g| {
        if g.moving == 0 {
            return Ok(());
        }
        g.control.ring();
        g.wait(|g| g.moving == 0)
    });
    let time = crate::anim::cycles() - start;
    WAITED.fetch_add(time, Ordering::Relaxed);
    WORST.fetch_max(time, Ordering::Relaxed);
}

// รอจนทุกคำสั่งเสร็จ รวมการขึ้นจอ (ใช้วัดความเร็ว)
pub fn finish() {
    with(|g| {
        g.control.ring();
        g.wait(|g| g.free == (1 << SLOTS) - 1)
    });
}

// เปลี่ยนรูปลูกศร (0xAARRGGBB 64 x 64) จุดชี้อยู่ที่ hot ของภาพ
pub fn set_pointer(picture: &[u32], hot: (u32, u32), output: usize, x: i32, y: i32) {
    with(|g| {
        g.wait(|g| g.moving == 0)?;
        if g.pointer.is_none() {
            let pixels = alloc::vec![0u32; POINTER_SIZE * POINTER_SIZE];
            let Some(id) = g.create(BGRA, POINTER_SIZE, POINTER_SIZE, pixels.as_ptr() as u64, pixels.len() * 4)? else { return Ok(()) };
            g.pointer = Some((id, pixels));
        }
        let Some((id, pixels)) = &mut g.pointer else { return Ok(()) };
        let id = *id;
        pixels.copy_from_slice(picture);
        // การ์ดต้องได้ภาพก่อนคำสั่งเปลี่ยนรูป ซึ่งไปคนละคิว จึงต้องรอ
        g.ask(TRANSFER_2D, &[0, 0, POINTER_SIZE as u32, POINTER_SIZE as u32, 0, 0, id, 0])?;
        g.send_pointer(UPDATE_CURSOR, output as u32, x, y, id, hot);
        Ok(())
    });
}

pub fn move_pointer(output: usize, x: i32, y: i32) {
    with(|g| {
        let id = g.pointer.as_ref().map_or(0, |p| p.0);
        g.send_pointer(MOVE_CURSOR, output as u32, x, y, id, (0, 0));
        Ok(())
    });
}

pub fn hide_pointer(output: usize) {
    with(|g| {
        g.send_pointer(UPDATE_CURSOR, output as u32, 0, 0, 0, (0, 0));
        Ok(())
    });
}

// จอถูกเสียบ/ถอด/ขยายหน้าต่างตั้งแต่ถามครั้งก่อนไหม
pub fn displays_changed() -> bool {
    with(|g| {
        let news = g.virtio.config32(0) & 1 != 0;
        if news {
            g.virtio.set_config32(4, 1);
        }
        Ok(news)
    })
    .unwrap_or(false)
}

// ทางฉุกเฉิน (panic, ส่งเครื่องต่อให้เคอร์เนลอื่น): การ์ดกลับเป็นจอแบบเดิมทันที ไม่ใช้กุญแจ
pub fn let_go() {
    let status = STATUS_AT.swap(0, Ordering::AcqRel);
    ALIVE.store(false, Ordering::Release);
    if status != 0 {
        crate::virtio::reset_at(status);
    }
}

pub fn has_3d() -> bool {
    with(|g| Ok(g.virtio.features & FEATURE_3D != 0)).unwrap_or(false)
}

// จำนวนจอที่การ์ดต่อได้
pub fn outputs() -> usize {
    with(|g| Ok(g.outputs)).unwrap_or(0)
}

// คำสั่งที่ประกอบมาเอง (virgl.rs) รอคำตอบ None = การ์ดไม่ตอบ
pub fn request(bytes: &[u8], payload: Option<(u64, u32)>) -> Option<Vec<u8>> {
    with(|g| g.call(bytes, payload, 64))
}

// ข้อมูลสำหรับคำสั่ง gpu
pub fn details() -> Vec<(&'static str, alloc::string::String)> {
    use alloc::format;
    let Some((outputs, three_d, sizes)) = with(|g| Ok((g.outputs, g.virtio.features & FEATURE_3D != 0, g.displays()?))) else {
        return Vec::new();
    };
    let frames = FRAMES.load(Ordering::Relaxed);
    let micros = |cycles: u64| crate::anim::micros(cycles);
    let mut out = alloc::vec![("Driver", format!("virtio-gpu, {} output(s), 3D {}", outputs, if three_d { "offered" } else { "not offered" }))];
    for (i, size) in sizes.iter().enumerate() {
        out.push(("Display", match size {
            Some((w, h)) => format!("{}: connected, window {} x {}", i + 1, w, h),
            None => format!("{}: not connected", i + 1),
        }));
    }
    out.push(("Frames", format!("{} shown, {} commands, {} errors", frames, COMMANDS.load(Ordering::Relaxed), ERRORS.load(Ordering::Relaxed))));
    for (x, y) in crate::virtio_input::places() {
        out.push(("Pointer", format!("drawn by the card, at {}% x {}%", x, y)));
    }
    let made = crate::compose::FRAMES.load(Ordering::Relaxed);
    out.push(("Desktop", if crate::compose::active() {
        format!("put together by the card, {} us of CPU per frame", micros(crate::compose::CPU_TIME.load(Ordering::Relaxed)) / made.max(1))
    } else {
        format!("drawn by the CPU, shown by the card")
    }));
    out.push(("Waiting", format!("{} us per frame, longest {} us", micros(WAITED.load(Ordering::Relaxed)) / frames.max(1), micros(WORST.load(Ordering::Relaxed)))));
    out
}
