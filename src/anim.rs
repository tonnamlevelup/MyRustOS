// anim.rs — แอนิเมชันของหน้าต่าง: เปิด ปิด ย่อ คืนจากแถบ ขยาย
//
// แนวคิด:
// - ถ่ายภาพหน้าต่างไว้ใบเดียวตอนเริ่ม แล้วเลื่อน/ย่อ/บิด "ภาพ" นั้น แอปจึงไม่ต้องวาดใหม่ทุกเฟรม
// - หน้าต่างจริงเปลี่ยนทันทีตั้งแต่เริ่ม (พิมพ์หรือคลิกได้เลย ไม่ต้องรอ) ภาพเป็นแค่ของที่ตาเห็น
// - จับเวลาทุกเฟรม: วาดไม่ทันสองครั้ง = เลิกทันทีและพักแอนิเมชันไว้ 30 วินาที เครื่องช้าต้องไม่ยิ่งช้า
// - ไฟล์นี้บอกแค่ว่า "ภาพอยู่ตรงไหน รูปทรงอะไร" (Place) คนวาดมีสองคน: การ์ดจอ (compose.rs) กับ CPU (gfx.rs)
//
// ภาพเบลอตามการเคลื่อนไหว (motion blur): กล้องถ่ายของที่วิ่งเร็วจะเห็นเป็นทางยาว เพราะเปิดรับแสงอยู่ช่วงหนึ่ง
// เราทำแบบเดียวกันโดยวางภาพหลายใบตามตำแหน่งในช่วงนั้น ให้น้ำหนักเท่ากันทุกใบ

use crate::gfx::{Canvas, Rect, ROUND};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, Ordering};

const SLOW_US: u64 = 10_000; // หนึ่งเฟรม = 1/100 วินาที
const PAUSE: u64 = 30 * crate::pic::TIMER_HZ;
const MS: u64 = 1_000_000;
const EXPOSURE: u64 = 16 * MS; // เปิดรับแสงนานเท่าไร (ยิ่งนานยิ่งเบลอ)
const BLUR_STEP: f32 = 5.0; // ภาพที่ซ้อนกันห่างกันไม่เกินกี่จุด (ห่างกว่านี้ตาเห็นเป็นภาพแยกกัน)

// ---------- แบบที่ผู้ใช้เลือกได้ (Settings > Personalization) ----------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Motion {
    Fly,   // ลอยเอียงอยู่ไกล ๆ แล้วพุ่งเข้ามา
    Genie, // ไหลออกจาก/ลงไปในไอคอนที่ Dock
    Soft,  // ค่อย ๆ ชัดขึ้น/จางลง
    Off,
}

pub const MOTIONS: [(Motion, &str); 4] = [(Motion::Fly, "3D zoom"), (Motion::Genie, "Genie"), (Motion::Soft, "Soft"), (Motion::Off, "None")];
const NAMES: [&str; 4] = ["fly", "genie", "soft", "off"]; // ในไฟล์
const FILE: &str = "motion.cfg";
// [ตอนเปิด, ตอนปิด] เป็นลำดับใน MOTIONS ค่าเริ่มมาจากคลิปที่ผู้ใช้เลือก (2026-12-26)
static CHOSEN: [AtomicU8; 2] = [AtomicU8::new(0), AtomicU8::new(1)];

pub fn chosen(closing: bool) -> Motion {
    MOTIONS[CHOSEN[closing as usize].load(Ordering::Relaxed) as usize % MOTIONS.len()].0
}

// ในไฟล์: "fly genie wobbly" = ตอนเปิด ตอนปิด ตอนลาก
pub fn load() {
    let path = crate::fs::join(&crate::users::home(), FILE);
    let text = crate::fs::FS.lock().read(&path).map(|d| d.to_vec()).unwrap_or_default();
    let mut words = core::str::from_utf8(&text).unwrap_or("").split_whitespace();
    for (i, slot) in CHOSEN.iter().enumerate() {
        // ไม่มีไฟล์ หรืออ่านไม่รู้เรื่อง = ค่าเริ่ม
        let at = words.next().and_then(|w| NAMES.iter().position(|n| *n == w)).unwrap_or(i);
        slot.store(at as u8, Ordering::Relaxed);
    }
    crate::wobble::ON.store(words.next() != Some("plain"), Ordering::Relaxed);
}

pub fn choose(closing: bool, motion: usize) {
    CHOSEN[closing as usize].store(motion as u8, Ordering::Relaxed);
    save();
}

