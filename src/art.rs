// art.rs — ไอคอนภาพและพื้นหลังของ desktop (วาดเองทั้งหมดด้วย tools/make_art.py)
//
// แนวคิด:
// - ไอคอนแต่ละตัวเก็บเป็นภาพโปร่งแสงห้าขนาด: จุดหนึ่งมีสีกับ "ความทึบ" (alpha) ขอบไอคอนจึงกลืนกับพื้นทุกสี
//   สีคูณ alpha ไว้แล้ว (premultiplied) ตอนวาดเหลือแค่ สีใหม่ = ไอคอน + พื้น x (1 - alpha)
// - พื้นหลังเป็น JPEG ถอดในงานเบื้องหลังครั้งเดียว แล้วเก็บเป็นภาพขนาดเท่าจอ: วาดใหม่ = ก๊อปแถว ไม่ต้องคำนวณ
// - ทุกคอร์วาดพร้อมกัน ภาพจึงต้องอยู่นิ่งตลอดไป (leak) และประกาศว่าพร้อมด้วยตัวแปร atomic

use crate::gfx::{Canvas, Rect, Rgb};
use crate::image::Image;
use crate::spin::SpinLock;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

const SIZES: [usize; 5] = [18, 28, 44, 56, 88]; // ตัวสุดท้ายเป็นต้นแบบของไอคอนที่กำลังขยายใน Dock
const EACH: usize = (18 * 18 + 28 * 28 + 44 * 44 + 56 * 56 + 88 * 88) * 4;
const COUNT: usize = Icon::Video as usize + 1; // Video = ตัวสุดท้ายใน enum
const FIRST: u32 = 0xE800; // ไอคอนภาพแทนด้วยตัวอักษรช่วงนี้ (ช่วง "ใช้ส่วนตัว" ของ Unicode) ส่งผ่าน (Rgb, char) เดิมได้เลย

// ลำดับต้องตรงกับ tools/art/icons.html
#[derive(Clone, Copy, PartialEq)]
#[repr(u32)]
pub enum Icon {
    Files, Terminal, NetSurf, Editor, Store, Tasks, Settings, Viewer, Music, Program, Trash, TrashFull, Start,
    Network, Sound, Bluetooth, Display, Palette, Keyboard, Storage, Accounts, About, Folder, File, Page,
    Calculator, Calendar, Clock, Zip, Video,
}

impl Icon {
    pub const fn look(self) -> (Rgb, char) {
        let c = match char::from_u32(FIRST + self as u32) {
            Some(c) => c,
            None => '?',
        };
        (Rgb(90, 96, 112), c)
    }

    pub fn draw(self, c: &mut Canvas, x: i32, y: i32, size: i32) {
        draw(c, x, y, size, self.look().1);
    }
}

static ICONS: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

pub fn init() {
    match crate::image::inflate_zlib(include_bytes!("art/icons.bin"), COUNT * EACH) {
        Ok(data) if data.len() == COUNT * EACH => ICONS.store(Box::leak(data.into_boxed_slice()).as_mut_ptr(), Ordering::Release),
        _ => serial_println!("art: icons.bin does not match art.rs"),
    }
}

// วาดไอคอนกลางกรอบ size x size (ขนาดที่มีใกล้ที่สุดที่ไม่ล้น) คืน false = ตัวอักษรนี้ไม่ใช่ไอคอนภาพ
pub fn draw(c: &mut Canvas, x: i32, y: i32, size: i32, letter: char) -> bool {
    if let Some((side, p)) = program_picture(letter, size) {
        c.draw_rgba_scaled(x, y, size, side, p);
        return true;
    }
    let which = SIZES.iter().rposition(|&s| s as i32 <= size).unwrap_or(0);
    let Some(pixels) = picture(letter, which) else { return false };
    let side = SIZES[which] as i32;
    let inset = (size - side) / 2;
    c.draw_rgba(x + inset, y + inset, side, pixels);
    true
}

// ขนาดไหนก็ได้ถึง 88: ย่อจากภาพใหญ่สุด (Dock ขยายไอคอนทีละพิกเซล)
pub fn draw_scaled(c: &mut Canvas, x: i32, y: i32, size: i32, letter: char) -> bool {
    if program_picture(letter, size).is_some() {
        return draw(c, x, y, size, letter);
    }
    let Some(pixels) = picture(letter, SIZES.len() - 1) else { return false };
    c.draw_rgba_scaled(x, y, size, SIZES[SIZES.len() - 1], pixels);
    true
}

