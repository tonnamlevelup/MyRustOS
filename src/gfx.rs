// gfx.rs — เครื่องมือวาดรูป: สี, สี่เหลี่ยม, วงกลม, ตัวหนังสือ, ลูกศรเมาส์
//
// แนวคิด:
// - Canvas = "ผืนผ้าใบ" คือก้อนพิกเซล (slice ของ u32) พร้อมความกว้าง ความสูง
//   วาดลง Canvas ได้ทั้งหน่วยความจำจอจริง และ back buffer ในหน่วยความจำปกติ (ดู framebuffer.rs)
// - stride = จำนวนพิกเซลต่อหนึ่งแถวในหน่วยความจำ (อาจมากกว่าความกว้างที่มองเห็น)
// - พิกัดใช้ i32 (ติดลบได้) เพราะหน้าต่างอาจถูกลากจนเลยขอบจอ ส่วนที่อยู่นอกจอจะถูกตัดทิ้ง (clipping)

// - SIMD (Single Instruction, Multiple Data) = คำสั่ง CPU ที่คำนวณหลายค่าพร้อมกัน CPU 64 บิตทุกตัวมีชุด SSE2:
//   รีจิสเตอร์กว้าง 128 บิต = 4 พิกเซลต่อคำสั่ง ใช้กับงานที่ทำซ้ำทุกจุด (ผสมสี ตัวหนังสือ)
//   ทุกฟังก์ชันที่เร่งแล้วยังเก็บแบบทีละจุดไว้คู่กัน ใช้กับเศษท้ายแถว และใช้เทียบว่าภาพเหมือนกันทุกจุด (self_test)

use crate::smooth::Face;
use crate::font::{FONT, GLYPH_HEIGHT, GLYPH_WIDTH};
use core::arch::x86_64::*;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::font_thai::THAI_FONT;

// รหัสตัวอักษรในฟอนต์ของเรา (glyph) 16 บิต:
//   0x000-0x0FF = ฟอนต์ CP437 เดิม (ASCII + สัญลักษณ์)
//   0x100-0x17F = ภาษาไทย U+0E00-U+0E7F (ลบ 0xE00 แล้วบวก 0x100)
// type = ตั้งชื่อเล่นให้ชนิดข้อมูล (Glyph ก็คือ u16 นั่นแหละ แต่อ่านโค้ดแล้วรู้ว่าใช้ทำอะไร)
pub type Glyph = u16;
const THAI_BASE: Glyph = 0x100;

// รูปของ glyph 16 แถว
// ตัวที่ฟอนต์ไม่มีแต่คำนวณรูปได้: ช่องแบ่งส่วน ▁▂▎▛▜ (U+2580-259F) และจุดเบรลล์ ⠋⠙⠹ (U+2800-28FF)
// โปรแกรมใน Terminal ใช้วาดรูป แถบความคืบหน้า และตัวหมุนระหว่างรอ
const BLOCKS: Glyph = 0x200;
const DOTS: Glyph = 0x300;

const fn block(n: usize) -> [u8; 16] {
    // บิตของสี่ช่องย่อย: 1 = บนซ้าย 2 = บนขวา 4 = ล่างซ้าย 8 = ล่างขวา (U+2596 ถึง U+259F)
    const QUARTERS: [u8; 10] = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14];
    let mut rows = [0u8; 16];
    let mut y = 0;
    while y < 16 {
        rows[y] = match n {
            0x01..=0x07 if y >= 16 - 2 * n => 0xFF, // สูงขึ้นมาจากล่าง n ใน 8
            0x09..=0x0F => !(0xFF >> (0x10 - n)),   // กว้างจากซ้าย 7 ถึง 1 ใน 8
            0x14 if y < 2 => 0xFF,
            0x15 => 0x01,
            0x16..=0x1F => {
                let half = if y < 8 { QUARTERS[n - 0x16] & 3 } else { QUARTERS[n - 0x16] >> 2 };
                (if half & 1 != 0 { 0xF0 } else { 0 }) | (if half & 2 != 0 { 0x0F } else { 0 })
            }
            _ => 0,
        };
        y += 1;
    }
    rows
}

const fn dots(n: usize) -> [u8; 16] {
    const PLACES: [(usize, u8); 8] = [(0, 0x60), (1, 0x60), (2, 0x60), (0, 0x06), (1, 0x06), (2, 0x06), (3, 0x60), (3, 0x06)];
    let mut rows = [0u8; 16];
    let mut i = 0;
    while i < 8 {
        if n >> i & 1 != 0 {
            let (row, bits) = PLACES[i];
            rows[row * 4 + 1] |= bits;
            rows[row * 4 + 2] |= bits;
        }
        i += 1;
    }
    rows
}

static BLOCK_ROWS: [[u8; 16]; 32] = {
    let mut all = [[0; 16]; 32];
    let mut i = 0;
    while i < 32 {
        all[i] = block(i);
        i += 1;
    }
    all
};
static DOT_ROWS: [[u8; 16]; 256] = {
    let mut all = [[0; 16]; 256];
    let mut i = 0;
    while i < 256 {
        all[i] = dots(i);
        i += 1;
    }
    all
};

fn glyph_rows(g: Glyph) -> &'static [u8] {
    if g >= BLOCKS && g < BLOCKS + 32 {
        return &BLOCK_ROWS[(g - BLOCKS) as usize];
    }
    if g >= DOTS && g < DOTS + 256 {
        return &DOT_ROWS[(g - DOTS) as usize];
    }
    if g >= THAI_BASE && g < THAI_BASE + 0x80 {
        &THAI_FONT[(g - THAI_BASE) as usize]
    } else {
        let b = (g & 0xFF) as usize;
        &FONT[b * GLYPH_HEIGHT..(b + 1) * GLYPH_HEIGHT]
    }
}

// สระบน/ล่าง และวรรณยุกต์ของไทย ("ตัวซ้อน" combining mark) ไม่กินช่องของตัวเอง
// แต่วาดซ้อนบนช่องของพยัญชนะตัวก่อนหน้า: ั ิ ี ึ ื ุ ู ฺ ็ ่ ้ ๊ ๋ ์ ํ ๎
pub fn is_combining(g: Glyph) -> bool {
    matches!(g, 0x131 | 0x134..=0x13A | 0x147..=0x14E)
}

pub fn is_combining_char(c: char) -> bool {
    matches!(c as u32, 0xE31 | 0xE34..=0xE3A | 0xE47..=0xE4E)
}

// สีแบบ RGB: tuple struct = struct ที่ช่องไม่มีชื่อ เรียกด้วยลำดับ .0 .1 .2
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

// แต่ละการ์ดจอเรียงสีในพิกเซลต่างกันได้ เก็บไว้ว่าแดง เขียว น้ำเงิน อยู่บิตที่เท่าไร
#[derive(Clone, Copy)]
pub struct PixelFormat {
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

impl PixelFormat {
    pub fn encode(&self, c: Rgb) -> u32 {
        (c.0 as u32) << self.red_shift | (c.1 as u32) << self.green_shift | (c.2 as u32) << self.blue_shift
    }

