// compose.rs — ให้การ์ดจอประกอบ desktop จากภาพเป็นชั้น ๆ (compositor)
//
// แนวคิด OS:
// - แบบเดิม: ทั้งจอเป็นภาพเดียว ลากหน้าต่างหนึ่งบาน CPU ต้องวาดทุกอย่างที่อยู่ใต้และใกล้มันใหม่
// - แบบนี้: ของแต่ละอย่างเป็น "ภาพของตัวเอง" อยู่ในการ์ด (พื้นหลังกับไอคอน, หน้าต่างบานละภาพ, แผ่นใสของแถบและเมนู)
//   ลากหน้าต่าง = บอกการ์ดว่าภาพนี้ย้ายไปตรงนี้ แล้วให้การ์ดวางซ้อนกันใหม่ทั้งจอ ซึ่งใช้เวลาไม่ถึงมิลลิวินาที
//   Windows (DWM), macOS (WindowServer) และ Linux (Wayland compositor) ทำแบบเดียวกัน
// - CPU ยังเป็นคนวาด "เนื้อ" ของแต่ละภาพ และส่งขึ้นการ์ดเฉพาะส่วนที่เปลี่ยน
// - ของที่ต้องคำนวณทุกจุดของจอ (มุมโค้ง เงานุ่ม เบลอหลังแผ่นใส แปลงสีวิดีโอ) การ์ดทำทั้งหมด
//
// แผ่นใส: โค้ดวาดแถบและเมนูเดิมทาสีทับพื้นเสมอ ไม่รู้จักความใส เราจึงวาดสองรอบ บนพื้นดำและบนพื้นขาว
//   จุดที่ออกมาเหมือนกันทั้งสองรอบ = ทึบ จุดที่ต่างกันมาก = ใส: ความทึบ = 255 - (บนขาว - บนดำ)
//   และภาพบนพื้นดำก็คือ "สีที่คูณความทึบมาแล้ว" พอดี โค้ดวาดทุกอันจึงใช้ต่อได้โดยไม่ต้องแก้
//
// ใช้ได้เมื่อการ์ดมีโหมด 3D และผ่าน virgl::self_test เท่านั้น ไม่งั้น desktop ใช้ทางเดิม (framebuffer.rs)

use crate::anim::Place;
use crate::framebuffer::Screen;
use crate::gfx::{Canvas, PixelFormat, Rect, Rgb, ROUND};
use crate::h264::Picture;
use crate::spin::SpinLock;
use crate::virgl::{self, List, Look, Pen, Quad, Texture, Warp};
use crate::virtio_gpu;
use crate::wobble::Bend;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const FORMAT: PixelFormat = PixelFormat { red_shift: 16, green_shift: 8, blue_shift: 0 };
const REACH: i32 = 56; // ภาพเบลอเอาสีจากไกลสุดกี่จุด
const LEVELS: usize = 3;

pub static COMPOSER: SpinLock<Option<Composer>> = SpinLock::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static OPENED: AtomicBool = AtomicBool::new(false); // เปิด context 3D ไว้แล้ว
static USELESS: AtomicBool = AtomicBool::new(false); // ลองแล้วใช้ไม่ได้ ไม่ต้องลองอีก
static UNSURE: AtomicBool = AtomicBool::new(false); // สร้างของใหม่ในการ์ดแล้วยังไม่ได้ตรวจว่ามันรับ
static SICK: AtomicBool = AtomicBool::new(false);
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static ERRORS_BEFORE: AtomicU32 = AtomicU32::new(0);
pub static FRAMES: AtomicU64 = AtomicU64::new(0);
pub static CPU_TIME: AtomicU64 = AtomicU64::new(0); // เวลา CPU ต่อเฟรม (รอบ TSC รวม)

// คำสั่ง "gpu check": ภาพบนจอต้องเหมือนกับที่ได้เมื่อวาดทุกชั้นใหม่หมด (ไม่มีส่วนไหนค้างของเก่า)
static CHECK_WANTED: AtomicBool = AtomicBool::new(false);
static CHECK_RESULT: SpinLock<Option<String>> = SpinLock::new(None);