pub fn choose_wobble(on: bool) {
    crate::wobble::ON.store(on, Ordering::Relaxed);
    save();
}

fn save() {
    let [open, close] = [0, 1].map(|i| NAMES[CHOSEN[i].load(Ordering::Relaxed) as usize % NAMES.len()]);
    let path = crate::fs::join(&crate::users::home(), FILE);
    let _ = crate::fs::FS.lock().write(&path, alloc::format!("{} {} {}\n", open, close, if crate::wobble::on() { "wobbly" } else { "plain" }).as_bytes(), false);
}

// ---------- รูปทรง ----------

// แผ่นที่หมุนรอบแกนตั้งแล้วมองแบบสามมิติ: ด้านซ้ายใกล้ตา (ใหญ่) ด้านขวาไกล (เล็ก)
#[derive(Clone, Copy)]
pub struct View {
    pub rect: Rect, // กรอบจริงของหน้าต่าง (จุดกลางอยู่กับที่)
    pub scale: f32,
    pub lean: f32, // sin ของมุมที่หมุน
}

impl View {
    // จุดบนแผ่น (พิกัดจอตอนที่ยังแบนเต็มขนาด) → (x, y บนจอ, ความลึกเทียบกับจุดกลาง)
    pub fn project(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let (cx, cy) = (self.rect.x as f32 + self.rect.w as f32 / 2.0, self.rect.y as f32 + self.rect.h as f32 / 2.0);
        let depth = 1.0 + (x - cx) * self.near();
        (cx + (x - cx) * self.turned() / depth, cy + (y - cy) * self.scale / depth, depth)
    }

    // ความลึกเพิ่มเท่าไรต่อหนึ่งจุดทางขวา: ตาอยู่ห่าง 1.4 เท่าของด้านยาว
    pub fn near(&self) -> f32 {
        self.lean / (1.4 * self.rect.w.max(self.rect.h) as f32)
    }

    // ความกว้างที่เหลือเมื่อหมุนแล้ว: cos จาก sin (อนุกรม ผิดไม่เกิน 0.0003 ที่มุมเท่านี้)
    pub fn turned(&self) -> f32 {
        let s = self.lean * self.lean;
        self.scale * (1.0 - s / 2.0 - s * s / 8.0)
    }
}

// แผ่นที่ถูกดูดลงไอคอน: ขอบซ้ายขวาโค้งเป็นรูปตัว S เข้าหาคอขวด เนื้อไหลลงไปตามนั้น
#[derive(Clone, Copy)]
pub struct Funnel {
    pub y0: f32,     // โค้งเริ่มที่ขอบบนของหน้าต่าง
    pub y1: f32,     // จบที่ไอคอน
    pub top: f32,    // ขอบบนของเนื้อตอนนี้
    pub bottom: f32, // ขอบล่าง
    pub span: f32,   // เนื้อทั้งภาพสูงเท่าไร (ส่วนที่เลยไอคอนลงไปไม่เห็นแล้ว)
    pub left: f32,
    pub width: f32,
    pub pull: (f32, f32), // ที่ก้นสุด ขอบซ้ายกับความกว้างเปลี่ยนไปเท่าไร
}

impl Funnel {
    // narrow = ก้นแคบลงและยืดไปถึงไอคอนแค่ไหนแล้ว, slide = ขอบบนไหลลงไปแค่ไหนแล้ว (0-1 ทั้งคู่)
    pub fn new(rect: Rect, spot: Rect, narrow: f32, slide: f32) -> Funnel {
        let (y0, y1) = (rect.y as f32, spot.y as f32 + spot.h as f32 / 2.0);
        let bottom = rect.bottom() as f32 + (y1 - rect.bottom() as f32) * narrow;
        let (left, width) = (rect.x as f32, rect.w as f32);
        // คอขวดแคบกว่าไอคอนนิดหน่อย จะได้หายไปหลังไอคอนพอดี
        let neck = spot.w as f32 * 0.7;
        let neck_left = spot.x as f32 + (spot.w as f32 - neck) / 2.0;
        Funnel { y0, y1, top: y0 + (y1 - y0) * slide, bottom, span: bottom - y0, left, width, pull: ((neck_left - left) * narrow, (neck - width) * narrow) }
    }