    // กลับกันกับ encode: อ่านค่าพิกเซลบนจอเป็นสี (ใช้ผสมสีแบบโปร่งแสง)
    pub fn decode(&self, v: u32) -> Rgb {
        Rgb((v >> self.red_shift) as u8, (v >> self.green_shift) as u8, (v >> self.blue_shift) as u8)
    }
}

// สี่เหลี่ยมบนจอ: มุมซ้ายบน (x, y) กว้าง w สูง h
#[derive(Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    // สี่เหลี่ยมเล็กที่สุดที่ครอบทั้งสองอัน (ใช้รวม "พื้นที่ที่ต้องวาดใหม่")
    pub fn union(&self, other: Rect) -> Rect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect::new(x, y, self.right().max(other.right()) - x, self.bottom().max(other.bottom()) - y)
    }

    // ส่วนที่ซ้อนทับกัน ถ้าไม่ทับกันเลยจะได้ Rect ว่าง (w หรือ h ≤ 0)
    pub fn intersect(&self, other: Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        Rect::new(x, y, self.right().min(other.right()) - x, self.bottom().min(other.bottom()) - y)
    }
}

// 'a = lifetime: Canvas ยืมก้อนพิกเซลมา จึงมีอายุได้ไม่เกินเจ้าของก้อนนั้น
pub const ROUND: i32 = 10; // รัศมีมุมหน้าต่าง
pub type Corners = [u32; (ROUND * ROUND * 4) as usize];

pub fn corners(r: Rect) -> [Rect; 4] {
    let (x, y) = (r.right() - ROUND, r.bottom() - ROUND);
    [(r.x, r.y), (x, r.y), (r.x, y), (x, y)].map(|(x, y)| Rect::new(x, y, ROUND, ROUND))
}

// จุดที่ห่างจากมุม (dx, dy) ของมุมทั้งสี่
fn corner_points(r: Rect, dx: i32, dy: i32) -> [(i32, i32); 4] {
    let (x1, y1) = (r.right() - 1 - dx, r.bottom() - 1 - dy);
    [(r.x + dx, r.y + dy), (x1, r.y + dy), (r.x + dx, y1), (x1, y1)]
}

// จุดนี้อยู่ในวงโค้งรัศมี radius กี่ส่วนจาก 256 (ลองดู 4 x 4 ตำแหน่งในจุดเดียว)
fn corner_cover(radius: i32, dx: i32, dy: i32) -> u32 {
    let mut hit = 0;
    for i in 0..4 {
        for j in 0..4 {
            // หน่วย 1/8 จุด จะได้ใช้เลขจำนวนเต็ม
            let (x, y) = (radius * 8 - (dx * 8 + i * 2 + 1), radius * 8 - (dy * 8 + j * 2 + 1));
            hit += (x * x + y * y <= radius * radius * 64) as u32;
        }
    }
    hit * 16
}

pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    stride: usize,
    pub format: PixelFormat,
    // พื้นที่ที่อนุญาตให้วาด (clip): ตอนวาดเฉพาะส่วนที่เปลี่ยน ทุกอย่างนอกกรอบนี้ถูกข้ามทันที
    // เช่น ลากขอบหน้าต่างเล็ก ๆ ไม่ต้องเสียเวลาระบายพื้นหลังทั้งจอ = ลื่นขึ้นมาก
    clip: Rect,
    // ผืนนี้อาจเป็นแค่ "แถบ" หนึ่งของจอ (แบ่งวาดหลายคอร์) หรือภาพของหน้าต่างบานเดียว (compose.rs):
    // pixels เริ่มที่จุดซ้ายบนของ area และวาดออกนอก area ไม่ได้
    area: Rect,
    fast: bool,
}