pub fn check_job() -> String {
    if !active() {
        return String::from("the CPU draws this desktop, there is nothing to compare");
    }
    CHECK_WANTED.store(true, Ordering::Release);
    while !crate::tasks::should_stop() {
        if let Some(text) = CHECK_RESULT.lock().take() {
            serial_println!("gpu check: {}", text);
            return text;
        }
        crate::tasks::sleep(5);
    }
    String::from("stopped")
}

pub fn check_wanted() -> bool {
    CHECK_WANTED.load(Ordering::Relaxed) && CHECK_WANTED.swap(false, Ordering::AcqRel)
}

pub fn check_done(before: &[u8], after: &[u8], width: i32) {
    let wrong: Vec<usize> = before.chunks_exact(3).zip(after.chunks_exact(3)).enumerate().filter(|(_, (a, b))| a.iter().zip(b.iter()).any(|(a, b)| a.abs_diff(*b) > 1)).map(|(i, _)| i).collect();
    let text = match wrong.first() {
        _ if before.is_empty() || before.len() != after.len() => String::from("could not read the screen back"),
        None => String::from("every point on the screen is right"),
        Some(&i) => alloc::format!("{} points are old, the first at {}, {}", wrong.len(), i as i32 % width, i as i32 / width),
    };
    *CHECK_RESULT.lock() = Some(text);
}

// desktop กำลังถูกประกอบด้วยการ์ดไหม
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub fn opened() -> bool {
    OPENED.load(Ordering::Acquire)
}

// ภาพหนึ่งใบ: ต้นฉบับใน RAM + ตัวจริงในการ์ด
struct Layer {
    pixels: Vec<u32>, // ห้ามย้ายที่: การ์ดจำที่อยู่ไว้
    texture: Texture,
}

impl Layer {
    fn new(list: &mut List, format: u32, width: usize, height: usize) -> Option<Layer> {
        let mut pixels: Vec<u32> = Vec::new();
        pixels.try_reserve_exact(width * height).ok()?;
        pixels.resize(width * height, 0);
        let texture = Texture::source(list, format, width, height, pixels.as_ptr() as *const u8);
        UNSURE.store(true, Ordering::Relaxed);
        Some(Layer { pixels, texture })
    }

    // วาดส่วน part (พิกัดฉาก) เมื่อภาพนี้เริ่มที่ (x, y) ของฉาก แล้วส่งขึ้นการ์ด
    fn paint(&mut self, x: i32, y: i32, part: Rect, draw: impl FnOnce(&mut Canvas)) {
        let whole = Rect::new(x, y, self.texture.width as i32, self.texture.height as i32);
        let part = part.intersect(whole);
        if part.is_empty() {
            return;
        }
        let mut canvas = Canvas::part(&mut self.pixels, whole, whole.w as usize, FORMAT);
        canvas.set_clip(part);
        draw(&mut canvas);
        self.texture.upload(Rect::new(part.x - x, part.y - y, part.w, part.h));
    }

    // ส่วนที่ใช้จริงของภาพ (ภาพของหน้าต่างเผื่อที่ไว้ จะได้ไม่ต้องสร้างใหม่ทุกจุดที่ลากขอบ)
    fn from(&self, part: Rect) -> [f32; 4] {
        let (w, h) = (self.texture.width as f32, self.texture.height as f32);
        [part.x as f32 / w, part.y as f32 / h, part.right() as f32 / w, part.bottom() as f32 / h]
    }
}

struct Film {
    planes: [Vec<u8>; 3],
    textures: [Texture; 3],
    serial: u32,
    from: [f32; 4],
    colors: [f32; 4],
}

// ของที่ต้องคืน RAM หลังการ์ดเลิกอ่านแล้ว
#[derive(Default)]
struct Graves {
    pixels: Vec<Vec<u32>>,
    planes: Vec<[Vec<u8>; 3]>,
}

