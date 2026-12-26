// viewer.rs — แอป Image Viewer: เปิดรูป PNG / JPEG / WebP / BMP จากระบบไฟล์
//
// - ถอดรูปในงานเบื้องหลัง (รูปใหญ่ใช้เวลาเป็นวินาที) ระหว่างนั้นหน้าจอยังลื่น แสดง "Loading..."
// - ย่อให้พอดีหน้าต่าง รูปเล็กขยายเป็นจำนวนเท่าเต็ม (2x 3x) ให้พิกเซลคมแบบที่ผู้ใช้ชอบ
// - ลูกศรซ้าย/ขวา = รูปก่อน/ถัดไปในโฟลเดอร์เดียวกัน

use crate::font::GLYPH_HEIGHT;
use crate::fs::{self, FS};
use crate::gfx::{text_width, Canvas, Rect, Rgb};
use crate::theme::Tone;
use crate::image::{self, Image};
use crate::keyboard::Key;
use crate::spin::SpinLock;
use crate::tasks::{self, Outcome};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const PIXEL_WIDTH: i32 = 640;
pub const PIXEL_HEIGHT: i32 = 480;
const BAR: i32 = 26;
const BACKGROUND: Tone = Tone(Rgb(26, 26, 29), Rgb(236, 236, 240));
const BAR_BG: Tone = crate::theme::BAR;
const TEXT: Tone = crate::theme::TEXT;
const DIM: Tone = crate::theme::DIM;
const ERROR: Tone = Tone(Rgb(240, 110, 100), Rgb(200, 40, 30));

enum State {
    Loading { task: u32, ticket: u32 },
    Ready { image: Arc<Image>, original: (usize, usize) },
    Failed(String),
}

// งานถอดรูปส่งผลกลับทางนี้: (ticket, รูป + ขนาดเดิม หรือข้อความผิดพลาด)
type Decoded = Result<(Image, (usize, usize)), &'static str>;
static MAILBOX: SpinLock<Vec<(u32, Decoded)>> = SpinLock::new(Vec::new());
static NEXT_TICKET: AtomicU32 = AtomicU32::new(1);

pub struct Viewer {
    path: String,
    pictures: Vec<String>, // รูปทุกไฟล์ในโฟลเดอร์เดียวกัน (path เต็ม) เรียงตามชื่อ
    state: State,
    bytes: usize,
    width: i32,
    height: i32,
}