// ปิดได้เฉพาะตอนวัดเวลาเทียบ (คำสั่ง gfxbench)
pub static FAST: AtomicBool = AtomicBool::new(true);

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize, stride: usize, format: PixelFormat) -> Canvas<'a> {
        Canvas::band(pixels, width, 0, height, stride, format)
    }

    // แถบแนวนอนของจอ แถว top ถึง top + rows พิกัดที่ใช้วาดยังเป็นพิกัดของทั้งจอเหมือนเดิม
    // แต่ละคอร์ได้ slice คนละช่วง Rust จึงรับรองได้ว่าไม่มีสองคอร์เขียนจุดเดียวกัน
    pub fn band(pixels: &'a mut [u32], width: usize, top: usize, rows: usize, stride: usize, format: PixelFormat) -> Canvas<'a> {
        Canvas::part(pixels, Rect::new(0, top as i32, width as i32, rows as i32), stride, format)
    }

    // ภาพของสี่เหลี่ยม area ในฉาก (อยู่นอกจอบางส่วนก็ได้) คนวาดยังใช้พิกัดของฉากเหมือนเดิม
    pub fn part(pixels: &'a mut [u32], area: Rect, stride: usize, format: PixelFormat) -> Canvas<'a> {
        Canvas { pixels, stride, format, clip: area, area, fast: FAST.load(Ordering::Relaxed) }
    }

    // ตำแหน่งในก้อนพิกเซลของจุด (x, y)
    fn at(&self, x: i32, y: i32) -> usize {
        (y - self.area.y) as usize * self.stride + (x - self.area.x) as usize
    }

    // สีเรียงแบบ 0x00RRGGBB เหมือนภาพของเรา (การ์ดจอส่วนใหญ่) ก๊อปค่าได้เลย ไม่ต้องแปลง
    fn same_layout(&self) -> bool {
        self.format.red_shift == 16 && self.format.green_shift == 8 && self.format.blue_shift == 0
    }

    // จำกัดการวาดให้อยู่ใน r (ตัดกับขอบจอด้วย)
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = r.intersect(self.area);
    }

    pub fn clip(&self) -> Rect {
        self.clip
    }

    // พื้นที่ที่วาดได้จริง (fill_rect ตัดกับกรอบนี้)
    pub fn bounds(&self) -> Rect {
        self.clip
    }

    // ระบายสี่เหลี่ยม (ตัดส่วนที่เกินจอออกก่อน)
    pub fn fill_rect(&mut self, r: Rect, color: Rgb) {
        let r = r.intersect(self.bounds());
        if r.is_empty() {
            return;
        }
        let value = self.format.encode(color);
        for y in r.y..r.bottom() {
            let start = self.at(r.x, y);
            // .fill() = ใส่ค่าเดียวกันทั้ง slice เร็วกว่าวนใส่ทีละตัวเอง
            self.pixels[start..start + r.w as usize].fill(value);
        }
    }

    // ระบายแบบโปร่งแสง (เหมือนกระจกฝ้าของ Windows): สีใหม่ = สีเดิม + (สีที่ทา - สีเดิม) * alpha / 256
    // alpha 0 = ใสหมด, 255 = ทึบเกือบเต็ม ต้องอ่านพิกเซลเดิมทุกตัว จึงช้ากว่า fill_rect เล็กน้อย
    pub fn blend_rect(&mut self, r: Rect, color: Rgb, alpha: u32) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        let a = alpha as i32;
        let mix = |old: u8, new: u8| -> u8 { (old as i32 + (new as i32 - old as i32) * a / 256) as u8 };
        let format = self.format;
        // แบบ SIMD คิดทีละไบต์ จึงใช้ได้เมื่อแต่ละสีกินไบต์ของตัวเองพอดี
        let simd = self.fast && alpha < 256 && [format.red_shift, format.green_shift, format.blue_shift].iter().all(|s| s % 8 == 0);
        for y in r.y..r.bottom() {
            let start = self.at(r.x, y);
            let row = &mut self.pixels[start..start + r.w as usize];
            // เศษที่ไม่ครบ 4 จุดท้ายแถว (หรือทั้งแถวถ้าไม่ใช้ SIMD) ทำทีละจุด
            let done = if simd { blend_row(row, format.encode(color), format.encode(Rgb(255, 255, 255)), alpha as i16) } else { 0 };
            for p in &mut row[done..] {
                let old = format.decode(*p);
                *p = format.encode(Rgb(mix(old.0, color.0), mix(old.1, color.1), mix(old.2, color.2)));
            }
        }
    }

    // ระบายสีพื้นหลังแบบไล่สีจากบนลงล่าง ระหว่างสี top กับ bottom
    pub fn fill_gradient(&mut self, r: Rect, top: Rgb, bottom: Rgb) {
        for i in 0..r.h {
            // mix = ผสมสีตามสัดส่วน i / h
            let mix = |a: u8, b: u8| -> u8 { (a as i32 + (b as i32 - a as i32) * i / r.h.max(1)) as u8 };
            let c = Rgb(mix(top.0, bottom.0), mix(top.1, bottom.1), mix(top.2, bottom.2));
            self.fill_rect(Rect::new(r.x, r.y + i, r.w, 1), c);
        }
    }

    // วาดเส้นขอบสี่เหลี่ยมหนา 1 พิกเซล
    pub fn stroke_rect(&mut self, r: Rect, color: Rgb) {
        self.fill_rect(Rect::new(r.x, r.y, r.w, 1), color);
        self.fill_rect(Rect::new(r.x, r.bottom() - 1, r.w, 1), color);
        self.fill_rect(Rect::new(r.x, r.y, 1, r.h), color);
        self.fill_rect(Rect::new(r.right() - 1, r.y, 1, r.h), color);
    }

    // วาดรูป (พิกเซล 0x00RRGGBB ขนาด src_w x src_h) ให้เต็มกรอบ dest ย่อ/ขยายแบบหยิบจุดที่ใกล้ที่สุด
    // (nearest neighbor: ขยายแล้วเห็นพิกเซลเป็นสี่เหลี่ยมคม ๆ ไม่เบลอ) วาดเฉพาะส่วนที่อยู่ใน clip
    pub fn draw_image(&mut self, dest: Rect, src_w: usize, src_h: usize, pixels: &[u32]) {
        let r = dest.intersect(self.clip);
        if r.is_empty() || src_w == 0 || src_h == 0 || pixels.len() < src_w * src_h {
            return;
        }
        let same = self.same_layout();
        let fast = self.fast && same;
        let mut last_row: Option<(usize, usize)> = None; // (แถวต้นทาง, ตำแหน่งแถวที่วาดไปแล้ว)
        // หารทุกจุดช้ามาก: เดินทีละจุดบวกเศษสะสมแทน (แบบ Bresenham) ได้คำตอบเดียวกับการหารเป๊ะ
        let (dw, first) = (dest.w as usize, (r.x - dest.x) as usize * src_w);
        let (step, extra) = (src_w / dw, src_w % dw);
        for y in r.y..r.bottom() {
            let sy = (y - dest.y) as usize * src_h / dest.h as usize;
            let src_row = &pixels[sy * src_w..sy * src_w + src_w];
            let start = self.at(r.x, y);
            let n = r.w as usize;
            if fast {
                if let Some((row, from)) = last_row.filter(|l| l.0 == sy) {
                    // ภาพขยาย: แถวนี้เหมือนแถวก่อน ก๊อปทั้งแถว
                    self.pixels.copy_within(from..from + n, start);
                    last_row = Some((row, start));
                    continue;
                }
                last_row = Some((sy, start));
                if src_w == dw {
                    let from = (r.x - dest.x) as usize;
                    self.pixels[start..start + n].copy_from_slice(&src_row[from..from + n]);
                    continue;
                }
                let (mut sx, mut rest) = (first / dw, first % dw);
                for p in &mut self.pixels[start..start + n] {
                    *p = src_row[sx];
                    sx += step;
                    rest += extra;
                    if rest >= dw {
                        rest -= dw;
                        sx += 1;
                    }
                }
                continue;
            }
            for x in r.x..r.right() {
                let p = src_row[(x - dest.x) as usize * src_w / dest.w as usize];
                self.pixels[start + (x - r.x) as usize] = if same { p } else { self.format.encode(Rgb((p >> 16) as u8, (p >> 8) as u8, p as u8)) };
            }
        }
    }

    // วางภาพแบบย่อ/ขยาย + โปร่งแสง (alpha 0-256) ภาพต้องเข้ารหัสสีแบบเดียวกับ canvas นี้แล้ว (แอนิเมชันหน้าต่าง)
    pub fn blend_image(&mut self, dest: Rect, src_w: usize, src_h: usize, pixels: &[u32], alpha: u32) {
        let r = dest.intersect(self.clip);
        if r.is_empty() || src_w == 0 || src_h == 0 || pixels.len() < src_w * src_h || alpha == 0 {
            return;
        }
        let alpha = alpha.min(256);
        let (dw, first) = (dest.w as usize, (r.x - dest.x) as usize * src_w);
        let (step, extra) = (src_w / dw, src_w % dw);
        let mut part = [0u32; 64]; // ย่อ/ขยายทีละ 64 จุดไว้ตรงนี้ก่อน แล้วผสมทีเดียว
        for y in r.y..r.bottom() {
            let sy = (y - dest.y) as usize * src_h / dest.h as usize;
            let src_row = &pixels[sy * src_w..sy * src_w + src_w];
            let start = self.at(r.x, y);
            let (mut sx, mut rest) = (first / dw, first % dw);
            for line in self.pixels[start..start + r.w as usize].chunks_mut(64) {
                for p in &mut part[..line.len()] {
                    *p = src_row[sx];
                    sx += step;
                    rest += extra;
                    if rest >= dw {
                        rest -= dw;
                        sx += 1;
                    }
                }
                let done = if self.fast { mix_row(line, &part, alpha as i16) } else { 0 };
                for (d, s) in line.iter_mut().zip(&part).skip(done) {
                    *d = mix(*d, *s, alpha);
                }
            }
        }
    }

    // สามเหลี่ยมหนึ่งอันจากภาพที่ถูกบิด (wobble.rs): แต่ละมุม = (x, y บนจอ, x, y ในภาพ)
    // color ได้ (x, y ในภาพ, สีเดิมบนจอ) คืนสีใหม่ None = จุดนี้ไม่ต้องวาด
    // จุดภาพเป็นของสามเหลี่ยมที่คลุม "กลางจุด" เท่านั้น สามเหลี่ยมที่ชนกันจึงไม่มีรอยแยกและไม่ทับกัน
    pub fn fill_triangle(&mut self, mut t: [(f32, f32, f32, f32); 3], color: impl Fn(i32, i32, u32) -> Option<u32>) {
        t.sort_unstable_by(|a, b| a.1.total_cmp(&b.1)); // บนลงล่าง
        let [a, b, c] = t;
        let area = (b.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (b.1 - a.1);
        if area.abs() < 0.001 {
            return;
        }
        let up = |v: f32| {
            let n = v as i32; // ปัดขึ้น
            if (n as f32) < v { n + 1 } else { n }
        };
        // ขยับไปทางขวาหนึ่งจุด (หรือลงหนึ่งแถว) ตำแหน่งในภาพเปลี่ยนไปเท่าไร: เท่ากันทั้งสามเหลี่ยม
        let slope = |p: f32, q: f32| ((p * (c.1 - a.1) - q * (b.1 - a.1)) / area, (q * (b.0 - a.0) - p * (c.0 - a.0)) / area);
        let ((ux, uy), (vx, vy)) = (slope(b.2 - a.2, c.2 - a.2), slope(b.3 - a.3, c.3 - a.3));
        let along = |p: (f32, f32, f32, f32), q: (f32, f32, f32, f32), y: f32| p.0 + (q.0 - p.0) * (y - p.1) / (q.1 - p.1);
        for y in up(a.1 - 0.5).max(self.clip.y)..up(c.1 - 0.5).min(self.clip.bottom()) {
            let middle = y as f32 + 0.5;
            let (p, q) = (along(a, c, middle), if middle < b.1 { along(a, b, middle) } else { along(b, c, middle) });
            let (x0, x1) = (up(p.min(q) - 0.5).max(self.clip.x), up(p.max(q) - 0.5).min(self.clip.right()));
            if x0 >= x1 {
                continue;
            }
            let (dx, dy) = (x0 as f32 + 0.5 - a.0, middle - a.1);
            // เลข 16.16: เดินทีละจุดด้วยการบวกอย่างเดียว
            let fixed = |v: f32| (v * 65536.0) as i32;
            let (mut u, mut v) = (fixed(a.2 + dx * ux + dy * uy), fixed(a.3 + dx * vx + dy * vy));
            let (du, dv) = (fixed(ux), fixed(vx));
            let start = self.at(x0, y);
            for pixel in &mut self.pixels[start..start + (x1 - x0) as usize] {
                if let Some(value) = color(u >> 16, v >> 16, *pixel) {
                    *pixel = value;
                }
                u = u.wrapping_add(du);
                v = v.wrapping_add(dv);
            }
        }
    }

    // ผสมสีลงแถว y ตั้งแต่ x0 ถึงก่อน x1 (alpha 0-256) สีของแต่ละจุดถามจาก color (ภาพที่ถูกบิด: anim.rs)
    pub fn blend_run(&mut self, y: i32, x0: i32, x1: i32, alpha: u32, color: impl Fn(i32) -> u32) {
        let r = Rect::new(x0, y, x1 - x0, 1).intersect(self.clip);
        if r.is_empty() || alpha == 0 {
            return;
        }
        let alpha = alpha.min(256);
        let (start, mut x) = (self.at(r.x, y), r.x);
        let mut part = [0u32; 64];
        for line in self.pixels[start..start + r.w as usize].chunks_mut(64) {
            for p in &mut part[..line.len()] {
                *p = color(x);
                x += 1;
            }
            let done = if self.fast { mix_row(line, &part, alpha as i16) } else { 0 };
            for (d, s) in line.iter_mut().zip(&part).skip(done) {
                *d = mix(*d, *s, alpha);
            }
        }
    }

    // ก๊อปภาพขนาด w x h (แถวละ w พิกเซล 0x00RRGGBB) มาวางที่ (x, y) แบบ 1:1 เฉพาะส่วนที่อยู่ทั้งใน clip และ limit
    // (หน้าต่างของโปรแกรมผู้ใช้: ภาพอาจใหญ่กว่ากรอบหน้าต่างชั่วครู่ ห้ามล้นออกไปทับหน้าต่างอื่น)
    pub fn blit(&mut self, x: i32, y: i32, w: i32, h: i32, pixels: &[u32], limit: Rect) {
        let r = Rect::new(x, y, w, h).intersect(self.clip).intersect(limit);
        if r.is_empty() || pixels.len() < (w * h) as usize {
            return;
        }
        let same = self.same_layout();
        for row in r.y..r.bottom() {
            let src = ((row - y) * w + (r.x - x)) as usize;
            let dst = self.at(r.x, row);
            let n = r.w as usize;
            if same {
                self.pixels[dst..dst + n].copy_from_slice(&pixels[src..src + n]);
            } else {
                for i in 0..n {
                    let p = pixels[src + i];
                    self.pixels[dst + i] = self.format.encode(Rgb((p >> 16) as u8, (p >> 8) as u8, p as u8));
                }
            }
        }
    }

    // เหมือน blit แต่ภาพมีความทึบต่อจุด (0xAARRGGBB สีคูณความทึบมาแล้ว): ผล = ภาพ + ของเดิม x (255 - ทึบ) / 255
    pub fn blend(&mut self, x: i32, y: i32, w: i32, h: i32, pixels: &[u32], limit: Rect) {
        let r = Rect::new(x, y, w, h).intersect(self.clip).intersect(limit);
        if r.is_empty() || pixels.len() < (w * h) as usize {
            return;
        }
        for row in r.y..r.bottom() {
            let src = ((row - y) * w + (r.x - x)) as usize;
            let dst = self.at(r.x, row);
            for (d, &s) in self.pixels[dst..dst + r.w as usize].iter_mut().zip(&pixels[src..src + r.w as usize]) {
                match s >> 24 {
                    0 => {}
                    255 => *d = self.format.encode(Rgb((s >> 16) as u8, (s >> 8) as u8, s as u8)),
                    a => {
                        let old = self.format.decode(*d);
                        let mix = |new: u32, old: u8| ((new & 255) + old as u32 * (255 - a) / 255).min(255) as u8;
                        *d = self.format.encode(Rgb(mix(s >> 16, old.0), mix(s >> 8, old.1), mix(s, old.2)));
                    }
                }
            }
        }
    }

    // ภาพโปร่งแสง side x side: จุดละ 4 ไบต์ B G R A สีคูณ alpha มาแล้ว  ผล = ภาพ + พื้นเดิม x (255 - alpha) / 255
    pub fn draw_rgba(&mut self, x: i32, y: i32, side: i32, pixels: &[u8]) {
        let r = Rect::new(x, y, side, side).intersect(self.clip);
        if r.is_empty() {
            return; // กว้างติดลบได้เมื่อไม่ทับกันเลย
        }
        for row in r.y..r.bottom() {
            let from = (((row - y) * side + (r.x - x)) * 4) as usize;
            let start = self.at(r.x, row);
            for (p, s) in self.pixels[start..start + r.w as usize].iter_mut().zip(pixels[from..].chunks_exact(4)) {
                match s[3] {
                    0 => {}
                    255 => *p = self.format.encode(Rgb(s[2], s[1], s[0])),
                    a => {
                        let old = self.format.decode(*p);
                        let mix = |new: u8, old: u8| (new as u32 + old as u32 * (255 - a as u32) / 255).min(255) as u8;
                        *p = self.format.encode(Rgb(mix(s[2], old.0), mix(s[1], old.1), mix(s[0], old.2)));
                    }
                }
            }
        }
    }

    // แบบเดียวกับ draw_rgba แต่ย่อ/ขยายเป็น size (ไม่เกิน 96) จุดปลายทาง = เฉลี่ยสี่จุดต้นทางรอบ ๆ ตามระยะ (bilinear)
    pub fn draw_rgba_scaled(&mut self, x: i32, y: i32, size: i32, side: usize, pixels: &[u8]) {
        let r = Rect::new(x, y, size, size).intersect(self.clip);
        if r.is_empty() || !(1..=96).contains(&size) || side < 2 || pixels.len() < side * side * 4 {
            return;
        }
        // ตำแหน่งในภาพต้นทาง: (จุดซ้าย, เศษ 0-255) คำนวณครั้งเดียวใช้ได้ทั้งแนวนอนและแนวตั้ง
        let mut place = [(0usize, 0u32); 96];
        for (i, p) in place[..size as usize].iter_mut().enumerate() {
            let at = ((2 * i + 1) * side * 128 / size as usize).saturating_sub(128).min((side - 1) * 256 - 1);
            *p = (at / 256, (at % 256) as u32);
        }
        for row in r.y..r.bottom() {
            let (sy, fy) = place[(row - y) as usize];
            let start = self.at(r.x, row);
            for i in 0..r.w as usize {
                let (sx, fx) = place[i + (r.x - x) as usize];
                let at = (sy * side + sx) * 4;
                let below = at + side * 4;
                let one = |k: usize| {
                    let top = pixels[at + k] as u32 * (256 - fx) + pixels[at + 4 + k] as u32 * fx;
                    let low = pixels[below + k] as u32 * (256 - fx) + pixels[below + 4 + k] as u32 * fx;
                    (top * (256 - fy) + low * fy + 32768) >> 16
                };
                let a = one(3);
                if a == 0 {
                    continue;
                }
                let p = &mut self.pixels[start + i];
                let old = self.format.decode(*p);
                let mix = |new: u32, old: u8| (new + old as u32 * (255 - a) / 255).min(255) as u8;
                *p = self.format.encode(Rgb(mix(one(2), old.0), mix(one(1), old.1), mix(one(0), old.2)));
            }
        }
    }

    // สี่เหลี่ยมโปร่งแสงมุมโค้งเรียบ (จุดตรงขอบโค้งจางตามส่วนที่ถูกทับจริง)
    pub fn blend_round(&mut self, r: Rect, radius: i32, color: Rgb, alpha: u32) {
        let radius = radius.min(r.w / 2).min(r.h / 2).max(0);
        if r.intersect(self.clip).is_empty() {
            return;
        }
        self.blend_rect(Rect::new(r.x, r.y + radius, r.w, r.h - 2 * radius), color, alpha);
        self.blend_rect(Rect::new(r.x + radius, r.y, r.w - 2 * radius, radius), color, alpha);
        self.blend_rect(Rect::new(r.x + radius, r.bottom() - radius, r.w - 2 * radius, radius), color, alpha);
        for dy in 0..radius {
            for dx in 0..radius {
                let a = alpha * corner_cover(radius, dx, dy) / 256;
                if a > 0 {
                    for (px, py) in corner_points(r, dx, dy) {
                        self.blend_rect(Rect::new(px, py, 1, 1), color, a);
                    }
                }
            }
        }
    }

    // มุมโค้งของหน้าต่าง: เก็บภาพข้างใต้ตรงมุมไว้ก่อนวาด แล้วเอากลับมาผสมหลังวาดเสร็จ
    // (แอปวาดเป็นสี่เหลี่ยมเต็มได้เหมือนเดิม ไม่ต้องรู้เรื่องมุม)
    pub fn grab_corners(&self, r: Rect) -> Corners {
        let mut saved = [0; (ROUND * ROUND * 4) as usize];
        if !self.touches_corners(r) {
            return saved;
        }
        for dy in 0..ROUND {
            for dx in 0..ROUND {
                for (k, (px, py)) in corner_points(r, dx, dy).into_iter().enumerate() {
                    if self.clip.contains(px, py) {
                        saved[((dy * ROUND + dx) * 4) as usize + k] = self.pixels[self.at(px, py)];
                    }
                }
            }
        }
        saved
    }

    pub fn round_corners(&mut self, r: Rect, saved: &Corners) {
        if !self.touches_corners(r) {
            return;
        }
        for dy in 0..ROUND {
            for dx in 0..ROUND {
                let cover = corner_cover(ROUND, dx, dy);
                if cover >= 256 {
                    continue;
                }
                for (k, (px, py)) in corner_points(r, dx, dy).into_iter().enumerate() {
                    if self.clip.contains(px, py) {
                        let under = self.format.decode(saved[((dy * ROUND + dx) * 4) as usize + k]);
                        self.blend_rect(Rect::new(px, py, 1, 1), under, (256 - cover).min(255));
                    }
                }
            }
        }
    }

    // ส่วนที่กำลังวาดโดนมุมไหนของ r ไหม
    fn touches_corners(&self, r: Rect) -> bool {
        corners(r).iter().any(|q| !q.intersect(self.clip).is_empty())
    }

    pub fn put_pixel(&mut self, x: i32, y: i32, color: Rgb) {
        let c = self.clip;
        if x >= c.x && y >= c.y && x < c.right() && y < c.bottom() {
            let value = self.format.encode(color);
            let i = self.at(x, y);
            self.pixels[i] = value;
        }
    }

    // วงกลมทึบ: ระบายพิกเซลที่ห่างจากศูนย์กลางไม่เกิน r (dx² + dy² ≤ r²)
    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, color: Rgb) {
        if Rect::new(cx - r, cy - r, 2 * r + 1, 2 * r + 1).intersect(self.clip).is_empty() {
            return;
        }
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r * r {
                    self.put_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    // ภาพขาวดำแบบมีเทา: จุดละ 4 บิต (0 = ไม่ทับ, 15 = ทับเต็ม) ผสมสี fg ตามส่วน (ตัวอักษรของฟอนต์เรียบ)
    pub fn cover(&mut self, x: i32, y: i32, w: i32, h: i32, bits: &[u8], fg: Rgb) {
        let r = Rect::new(x, y, w, h).intersect(self.clip);
        if r.is_empty() {
            return;
        }
        let value = self.format.encode(fg);
        for py in r.y..r.bottom() {
            let start = self.at(r.x, py);
            let first = ((py - y) * w + r.x - x) as usize;
            for (i, p) in self.pixels[start..start + r.w as usize].iter_mut().enumerate() {
                let n = first + i;
                match bits[n / 2] >> (n % 2 * 4) & 15 {
                    0 => {}
                    15 => *p = value,
                    a => *p = mix(*p, value, a as u32 * 17),
                }
            }
        }
    }

    // วาดตัวอักษรหนึ่งตัวจากฟอนต์ 8x16: ไล่ 16 แถว แต่ละแถวดู 8 บิต บิตไหนเป็น 1 ก็ระบาย
    // bg = Some(สี) จะระบายพื้นหลังด้วย, None = พื้นหลังโปร่งใส (เห็นของที่อยู่ข้างใต้)
    pub fn draw_char(&mut self, x: i32, y: i32, byte: u8, fg: Rgb, bg: Option<Rgb>) {
        self.draw_glyph(x, y, byte as Glyph, fg, bg);
    }

    pub fn draw_glyph(&mut self, x: i32, y: i32, g: Glyph, fg: Rgb, bg: Option<Rgb>) {
        if Rect::new(x, y, GLYPH_WIDTH as i32, GLYPH_HEIGHT as i32).intersect(self.clip).is_empty() {
            return; // ตัวนี้อยู่นอกพื้นที่ที่ต้องวาด ข้ามเลย
        }
        if let Some(bg) = bg {
            self.fill_rect(Rect::new(x, y, GLYPH_WIDTH as i32, GLYPH_HEIGHT as i32), bg);
        }
        let c = self.clip;
        if self.fast && x >= c.x && x + GLYPH_WIDTH as i32 <= c.right() {
            // เห็นเต็มความกว้าง: วาดทีละแถว แถวละ 8 จุดพร้อมกัน (เช็กขอบแค่ครั้งเดียวต่อแถว)
            let value = self.format.encode(fg);
            for (row, &bits) in glyph_rows(g).iter().enumerate() {
                let y = y + row as i32;
                if bits != 0 && y >= c.y && y < c.bottom() {
                    let i = self.at(x, y);
                    let line: &mut [u32; 8] = (&mut self.pixels[i..i + 8]).try_into().unwrap();
                    glyph_row(line, bits, value);
                }
            }
            return;
        }
        for (row, bits) in glyph_rows(g).iter().enumerate() {
            for col in 0..GLYPH_WIDTH {
                // 0x80 >> col = บิตที่ col นับจากซ้าย
                if bits & (0x80 >> col) != 0 {
                    self.put_pixel(x + col as i32, y + row as i32, fg);
                }
            }
        }
    }

    // วาดข้อความแบบขยาย scale เท่า: แต่ละจุดของฟอนต์กลายเป็นสี่เหลี่ยม scale x scale พิกเซล
    // (ฟอนต์เรามีขนาดเดียว 8x16 ขยายแบบนี้ได้ตัวใหญ่ที่ขอบเป็นขั้นบันไดนิดหน่อย แต่อ่านง่าย)
    pub fn draw_text_scaled(&mut self, x: i32, y: i32, text: &str, fg: Rgb, scale: i32) -> i32 {
        if scale == 2 && crate::smooth::on() {
            return crate::smooth::draw(self, x, y, text, fg, Face::Big);
        }
        let mut cx = x;
        for c in text.chars() {
            let g = to_glyph(c);
            if is_combining(g) && cx > x {
                // ตัวซ้อน: วาดทับช่องก่อนหน้า ไม่ขยับไปช่องถัดไป
                self.draw_glyph_scaled(cx - GLYPH_WIDTH as i32 * scale, y, g, fg, scale);
                continue;
            }
            self.draw_glyph_scaled(cx, y, g, fg, scale);
            cx += GLYPH_WIDTH as i32 * scale;
        }
        cx - x
    }

    pub fn draw_glyph_scaled(&mut self, x: i32, y: i32, g: Glyph, fg: Rgb, scale: i32) {
        if scale == 1 {
            self.draw_glyph(x, y, g, fg, None);
            return;
        }
        for (row, bits) in glyph_rows(g).iter().enumerate() {
            for col in 0..GLYPH_WIDTH {
                if bits & (0x80 >> col) != 0 {
                    self.fill_rect(Rect::new(x + col as i32 * scale, y + row as i32 * scale, scale, scale), fg);
                }
            }
        }
    }

    // วาดข้อความทั้งบรรทัด คืนค่าความกว้างที่ใช้ไป (พิกเซล)
    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, fg: Rgb) -> i32 {
        if crate::smooth::on() {
            return crate::smooth::draw(self, x, y, text, fg, Face::Text);
        }
        self.draw_text_mono(x, y, text, fg)
    }

    // ตัวหนา (มีเฉพาะฟอนต์เรียบ) ใช้คู่กับ text_width_bold
    pub fn draw_text_bold(&mut self, x: i32, y: i32, text: &str, fg: Rgb) -> i32 {
        if crate::smooth::on() {
            return crate::smooth::draw(self, x, y, text, fg, Face::Bold);
        }
        self.draw_text_mono(x, y, text, fg)
    }

    // ฟอนต์พิกเซลเสมอ ทุกช่องกว้าง 8 เท่ากัน (โค้ดใน Editor ต้องตรงแถว)
    pub fn draw_text_mono(&mut self, x: i32, y: i32, text: &str, fg: Rgb) -> i32 {
        let mut cx = x;
        for c in text.chars() {
            let g = to_glyph(c);
            if is_combining(g) && cx > x {
                self.draw_glyph(cx - GLYPH_WIDTH as i32, y, g, fg, None);
                continue;
            }
            self.draw_glyph(cx, y, g, fg, None);
            cx += GLYPH_WIDTH as i32;
        }
        cx - x
    }

    // วาดรูปจาก "ภาพตัวอักษร": '#' = สี dark, '.' = สี light, ช่องว่าง = โปร่งใส
    pub fn draw_bitmap(&mut self, x: i32, y: i32, rows: &[&str], dark: Rgb, light: Rgb) {
        for (dy, row) in rows.iter().enumerate() {
            for (dx, c) in row.bytes().enumerate() {
                match c {
                    b'#' => self.put_pixel(x + dx as i32, y + dy as i32, dark),
                    b'.' => self.put_pixel(x + dx as i32, y + dy as i32, light),
                    _ => {}
                }
            }
        }
    }
}