// สิ่งที่จะวาง เรียงจากล่างขึ้นบน (rect เป็นพิกัดฉาก)
pub enum Item {
    Shadow { rect: Rect, radius: i32, blur: i32, down: i32, alpha: f32 },
    Window { id: u64, rect: Rect, radius: i32 },
    // หน้าต่างที่ภาพมีความทึบต่อจุด (เมนูลอยของโปรแกรม)
    Float { id: u64, rect: Rect },
    Video { id: u64, rect: Rect, window: Rect, radius: i32 },
    // ส่วนหนึ่งของหน้าต่างที่ต้องอยู่เหนือวิดีโอ (แถบควบคุม)
    Patch { id: u64, window: Rect, rect: Rect, radius: i32 },
    // ของที่ตามมาทุกอย่างอยู่บนผิวโค้งนี้ (หน้าต่างที่กำลังแกว่ง) จนกว่าจะเจอ Bend(None)
    Bend(Option<Bend>),
    // ภาพนิ่งของหน้าต่างที่กำลังเปิด/ปิด/ย่อ และเงาของมัน
    Shot { place: Place, alpha: f32 },
    ShotShadow { place: Place, alpha: f32 },
    Flat { rect: Rect, radius: i32, color: Rgb, alpha: f32 },
}

pub struct Composer {
    list: List,
    pen: Pen,
    width: usize,
    height: usize,
    target: Texture,
    base: Layer,
    sheet: Layer,
    white: Vec<u32>, // แผ่นใสที่วาดบนพื้นขาว
    sheet_areas: Vec<Rect>, // ตรงไหนของแผ่นใสมีของอยู่
    blur: [Texture; LEVELS],
    windows: Vec<(u64, Layer)>,
    films: Vec<(u64, Film)>,
    shot: Option<Layer>, // ภาพนิ่งของหน้าต่างที่กำลังเปิด/ปิด/ย่อ
    warp: Warp, // Item::Bend ล่าสุด
    pointer: Option<Layer>,
    graves: Graves,
}

// เริ่มใช้ หรือเปลี่ยนขนาดฉาก None = ใช้การ์ดประกอบไม่ได้ (คนเรียกถอยไปใช้โหมด 2D)
pub fn start(width: usize, height: usize, places: &[Rect]) -> Option<Screen> {
    if USELESS.load(Ordering::Relaxed) || !virtio_gpu::has_3d() || crate::heap::free_bytes() < width * height * 4 * 4 + (96 << 20) {
        return None;
    }
    let mut guard = COMPOSER.lock();
    let ready = match guard.as_mut() {
        Some(c) => c.resize(width, height).then_some(()).ok_or(String::from("not enough memory")),
        None => Composer::new(width, height).map(|c| *guard = Some(c)),
    };
    if let Err(why) = ready {
        serial_println!("compose: the graphics card cannot draw the desktop: {}", why);
        USELESS.store(true, Ordering::Relaxed);
        if let Some(broken) = guard.take() {
            // การ์ดอาจยังอ่านอยู่: รอให้จบก่อนคืน RAM
            virtio_gpu::finish();
            drop(broken);
        }
        ACTIVE.store(false, Ordering::Release);
        return None;
    }
    virtio_gpu::set_picture(guard.as_ref()?.target.id, places);
    ERRORS_BEFORE.store(virtio_gpu::errors(), Ordering::Relaxed);
    if !ACTIVE.swap(true, Ordering::AcqRel) {
        serial_println!("compose: the graphics card draws the desktop");
    }
    Some(Screen::layered(width, height))
}

// การ์ดเริ่มปฏิเสธคำสั่ง หรือเลิกตอบ
pub fn failed() -> bool {
    active() && (SICK.load(Ordering::Relaxed) || virtio_gpu::errors() > ERRORS_BEFORE.load(Ordering::Relaxed))
}

// desktop เรียก 10 ครั้งต่อวินาที: ตรวจเมื่อจอนิ่งแล้วครึ่งวินาที (ใช้เวลาราว 10 ms) และมีของใหม่ในการ์ดตั้งแต่ตรวจครั้งก่อน
pub fn watch() {
    if !active() || !UNSURE.load(Ordering::Relaxed) || crate::pic::ticks() < LAST_FRAME.load(Ordering::Relaxed) + 50 {
        return;
    }
    UNSURE.store(false, Ordering::Relaxed);
    if let Some(c) = COMPOSER.lock().as_mut() {
        c.begin();
        // รายการที่ยังไม่ได้ส่ง (คำสั่งสร้างภาพ) ไปพร้อมกับการตรวจนี้
        if !virgl::healthy(&mut c.pen, &mut c.list) {
            SICK.store(true, Ordering::Relaxed);
        }
    }
}

