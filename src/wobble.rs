// wobble.rs — หน้าต่างที่นุ่มเหมือนวุ้นตอนลาก (Linux เรียก wobbly windows)
//
// แนวคิด:
// - หน้าต่างคือตาข่าย 4 x 4 จุด แต่ละจุดมีน้ำหนัก จุดที่อยู่ติดกันต่อกันด้วยสปริง
//   จุดที่ใกล้เมาส์สุดถูกตรึงไว้กับกรอบจริง ที่เหลือถูกสปริงลากตามมา จึงตามมาช้ากว่าแล้วแกว่งเลยไป
// - กรอบจริงของหน้าต่างขยับตามเมาส์ทันทีเหมือนเดิม (คลิกและพิมพ์ใช้กรอบนั้น) ที่โค้งเป็นแค่ภาพที่ตาเห็น
//   ในนี้จึงเก็บแค่ว่าแต่ละจุด "ห่างจากที่ที่ควรอยู่" เท่าไร พอทุกจุดห่างเป็นศูนย์ก็คือหน้าต่างปกติ เลิกคำนวณได้
// - ผิวระหว่างจุดเป็นผิวโค้งเบซีเย (bicubic Bezier): 16 จุดดึงผิวเรียบแผ่นเดียว ไม่เห็นรอยหักตรงจุดต่อ
// - สปริงคำนวณทีละ 4 มิลลิวินาที ไม่ว่าจอจะวาดเร็วหรือช้า ความนุ่มจึงเท่ากันทุกเครื่อง
//
// ผิวโค้งส่งให้การ์ดจอเป็นตารางสี่เหลี่ยมเล็ก ๆ (virgl.rs) เครื่องที่ไม่มีการ์ด 3D ให้ CPU วาดตารางเดียวกันจากภาพถ่าย (draw)

use crate::gfx::{Canvas, Rect, ROUND};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

const STIFF: f32 = 900.0; // แรงสปริงต่อระยะที่ยืด (ยิ่งมากยิ่งแข็ง)
const DRAG: f32 = 7.0; // แรงต้าน: ความเร็วหายไปกี่ส่วนต่อวินาที (ยิ่งมากยิ่งหยุดแกว่งเร็ว)
const STEP: f32 = 0.004; // วินาที
const REACH: f32 = 0.16; // จุดที่ห่างจากจุดที่จับหนึ่งช่อง ยืดได้ไม่เกินกี่ส่วนของด้านสั้น (เมาส์กระโดดไกลแล้วภาพไม่ขาด)

// ผู้ใช้เปิด/ปิดใน Settings > Personalization (เก็บใน motion.cfg รวมกับแอนิเมชันอื่น: anim.rs)
pub static ON: AtomicBool = AtomicBool::new(true);

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

type Point = (f32, f32);

// ผิวโค้งหนึ่งผืน: จุดบนหน้าต่างที่แบน → จุดบนจอ
#[derive(Clone, Copy)]
pub struct Bend {
    pub rect: Rect,
    off: [[Point; 4]; 4], // [แถว][คอลัมน์] ห่างจากที่ควรอยู่
}

// น้ำหนักของจุดควบคุมสี่จุดที่ตำแหน่ง t (รวมกันได้ 1 เสมอ)
fn weights(t: f32) -> [f32; 4] {
    let s = 1.0 - t;
    [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t]
}

impl Bend {
    // เลยขอบออกไปเล็กน้อย (เงา) ก็ใช้ได้: ผิวต่อเนื่องออกไปเอง
    pub fn at(&self, x: f32, y: f32) -> Point {
        let r = self.rect;
        let (across, down) = (weights((x - r.x as f32) / r.w as f32), weights((y - r.y as f32) / r.h as f32));
        let (mut dx, mut dy) = (0.0, 0.0);
        for (row, b) in self.off.iter().zip(down) {
            for (p, a) in row.iter().zip(across) {
                dx += p.0 * a * b;
                dy += p.1 * a * b;
            }
        }
        (x + dx, y + dy)
    }