// ---------- SIMD (SSE2) ----------
// ชื่อคำสั่งอ่านแบบนี้: _mm = 128 บิต, epu8/epi16/epi32 = มองเป็นเลข 8/16/32 บิตกี่ตัว

// ผสมสี new (alpha/256) ลงบนทั้งแถว ทีละ 4 พิกเซล คืนจำนวนจุดที่ทำไปแล้ว
// สูตรเดิม old + (new - old) * a / 256 ปัดเศษเข้าหาศูนย์ จึงแยกเป็นสองทิศที่ไม่ติดลบ:
//   ส่วนที่ต้องสว่างขึ้น (new - old) กับส่วนที่ต้องมืดลง (old - new) อย่างหนึ่งเป็น 0 เสมอ คูณแล้วเลื่อนบิตได้ผลตรงกันพอดี
fn blend_row(row: &mut [u32], new: u32, keep: u32, alpha: i16) -> usize {
    let count = row.len() / 4 * 4;
    // SAFETY: SSE2 มีใน CPU 64 บิตทุกตัว และอ่าน/เขียนไม่เกิน count จุดของ row (loadu/storeu ไม่ต้องเรียงแนว)
    unsafe {
        let new = _mm_set1_epi32(new as i32);
        let keep = _mm_set1_epi32(keep as i32); // ล้างไบต์ที่ไม่ใช่สี ให้เหมือน encode
        let alpha = _mm_set1_epi16(alpha);
        let zero = _mm_setzero_si128();
        // ไบต์ 16 ตัว x alpha / 256: ขยายเป็น 16 บิตก่อน (255 x 255 ไม่ล้น) แล้วบีบกลับ
        let scale = |v: __m128i| {
            let low = _mm_srli_epi16(_mm_mullo_epi16(_mm_unpacklo_epi8(v, zero), alpha), 8);
            let high = _mm_srli_epi16(_mm_mullo_epi16(_mm_unpackhi_epi8(v, zero), alpha), 8);
            _mm_packus_epi16(low, high)
        };
        for i in (0..count).step_by(4) {
            let p = row.as_mut_ptr().add(i) as *mut __m128i;
            let old = _mm_and_si128(_mm_loadu_si128(p), keep);
            let up = scale(_mm_subs_epu8(new, old)); // subs = ลบแบบไม่ต่ำกว่า 0
            let down = scale(_mm_subs_epu8(old, new));
            _mm_storeu_si128(p, _mm_sub_epi8(_mm_add_epi8(old, up), down));
        }
    }
    count
}

