// wallpaper.rs — ภาพพื้นหลัง desktop ที่เลือกได้ จำค่าไว้ในไฟล์ settings.cfg (จึงอยู่รอดหลังปิดเครื่องเพราะไฟล์อยู่บนดิสก์)
//
// รูปของผู้ใช้เอง ("custom"):
// - เก็บสำเนาไฟล์รูปไว้ที่ ~/.wallpaper ลบหรือย้ายต้นฉบับแล้วพื้นหลังไม่หาย
// - ถอดรูปและย่อให้พอดีจอในงานเบื้องหลังงานเดียว desktop วาดจากภาพที่พอดีจอแล้วเสมอ จึงเร็วเท่าพื้นหลังอื่น
// - ระหว่างรอ (หรือรูปอ่านไม่ได้) ใช้ภาพทะเลสาบไปก่อน
// - เปลี่ยนคนล็อกอิน = ลืมทุกอย่าง (forget): รูปของคนหนึ่งต้องไม่โผล่ให้อีกคนเห็น

use crate::fs::{self, FS};
use crate::gfx::{Canvas, Rect, Rgb};
use crate::image::{self, Image};
use crate::spin::SpinLock;
use crate::tasks::{self, Outcome};
use crate::users::Cred;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

pub struct Wallpaper {
    pub name: &'static str,
    top: Rgb,
    bottom: Rgb,
    stars: bool,
}

// ตัวแรก = ค่าเริ่มต้น เป็นภาพ (art.rs) สีที่ให้ไว้ใช้ระหว่างรอถอดภาพ
pub const WALLPAPERS: [Wallpaper; 6] = [
    Wallpaper { name: "lake", top: Rgb(58, 92, 158), bottom: Rgb(46, 74, 122), stars: false },
    Wallpaper { name: "ocean", top: Rgb(28, 42, 74), bottom: Rgb(70, 110, 160), stars: false },
    Wallpaper { name: "sunset", top: Rgb(60, 30, 90), bottom: Rgb(235, 130, 80), stars: false },
    Wallpaper { name: "forest", top: Rgb(16, 40, 30), bottom: Rgb(70, 130, 80), stars: false },
    Wallpaper { name: "night", top: Rgb(4, 6, 18), bottom: Rgb(24, 32, 70), stars: true },
    Wallpaper { name: "graphite", top: Rgb(40, 40, 46), bottom: Rgb(90, 90, 100), stars: false },
];

pub const CUSTOM: usize = WALLPAPERS.len(); // ลำดับของ "รูปของผู้ใช้เอง" (ต่อจากภาพที่มากับ OS)
const SETTINGS_FILE: &str = "settings.cfg";
const COPY: &str = ".wallpaper";
const MOST_BYTES: usize = 64 << 20; // ไฟล์รูปใหญ่สุดที่รับ

pub fn find(name: &str) -> Option<usize> {
    if name == "custom" { Some(CUSTOM) } else { WALLPAPERS.iter().position(|w| w.name == name) }
}

// อ่านค่าที่บันทึกไว้ ("wallpaper=night") ไม่มีไฟล์หรืออ่านไม่ออกใช้ตัวแรก
pub fn load() -> usize {
    let path = crate::fs::join(&crate::users::home(), SETTINGS_FILE); // แต่ละคนมีพื้นหลังของตัวเอง
    let fs = FS.lock();
    let Ok(data) = fs.read(&path) else { return 0 };
    let text = core::str::from_utf8(&data).unwrap_or("");
    WHOLE.store(text.lines().any(|line| line == "fit=whole"), Ordering::Relaxed);
    text.lines()
        .filter_map(|line| line.strip_prefix("wallpaper=")) // strip_prefix = ตัดคำนำหน้าออก ถ้าไม่ได้ขึ้นต้นแบบนั้นได้ None
        .find_map(|name| find(name.trim()))
        .unwrap_or(0)
}

pub fn save(index: usize) {
    let name = WALLPAPERS.get(index).map_or("custom", |w| w.name);
    let text = format!("wallpaper={}\nfit={}\n", name, if whole() { "whole" } else { "fill" });
    let path = crate::fs::join(&crate::users::home(), SETTINGS_FILE);
    let _ = FS.lock().write(&path, text.as_bytes(), false);
}

// ---------- รูปของผู้ใช้เอง ----------

struct Mine {
    age: u32, // นับทุกครั้งที่เปลี่ยนคน/เปลี่ยนรูป: งานที่เริ่มก่อนหน้านั้นส่งผลมาแล้วไม่ใช้
    image: Option<Arc<Image>>, // พอดีจอแล้ว
    whole: bool,               // ภาพข้างบนทำแบบไหน
    thumb: Option<Arc<Image>>, // ตัวอย่างในหน้า Settings
    thumb_asked: u32,          // ขอไปแล้วตอน age นี้ (รูปเสียก็ไม่ลองซ้ำไม่รู้จบ)
    want: Option<Job>,
    worker: Option<u32>, // งานที่กำลังทำอยู่ (มีงานใหม่ก็หยิบไปทำต่อเอง)
}