pub fn stop() {
    if ACTIVE.swap(false, Ordering::AcqRel) {
        USELESS.store(true, Ordering::Relaxed);
        virtio_gpu::finish(); // หลังจากนี้การ์ดไม่อ่าน RAM ของเราแล้ว (หรือถูกรีเซ็ตไปแล้ว)
        *COMPOSER.lock() = None;
    }
}

// ภาพบนจอตอนนี้ (ถ่ายภาพจอ)
pub fn picture(r: Rect) -> Vec<u8> {
    let guard = COMPOSER.lock();
    let Some(c) = guard.as_ref() else { return Vec::new() };
    virtio_gpu::finish();
    let r = r.intersect(Rect::new(0, 0, c.width as i32, c.height as i32));
    match c.target.read(r) {
        Ok(pixels) => pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect(),
        Err(why) => {
            serial_println!("compose: {}", why);
            Vec::new()
        }
    }
}

impl Composer {
    fn new(width: usize, height: usize) -> Result<Composer, String> {
        if !OPENED.load(Ordering::Acquire) {
            virgl::open()?;
            OPENED.store(true, Ordering::Release);
        }
        let mut list = List::default();
        let mut pen = Pen::new(&mut list);
        virgl::self_test(&mut pen, &mut list)?;
        let parts = Composer::parts(&mut list, width, height).ok_or("not enough memory")?;
        let (target, base, sheet, white, blur) = parts;
        Ok(Composer {
            list, pen, width, height, target, base, sheet, white, blur,
            sheet_areas: Vec::new(), windows: Vec::new(), films: Vec::new(), shot: None, warp: Warp::None, pointer: None, graves: Graves::default(),
        })
    }

    #[allow(clippy::type_complexity)]
    fn parts(list: &mut List, width: usize, height: usize) -> Option<(Texture, Layer, Layer, Vec<u32>, [Texture; LEVELS])> {
        let base = Layer::new(list, virgl::BGRX, width, height)?;
        let sheet = Layer::new(list, virgl::BGRA, width, height)?;
        let mut white = Vec::new();
        white.try_reserve_exact(width * height).ok()?;
        white.resize(width * height, 0);
        let target = Texture::target(list, width, height, true);
        let blur = [1, 2, 3].map(|k| Texture::target(list, (width >> k).max(1), (height >> k).max(1), false));
        Some((target, base, sheet, white, blur))
    }

    fn resize(&mut self, width: usize, height: usize) -> bool {
        self.begin();
        let Some((target, base, sheet, white, blur)) = Composer::parts(&mut self.list, width, height) else { return false };
        // ภาพเก่ายังอยู่บนจอจนกว่าภาพใหม่จะขึ้น: virtio_gpu เป็นคนทิ้งให้
        core::mem::replace(&mut self.target, target).drop_from(&mut self.list, true);
        for old in [core::mem::replace(&mut self.base, base), core::mem::replace(&mut self.sheet, sheet)] {
            old.texture.drop_from(&mut self.list, false);
            self.graves.pixels.push(old.pixels);
        }
        for old in core::mem::replace(&mut self.blur, blur) {
            old.drop_from(&mut self.list, false);
        }
        self.white = white;
        self.sheet_areas.clear();
        (self.width, self.height) = (width, height);
        true
    }

    // เริ่มเฟรมใหม่: เฟรมก่อนขึ้นจอแล้ว การ์ดไม่อ่านต้นฉบับอันไหนอยู่
    pub fn begin(&mut self) {
        virtio_gpu::begin_frame();
        self.graves = Graves::default();
        self.list.recycle();
        self.pen.begin();
    }

    // พื้นหลัง + ไอคอน (ทึบ เต็มฉาก) ภาพใหญ่แบ่งให้หลายคอร์ช่วยกัน
    pub fn paint_base(&mut self, screen: &Screen, part: Rect, draw: &(dyn Fn(&mut Canvas) + Sync)) {
        let part = part.intersect(screen.bounds());
        if !part.is_empty() {
            screen.draw_scene(&mut self.base.pixels, part, draw);
            self.base.texture.upload(part);
        }
    }