// ผสมสองสีทีละไบต์: (เก่า x (256 - a) + ใหม่ x a) / 256
fn mix(old: u32, new: u32, alpha: u32) -> u32 {
    let (a, b) = (old.to_le_bytes(), new.to_le_bytes());
    u32::from_le_bytes(core::array::from_fn(|i| ((a[i] as u32 * (256 - alpha) + b[i] as u32 * alpha) >> 8) as u8))
}

// แบบเดียวกับ mix แต่ทีละ 4 พิกเซล คืนจำนวนจุดที่ทำไปแล้ว (ผลบวกไม่เกิน 255 x 256 จึงไม่ล้น 16 บิต)
fn mix_row(row: &mut [u32], new: &[u32; 64], alpha: i16) -> usize {
    let count = row.len().min(64) / 4 * 4;
    // SAFETY: อ่าน/เขียนไม่เกิน count จุด ซึ่งไม่เกินทั้ง row และ new
    unsafe {
        let (a, b) = (_mm_set1_epi16(alpha), _mm_set1_epi16(256 - alpha));
        let zero = _mm_setzero_si128();
        for i in (0..count).step_by(4) {
            let p = row.as_mut_ptr().add(i) as *mut __m128i;
            let (old, new) = (_mm_loadu_si128(p), _mm_loadu_si128(new.as_ptr().add(i) as *const __m128i));
            let sum = |o: __m128i, n: __m128i| _mm_srli_epi16(_mm_add_epi16(_mm_mullo_epi16(o, b), _mm_mullo_epi16(n, a)), 8);
            let low = sum(_mm_unpacklo_epi8(old, zero), _mm_unpacklo_epi8(new, zero));
            let high = sum(_mm_unpackhi_epi8(old, zero), _mm_unpackhi_epi8(new, zero));
            _mm_storeu_si128(p, _mm_packus_epi16(low, high));
        }
    }
    count
}