    // แถว y ของจอ: เนื้อเริ่มที่ x เท่าไร กว้างเท่าไร (smoothstep: ปลายสองข้างตั้งตรง ตรงกลางเอียง)
    pub fn row(&self, y: f32) -> (f32, f32) {
        let f = ((y - self.y0) / (self.y1 - self.y0)).clamp(0.0, 1.0);
        let k = f * f * (3.0 - 2.0 * f);
        (self.left + self.pull.0 * k, self.width + self.pull.1 * k)
    }
}

#[derive(Clone, Copy)]
pub enum Place {
    Flat(Rect),
    Tilted(View),
    Funnel(Funnel),
}

fn floor(x: f32) -> i32 {
    let n = x as i32; // ตัดเศษเข้าหาศูนย์
    if (n as f32) > x { n - 1 } else { n }
}

fn around(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
    let (x, y) = (floor(x0), floor(y0));
    Rect::new(x, y, (floor(x1) + 1 - x).max(1), (floor(y1) + 1 - y).max(1))
}

impl Place {
    // กรอบเล็กสุดที่คลุมทั้งรูป
    pub fn bounds(&self) -> Rect {
        match self {
            Place::Flat(r) => *r,
            Place::Tilted(v) => {
                let r = v.rect;
                let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
                // ด้านที่ใกล้ตาสูงกว่า
                let (left, right) = (v.project(x0, y0), v.project(x1, y0));
                let (low, end) = (v.project(x0, y1), v.project(x1, y1));
                around(left.0, left.1.min(right.1), right.0, low.1.max(end.1))
            }
            Place::Funnel(f) => {
                let ((a, aw), (b, bw)) = (f.row(f.top), f.row(f.bottom));
                around(a.min(b), f.top, (a + aw).max(b + bw), f.bottom)
            }
        }
    }

    // จุดที่ไปไกลที่สุดเดินไปกี่จุด ระหว่างสองรูปนี้
    fn distance(&self, other: &Place) -> f32 {
        let gap = |a: f32, b: f32| if a > b { a - b } else { b - a };
        match (self, other) {
            (Place::Tilted(a), Place::Tilted(b)) => {
                let (w, h) = (a.rect.w as f32 / 2.0, a.rect.h as f32 / 2.0);
                gap(a.scale, b.scale) * w.max(h) * 1.1
            }
            (Place::Funnel(a), Place::Funnel(b)) => {
                let (p, q) = (a.row(a.bottom), b.row(b.bottom));
                gap(a.top, b.top).max(gap(p.0, q.0)).max(gap(p.0 + p.1, q.0 + q.1))
            }
            _ => 0.0,
        }
    }
}

// ---------- วาดด้วย CPU (เครื่องที่การ์ดจอประกอบ desktop ให้ไม่ได้) ----------

// มุมโค้งของหน้าต่าง: แถวที่ห่างขอบบน (หรือล่าง) edge จุด เนื้อเริ่มห่างจากขอบข้างกี่จุด
fn inset(edge: i32) -> i32 {
    let up = ROUND - edge;
    if up <= 0 {
        return 0;
    }
    (0..ROUND).find(|dx| (ROUND - dx) * (ROUND - dx) + up * up <= ROUND * ROUND + ROUND).unwrap_or(ROUND)
}

fn draw_funnel(c: &mut Canvas, f: &Funnel, (w, h): (usize, usize), pixels: &[u32], alpha: u32) {
    let area = Place::Funnel(*f).bounds().intersect(c.clip());
    for y in area.y..area.bottom() {
        let middle = y as f32 + 0.5;
        let v = (middle - f.top) / f.span;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let sy = ((v * h as f32) as usize).min(h - 1);
        let source = &pixels[sy * w..sy * w + w];
        let (left, width) = f.row(middle);
        let cut = inset(sy.min(h - 1 - sy) as i32) as f32 * width / w as f32;
        // ตำแหน่งในแถวต้นฉบับเป็นเลข 16.16 (เดินทีละก้าวเท่ากัน ไม่ต้องหารทุกจุด)
        let step = (w as f32 / width * 65536.0) as i64;
        let first = ((0.5 - left) * w as f32 / width * 65536.0) as i64;
        c.blend_run(y, floor(left + cut + 0.5), floor(left + width - cut + 0.5), alpha, |x| {
            source[((first + step * x as i64) >> 16).clamp(0, w as i64 - 1) as usize]
        });
    }
}