fn picture(letter: char, which: usize) -> Option<&'static [u8]> {
    let index = (letter as u32).wrapping_sub(FIRST) as usize;
    let data = ICONS.load(Ordering::Acquire);
    if index >= COUNT || data.is_null() {
        return None;
    }
    let side = SIZES[which];
    let start = index * EACH + SIZES[..which].iter().map(|s| s * s * 4).sum::<usize>();
    // SAFETY: init เก็บก้อนยาว COUNT * EACH ไว้ตลอดไปและไม่มีใครแก้ start + ภาพนี้อยู่ในก้อนเสมอ
    Some(unsafe { core::slice::from_raw_parts(data.add(start), side * side * 4) })
}

// ---------- ไอคอนของโปรแกรม Linux ----------

// โปรแกรมจาก Debian: แต่ละชื่อได้ที่ของตัวเองใน Dock ไอคอนจริงของมันมาจาก linux_apps.rs
// ไม่มีไอคอน (หรือเป็น SVG) = อักษรตัวแรกบนสีประจำชื่อ วาดครั้งเดียวแล้วย่อขยายเหมือนไอคอนภาพ
const PROGRAM: usize = 44;
const PROGRAM_FIRST: u32 = 0xF000;
const PROGRAM_MOST: usize = 128; // ชื่อที่จำได้ (จำตลอดไป) โปรแกรมเกเรตั้งชื่อใหม่ไม่จบ = เกินนี้ใช้ไอคอนรวม

// ภาพโปร่งแสงหนึ่งขนาด: (กี่จุดต่อด้าน, เนื้อ)
type Picture = (usize, &'static [u8]);

struct Program {
    name: &'static str,
    pictures: Vec<Picture>,          // จากใหญ่ไปเล็ก ทีละครึ่ง: ย่อจากขนาดใกล้เคียงแล้วไม่แตก
    command: Option<&'static str>, // เปิดด้วยคำสั่งนี้ (None = รู้จักแค่จากหน้าต่างที่มันเปิด)
}

static PROGRAMS: SpinLock<Vec<Program>> = SpinLock::new(Vec::new());

pub fn program(name: &str) -> Option<u16> {
    let find = |all: &[Program]| all.iter().position(|p| p.name == name).map(|i| i as u16);
    let known = PROGRAMS.lock();
    if known.len() >= PROGRAM_MOST || find(&known).is_some() {
        return find(&known);
    }
    drop(known); // วาดโดยไม่ถือล็อก: คอร์ที่กำลังวาดจอจะได้ไม่ต้องรอ
    let pictures = sizes(PROGRAM, letter_picture(name));
    let mut known = PROGRAMS.lock();
    find(&known).or_else(|| {
        known.push(Program { name: Box::leak(String::from(name).into_boxed_str()), pictures, command: None });
        Some((known.len() - 1) as u16)
    })
}

// โปรแกรมที่ติดตั้งอยู่ (linux_apps.rs): ใส่ไอคอนจริงและคำสั่งเปิดให้ชื่อนี้
pub fn adopt(name: &str, picture: Option<crate::image::Image>, command: &str) -> Option<u16> {
    let index = program(name)?;
    let pictures = picture.map(|image| {
        // พอดีกรอบ 88 จุด กลางกรอบ แล้วคูณความทึบไว้ก่อน (แบบที่ draw_rgba ต้องการ)
        const BIG: usize = 88;
        let mut out = alloc::vec![0u8; BIG * BIG * 4];
        let (w, h) = (image.width, image.height);
        let most = w.max(h);
        for y in 0..BIG {
            for x in 0..BIG {
                // เฉลี่ยทุกจุดของภาพเดิมที่ตกในช่องนี้ ถ่วงด้วยความทึบ
                let range = |v: usize, inset: usize| (v * most / BIG, ((v + 1) * most / BIG).max(v * most / BIG + 1), inset);
                let ((x0, x1, dx), (y0, y1, dy)) = (range(x, (most - w) / 2), range(y, (most - h) / 2));
                let (mut sum, mut n) = ([0u32; 4], 0);
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        n += 1;
                        let (Some(px), Some(py)) = (sx.checked_sub(dx).filter(|v| *v < w), sy.checked_sub(dy).filter(|v| *v < h)) else { continue };
                        let p = image.pixels[py * w + px];
                        let a = 255 - (p >> 24); // image.rs เก็บความใส (0 = ทึบ)
                        for (s, v) in sum.iter_mut().zip([p & 255, p >> 8 & 255, p >> 16 & 255]) {
                            *s += v * a / 255;
                        }
                        sum[3] += a;
                    }
                }
                let at = (y * BIG + x) * 4;
                for (o, s) in out[at..at + 4].iter_mut().zip(sum) {
                    *o = (s / n) as u8;
                }
            }
        }
        sizes(BIG, out)
    });
    let mut known = PROGRAMS.lock();
    let p = known.get_mut(index as usize)?;
    if let Some(pictures) = pictures.filter(|new| new.first().map(|n| n.1) != p.pictures.first().map(|o| o.1)) {
        p.pictures = pictures;
    }
    if p.command != Some(command) {
        p.command = Some(Box::leak(String::from(command).into_boxed_str()));
    }
    Some(index)
}