// หนึ่งแถวของตัวอักษร: บิตที่เป็น 1 ได้สี value ที่เหลือคงเดิม
fn glyph_row(line: &mut [u32; 8], bits: u8, value: u32) {
    // SAFETY: line ยาว 8 จุดพอดี = สองรีจิสเตอร์
    unsafe {
        let color = _mm_set1_epi32(value as i32);
        let all = _mm_set1_epi32(bits as i32);
        for (half, which) in [_mm_setr_epi32(0x80, 0x40, 0x20, 0x10), _mm_setr_epi32(8, 4, 2, 1)].into_iter().enumerate() {
            let p = line.as_mut_ptr().add(half * 4) as *mut __m128i;
            let mask = _mm_cmpeq_epi32(_mm_and_si128(all, which), which); // จุดที่ต้องระบาย = 1 ทุกบิต
            _mm_storeu_si128(p, _mm_or_si128(_mm_and_si128(mask, color), _mm_andnot_si128(mask, _mm_loadu_si128(p))));
        }
    }
}

// ก๊อปไปหน่วยความจำจอแบบ write-combining: stream = เขียนทะลุ cache เต็มก้อน 64 ไบต์ (ส่งเข้าการ์ดจอทีเดียว)
// ผู้เรียกต้องเรียก finish_stream หลังก๊อปเสร็จ
pub unsafe fn stream_copy(mut dst: *mut u32, src: &[u32]) {
    let mut i = 0;
    // คำสั่ง stream ต้องการปลายทางที่หาร 16 ลงตัว: ทำเศษหน้าทีละจุดก่อน
    while i < src.len() && dst as usize % 16 != 0 {
        dst.write_volatile(src[i]);
        dst = dst.add(1);
        i += 1;
    }
    while i + 16 <= src.len() {
        let from = src.as_ptr().add(i) as *const __m128i;
        let to = dst as *mut __m128i;
        for k in 0..4 {
            _mm_stream_si128(to.add(k), _mm_loadu_si128(from.add(k)));
        }
        dst = dst.add(16);
        i += 16;
    }
    for &p in &src[i..] {
        dst.write_volatile(p);
        dst = dst.add(1);
    }
}