    // ผิวไม่มีทางออกนอกกรอบที่คลุมจุดควบคุมทั้งหมด
    pub fn bounds(&self) -> Rect {
        let points = || self.off.iter().flatten();
        let least = |f: fn(&Point) -> f32| points().map(f).fold(0.0, f32::min) as i32 - 1;
        let most = |f: fn(&Point) -> f32| points().map(f).fold(0.0, f32::max) as i32 + 1;
        let r = self.rect;
        let (x, y) = (r.x + least(|p| p.0), r.y + least(|p| p.1));
        Rect::new(x, y, r.right() + most(|p| p.0) - x, r.bottom() + most(|p| p.1) - y)
    }

    // แบ่งเป็นช่องละราว 56 จุด: เล็กพอที่ตาไม่เห็นว่าเป็นเหลี่ยม
    pub fn cells(area: Rect) -> (i32, i32) {
        ((area.w / 56).clamp(1, 16), (area.h / 56).clamp(1, 12))
    }
}

pub struct Wobble {
    pub id: u64,        // หน้าต่างไหน (Window.id)
    home: Rect,         // กรอบจริงที่คำนวณไปแล้ว
    grab: Point,        // จับตรงไหน (0-1 ของหน้าต่าง)
    pin: (usize, usize), // จุดของตาข่ายที่ตรึงไว้ (คอลัมน์, แถว)
    hold: Point,        // เลื่อนทั้งผืนกลับเท่านี้ จุดที่จับจึงอยู่ใต้เมาส์พอดี (จุดที่ตรึงอยู่แค่ใกล้ ๆ)
    off: [[Point; 4]; 4],
    speed: [[Point; 4]; 4],
    then: u64, // คำนวณถึงเวลานี้แล้ว (นาโนวินาที)
    rest: f32, // เวลาที่ยังไม่ครบหนึ่งก้าว
    // ภาพถ่ายของหน้าต่าง: ใช้เฉพาะตอนที่ CPU วาดเอง
    pub picture: Vec<u32>,
    pub taken: u64,
}

impl Wobble {
    pub fn new(id: u64, home: Rect) -> Wobble {
        let still = [[(0.0, 0.0); 4]; 4];
        Wobble { id, home, grab: (0.5, 0.0), pin: (1, 0), hold: (0.0, 0.0), off: still, speed: still, then: crate::pic::nanoseconds(), rest: 0.0, picture: Vec::new(), taken: 0 }
    }

    // เมาส์จับที่จุดนี้ของหน้าต่าง (จับใหม่ขณะยังแกว่งอยู่ก็ได้)
    pub fn grab(&mut self, x: i32, y: i32) {
        let part = |v: i32, size: i32| (v as f32 / size.max(1) as f32).clamp(0.0, 1.0);
        self.grab = (part(x, self.home.w), part(y, self.home.h));
        self.pin = ((self.grab.0 * 3.0 + 0.5) as usize, (self.grab.1 * 3.0 + 0.5) as usize);
    }

    // ผลักขอบล่างไปทางขวา (ตัวอย่างใน Settings)
    pub fn push(&mut self) {
        for (j, row) in self.speed.iter_mut().enumerate() {
            row.iter_mut().for_each(|v| v.0 = 700.0 * j as f32 / 3.0);
        }
    }

    // เวลาเดินมาถึงตอนนี้ และกรอบจริงอยู่ที่ rect แล้ว คืน false = นิ่งแล้ว (หรือขนาดเปลี่ยน) เลิกได้
    pub fn step(&mut self, rect: Rect) -> bool {
        if (rect.w, rect.h) != (self.home.w, self.home.h) {
            return false;
        }
        let now = crate::pic::nanoseconds();
        // หายไปนาน (เครื่องสะดุด): อย่าไล่คำนวณย้อนหลังทั้งหมด
        let passed = (now.saturating_sub(self.then) as f32 / 1e9).min(0.05) + self.rest;
        self.then = now;
        let steps = (passed / STEP) as i32;
        self.rest = passed - steps as f32 * STEP;
        let moved = ((rect.x - self.home.x) as f32, (rect.y - self.home.y) as f32);
        self.home = rect;
        if steps == 0 {
            self.shift(moved);
            return true;
        }
        // กรอบขยับทีละนิดตลอดช่วงนั้น ไม่ใช่กระโดดทีเดียว
        let each = (moved.0 / steps as f32, moved.1 / steps as f32);
        for _ in 0..steps {
            self.shift(each);
            self.spring(each);
            // ตามจุดที่จับแบบเร็วมากแต่ไม่กระโดด: ตอนจับใหม่ที่อีกจุดภาพจึงไม่กระตุก
            let (x, y) = self.grabbed();
            let at = self.surface((0.0, 0.0)).at(x, y);
            self.hold.0 += (at.0 - x - self.hold.0) * 0.25;
            self.hold.1 += (at.1 - y - self.hold.1) * 0.25;
        }
        // นิ่งแล้ว = ทุกจุดอยู่ใกล้ที่ของมันไม่ถึงครึ่งจุดจอ และแทบไม่ขยับ
        let calm = |points: &[[Point; 4]; 4], most: f32| points.iter().flatten().all(|p| p.0.abs() < most && p.1.abs() < most);
        moved != (0.0, 0.0) || !calm(&self.off, 0.4) || !calm(&self.speed, 12.0)
    }