pub fn program_command(index: u16) -> Option<&'static str> {
    PROGRAMS.lock().get(index as usize).and_then(|p| p.command)
}

// ภาพนี้กับขนาดครึ่งหนึ่งของมันลงไปเรื่อย ๆ (อยู่ตลอดไป: ไอคอนหนึ่งตัว ~40 KB มีได้ไม่เกิน PROGRAM_MOST ชื่อ)
fn sizes(side: usize, picture: Vec<u8>) -> Vec<Picture> {
    let mut out = Vec::new();
    let (mut side, mut now) = (side, picture);
    loop {
        let kept: &'static [u8] = Box::leak(now.into_boxed_slice());
        out.push((side, kept));
        if side <= 22 {
            return out;
        }
        let half = side / 2;
        now = (0..half * half * 4).map(|i| {
            let (x, y, k) = (i / 4 % half * 2, i / 4 / half * 2, i % 4);
            let at = |x: usize, y: usize| kept[(y * side + x) * 4 + k] as u32;
            ((at(x, y) + at(x + 1, y) + at(x, y + 1) + at(x + 1, y + 1) + 2) / 4) as u8
        }).collect();
        side = half;
    }
}

pub fn program_name(index: u16) -> &'static str {
    PROGRAMS.lock().get(index as usize).map_or("Program", |p| p.name)
}

pub fn program_look(index: u16) -> (Rgb, char) {
    (Rgb(90, 96, 112), char::from_u32(PROGRAM_FIRST + index as u32).unwrap_or('?'))
}

// ขนาดเล็กสุดที่ยังไม่เล็กกว่าที่จะวาด
fn program_picture(letter: char, size: i32) -> Option<Picture> {
    let index = (letter as u32).wrapping_sub(PROGRAM_FIRST) as usize;
    if index >= PROGRAM_MOST {
        return None;
    }
    let known = PROGRAMS.lock();
    let pictures = &known.get(index)?.pictures;
    pictures.iter().rev().find(|p| p.0 as i32 >= size).or(pictures.first()).copied()
}

fn letter_picture(name: &str) -> Vec<u8> {
    const COLORS: [Rgb; 8] = [
        Rgb(58, 122, 226), Rgb(224, 92, 74), Rgb(52, 158, 104), Rgb(140, 92, 214),
        Rgb(222, 138, 40), Rgb(34, 150, 170), Rgb(206, 78, 138), Rgb(98, 112, 136),
    ];
    const SIDE: i32 = PROGRAM as i32;
    let color = COLORS[name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) as usize % COLORS.len()];
    let first: String = name.chars().take(1).collect();
    let format = crate::gfx::PixelFormat { red_shift: 16, green_shift: 8, blue_shift: 0 };
    let square = Rect::new(2, 2, SIDE - 4, SIDE - 4); // ขอบว่างเท่าไอคอนตัวอื่น
    // สองผืน: หน้าตา (ทึบทั้งผืน) กับรูปร่าง (ขาว = มีภาพ) แล้วรวมเป็นภาพโปร่งแสงผืนเดียว
    let (mut face, mut shape) = (alloc::vec![0u32; PROGRAM * PROGRAM], alloc::vec![0u32; PROGRAM * PROGRAM]);
    let mut c = Canvas::new(&mut face, PROGRAM, PROGRAM, PROGRAM, format);
    for y in 0..SIDE {
        // สว่างบน เข้มล่าง แบบไอคอนที่เหลือ
        let light = |v: u8| (v as i32 + (SIDE / 2 - y) * 5 / 4).clamp(0, 255) as u8;
        c.fill_rect(Rect::new(0, y, SIDE, 1), Rgb(light(color.0), light(color.1), light(color.2)));
    }
    let w = crate::gfx::text_width_big(&first);
    c.draw_text_scaled((SIDE - w) / 2, (SIDE - 32) / 2, &first, Rgb(255, 255, 255), 2);
    Canvas::new(&mut shape, PROGRAM, PROGRAM, PROGRAM, format).blend_round(square, 10, Rgb(255, 255, 255), 255);
    let mut out = Vec::with_capacity(PROGRAM * PROGRAM * 4);
    for (f, s) in face.iter().zip(&shape) {
        let a = s & 255;
        out.extend([f & 255, f >> 8 & 255, f >> 16 & 255].map(|v| (v * a / 255) as u8));
        out.push(a as u8);
    }
    out
}