struct Job {
    age: u32,
    cred: Cred,
    source: Option<String>, // ไฟล์ที่เพิ่งเลือก (None = สำเนาที่เก็บไว้)
    copy: String,
    size: (usize, usize),
    whole: bool,
    keep: bool, // ใช้เป็นพื้นหลังตอนนี้ (ไม่ใช่แค่ทำภาพตัวอย่าง)
}

static MINE: SpinLock<Mine> = SpinLock::new(Mine { age: 1, image: None, whole: false, thumb: None, thumb_asked: 0, want: None, worker: None });
static WHOLE: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false); // มีภาพใหม่ให้วาด
static CHOSEN: AtomicBool = AtomicBool::new(false); // รูปที่เพิ่งเลือกใช้ได้: เปลี่ยนพื้นหลังเป็น custom
const THUMB: (usize, usize) = (274, 154);

// เห็นทั้งภาพ (มีขอบ) แทนที่จะเต็มจอ
pub fn whole() -> bool {
    WHOLE.load(Ordering::Relaxed)
}

pub fn set_whole(on: bool) {
    WHOLE.store(on, Ordering::Relaxed);
}

pub fn has_copy() -> bool {
    let path = fs::join(&crate::users::home(), COPY);
    FS.lock().exists(&path)
}

// (มีภาพใหม่, ผู้ใช้เพิ่งเลือกรูปใหม่) ตั้งแต่ถามครั้งก่อน
pub fn news() -> (bool, bool) {
    (READY.swap(false, Ordering::AcqRel), CHOSEN.swap(false, Ordering::AcqRel))
}

// ใช้ไฟล์นี้เป็นพื้นหลัง (ผลมาทีหลังทาง news หรือข้อความแจ้งเตือนถ้าใช้ไม่ได้)
pub fn use_file(path: String, size: (usize, usize)) {
    MINE.lock().age += 1;
    ask(Some(path), size, true);
}

// เตรียมภาพจากสำเนาที่เก็บไว้ให้พอดีจอ (พร้อมอยู่แล้ว = ไม่ทำอะไร)
pub fn prepare(size: (usize, usize)) {
    let ready = {
        let mine = MINE.lock();
        mine.whole == whole() && mine.image.as_ref().is_some_and(|i| (i.width, i.height) == size)
    };
    if !ready {
        ask(None, size, true);
    }
}

// หน้า Settings เปิดอยู่: ทำภาพตัวอย่างถ้ายังไม่มี
pub fn want_thumb() {
    let first = {
        let mut mine = MINE.lock();
        let age = mine.age;
        mine.thumb.is_none() && core::mem::replace(&mut mine.thumb_asked, age) != age
    };
    if first && has_copy() {
        ask(None, THUMB, false);
    }
}

// ไม่ได้ใช้เป็นพื้นหลังแล้ว: คืน RAM ของภาพเต็มจอ เหลือไว้แค่ตัวอย่าง
pub fn rest() {
    let old = MINE.lock().image.take();
    drop(old); // คืนหลังปล่อยกุญแจแล้ว
}

// เปลี่ยนคนล็อกอิน
pub fn forget() {
    let mut mine = MINE.lock();
    mine.age += 1;
    mine.want = None;
    let old = (mine.image.take(), mine.thumb.take());
    drop(mine);
    drop(old);
    news();
    set_whole(false);
}

fn ask(source: Option<String>, size: (usize, usize), keep: bool) {
    // home ขอกุญแจอื่นเอง: เรียกก่อนล็อก
    let (cred, copy) = (tasks::cred(), fs::join(&crate::users::home(), COPY));
    let mut mine = MINE.lock();
    // คำขอที่ยังไม่ได้เริ่มถูกแทนด้วยอันใหม่ แต่ไฟล์ที่ผู้ใช้เพิ่งเลือกต้องไม่หายไปเพราะจอเปลี่ยนขนาดพอดี
    let source = source.or_else(|| mine.want.take().and_then(|j| j.source));
    let age = mine.age;
    mine.want = Some(Job { age, cred, source, copy, size, whole: whole(), keep });
    let busy = mine.worker;
    drop(mine);
    if busy.is_some_and(|id| matches!(tasks::collect(id), Outcome::Running)) {
        return;
    }
    // killable: ไฟล์รูปที่ทำให้ตัวถอดล่มต้องปิดแค่งานนี้
    let worker = tasks::spawn("wallpaper", true, || {
        tasks::set_nice(0, 5);
        loop {
            let job = {
                let mut mine = MINE.lock();
                let job = mine.want.take();
                if job.is_none() {
                    mine.worker = None; // ใต้กุญแจเดียวกับที่ดูว่าไม่มีงาน: คนที่ขอทีหลังจะเปิดงานใหม่เอง
                }
                job
            };
            let Some(job) = job else { return String::new() };
            let quiet = job.source.is_none() && !job.keep; // แค่ทำภาพตัวอย่าง
            if let Err(why) = work(job) {
                if !quiet {
                    crate::downloads::tell(format!("Cannot use this picture: {}", why));
                }
            }
        }
    });
    if let Some(id) = worker {
        // งานอาจจบไปแล้วก่อนถึงบรรทัดนี้: จดเลขไว้ก็ไม่เป็นไร ครั้งหน้า collect จะบอกว่าไม่อยู่แล้ว
        MINE.lock().worker = Some(id);
    }
}