    // มีภาพของหน้าต่างนี้ที่ใหญ่พอไหม ไม่มี = สร้าง และคืน true (ต้องวาดใหม่ทั้งบาน)
    // see_through = ภาพมีความทึบต่อจุด (หน้าต่างหนึ่งเป็นแบบไหนแล้วไม่เปลี่ยน)
    pub fn window(&mut self, id: u64, width: i32, height: i32, see_through: bool) -> bool {
        let (w, h) = (width.max(1) as usize, height.max(1) as usize);
        let at = self.windows.iter().position(|(i, _)| *i == id);
        if let Some(at) = at {
            let t = &self.windows[at].1.texture;
            if t.width >= w && t.height >= h && t.width <= w + 512 && t.height <= h + 512 {
                return false;
            }
        }
        // เผื่อที่ไว้: ลากขอบให้ใหญ่ขึ้นไม่ต้องสร้างใหม่ทุกครั้ง
        let Some(new) = Layer::new(&mut self.list, if see_through { virgl::BGRA } else { virgl::BGRX }, (w + 191) & !127, (h + 191) & !127) else { return false };
        match at {
            Some(at) => {
                let old = core::mem::replace(&mut self.windows[at].1, new);
                self.bury(old);
            }
            None => self.windows.push((id, new)),
        }
        true
    }

    fn bury(&mut self, layer: Layer) {
        layer.texture.drop_from(&mut self.list, false);
        self.graves.pixels.push(layer.pixels);
    }

    // หน้าต่างที่ปิดไปแล้ว: ทิ้งภาพ
    pub fn keep_only(&mut self, alive: impl Fn(u64) -> bool) {
        while let Some(at) = self.windows.iter().position(|(id, _)| !alive(*id)) {
            let old = self.windows.swap_remove(at).1;
            self.bury(old);
        }
        while let Some(at) = self.films.iter().position(|(id, _)| !alive(*id)) {
            let film = self.films.swap_remove(at).1;
            self.bury_film(film);
        }
    }

    fn bury_film(&mut self, film: Film) {
        for t in film.textures {
            t.drop_from(&mut self.list, false);
        }
        self.graves.planes.push(film.planes);
    }

    pub fn paint_window(&mut self, id: u64, rect: Rect, part: Rect, draw: impl FnOnce(&mut Canvas)) {
        if let Some((_, layer)) = self.windows.iter_mut().find(|(i, _)| *i == id) {
            layer.paint(rect.x, rect.y, part.intersect(rect), draw);
        }
    }

    // แผ่นใส: areas = ตรงไหนมีของอยู่ตอนนี้ ส่วนที่เคยมีแล้วหายไปต้องล้างด้วย
    pub fn paint_sheet(&mut self, dirty: Rect, areas: Vec<Rect>, draw: &dyn Fn(&mut Canvas)) {
        let whole = Rect::new(0, 0, self.width as i32, self.height as i32);
        let old = core::mem::replace(&mut self.sheet_areas, areas);
        let mut parts: Vec<Rect> = Vec::new();
        for area in old.iter().chain(&self.sheet_areas) {
            let part = area.intersect(dirty).intersect(whole);
            if part.is_empty() {
                continue;
            }
            // ชิ้นที่ทับกันรวมเป็นชิ้นเดียว จะได้ไม่วาดซ้ำ
            match parts.iter_mut().find(|p| !p.intersect(part).is_empty()) {
                Some(p) => *p = p.union(part),
                None => parts.push(part),
            }
        }
        for part in parts {
            for (pixels, color) in [(&mut self.sheet.pixels, Rgb(0, 0, 0)), (&mut self.white, Rgb(255, 255, 255))] {
                let mut canvas = Canvas::new(pixels, self.width, self.height, self.width, FORMAT);
                canvas.set_clip(part);
                canvas.fill_rect(part, color);
                draw(&mut canvas);
            }
            for y in part.y as usize..part.bottom() as usize {
                let row = y * self.width + part.x as usize..y * self.width + part.right() as usize;
                for (black, white) in self.sheet.pixels[row.clone()].iter_mut().zip(&self.white[row]) {
                    // ช่องเขียวละเอียดพอเป็นตัวแทนของทั้งสามสี
                    let gap = (white >> 8 & 255).saturating_sub(*black >> 8 & 255);
                    *black = *black & 0xFF_FFFF | (255 - gap) << 24;
                }
            }
            self.sheet.texture.upload(part);
        }
    }