// ดันสิ่งที่ค้างในบัฟเฟอร์รวมก้อนของ CPU ออกไปที่จอ (ไม่ทำ = บางจุดอาจขึ้นช้า)
pub fn finish_stream() {
    unsafe { _mm_sfence() };
}

// สุ่มวาด count ครั้งทั้งแบบเดิมและแบบเร็วลงสองผืน แล้วเทียบทุกจุด คืนจำนวนครั้งที่ไม่ตรง
pub fn self_test(count: u32) -> u32 {
    const W: usize = 200;
    const H: usize = 120;
    let mut seed = 2_463_534_242u32;
    let mut random = |n: i32| -> i32 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed >> 1) as i32 % n
    };
    let picture: alloc::vec::Vec<u32> = (0..64 * 48).map(|_| random(1 << 24) as u32).collect();
    let mut slow: alloc::vec::Vec<u32> = (0..W * H).map(|_| random(1 << 24) as u32).collect();
    let mut quick = slow.clone();
    let mut wrong = 0;
    for round in 0..count {
        let format = if round % 2 == 0 {
            PixelFormat { red_shift: 16, green_shift: 8, blue_shift: 0 }
        } else {
            PixelFormat { red_shift: 0, green_shift: 8, blue_shift: 16 }
        };
        let r = Rect::new(random(240) - 30, random(150) - 20, random(150) + 1, random(90) + 1);
        let clip = Rect::new(random(150), random(90), random(200) + 1, random(100) + 1);
        let color = Rgb(random(256) as u8, random(256) as u8, random(256) as u8);
        let (kind, alpha, glyph) = (random(5), random(256) as u32, random(0x180) as Glyph);
        for (pixels, fast) in [(&mut slow, false), (&mut quick, true)] {
            let mut c = Canvas::new(pixels, W, H, W, format);
            c.fast = fast;
            c.set_clip(clip);
            match kind {
                0 => c.blend_rect(r, color, alpha),
                1 => c.draw_glyph(r.x, r.y, glyph, color, None),
                2 => c.draw_image(r, 64, 48, &picture),
                3 => c.blend_image(r, 64, 48, &picture, alpha + 1),
                _ => c.blit(r.x, r.y, 64, 48, &picture, r),
            }
        }
        if slow != quick {
            wrong += 1;
            quick.copy_from_slice(&slow);
        }
    }
    wrong
}

// ความกว้างของข้อความเป็นพิกเซล (ทุกช่องกว้าง 8 เท่ากัน ตัวซ้อนของไทยไม่กินช่อง)
pub fn text_width(text: &str) -> i32 {
    if crate::smooth::on() {
        return crate::smooth::width(text, Face::Text);
    }
    text_width_mono(text)
}

pub fn text_width_bold(text: &str) -> i32 {
    if crate::smooth::on() { crate::smooth::width(text, Face::Bold) } else { text_width_mono(text) }
}

// ความกว้างเมื่อวาดด้วย draw_text_scaled ขนาด 2
pub fn text_width_big(text: &str) -> i32 {
    if crate::smooth::on() { crate::smooth::width(text, Face::Big) } else { text_width_mono(text) * 2 }
}

pub fn text_width_mono(text: &str) -> i32 {
    (text.chars().filter(|&c| !is_combining_char(c)).count() * GLYPH_WIDTH) as i32
}