// ---------- พื้นหลัง ----------

// Arc: คนที่กำลังวาดถือภาพเดิมไว้ได้จนวาดเสร็จ แม้เพิ่งมีภาพขนาดใหม่มาแทน (แล้วภาพเก่าคืน RAM เอง)
static LAKE: SpinLock<Option<Arc<Image>>> = SpinLock::new(None);
static LOADING: AtomicBool = AtomicBool::new(false);
static CHANGED: AtomicBool = AtomicBool::new(false);

pub fn lake() -> Option<Arc<Image>> {
    LAKE.lock().clone()
}

// มีภาพใหม่ตั้งแต่ถามครั้งก่อนไหม
pub fn take_changed() -> bool {
    CHANGED.load(Ordering::Relaxed) && CHANGED.swap(false, Ordering::AcqRel)
}

// เตรียมภาพให้พอดีจอ w x h ในงานเบื้องหลัง (ระหว่างนั้น wallpaper.rs วาดไล่สีแทน)
pub fn load_lake(w: usize, h: usize) {
    if lake().is_some_and(|i| (i.width, i.height) == (w, h)) || LOADING.swap(true, Ordering::AcqRel) {
        return;
    }
    // ถอดภาพใช้ ~25 MB ชั่วคราว: เครื่อง RAM น้อยใช้พื้นหลังไล่สีไป
    if crate::heap::free_bytes() < 72 << 20 {
        LOADING.store(false, Ordering::Release);
        return;
    }
    let task = crate::tasks::spawn("wallpaper", false, move || {
        match crate::image::decode(include_bytes!("art/lake.jpg")) {
            Ok(image) => {
                let image = Arc::new(cover(image, w, h));
                let old = LAKE.lock().replace(image);
                drop(old); // คืนหลังปล่อยกุญแจแล้ว
            }
            Err(_) => serial_println!("art: lake.jpg cannot be read"),
        }
        LOADING.store(false, Ordering::Release);
        CHANGED.store(true, Ordering::Release); // หลัง LOADING: ถ้าจอเปลี่ยนขนาดไปอีกแล้ว desktop จะสั่งทำใหม่ได้ทันที
        String::new()
    });
    match task {
        Some(id) => crate::tasks::release(id),
        None => LOADING.store(false, Ordering::Release),
    }
}

// ย่อ/ขยายให้เต็ม w x h พอดี ส่วนที่เกินตัดออกเท่ากันสองข้าง แต่ละจุด = เฉลี่ยจุดต้นทางที่มันทับอยู่
fn cover(image: Image, w: usize, h: usize) -> Image {
    if (image.width, image.height) == (w, h) {
        return image;
    }
    // ส่วนของภาพเดิมที่ใช้ (สัดส่วนเท่าจอ)
    let (cw, ch) = if image.width * h > image.height * w { (image.height * w / h, image.height) } else { (image.width, image.width * h / w) };
    let (left, top) = ((image.width - cw) / 2, (image.height - ch) / 2);
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        let (y0, y1) = (top + y * ch / h, top + ((y + 1) * ch / h).max(y * ch / h + 1));
        for x in 0..w {
            let (x0, x1) = (left + x * cw / w, left + ((x + 1) * cw / w).max(x * cw / w + 1));
            let (mut r, mut g, mut b, mut n) = (0, 0, 0, 0);
            for sy in y0..y1.min(image.height) {
                for &p in &image.pixels[sy * image.width + x0..sy * image.width + x1.min(image.width)] {
                    (r, g, b, n) = (r + (p >> 16 & 255), g + (p >> 8 & 255), b + (p & 255), n + 1);
                }
            }
            let n: u32 = n.max(1);
            pixels.push((r / n) << 16 | (g / n) << 8 | b / n);
        }
    }
    Image { width: w, height: h, pixels }
}

pub fn draw_lake(c: &mut Canvas, r: Rect) -> bool {
    let Some(image) = lake() else { return false };
    c.draw_image(r, image.width, image.height, &image.pixels);
    true
}