    // ภาพนิ่งของหน้าต่างสำหรับแอนิเมชัน
    pub fn set_shot(&mut self, picture: &[u32], size: (usize, usize)) {
        self.drop_shot();
        if let Some(mut layer) = Layer::new(&mut self.list, virgl::BGRX, size.0, size.1) {
            layer.pixels.copy_from_slice(&picture[..size.0 * size.1]);
            layer.texture.upload(Rect::new(0, 0, size.0 as i32, size.1 as i32));
            self.shot = Some(layer);
        }
    }

    pub fn drop_shot(&mut self) {
        if let Some(old) = self.shot.take() {
            self.bury(old);
        }
    }

    // ภาพใหม่ของวิดีโอในหน้าต่างนี้ (สีดิบสามแผ่น ไม่ต้องแปลงก่อน)
    pub fn set_video(&mut self, id: u64, serial: u32, p: &Picture) {
        let at = self.films.iter().position(|(i, _)| *i == id);
        let same = at.is_some_and(|at| self.films[at].1.planes[0].len() == p.y.len() && self.films[at].1.textures[0].width == p.w);
        if at.is_some_and(|at| same && self.films[at].1.serial == serial) {
            return;
        }
        let at = match at {
            Some(at) if same => at,
            _ => {
                if let Some(at) = at {
                    let old = self.films.swap_remove(at).1;
                    self.bury_film(old);
                }
                let planes = [&p.y, &p.u, &p.v].map(|plane| alloc::vec![0u8; plane.len()]);
                let sizes = [(p.w, p.h), (p.w / 2, p.h / 2), (p.w / 2, p.h / 2)];
                let mut i = 0;
                let textures = sizes.map(|(w, h)| {
                    i += 1;
                    Texture::source(&mut self.list, virgl::R8, w, h, planes[i - 1].as_ptr())
                });
                self.films.push((id, Film { planes, textures, serial: 0, from: [0.0; 4], colors: [0.0; 4] }));
                self.films.len() - 1
            }
        };
        let film = &mut self.films[at].1;
        for ((to, from), t) in film.planes.iter_mut().zip([&p.y, &p.u, &p.v]).zip(&film.textures) {
            to.copy_from_slice(from);
            t.upload(Rect::new(0, 0, t.width as i32, t.height as i32));
        }
        film.serial = serial;
        let (w, h) = (p.w as f32, p.h as f32);
        let [left, _, top, _] = p.crop.map(|c| c as f32);
        let (vw, vh) = p.size();
        film.from = [left / w, top / h, (left + vw as f32) / w, (top + vh as f32) / h];
        // ภาพคมชัดสูงใช้สูตรสี BT.709 ภาพเล็กใช้ BT.601 (ตรงกับ yuv.rs)
        film.colors = if vh >= 720 { [1.793, 0.213, 0.533, 2.112] } else { [1.596, 0.392, 0.813, 2.017] };
    }

    // รูปลูกศร (เมื่อการ์ดไม่ได้วาดลูกศรแยกชั้นให้)
    pub fn set_pointer(&mut self, picture: &[u32]) {
        let side = virtio_gpu::POINTER_SIZE;
        if self.pointer.is_none() {
            self.pointer = Layer::new(&mut self.list, virgl::BGRA, side, side);
        }
        if let Some(layer) = &mut self.pointer {
            layer.pixels.copy_from_slice(picture);
            layer.texture.upload(Rect::new(0, 0, side as i32, side as i32));
        }
    }