fn draw_tilted(c: &mut Canvas, view: &View, (w, h): (usize, usize), pixels: &[u32], alpha: u32) {
    let area = Place::Tilted(*view).bounds().intersect(c.clip());
    if area.is_empty() {
        return;
    }
    let (near, turned) = (view.near(), view.turned());
    let (cx, cy) = (view.rect.x as f32 + view.rect.w as f32 / 2.0, view.rect.y as f32 + view.rect.h as f32 / 2.0);
    let (half_w, half_h) = (w as f32 / 2.0, h as f32 / 2.0);
    // ทั้งคอลัมน์ลึกเท่ากัน: คิดครั้งเดียวว่ามาจากคอลัมน์ไหนของต้นฉบับ และย่อแนวตั้งเท่าไร (project แบบย้อนกลับ)
    let columns: Vec<(f32, f32)> = (area.x..area.right())
        .map(|x| {
            let d = x as f32 + 0.5 - cx;
            let flat = d / (turned - d * near);
            (flat + half_w, (1.0 + flat * near) / view.scale)
        })
        .collect();
    let source = |x: i32, dy: f32| {
        let (sx, stretch) = columns[(x - area.x) as usize];
        (floor(sx), floor(dy * stretch + half_h))
    };
    let (sw, sh) = (w as i32, h as i32);
    let inside = |(x, y): (i32, i32)| {
        let cut = inset(y.min(sh - 1 - y));
        y >= 0 && y < sh && x >= cut && x < sw - cut
    };
    for y in area.y..area.bottom() {
        let dy = y as f32 + 0.5 - cy;
        let (mut x0, mut x1) = (area.x, area.right());
        while x0 < x1 && !inside(source(x0, dy)) {
            x0 += 1;
        }
        while x1 > x0 && !inside(source(x1 - 1, dy)) {
            x1 -= 1;
        }
        c.blend_run(y, x0, x1, alpha, |x| {
            let (sx, sy) = source(x, dy);
            pixels[(sy.clamp(0, sh - 1) * sw + sx.clamp(0, sw - 1)) as usize]
        });
    }
}

// ---------- การเคลื่อนไหว ----------

#[derive(Clone, Copy)]
enum Path {
    Straight { from: (Rect, u32), to: (Rect, u32) }, // จากกรอบหนึ่งไปอีกกรอบ (ความทึบ 0-256)
    Fly { rect: Rect, out: bool },
    Genie { rect: Rect, spot: Rect, out: bool },
}

pub struct Anim {
    pub slot: Option<usize>, // หน้าต่างจริงที่ซ่อนไว้ระหว่างนี้ (ปิด/ย่อ = ไม่มี)
    pub picture: Vec<u32>,
    pub size: (usize, usize),
    // คำนวณใน step ไม่ใช่ตอนวาด: หลายคอร์วาดพร้อมกันต้องเห็นค่าเดียวกัน
    pub copies: Vec<(Place, f32)>, // วางตามลำดับนี้ (รูป, ความทึบ 0-1)
    pub shadow: (Place, f32),
    path: Path,
    start: u64, // นาโนวินาที (ละเอียดกว่า tick: จอ 60 ภาพ/วินาทีกับ timer 100 ครั้งไม่ลงตัวกัน)
    length: u64,
    pub slow: u32,
}

impl Anim {
    fn new(slot: Option<usize>, picture: (Vec<u32>, (usize, usize)), path: Path, length: u64) -> Anim {
        let first = Place::Flat(Rect::new(0, 0, 0, 0));
        let mut anim = Anim { slot, picture: picture.0, size: picture.1, copies: Vec::new(), shadow: (first, 0.0), path, start: crate::pic::nanoseconds(), length: length * MS, slow: 0 };
        anim.place(0, 1);
        anim
    }

    pub fn straight(slot: Option<usize>, picture: (Vec<u32>, (usize, usize)), from: (Rect, u32), to: (Rect, u32), ms: u64) -> Anim {
        Anim::new(slot, picture, Path::Straight { from, to }, ms)
    }