// แปลงตัวอักษร Rust (char) เป็นรหัสในฟอนต์ ASCII ใช้ตรง ๆ ได้ ไทยอยู่ช่วง 0x100
// ฟอนต์ CP437 มีสัญลักษณ์คณิตศาสตร์บางตัวด้วย ที่เหลือแสดงเป็น ■ (0xFE)
pub fn to_glyph(c: char) -> Glyph {
    match c as u32 {
        0xE01..=0xE5B => THAI_BASE + (c as u32 - 0xE00) as Glyph,
        0x2581..=0x2583 | 0x2585..=0x2587 | 0x2589..=0x258B | 0x258D..=0x258F | 0x2594..=0x259F => BLOCKS + (c as u32 - 0x2580) as Glyph,
        0x2800..=0x28FF => DOTS + (c as u32 - 0x2800) as Glyph,
        _ => to_font_byte(c) as Glyph,
    }
}

// ตรงข้ามกับ to_glyph: glyph → ตัวอักษร Unicode (ใช้ตอนคัดลอกข้อความจากจอไปคลิปบอร์ด)
// ฟอนต์ของเราเป็น CP437 (ชุดตัวอักษรของ PC ยุค DOS) ตารางข้างล่างคือ Unicode ของ glyph 0x00-0x1F และ 0x80-0xFF
const CP437_LOW: &str = " ☺☻♥♦♣♠•◘○◙♂♀♪♫☼►◄↕‼¶§▬↨↑↓→←∟↔▲▼";
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

pub fn glyph_char(g: Glyph) -> char {
    match g {
        0x20..=0x7E => g as u8 as char,
        0x00..=0x1F => CP437_LOW.chars().nth(g as usize).unwrap_or('?'),
        0x80..=0xFF => CP437_HIGH.chars().nth(g as usize - 0x80).unwrap_or('?'),
        THAI_BASE..=0x17F => char::from_u32(0xE00 + (g as u32 - THAI_BASE as u32)).unwrap_or('?'),
        BLOCKS..=0x21F => char::from_u32(0x2580 + (g - BLOCKS) as u32).unwrap_or('?'),
        DOTS..=0x3FF => char::from_u32(0x2800 + (g - DOTS) as u32).unwrap_or('?'),
        _ => '?',
    }
}

pub fn to_font_byte(c: char) -> u8 {
    match c {
        c if (c as u32) < 0x80 => c as u8,
        '♪' => 0x0D,
        '÷' => 0xF6,
        '±' => 0xF1,
        '√' => 0xFB,
        '²' => 0xFD,
        '·' => 0xFA,
        // ที่ฟอนต์ไม่มี ใช้ตัวที่ใกล้ที่สุด (โปรแกรมเต็มจอวาดกรอบมุมโค้ง, เครื่องหมายคำพูดแบบสวย)
        '╭' => 0xDA,
        '╮' => 0xBF,
        '╰' => 0xC0,
        '╯' => 0xD9,
        '━' | '–' | '—' | '╌' | '┄' => 0xC4,
        '┃' | '╎' | '┆' => 0xB3,
        '•' | '●' | '⏺' | '◉' | '◐' | '◑' | '◒' | '◓' => 0x07,
        '○' | '◯' | '◌' => 0x09,
        '✻' | '✶' | '✽' | '✢' | '✳' | '✱' | '✲' | '✴' | '✷' | '✸' | '✹' | '✺' | '★' | '☆' => b'*',
        '❯' | '›' => b'>',
        '❮' | '‹' => b'<',
        '✗' | '✘' | '✕' | '✖' | '×' | '☒' => b'x',
        '⎿' | '↳' => 0xC0,
        '⏵' => 0x10,
        '⏸' => 0xBA,
        '⚠' => b'!',
        'ℹ' => b'i',
        '⋮' => b':',
        '╱' => b'/',
        '╲' => b'\\',
        '‘' | '’' => b'\'',
        '“' | '”' => b'"',
        '…' => 0xFA,
        '▽' | '▾' => 0x1F,
        '△' | '▴' => 0x1E,
        '▷' | '▸' => 0x10,
        '◁' | '◂' => 0x11,
        '✓' | '✔' => 0xFB,
        _ => CP437_HIGH.chars().position(|h| h == c).map(|i| 0x80 + i).or_else(|| CP437_LOW.chars().position(|h| h == c)).map_or(0xFE, |g| g as u8),
    }
}

// ลูกศรเมาส์ขนาด 12x19: '#' = ขอบดำ, '.' = เนื้อขาว
pub const ARROW: [&str; 19] = [
    "#           ",
    "##          ",
    "#.#         ",
    "#..#        ",
    "#...#       ",
    "#....#      ",
    "#.....#     ",
    "#......#    ",
    "#.......#   ",
    "#........#  ",
    "#.........# ",
    "#..........#",
    "#......#####",
    "#...#..#    ",
    "#..# #..#   ",
    "#.#  #..#   ",
    "##    #..#  ",
    "      #..#  ",
    "       ##   ",
];
pub const ARROW_WIDTH: i32 = 12;
pub const ARROW_HEIGHT: i32 = 19;

// ---------- ตำแหน่งในข้อความที่มีภาษาไทย ----------
// String ของ Rust เก็บเป็น UTF-8: ตัวไทยหนึ่งตัวกิน 3 ไบต์ และสระบน/ล่าง/วรรณยุกต์ไม่กินช่องบนจอ
// ตำแหน่งเคอร์เซอร์จึงเก็บเป็น "เลขไบต์" ที่ต้องอยู่ต้นตัวอักษรเสมอ แล้วแปลงเป็นช่องบนจอตอนวาด
// "กลุ่มตัวอักษร" (cluster) = ตัวที่กินช่อง + ตัวซ้อนที่ตามมา เช่น "นี้" = น + ี + ้ (1 ช่อง)

// จำนวนช่องที่ข้อความใช้บนจอ
pub fn str_cells(text: &str) -> usize {
    text.chars().filter(|&c| !is_combining_char(c)).count()
}

// ไบต์ที่ช่องที่ n เริ่ม (เกินความยาว = ท้ายข้อความ)
pub fn byte_at_cell(text: &str, n: usize) -> usize {
    let mut seen = 0;
    for (i, c) in text.char_indices() {
        if !is_combining_char(c) {
            if seen == n {
                return i;
            }
            seen += 1;
        }
    }
    text.len()
}

// ต้นตัวอักษรก่อนหน้า (ใช้กับ Backspace: ลบทีละตัว เหมือนพิมพ์ไทยบน Windows ที่ลบวรรณยุกต์ก่อน)
pub fn prev_char(text: &str, at: usize) -> usize {
    text[..at].char_indices().last().map_or(0, |(i, _)| i)
}

// ต้นกลุ่มตัวอักษรก่อนหน้า (ลูกศรซ้าย: ข้ามสระบน/ล่างไปทั้งกลุ่ม)
pub fn prev_cluster(text: &str, at: usize) -> usize {
    let mut i = prev_char(text, at);
    while i > 0 && text[i..].chars().next().map_or(false, is_combining_char) {
        i = prev_char(text, i);
    }
    i
}

// ต้นกลุ่มตัวอักษรถัดไป (ลูกศรขวา, Delete)
pub fn next_cluster(text: &str, at: usize) -> usize {
    let mut chars = text[at..].char_indices();
    chars.next(); // ข้ามตัวแรก
    for (i, c) in chars {
        if !is_combining_char(c) {
            return at + i;
        }
    }
    text.len()
}