    // วางทุกชั้นซ้อนกันแล้วขึ้นจอ: glass = แผ่นใสที่ต้องเบลอของข้างหลัง (กรอบ, รัศมีมุม)
    pub fn show(&mut self, items: &[Item], glass: &[(Rect, i32)], over: &[Item], pointer: Option<(i32, i32)>) {
        let size = (self.width, self.height);
        let whole = Rect::new(0, 0, size.0 as i32, size.1 as i32);
        self.list.target(&self.target);
        self.list.sources(&[&self.base.texture]);
        self.pen.draw(&mut self.list, Look::Sheet, size, &[Quad::new(whole)]);
        for item in items {
            self.put(item);
        }
        if !glass.is_empty() {
            self.blur_behind(glass);
            for &(rect, radius) in glass.iter().filter(|g| g.1 > 0) {
                self.put(&Item::Shadow { rect, radius, blur: 20, down: 6, alpha: 0.34 });
            }
            self.list.sources(&[&self.blur[0]]);
            let quads: Vec<Quad> = glass
                .iter()
                .map(|&(rect, radius)| {
                    let mut q = Quad::new(rect);
                    q.radius = radius as f32;
                    q.from = part_of(rect, size);
                    q
                })
                .collect();
            self.pen.draw(&mut self.list, Look::Glass, size, &quads);
        }
        for item in over {
            self.put(item);
        }
        self.list.sources(&[&self.sheet.texture]);
        // เฉพาะตรงที่มีของ (ชิ้นที่ซ้อนกันต้องไม่ถูกวางสองรอบ: สีจะเข้มเกิน)
        self.pen.draw(&mut self.list, Look::Sheet, size, &[Quad::new(whole)]);
        if let (Some((x, y)), Some(layer)) = (pointer, &self.pointer) {
            let side = virtio_gpu::POINTER_SIZE as i32;
            self.list.sources(&[&layer.texture]);
            self.pen.draw(&mut self.list, Look::Sheet, size, &[Quad::new(Rect::new(x, y, side, side))]);
        }
        self.list.send();
        virgl::free_textures();
        virtio_gpu::show_all(whole.w, whole.h);
        FRAMES.fetch_add(1, Ordering::Relaxed);
        LAST_FRAME.store(crate::pic::ticks(), Ordering::Relaxed);
    }

    fn put(&mut self, item: &Item) {
        let size = (self.width, self.height);
        let (list, pen, warp) = (&mut self.list, &mut self.pen, self.warp);
        match *item {
            Item::Bend(bend) => self.warp = bend.map_or(Warp::None, Warp::Bend),
            Item::Shadow { rect, radius, blur, down, alpha } => {
                let r = blur + down;
                let mut q = Quad::new(Rect::new(rect.x - r, rect.y - r, rect.w + 2 * r, rect.h + 2 * r));
                (q.shape, q.radius, q.alpha, q.warp) = (rect, radius as f32, alpha, warp);
                q.extra = [blur as f32, down as f32, 0.0, 0.0];
                pen.draw(list, Look::Shadow, size, &[q]);
            }
            Item::Window { id, rect, radius } => {
                let Some((_, layer)) = self.windows.iter().find(|(i, _)| *i == id) else { return };
                let mut q = Quad::new(rect);
                q.from = layer.from(Rect::new(0, 0, rect.w, rect.h));
                (q.radius, q.warp) = (radius as f32, warp);
                list.sources(&[&layer.texture]);
                pen.draw(list, Look::Window, size, &[q]);
            }
            Item::Float { id, rect } => {
                let Some((_, layer)) = self.windows.iter().find(|(i, _)| *i == id) else { return };
                let mut q = Quad::new(rect);
                q.from = layer.from(Rect::new(0, 0, rect.w, rect.h));
                list.sources(&[&layer.texture]);
                pen.draw(list, Look::Sheet, size, &[q]);
            }
            Item::Patch { id, window, rect, radius } => {
                let Some((_, layer)) = self.windows.iter().find(|(i, _)| *i == id) else { return };
                let mut q = Quad::new(rect);
                q.from = layer.from(Rect::new(rect.x - window.x, rect.y - window.y, rect.w, rect.h));
                (q.radius, q.alpha, q.warp) = (radius as f32, 0.86, warp);
                list.sources(&[&layer.texture]);
                pen.draw(list, Look::Window, size, &[q]);
            }
            Item::Video { id, rect, window, radius } => {
                let Some((_, film)) = self.films.iter().find(|(i, _)| *i == id) else { return };
                let mut q = Quad::new(rect);
                (q.from, q.extra, q.shape, q.radius, q.warp) = (film.from, film.colors, window, radius as f32, warp);
                let [y, u, v] = &film.textures;
                list.sources(&[y, u, v]);
                pen.draw(list, Look::Video, size, &[q]);
            }
            Item::Shot { place, alpha } => {
                let Some(layer) = &self.shot else { return };
                list.sources(&[&layer.texture]);
                let (rect, view) = match place {
                    Place::Funnel(f) => return pen.draw(list, Look::Funnel, size, &[Quad::funnel(&f, alpha)]),
                    Place::Tilted(view) => (view.rect, Warp::View(view)),
                    Place::Flat(rect) => (rect, Warp::None),
                };
                let mut q = Quad::new(rect);
                (q.radius, q.alpha, q.warp) = (ROUND as f32, alpha, view);
                pen.draw(list, Look::Window, size, &[q]);
            }
            Item::ShotShadow { place, alpha } => {
                let (rect, view) = match place {
                    Place::Tilted(view) => (view.rect, Warp::View(view)),
                    _ => (place.bounds(), Warp::None),
                };
                let (blur, down) = (34, 14); // เท่ากับเงาของหน้าต่างที่ใช้อยู่
                let r = blur + down;
                let mut q = Quad::new(Rect::new(rect.x - r, rect.y - r, rect.w + 2 * r, rect.h + 2 * r));
                (q.shape, q.radius, q.alpha, q.warp) = (rect, ROUND as f32, 0.46 * alpha, view);
                q.extra = [blur as f32, down as f32, 0.0, 0.0];
                pen.draw(list, Look::Shadow, size, &[q]);
            }
            Item::Flat { rect, radius, color, alpha } => {
                let mut q = Quad::new(rect);
                (q.radius, q.alpha) = (radius as f32, alpha);
                q.extra = [color.0 as f32 / 255.0, color.1 as f32 / 255.0, color.2 as f32 / 255.0, 1.0];
                pen.draw(list, Look::Flat, size, &[q]);
            }
        }
    }