    // หน้าต่างโผล่มาหรือหายไปที่ rect ตามแบบที่ผู้ใช้เลือก, spot = ไอคอนของมันใน Dock
    pub fn window(slot: Option<usize>, picture: (Vec<u32>, (usize, usize)), motion: Motion, rect: Rect, spot: Rect, out: bool) -> Option<Anim> {
        let (path, ms) = match motion {
            Motion::Off => return None,
            Motion::Fly => (Path::Fly { rect, out }, if out { 230 } else { 270 }),
            // ไอคอนอยู่เหนือหรือชิดขอบบนของหน้าต่าง: ไม่มีที่ให้ไหล
            Motion::Genie if spot.y + spot.h / 2 > rect.y + 80 => (Path::Genie { rect, spot, out }, 330),
            _ => {
                let small = Rect::new(rect.x + rect.w / 20, rect.y + rect.h / 20, rect.w - rect.w / 10, rect.h - rect.h / 10);
                let (from, to) = if out { ((rect, 256), (small, 0)) } else { ((small, 0), (rect, 256)) };
                (Path::Straight { from, to }, if out { 100 } else { 140 })
            }
        };
        Some(Anim::new(slot, picture, path, ms))
    }

    // รูป, ความทึบ, ความเข้มของเงา ที่เวลา t (0-1)
    fn at(&self, t: f32) -> (Place, f32, f32) {
        match self.path {
            Path::Straight { from, to } => {
                // ease-out: เร็วตอนต้น ค่อย ๆ หยุดตอนท้าย
                let left = 1.0 - t;
                let k = 1.0 - left * left * left;
                let between = |a: i32, b: i32| a + ((b - a) as f32 * k) as i32;
                let (a, b) = (from.0, to.0);
                let rect = Rect::new(between(a.x, b.x), between(a.y, b.y), between(a.w, b.w).max(1), between(a.h, b.h).max(1));
                let alpha = between(from.1 as i32, to.1 as i32) as f32 / 256.0;
                (Place::Flat(rect), alpha, alpha)
            }
            Path::Fly { rect, out } => {
                let t = if out { 1.0 - t } else { t };
                // ช้า-เร็ว-ช้า (วัดจากคลิป: ขนาด 50% 52% 64% 88% 100% ห่างกันภาพละ 1/30 วินาที)
                let left = 1.0 - t;
                let k = if t < 0.5 { 4.0 * t * t * t } else { 1.0 - 4.0 * left * left * left };
                let view = View { rect, scale: 0.5 + 0.5 * k, lean: 0.4 * (1.0 - k) };
                let alpha = (t / 0.28).min(1.0);
                (Place::Tilted(view), alpha, alpha * k)
            }
            Path::Genie { rect, spot, out } => {
                let t = if out { t } else { 1.0 - t };
                // สองจังหวะที่เหลื่อมกัน (วัดจากคลิป): ก้นรีบแคบลงก่อน แล้วขอบบนไหลตามลงไปเร็วขึ้นเรื่อย ๆ
                let a = 1.0 - (t / 0.67).min(1.0);
                let b = ((t - 0.37) / 0.63).max(0.0);
                let funnel = Funnel::new(rect, spot, 1.0 - a * a, 0.25 * b + 0.75 * b * b);
                (Place::Funnel(funnel), 1.0, (1.0 - t * 6.0).max(0.0))
            }
        }
    }

    // most = วางภาพซ้อนเพื่อความเบลอได้ไม่เกินกี่ใบ
    fn place(&mut self, passed: u64, most: usize) {
        let moment = |ns: u64| ns as f32 / self.length as f32;
        let (now, alpha, shade) = self.at(moment(passed));
        self.shadow = (match now {
            Place::Funnel(_) => match self.path {
                Path::Genie { rect, .. } => Place::Flat(rect),
                _ => now,
            },
            _ => now,
        }, shade);
        let before = self.at(moment(passed.saturating_sub(EXPOSURE))).0;
        let wanted = (now.distance(&before) / BLUR_STEP) as usize + 1;
        let count = wanted.min(most.max(1));
        // วาดได้น้อยกว่าที่ต้องใช้: เบลอสั้นลงแทน ไม่งั้นห่างกันจนเห็นเป็นภาพซ้อน
        let exposure = EXPOSURE * count as u64 / wanted as u64;
        // ใบเล็กสุดก่อน ใบใหญ่ทับทีหลัง: ใบที่ i ทึบ 1/i ทำให้ทุกใบมีน้ำหนักเท่ากันพอดี
        // และตรงขอบที่มีแค่บางใบคลุมถึง ก็เหลือพื้นหลังตามสัดส่วนพอดีด้วย
        let growing = !matches!(self.path, Path::Fly { out: true, .. } | Path::Genie { out: true, .. });
        let each = alpha / count as f32;
        let copies = (0..count).map(|i| {
            let back = if growing { count - 1 - i } else { i };
            let place = if back == 0 { now } else { self.at(moment(passed.saturating_sub(exposure * back as u64 / count as u64))).0 };
            (place, each / (1.0 - each * (count - 1 - i) as f32))
        });
        self.copies = copies.collect();
    }