impl Viewer {
    pub fn open(path: &str) -> Viewer {
        let dir = String::from(fs::parent(path));
        let pictures: Vec<String> = FS
            .lock()
            .list_dir(&dir)
            .into_iter()
            .filter(|e| !e.is_dir && image::is_image_name(&e.name))
            .map(|e| fs::join(&dir, &e.name))
            .collect();
        let mut viewer = Viewer {
            path: String::from(path),
            pictures,
            state: State::Failed(String::new()),
            bytes: 0,
            width: PIXEL_WIDTH,
            height: PIXEL_HEIGHT,
        };
        viewer.load();
        viewer
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn title(&self) -> String {
        alloc::format!("{} - Image Viewer", fs::base_name(&self.path))
    }

    // เริ่มถอดรูปของ self.path ในงานเบื้องหลัง
    fn load(&mut self) {
        self.stop();
        // ขนาดไฟล์จากรายการในโฟลเดอร์ (ตัวไฟล์อ่านในงานเบื้องหลัง: ถ้าอยู่บน USB อาจนาน)
        let size = FS.lock().list_dir(fs::parent(&self.path)).into_iter().find(|e| e.name == fs::base_name(&self.path)).map(|e| e.size);
        let Some(size) = size else {
            self.state = State::Failed(String::from("file not found"));
            return;
        };
        self.bytes = size;
        let path = self.path.clone();
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        let spawned = tasks::spawn("decode", true, move || {
            let result = fs::read_any(&path).map_err(|_| "cannot read the file").and_then(|data| image::decode_large(&data, crate::heap::free_bytes() / 2)).map(|picture| {
                let original = (picture.width, picture.height);
                // เก็บไม่เกินขนาดจอใหญ่สุดที่รองรับ ประหยัด RAM (รูปกล้อง 4000x3000 = 48 MB ถ้าไม่ย่อ)
                (image::shrink(picture, 1920, 1200), original)
            });
            let mut mailbox = MAILBOX.lock();
            if mailbox.len() >= 4 {
                let _ = mailbox.remove(0);
            }
            mailbox.push((ticket, result));
            String::new()
        });
        self.state = match spawned {
            Some(task) => State::Loading { task, ticket },
            None => State::Failed(String::from("too many tasks running")),
        };
    }

    fn stop(&mut self) {
        if let State::Loading { task, .. } = self.state {
            tasks::detach(task); // ผลที่มาทีหลังไม่มีใครรับ งานจบแล้วถูกล้างเอง
        }
    }

    // desktop เรียกทุก tick: งานถอดเสร็จหรือยัง (คืน true = ต้องวาดใหม่)
    pub fn update(&mut self, _now: u64) -> bool {
        let State::Loading { task, ticket } = self.state else { return false };
        match tasks::collect(task) {
            Outcome::Running => false,
            outcome => {
                let result = {
                    let mut mailbox = MAILBOX.lock();
                    mailbox.iter().position(|(t, _)| *t == ticket).map(|i| mailbox.remove(i).1)
                };
                self.state = match (result, outcome) {
                    (Some(Ok((picture, original))), _) => State::Ready { image: Arc::new(picture), original },
                    (Some(Err(e)), _) => State::Failed(String::from(e)),
                    (None, Outcome::Ended { note, .. }) => State::Failed(alloc::format!("decoder crashed: {}", note.as_str())),
                    (None, _) => State::Failed(String::from("stopped")),
                };
                true
            }
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        self.width = w.max(200);
        self.height = h.max(120);
    }

    // ไปรูปที่ห่างจากรูปนี้ step รูป (วนรอบได้)
    fn step(&mut self, step: isize) {
        if self.pictures.is_empty() {
            return;
        }
        let n = self.pictures.len() as isize;
        let at = self.pictures.iter().position(|p| *p == self.path).unwrap_or(0) as isize;
        // rem_euclid = เศษแบบไม่ติดลบ (-1 mod 5 = 4)
        self.path = self.pictures[(at + step).rem_euclid(n) as usize].clone();
        self.load();
    }

    pub fn key(&mut self, key: Key) {
        match key {
            Key::Left | Key::Up | Key::PageUp | Key::Char('\u{8}') => self.step(-1),
            Key::Right | Key::Down | Key::PageDown | Key::Char(' ') => self.step(1),
            Key::Home => {
                if let Some(first) = self.pictures.first().cloned() {
                    self.path = first;
                    self.load();
                }
            }
            Key::End => {
                if let Some(last) = self.pictures.last().cloned() {
                    self.path = last;
                    self.load();
                }
            }
            _ => {}
        }
    }

    // คลิกครึ่งซ้าย = รูปก่อน, ครึ่งขวา = รูปถัดไป
    pub fn click(&mut self, x: i32, _y: i32) {
        if self.pictures.len() > 1 {
            self.step(if x < self.width / 2 { -1 } else { 1 });
        }
    }

    pub fn draw(&self, c: &mut Canvas, x: i32, y: i32) {
        let area = Rect::new(x, y, self.width, self.height - BAR);
        c.fill_rect(area, BACKGROUND.now());
        let center = |c: &mut Canvas, text: &str, color: Rgb| {
            c.draw_text(x + (self.width - text_width(text)) / 2, y + (area.h - GLYPH_HEIGHT as i32) / 2, text, color);
        };
        let mut info = String::new();
        match &self.state {
            State::Loading { .. } => {
                center(c, "Loading...", DIM.now());
                info = alloc::format!("{} KB", (self.bytes + 1023) / 1024);
            }
            State::Failed(message) => center(c, message, ERROR.now()),
            State::Ready { image, original } => {
                let (iw, ih) = (image.width as i32, image.height as i32);
                // พอดีกรอบ: เล็กกว่ากรอบ = ขยายเป็นจำนวนเท่าเต็ม (คม), ใหญ่กว่า = ย่อตามสัดส่วน
                let (aw, ah) = (area.w - 8, area.h - 8);
                let (w, h) = if iw <= aw && ih <= ah {
                    let k = (aw / iw).min(ah / ih).clamp(1, 8);
                    (iw * k, ih * k)
                } else if iw * ah > ih * aw {
                    (aw, (ih * aw / iw).max(1))
                } else {
                    ((iw * ah / ih).max(1), ah)
                };
                let dest = Rect::new(x + (self.width - w) / 2, y + (area.h - h) / 2, w, h);
                c.draw_image(dest, image.width, image.height, &image.pixels);
                info = alloc::format!("{} x {}  {}%  {} KB", original.0, original.1, w * 100 / (original.0 as i32).max(1), (self.bytes + 1023) / 1024);
            }
        }
        // แถบล่าง: ชื่อไฟล์ ขนาด ลำดับในโฟลเดอร์
        let bar = Rect::new(x, y + self.height - BAR, self.width, BAR);
        c.fill_rect(bar, BAR_BG.now());
        let text_y = bar.y + (BAR - GLYPH_HEIGHT as i32) / 2;
        let after = bar.x + 10 + c.draw_text(bar.x + 10, text_y, fs::base_name(&self.path), TEXT.now()); // draw_text คืนความกว้าง
        c.draw_text(after + 16, text_y, &info, DIM.now());
        if self.pictures.len() > 1 {
            let at = self.pictures.iter().position(|p| *p == self.path).map_or(0, |i| i + 1);
            let nav = alloc::format!("< {} / {} >", at, self.pictures.len());
            c.draw_text(bar.right() - 10 - text_width(&nav), text_y, &nav, DIM.now());
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.stop();
    }
}