    // เบลอฉากตรงหลังแผ่นใส: ย่อลงทีละครึ่งสามครั้งแล้วขยายกลับ ทำเฉพาะบริเวณที่ต้องใช้
    fn blur_behind(&mut self, glass: &[(Rect, i32)]) {
        let whole = Rect::new(0, 0, self.width as i32, self.height as i32);
        let near: Vec<Rect> = glass.iter().map(|(r, _)| Rect::new(r.x - REACH, r.y - REACH, r.w + 2 * REACH, r.h + 2 * REACH).intersect(whole)).filter(|r| !r.is_empty()).collect();
        // (จากภาพไหน, ไปภาพไหน): 0 = ฉาก, k = ย่อ k ครั้ง
        for (from, to) in [(0, 1), (1, 2), (2, 3), (3, 2), (2, 1)] {
            let source = if from == 0 { &self.target } else { &self.blur[from - 1] };
            let target = &self.blur[to - 1];
            let size = (target.width, target.height);
            let half = [0.75 / source.width as f32, 0.75 / source.height as f32, 0.0, 0.0];
            let quads: Vec<Quad> = near
                .iter()
                .map(|r| {
                    let (x, y) = (r.x >> to, r.y >> to);
                    let (right, bottom) = (((r.right() >> to) + 1).min(size.0 as i32), ((r.bottom() >> to) + 1).min(size.1 as i32));
                    let mut q = Quad::new(Rect::new(x, y, right - x, bottom - y));
                    (q.from, q.extra) = (source.look(part_of(q.area, size)), half);
                    q
                })
                .collect();
            self.list.target(target);
            self.list.sources(&[source]);
            self.pen.draw(&mut self.list, if to > from { Look::Smaller } else { Look::Bigger }, size, &quads);
        }
        self.list.target(&self.target);
    }
}

// กรอบนี้เป็นส่วนไหนของภาพขนาด size (0-1)
fn part_of(r: Rect, size: (usize, usize)) -> [f32; 4] {
    let (w, h) = (size.0 as f32, size.1 as f32);
    [r.x as f32 / w, r.y as f32 / h, r.right() as f32 / w, r.bottom() as f32 / h]
}