    // ขยับไปตามเวลา คืน false = จบแล้ว
    pub fn step(&mut self, most: usize) -> bool {
        let passed = crate::pic::nanoseconds().saturating_sub(self.start);
        if passed >= self.length || self.slow >= 2 {
            return false;
        }
        self.place(passed, most);
        true
    }

    // วาดด้วย CPU (ไม่รวมเงา)
    pub fn draw(&self, c: &mut Canvas) {
        if self.picture.len() < self.size.0 * self.size.1 || self.picture.is_empty() {
            return;
        }
        for (place, alpha) in &self.copies {
            let alpha = (alpha * 256.0 + 0.5) as u32;
            match place {
                Place::Flat(r) => {
                    let under = c.grab_corners(*r);
                    c.blend_image(*r, self.size.0, self.size.1, &self.picture, alpha);
                    c.round_corners(*r, &under);
                }
                Place::Tilted(v) => draw_tilted(c, v, self.size, &self.picture, alpha),
                Place::Funnel(f) => draw_funnel(c, f, self.size, &self.picture, alpha),
            }
        }
    }

    // ทุกอย่างที่วาดอยู่ตอนนี้อยู่ในกรอบนี้ (ไม่รวมส่วนที่เงาล้นออกไป)
    pub fn area(&self) -> Rect {
        let start = if self.shadow.1 > 0.0 { self.shadow.0.bounds() } else { Rect::new(0, 0, 0, 0) };
        self.copies.iter().fold(start, |all, (p, _)| all.union(p.bounds()))
    }
}

// จับเวลาเป็นไมโครวินาทีด้วยตัวนับของ CPU (rdtsc) เทียบความเร็วกับ timer ตั้งแต่เปิดเครื่อง
pub struct Meter {
    first: (u64, u64), // (ตัวนับ CPU, tick)
    paused_until: u64,
    pub frames: u64,
    pub late: u64,
    pub worst: u64,
}

pub fn cycles() -> u64 {
    // SAFETY: CPU 64 บิตทุกตัวมีคำสั่งนี้ (desktop อยู่คอร์ 0 เสมอ ค่าจึงมาจากคอร์เดียวกัน)
    unsafe { core::arch::x86_64::_rdtsc() }
}

// รอบ CPU → ไมโครวินาที (วัดความเร็วนาฬิกาจากช่วงที่เปิดเครื่องมา ใช้ได้หลังบูตสักครู่)
pub fn micros(count: u64) -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static FIRST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    let (now, tick) = (cycles(), crate::pic::ticks());
    if FIRST[0].load(Ordering::Relaxed) == 0 {
        FIRST[1].store(tick, Ordering::Relaxed);
        FIRST[0].store(now, Ordering::Relaxed);
    }
    let ticks = tick - FIRST[1].load(Ordering::Relaxed);
    let per_tick = (now - FIRST[0].load(Ordering::Relaxed)) / ticks.max(1);
    if ticks == 0 || per_tick == 0 { 0 } else { (count as u128 * (1_000_000 / crate::pic::TIMER_HZ) as u128 / per_tick as u128) as u64 }
}

impl Meter {
    pub const fn new() -> Meter {
        Meter { first: (0, 0), paused_until: 0, frames: 0, late: 0, worst: 0 }
    }

    pub fn start(&mut self) {
        self.first = (cycles(), crate::pic::ticks());
    }

    pub fn allowed(&self) -> bool {
        crate::pic::ticks() >= self.paused_until
    }

    pub fn pause(&mut self) {
        self.paused_until = crate::pic::ticks() + PAUSE;
    }

    // วาดเฟรมที่มีของเคลื่อนไหวเสร็จ ใช้ไป used รอบ CPU คืน true = ช้าเกินไป
    pub fn frame(&mut self, used: u64) -> bool {
        let now = crate::pic::ticks();
        let per_tick = cycles().saturating_sub(self.first.0) / now.saturating_sub(self.first.1).max(1);
        let us = used * (1_000_000 / crate::pic::TIMER_HZ) / per_tick.max(1);
        self.frames += 1;
        self.worst = self.worst.max(us);
        if us > SLOW_US {
            self.late += 1;
        }
        us > SLOW_US
    }
}