fn work(job: Job) -> Result<(), String> {
    let _user = tasks::AsUser::new(job.cred); // งานนี้อาจเริ่มโดยคนที่ล็อกอินก่อนหน้า
    let path = job.source.as_ref().unwrap_or(&job.copy);
    let data = fs::open_any(path).map_err(|_| String::from("the file cannot be read"))?;
    if data.len() > MOST_BYTES {
        return Err(String::from("the file is too big (more than 64 MB)"));
    }
    let picture = image::decode_large(&data, crate::heap::free_bytes() / 2)?;
    if job.source.is_some() {
        fs::store_any(&job.copy, data).map_err(|_| String::from("there is no room on the disk to keep a copy"))?;
    }
    // ภาพตัวอย่างทำจากภาพที่ย่อแล้ว (เร็วกว่าย่อจากต้นฉบับอีกรอบ)
    let (w, h) = job.size;
    let screen = image::fit(picture, w, h, job.whole);
    let small = image::fit(Image { width: w, height: h, pixels: screen.pixels.clone() }, THUMB.0, THUMB.1, false);
    let mut mine = MINE.lock();
    if mine.age != job.age {
        return Ok(()); // เปลี่ยนคนหรือเลือกรูปอื่นไปแล้วระหว่างทำ
    }
    let mut old = (mine.thumb.replace(Arc::new(small)), None);
    if job.keep {
        old.1 = mine.image.replace(Arc::new(screen));
        mine.whole = job.whole;
    }
    drop(mine);
    drop(old);
    if job.source.is_some() {
        CHOSEN.store(true, Ordering::Release);
    }
    READY.store(true, Ordering::Release);
    Ok(())
}

// ตัวอย่างย่อในหน้า Settings
pub fn preview(c: &mut Canvas, index: usize, r: Rect) {
    if index == CUSTOM {
        let thumb = MINE.lock().thumb.clone();
        match thumb {
            Some(t) => c.draw_image(r, t.width, t.height, &t.pixels),
            None => {
                // ยังไม่มีรูป: ช่องว่างกับเครื่องหมายบวก
                c.fill_rect(r, crate::theme::CARD.now());
                c.stroke_rect(r, crate::theme::DIM.now());
                let (x, y) = (r.x + r.w / 2, r.y + r.h / 2);
                c.fill_rect(Rect::new(x - 10, y - 1, 21, 3), crate::theme::DIM.now());
                c.fill_rect(Rect::new(x - 1, y - 10, 3, 21), crate::theme::DIM.now());
            }
        }
        return;
    }
    let w = &WALLPAPERS[index % WALLPAPERS.len()];
    if index == 0 && crate::art::draw_lake(c, r) {
        return;
    }
    c.fill_gradient(r, w.top, w.bottom);
    if w.stars {
        for i in 0..24 {
            c.put_pixel(r.x + (i * 53 + 11) % r.w, r.y + (i * 29 + 7) % (r.h * 2 / 3), Rgb(220, 220, 230));
        }
    }
}

// พื้นหลังของจอหนึ่งใบ (area = จอนั้นอยู่ตรงไหนของฉาก)
pub fn draw(c: &mut Canvas, index: usize, area: Rect) {
    if index == CUSTOM {
        if area.intersect(c.clip()).is_empty() {
            return;
        }
        let image = MINE.lock().image.clone();
        if let Some(i) = image {
            return c.draw_image(area, i.width, i.height, &i.pixels);
        }
        return draw(c, 0, area); // ยังเตรียมไม่เสร็จ
    }
    let w = &WALLPAPERS[index % WALLPAPERS.len()];
    let (width, height) = (area.w, area.h);
    if area.intersect(c.clip()).is_empty() || index == 0 && crate::art::draw_lake(c, area) {
        return;
    }
    c.fill_gradient(area, w.top, w.bottom);
    if w.stars {
        // ดาว: ตำแหน่ง "สุ่ม" ที่ได้เท่าเดิมทุกครั้ง (คำนวณจากเลขลำดับ) วาดใหม่กี่รอบดาวก็ไม่ขยับ
        let mut seed: u32 = 12345;
        for _ in 0..160 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let x = (seed >> 8) as i32 % width;
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let y = (seed >> 8) as i32 % (height * 2 / 3);
            let bright = 150 + (seed % 100) as u8;
            let size = if seed % 7 == 0 { 2 } else { 1 };
            c.fill_rect(Rect::new(area.x + x, area.y + y, size, size), Rgb(bright, bright, bright));
        }
    }
}