    // กรอบจริงไปแล้ว แต่จุดที่ไม่ได้ถูกตรึงยังอยู่ที่เดิมบนจอ = ห่างจากที่ควรอยู่มากขึ้น
    fn shift(&mut self, by: Point) {
        for (j, row) in self.off.iter_mut().enumerate() {
            for (i, d) in row.iter_mut().enumerate() {
                if (i, j) != self.pin {
                    d.0 -= by.0;
                    d.1 -= by.1;
                }
            }
        }
    }

    fn spring(&mut self, pin_moved: Point) {
        let before = self.off;
        let short = self.home.w.min(self.home.h) as f32;
        for j in 0..4 {
            for i in 0..4 {
                if (i, j) == self.pin {
                    // เพิ่งถูกตรึงขณะแกว่งอยู่: กลับเข้าที่ในไม่กี่สิบมิลลิวินาที
                    let d = &mut self.off[j][i];
                    (d.0, d.1) = (d.0 * 0.8, d.1 * 0.8);
                    self.speed[j][i] = (pin_moved.0 / STEP, pin_moved.1 / STEP);
                    continue;
                }
                // สปริงเส้นหนึ่งดึงแรงเท่ากับที่สองปลายห่างจากที่ควรอยู่ต่างกันเท่าไร
                let (d, mut pull) = (before[j][i], (0.0, 0.0));
                let near = [(i.wrapping_sub(1), j), (i + 1, j), (i, j.wrapping_sub(1)), (i, j + 1)];
                for (a, b) in near.into_iter().filter(|&(a, b)| a < 4 && b < 4) {
                    pull.0 += before[b][a].0 - d.0;
                    pull.1 += before[b][a].1 - d.1;
                }
                let v = &mut self.speed[j][i];
                v.0 += (pull.0 * STIFF - v.0 * DRAG) * STEP;
                v.1 += (pull.1 * STIFF - v.1 * DRAG) * STEP;
                let mut d = (d.0 + v.0 * STEP, d.1 + v.1 * STEP);
                let gone = (i.abs_diff(self.pin.0) + j.abs_diff(self.pin.1)) as f32;
                let most = short * REACH * gone;
                let far2 = d.0 * d.0 + d.1 * d.1;
                if far2 > most * most {
                    // ยืดสุดแล้ว: ดึงกลับมาที่ขอบเขต (ไม่มี sqrt ใน core: ประมาณ 1/รากที่สองด้วยวิธีนิวตัน)
                    let k = most * inverse_root(far2);
                    d = (d.0 * k, d.1 * k);
                }
                self.off[j][i] = d;
            }
        }
    }

    fn grabbed(&self) -> Point {
        let r = self.home;
        (r.x as f32 + self.grab.0 * r.w as f32, r.y as f32 + self.grab.1 * r.h as f32)
    }

    fn surface(&self, back: Point) -> Bend {
        Bend { rect: self.home, off: self.off.map(|row| row.map(|p| (p.0 - back.0, p.1 - back.1))) }
    }

    // ผิวที่จะวาดตอนนี้
    pub fn bend(&self) -> Bend {
        self.surface(self.hold)
    }
}

fn inverse_root(x: f32) -> f32 {
    let mut y = f32::from_bits(0x5F37_59DF - (x.to_bits() >> 1)); // เดาจากเลขชี้กำลัง ผิดไม่เกิน 4%
    for _ in 0..2 {
        y *= 1.5 - 0.5 * x * y * y;
    }
    y
}

// ---------- วาดด้วย CPU ----------

type Corner = (f32, f32, f32, f32); // (x, y บนจอ, x, y ในภาพ)

// แบ่งกรอบ area เป็นช่อง ๆ แล้วส่งสามเหลี่ยมของแต่ละช่องที่อยู่ในส่วนที่กำลังวาดให้ paint (ช่องที่, จำนวนช่อง, สามเหลี่ยม)
fn mesh(bend: &Bend, area: Rect, clip: Rect, mut paint: impl FnMut((i32, i32), (i32, i32), [Corner; 3])) {
    let (across, down) = Bend::cells(area);
    let corner = |i: i32, j: i32| {
        let (u, v) = ((area.w * i / across) as f32, (area.h * j / down) as f32);
        let p = bend.at(area.x as f32 + u, area.y as f32 + v);
        (p.0, p.1, u, v)
    };
    for j in 0..down {
        for i in 0..across {
            let [a, b, d, e] = [corner(i, j), corner(i + 1, j), corner(i, j + 1), corner(i + 1, j + 1)];
            let (top, end) = (a.1.min(b.1).min(d.1).min(e.1), a.1.max(b.1).max(d.1).max(e.1));
            if end < clip.y as f32 || top > clip.bottom() as f32 {
                continue; // ช่องนี้อยู่นอกแถบที่คอร์นี้วาด
            }
            paint((i, j), (across, down), [a, b, d]);
            paint((i, j), (across, down), [d, b, e]);
        }
    }
}

// เงาที่โค้งตามหน้าต่าง: ดำจาง ๆ ซ้อนกันหลายชั้นแบบเดียวกับเงาปกติ วาดเฉพาะช่องริม (ตรงกลางถูกหน้าต่างบังอยู่แล้ว)
pub fn shadow(c: &mut Canvas, bend: &Bend) {
    let r = bend.rect;
    for (grow, lower, alpha) in [(8, 6, 12), (6, 5, 14), (4, 4, 18), (2, 3, 24), (1, 1, 30)] {
        let area = Rect::new(r.x - grow, r.y - grow + lower, r.w + 2 * grow, r.h + 2 * grow);
        let clip = c.clip();
        mesh(bend, area, clip, |(i, j), (across, down), t| {
            if i == 0 || j == 0 || i == across - 1 || j == down - 1 {
                // คูณทุกช่องสีพร้อมกัน: แยกไบต์คู่กับไบต์คี่ จะได้ไม่ล้นเข้าหากัน
                let keep = 256 - alpha;
                c.fill_triangle(t, |_, _, old| Some((old & 0xFF00FF) * keep >> 8 & 0xFF00FF | (old >> 8 & 0xFF00FF) * keep & 0xFF00FF00));
            }
        });
    }
}

pub fn draw(c: &mut Canvas, bend: &Bend, picture: &[u32]) {
    let r = bend.rect;
    let (w, h) = (r.w, r.h);
    if w <= 0 || h <= 0 || picture.len() < (w * h) as usize {
        return;
    }
    let point = |x: i32, y: i32| picture[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize];
    let clip = c.clip();
    mesh(bend, r, clip, |(i, j), (across, down), t| {
        // มุมโค้งของหน้าต่าง: ตรวจเฉพาะช่องที่มุม
        if (i == 0 || i == across - 1) && (j == 0 || j == down - 1) {
            c.fill_triangle(t, |x, y, _| (!cut(x, y, w, h)).then(|| point(x, y)));
        } else {
            c.fill_triangle(t, |x, y, _| Some(point(x, y)));
        }
    });
}

// จุดนี้อยู่นอกมุมโค้งของหน้าต่างไหม
fn cut(x: i32, y: i32, w: i32, h: i32) -> bool {
    let (dx, dy) = (ROUND - x.min(w - 1 - x), ROUND - y.min(h - 1 - y));
    dx > 0 && dy > 0 && dx * dx + dy * dy > ROUND * ROUND + ROUND
}
