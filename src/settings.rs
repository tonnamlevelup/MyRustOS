// settings.rs — แอป Settings (แบบ Windows): รวมการตั้งค่าทุกอย่างไว้ที่เดียว
//
// แนวคิด:
// - ซ้าย = หมวด, ขวา = หน้าของหมวดนั้น หน้า Network คือแอป Network Settings เดิมทั้งหน้า (netsettings.rs)
// - แอปนี้ทำงานในนามของคนที่ล็อกอิน ไม่ใช่ root: เปลี่ยนรหัสต้องใส่รหัสเดิม เพิ่มบัญชีต้องเป็นผู้ดูแลและใส่รหัสตัวเอง
//   (เหมือน sudo) การตรวจทำในงานเบื้องหลัง "accounts" เพราะคำนวณรหัสช้าโดยตั้งใจ

use crate::art::Icon;
use crate::audio;
use crate::bluetooth;
use crate::display;
use crate::gfx::{text_width, Canvas, Rect, Rgb};
use crate::theme::Tone;
use crate::keyboard::{self, Key};
use crate::netsettings::{self, NetSettings};
use crate::spin::SpinLock;
use crate::tasks::{self, AsUser};
use crate::users::{self, User};
use crate::anim::MOTIONS;
use crate::wallpaper::{self, CUSTOM, WALLPAPERS};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const PIXEL_WIDTH: i32 = 686;
pub const PIXEL_HEIGHT: i32 = 580;

const SIDE_W: i32 = 70; // เนื้อหาของหน้าเริ่มที่ x นี้ (ซ้ายเป็นปุ่มย้อนกลับ)
const TOP_H: i32 = 52; // แถบค้นหาของหน้าแรก
const TILE: i32 = 142;
const TILE_GAP: i32 = 16;

const PAGE: Tone = crate::theme::PAGE;
const SIDE: Tone = crate::theme::SIDE;
const LINE: Tone = crate::theme::LINE;
const TEXT: Tone = crate::theme::TEXT;
const DIM: Tone = crate::theme::DIM;
const SELECT: Tone = crate::theme::SELECT;
const ACCENT: Rgb = crate::theme::ACCENT;
const BUTTON: Tone = crate::theme::BUTTON;
const WHITE: Rgb = crate::theme::WHITE;
const GOOD: Tone = crate::theme::GOOD;
const BAD: Tone = crate::theme::BAD;

#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    Home, // ตารางไอคอนของทุกหน้า + ช่องค้นหา
    Network,
    Sound,
    Bluetooth,
    Display,
    Personalization,
    Language,
    Storage,
    Accounts,
    About,
}

const PAGES: [(Page, &str, Icon, &str); 9] = [
    // หน้า, ชื่อ, ไอคอน, คำอื่นที่คนอาจพิมพ์ค้น
    (Page::Accounts, "Accounts", Icon::Accounts, "user password login lock"),
    (Page::Display, "Display", Icon::Display, "screen resolution monitor"),
    (Page::Personalization, "Personalization", Icon::Palette, "wallpaper background theme font text dark light animation genie zoom effects open close wobbly drag"),
    (Page::Network, "Network", Icon::Network, "internet dns ip lan wifi"),
    (Page::Sound, "Sound", Icon::Sound, "volume speaker audio mute"),
    (Page::Bluetooth, "Bluetooth", Icon::Bluetooth, "wireless mouse headphones"),
    (Page::Language, "Keyboard", Icon::Keyboard, "language thai english typing"),
    (Page::Storage, "Storage", Icon::Storage, "disk usb space"),
    (Page::About, "About", Icon::About, "system memory processor version"),
];

const BACK: usize = usize::MAX;

// หน้าที่คำในคำสั่ง `settings NAME` หมายถึง
pub fn find_page(name: &str) -> Option<Page> {
    let name = name.to_ascii_lowercase();
    PAGES.iter().find(|p| !name.is_empty() && p.1.to_ascii_lowercase().starts_with(&name)).map(|p| p.0)
}

// หน้าที่ตรงกับคำค้น (เมนูแอปของ desktop ใช้)
pub fn search(word: &str) -> impl Iterator<Item = (Page, &'static str, Icon)> {
    let word = word.trim().to_ascii_lowercase();
    PAGES.iter().filter(move |p| matches(p, &word)).map(|p| (p.0, p.1, p.2))
}

fn matches(page: &(Page, &str, Icon, &str), word: &str) -> bool {
    page.1.to_ascii_lowercase().contains(word) || page.3.split(' ').any(|w| w.starts_with(word))
}

pub enum Action {
    Wallpaper(usize),
    PickPicture, // เลือกรูปของตัวเองเป็นพื้นหลัง: พาไปที่ Files
    LookChanged, // สลับฟอนต์หรือธีม ต้องวาดใหม่ทั้งจอ
    LanguageChanged, // ป้ายภาษาบนแถบบนต้องวาดใหม่
    Motion(bool),    // เลือกแอนิเมชันใหม่ (true = ตอนปิด): เล่นให้ดู
    Wobble,          // เปิด/ปิดหน้าต่างนุ่ม
}

type Answer = Arc<SpinLock<Option<Result<String, String>>>>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    MyPassword,
    AddAccount,
    Encrypt,      // เข้ารหัสทั้งดิสก์
    DiskPassword, // เปลี่ยนรหัสของดิสก์
    Decrypt,
}

// ฟอร์มในหน้า Accounts และ Storage
struct Form {
    kind: Kind,
    fields: Vec<(&'static str, bool, String)>, // (ป้าย, เป็นรหัสผ่านไหม, ที่พิมพ์)
    admin: bool,                      // ให้บัญชีใหม่ใช้ sudo ได้
    focus: usize,
}

pub struct Settings {
    page: Page,
    network: NetSettings,
    user: Option<User>,
    is_admin: bool,
    users: Vec<(User, bool, String)>, // (บัญชี, เป็นผู้ดูแลไหม, ใช้ดิสก์ไปเท่าไร)
    recovery: Option<String>, // รหัสสำรองของดิสก์ที่เพิ่งเข้ารหัส: แสดงจนกว่าผู้ใช้บอกว่าจดแล้ว
    disk: Option<(crate::storage::Encrypted, u64, u64)>, // ที่วาดอยู่ตอนนี้ (สถานะ, เพิ่มได้อีก, นับการบันทึก)
    form: Option<Form>,
    waiting: Option<Answer>,
    message: Option<(bool, String)>, // (สำเร็จไหม, ข้อความ)
    sample: String,                  // ช่องลองพิมพ์ในหน้าภาษา
    wallpaper: usize,
    search: String,       // ที่พิมพ์ในช่องค้นหาของหน้าแรก
    picked: usize,        // การ์ดที่เลือกด้วยลูกศร
    hot: Option<usize>,   // การ์ดที่เมาส์ชี้ (BACK = ปุ่มย้อนกลับ)
    sound: audio::Info,
    bluetooth: bluetooth::Info,
    stage: crate::update::Stage, // การอัปเดตที่วาดอยู่ (หน้า About)
    up: u64, // วินาทีที่เปิดเครื่องมา (หน้า About)
    width: i32,
    height: i32,
}

impl Settings {
    pub fn new(page: Page) -> Settings {
        let mut s = Settings {
            page,
            network: NetSettings::new(),
            user: users::by_uid(tasks::cred().uid),
            is_admin: false,
            users: Vec::new(),
            recovery: None,
            disk: None,
            form: None,
            waiting: None,
            message: None,
            stage: crate::update::stage(),
            sample: String::new(),
            wallpaper: wallpaper::load(),
            search: String::new(),
            picked: 0,
            hot: None,
            sound: audio::info(),
            bluetooth: bluetooth::info(),
            up: 0,
            width: PIXEL_WIDTH,
            height: PIXEL_HEIGHT,
        };
        s.read_users();
        s
    }

    fn read_users(&mut self) {
        self.is_admin = self.user.as_ref().map_or(false, users::is_admin);
        self.users = users::all().into_iter().filter(|u| u.uid >= 1000).map(|u| {
            let admin = users::is_admin(&u);
            let (used, limit) = crate::fs::FS.lock().usage_of(u.uid);
            let mut text = format!("{} in {} files", size(used.bytes as usize), used.files);
            if limit.bytes > 0 {
                text.push_str(&format!(", limit {}", size(limit.bytes as usize)));
            }
            (u, admin, text)
        }).collect();
    }

    pub fn show(&mut self, page: Page) {
        self.page = page;
        self.search.clear();
        self.picked = 0;
        self.hot = None;
        self.form = None;
        self.message = None;
        self.wallpaper = wallpaper::load();
        self.read_users();
    }

    // พื้นหลังเปลี่ยนจากที่อื่น (เมนูของไฟล์, Terminal)
    pub fn wallpaper_is(&mut self, index: usize) {
        self.wallpaper = index;
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        self.width = w;
        self.height = h;
    }

    // เรียกทุกรอบ: true = ต้องวาดใหม่
    pub fn update(&mut self, now: u64) -> bool {
        let up = now / crate::pic::TIMER_HZ;
        let clock = core::mem::replace(&mut self.up, up) != up && self.page == Page::About;
        let mut network = (self.network.update(now) && self.page == Page::Network) || clock;
        if self.page == Page::Personalization && now % 20 < 2 {
            wallpaper::want_thumb();
        }
        if self.page == Page::About && now % 10 < 2 {
            let stage = crate::update::stage();
            network |= stage != self.stage;
            self.stage = stage;
        }
        if self.page == Page::Sound && now % 10 < 2 {
            let sound = audio::info();
            network |= sound != self.sound;
            self.sound = sound;
        }
        if self.page == Page::Bluetooth && now % 20 < 2 {
            let info = bluetooth::info();
            network |= info != self.bluetooth;
            self.bluetooth = info;
        }
        if self.page == Page::Storage && now % 20 < 2 {
            let disk = crate::storage::info().map(|d| (d.encrypted, crate::storage::spare(), d.generation));
            network |= disk != self.disk;
            self.disk = disk;
        }
        let Some(result) = self.waiting.as_ref().and_then(|a| a.lock().take()) else { return network };
        self.waiting = None;
        match result {
            Ok(text) if self.form.as_ref().is_some_and(|f| f.kind == Kind::Encrypt) => {
                self.form = None;
                self.recovery = Some(text);
            }
            Ok(text) => {
                self.form = None;
                self.message = Some((true, text));
                self.read_users();
            }
            Err(why) => self.message = Some((false, why)),
        }
        true
    }

    // ---------- ตำแหน่ง (นับจากมุมแอป) ----------

    // การ์ดใบที่ i ของหน้าแรก: กี่คอลัมน์แล้วแต่ความกว้างหน้าต่าง จัดกลาง
    fn columns(&self) -> i32 {
        ((self.width - 24 + TILE_GAP) / (TILE + TILE_GAP)).clamp(1, PAGES.len() as i32)
    }

    fn tile(&self, i: usize) -> Rect {
        let n = self.columns();
        let left = (self.width - n * (TILE + TILE_GAP) + TILE_GAP) / 2;
        Rect::new(left + i as i32 % n * (TILE + TILE_GAP), TOP_H + 8 + i as i32 / n * (TILE + TILE_GAP), TILE, TILE)
    }

    fn search_box(&self) -> Rect {
        let w = 290.min(self.width - 40);
        Rect::new((self.width - w) / 2, 12, w, 30)
    }

    // หน้าที่ตรงกับคำค้น (ว่าง = ทุกหน้า)
    fn found(&self) -> Vec<usize> {
        let word = self.search.trim().to_ascii_lowercase();
        (0..PAGES.len()).filter(|&i| matches(&PAGES[i], &word)).collect()
    }

    fn back_button(&self) -> Rect {
        Rect::new(16, 18, 38, 34)
    }

    // เมาส์อยู่ตรงไหนของแอป (None = ออกไปแล้ว) คืน true = ต้องวาดใหม่
    pub fn hover(&mut self, at: Option<(i32, i32)>) -> bool {
        let hot = at.and_then(|(x, y)| {
            if self.page == Page::Home {
                (0..self.found().len()).find(|&i| self.tile(i).contains(x, y))
            } else {
                self.back_button().contains(x, y).then_some(BACK)
            }
        });
        core::mem::replace(&mut self.hot, hot) != hot
    }

    fn body(&self) -> Rect {
        Rect::new(SIDE_W, 20, self.width - SIDE_W - 30, self.height - 40)
    }

    fn paper_rect(&self, i: usize) -> Rect {
        let b = self.body();
        let w = ((b.w - 36) / 4).min(137);
        let (col, row) = (i as i32 % 4, i as i32 / 4);
        Rect::new(b.x + col * (w + 12), b.y + 70 + row * 108, w, 77)
    }

    // ตัวเลือกใต้ภาพพื้นหลัง: แถว row (ตัวอักษร, ธีม, ตอนเปิด, ตอนปิด, ตอนลาก, การวางรูปของตัวเอง) ช่องที่ i
    fn look_rect(&self, row: i32, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x + 142 + i as i32 * 112, b.y + 290 + row * 40, 108, 34)
    }

    fn language_rect(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 66 + i as i32 * 40, 240, 34)
    }

    fn sample_rect(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 190, b.w.min(400), 30)
    }

    // หน้า Sound: แถบความดังรวม, ปุ่ม Mute/Test, ตัวเลือกช่องเสียง (0 = อัตโนมัติ), แถบของแต่ละโปรแกรม
    fn volume_rect(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 72, 260, 8)
    }

    fn sound_button(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x + i as i32 * 130, b.y + 98, 120, 30)
    }

    fn output_rect(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 166 + i as i32 * 26, 300, 24)
    }

    fn stream_rect(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x + 150, b.y + 236 + self.sound.outputs.len().min(4) as i32 * 26 + i as i32 * 28, 160, 8)
    }

    fn mode_rect(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 72 + i as i32 * 36, 300, 32)
    }

    fn second_rect(&self, i: usize) -> Rect {
        let r = self.mode_rect(i);
        Rect::new(r.right() + 24, r.y, 200, r.h)
    }

    fn draw_display(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        c.draw_text(b.x, b.y + 46, "Display resolution", TEXT.now());
        let now = display::current();
        let (size, second, has_second) = display::choice();
        if !display::can_change() {
            c.draw_text(b.x, b.y + 74, &format!("{} x {}", now.0, now.1), DIM.now());
            c.draw_text(b.x, b.y + 98, "This graphics card is set once, when the computer starts.", DIM.now());
            c.draw_text(b.x, b.y + 116, "1920 x 1080 is used if the screen can show it.", DIM.now());
            return;
        }
        let button = |c: &mut Canvas, r: Rect, on: bool, text: &str| {
            let r = Rect::new(r.x + x, r.y + y, r.w, r.h);
            c.blend_round(r, 6, if on { ACCENT } else { BUTTON.now() }, 255);
            c.draw_text(r.x + 12, r.y + 8, text, if on { Rgb(255, 255, 255) } else { TEXT.now() });
        };
        let modes = display::modes();
        for (i, &mode) in modes.iter().enumerate() {
            let note = if mode == display::RECOMMENDED { "  (Recommended)" } else { "" };
            button(c, self.mode_rect(i), size == Some(mode), &format!("{} x {}{}", mode.0, mode.1, note));
        }
        if !display::on_card() {
            return;
        }
        let text = if size.is_none() { format!("Same as the window  ({} x {})", now.0, now.1) } else { String::from("Same as the window") };
        button(c, self.mode_rect(modes.len()), size.is_none(), &text);
        let right = self.second_rect(0);
        c.draw_text(right.x + x, b.y + 46, "Second display", TEXT.now());
        if !has_second {
            c.draw_text(right.x + x, b.y + 80, "This card has one output", DIM.now());
            return;
        }
        for (i, (kind, _, name)) in display::Second::ALL.iter().enumerate() {
            button(c, self.second_rect(i), second == *kind, name);
        }
    }

    fn search_rect(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 64, 150, 30)
    }

    fn draw_bluetooth(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        let s = &self.bluetooth;
        c.draw_text(b.x, b.y + 40, &crate::desktop::fit_text(&s.status, b.w), if s.ready { DIM.now() } else { BAD.now() });
        if !s.ready {
            return;
        }
        let r = self.search_rect();
        let r = Rect::new(r.x + x, r.y + y, r.w, r.h);
        let label = if s.searching { "Searching..." } else { "Search again" };
        c.blend_round(r, 6, if s.searching { SELECT.now() } else { BUTTON.now() }, 255);
        c.draw_text(r.x + (r.w - text_width(label)) / 2, r.y + 7, label, TEXT.now());
        if let Some((good, text)) = &s.message {
            c.draw_text(r.right() + 14, r.y + 7, &crate::desktop::fit_text(text, b.right() - r.right() - 14), if *good { GOOD.now() } else { BAD.now() });
        }
        if let Some(code) = &s.passkey {
            // ต้องเห็นชัด: ผู้ใช้กำลังมองจอแล้วพิมพ์บนอีกเครื่อง
            let card = Rect::new(b.x, b.y + 104, b.w, 64);
            c.blend_round(card, 8, ACCENT, 255);
            c.draw_text(card.x + 16, card.y + 12, "Type this on the keyboard you are connecting,", WHITE);
            c.draw_text(card.x + 16, card.y + 34, "then press Enter on it", WHITE);
            c.draw_text_scaled(card.right() - 130, card.y + 16, code, WHITE, 2);
        }
        for (r, row) in self.bluetooth_rows() {
            let r = Rect::new(r.x + x, r.y + y, r.w, r.h);
            let (kind, title, detail, near) = match row {
                BlueRow::Title(text) => {
                    c.draw_text(r.x, r.y + 12, text, DIM.now());
                    continue;
                }
                BlueRow::Mine(i) => {
                    let Some(m) = s.mine.get(i) else { continue };
                    let mut detail = String::from(match m.power {
                        bluetooth::Power::On => "Connected",
                        bluetooth::Power::Connecting => "Connecting...",
                        bluetooth::Power::Off => "Not connected",
                    });
                    if let Some(level) = m.battery {
                        detail.push_str(&format!("  battery {}%", level));
                    }
                    (m.kind, m.name.clone(), detail, None)
                }
                BlueRow::Near(i) => {
                    let Some(d) = s.devices.get(i) else { continue };
                    let detail = if can_connect(d.kind) { String::from(d.kind.name()) } else { format!("{} (not supported yet)", d.kind.name()) };
                    (d.kind, d.title(), detail, Some(d.rssi))
                }
            };
            c.fill_rect(Rect::new(r.x, r.y, 28, 28), kind.color());
            c.draw_char(r.x + 10, r.y + 6, crate::gfx::to_font_byte(kind.letter()), WHITE, None);
            c.draw_text(r.x + 38, r.y - 1, &crate::desktop::fit_text(&title, r.w - 260), TEXT.now());
            c.draw_text(r.x + 38, r.y + 14, &detail, DIM.now());
            // แท่งสัญญาณ: -50 dBm = ใกล้มาก, -90 = ไกล
            if let Some(rssi) = near {
                for bar in 0..4 {
                    let h = 5 + bar * 4;
                    let on = rssi as i32 >= -88 + bar * 11;
                    c.fill_rect(Rect::new(r.right() - 130 + bar * 6, r.y + 22 - h, 4, h), if on { GOOD.now() } else { LINE.now() });
                }
            }
            for (k, label) in self.bluetooth_buttons(row).into_iter().enumerate() {
                button(c, blue_button(r, k), label, false);
            }
        }
    }

    // แถวทั้งหมดของหน้า Bluetooth ใช้ทั้งวาดและคลิก (นับจากมุมแอป)
    fn bluetooth_rows(&self) -> Vec<(Rect, BlueRow)> {
        let (b, s) = (self.body(), &self.bluetooth);
        let mut out = Vec::new();
        let mut y = b.y + if s.passkey.is_some() { 176 } else { 100 };
        let mut add = |row: BlueRow| {
            if y + 30 <= b.bottom() {
                out.push((Rect::new(b.x, y, b.w, 30), row));
            }
            y += 36;
        };
        if !s.mine.is_empty() {
            add(BlueRow::Title("My devices"));
            (0..s.mine.len()).for_each(|i| add(BlueRow::Mine(i)));
        }
        add(BlueRow::Title("Nearby"));
        let new = |d: &bluetooth::Found| !s.mine.iter().any(|m| m.address == d.address);
        s.devices.iter().enumerate().filter(|(_, d)| new(d)).for_each(|(i, _)| add(BlueRow::Near(i)));
        out
    }

    fn bluetooth_buttons(&self, row: BlueRow) -> Vec<&'static str> {
        let s = &self.bluetooth;
        match row {
            BlueRow::Mine(i) => match s.mine.get(i) {
                Some(m) if s.busy == Some(m.address) => alloc::vec!["..."],
                Some(m) => alloc::vec!["Remove", if m.power == bluetooth::Power::Off { "Connect" } else { "Disconnect" }],
                None => Vec::new(),
            },
            BlueRow::Near(i) => match s.devices.get(i) {
                Some(d) if s.busy == Some(d.address) => alloc::vec!["Pairing..."],
                Some(d) if can_connect(d.kind) && s.busy.is_none() => alloc::vec!["Connect"],
                _ => Vec::new(),
            },
            BlueRow::Title(_) => Vec::new(),
        }
    }

    fn click_bluetooth(&mut self, x: i32, y: i32) {
        if self.search_rect().contains(x, y) {
            bluetooth::search();
            return;
        }
        for (r, row) in self.bluetooth_rows() {
            let Some(label) = self.bluetooth_buttons(row).into_iter().enumerate().find(|(k, _)| blue_button(r, *k).contains(x, y)).map(|b| b.1) else { continue };
            let s = &self.bluetooth;
            let (address, le) = match row {
                BlueRow::Mine(i) => (s.mine[i].address, s.mine[i].le),
                BlueRow::Near(i) => (s.devices[i].address, s.devices[i].le),
                BlueRow::Title(_) => return,
            };
            match label {
                "Connect" => bluetooth::connect(address, le),
                "Disconnect" => bluetooth::disconnect(address),
                "Remove" => bluetooth::forget(address),
                _ => {}
            }
            return;
        }
    }

    fn click_sound(&mut self, x: i32, y: i32) {
        // คืนเปอร์เซ็นต์ถ้าคลิกโดนแถบ (เผื่อขอบบนล่างให้กดง่าย)
        let hit = |r: Rect| Rect::new(r.x - 4, r.y - 8, r.w + 8, r.h + 16).contains(x, y).then(|| ((x - r.x).clamp(0, r.w) * 100 / r.w) as u8);
        if let Some(volume) = hit(self.volume_rect()) {
            audio::set_volume(volume);
            audio::blip();
        } else if self.sound_button(0).contains(x, y) {
            audio::set_muted(!audio::muted());
        } else if self.sound_button(1).contains(x, y) {
            if let Some(task) = tasks::spawn("soundtest", true, audio::test_speakers) {
                tasks::release(task);
            }
        } else if let Some(i) = (0..=self.sound.outputs.len().min(4)).find(|&i| self.output_rect(i).contains(x, y)) {
            audio::set_output(i as u8);
        } else if let Some((id, volume)) = (0..self.sound.streams.len().min(4)).find_map(|i| hit(self.stream_rect(i)).map(|v| (self.sound.streams[i].0, v))) {
            audio::set_stream_volume(id, volume);
        } else {
            return;
        }
        audio::save_settings();
        self.sound = audio::info();
    }

    fn draw_sound(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        let at = |r: Rect| Rect::new(r.x + x, r.y + y, r.w, r.h);
        let s = &self.sound;
        let card = if let Some((name, true)) = &s.wireless { &format!("{} (Bluetooth)", name) } else if s.card.is_empty() { "No sound card found (beep uses the PC speaker)" } else { &s.card };
        c.draw_text(b.x, b.y + 40, card, DIM.now());
        let v = at(self.volume_rect());
        crate::desktop::draw_slider(c, v, s.volume, s.muted);
        c.draw_text(v.right() + 14, v.y - 4, &if s.muted { String::from("Muted") } else { format!("{}%", s.volume) }, TEXT.now());
        for (i, label) in [if s.muted { "Unmute" } else { "Mute" }, "Test speakers"].into_iter().enumerate() {
            let r = at(self.sound_button(i));
            c.blend_round(r, 6, BUTTON.now(), 255);
            c.draw_text(r.x + (r.w - text_width(label)) / 2, r.y + 7, label, TEXT.now());
        }
        c.draw_text(b.x, b.y + 144, "Play through", TEXT.now());
        for i in 0..=s.outputs.len().min(4) {
            let r = at(self.output_rect(i));
            c.fill_circle(r.x + 8, r.y + 12, 6, LINE.now());
            c.fill_circle(r.x + 8, r.y + 12, 4, if s.choice as usize == i { ACCENT } else { PAGE.now() });
            let text = match i.checked_sub(1).map(|i| &s.outputs[i]) {
                None => match &s.wireless {
                    Some((name, on)) => format!("Automatic: {}, Bluetooth{}", name, if *on { "  (in use)" } else { "" }),
                    None => String::from("Automatic (headphones first)"),
                },
                Some((name, plugged, on)) => format!("{}{}{}", name, match plugged { Some(true) => " - plugged in", Some(false) => " - nothing plugged in", None => "" }, if *on && !s.wireless.as_ref().is_some_and(|w| w.1) { "  (in use)" } else { "" }),
            };
            c.draw_text(r.x + 24, r.y + 4, &text, TEXT.now());
        }
        let top = at(self.stream_rect(0)).y - 26;
        c.draw_text(b.x, top, "Programs playing now", TEXT.now());
        if s.streams.is_empty() {
            c.draw_text(b.x, top + 22, "None", DIM.now());
        }
        for (i, (_, name, volume, level)) in s.streams.iter().take(4).enumerate() {
            let r = at(self.stream_rect(i));
            c.draw_text(b.x, r.y - 4, &crate::desktop::fit_text(name, 140), TEXT.now());
            crate::desktop::draw_slider(c, r, *volume, false);
            c.fill_rect(Rect::new(r.right() + 16, r.y, 80, r.h), BUTTON.now());
            c.fill_rect(Rect::new(r.right() + 16, r.y, 80 * *level as i32 / 100, r.h), GOOD.now());
        }
    }

    // ปุ่มใต้รายชื่อบัญชี: 0 = เปลี่ยนรหัส, 1 = เพิ่มบัญชี
    fn account_button(&self, i: usize) -> Rect {
        let b = self.body();
        let y = b.y + 56 + self.users.len().min(7) as i32 * 36 + 12;
        Rect::new(b.x + i as i32 * 170, y, 158, 30)
    }

    fn field_rect(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y + 74 + i as i32 * 56, 300, 28)
    }

    fn admin_rect(&self) -> Rect {
        let last = self.field_rect(4);
        Rect::new(last.x, last.y - 16, 300, 22)
    }

    // ปุ่มของฟอร์ม: 0 = ตกลง, 1 = ยกเลิก
    fn form_button(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x + 320 + 0 * i as i32, b.y + 74 + i as i32 * 40, 120, 30)
    }

    // ---------- เมาส์และแป้นพิมพ์ ----------

    pub fn click(&mut self, x: i32, y: i32, now: u64) -> Option<Action> {
        if self.page == Page::Home {
            let found = self.found();
            if let Some(i) = (0..found.len()).find(|&i| self.tile(i).contains(x, y)) {
                self.show(PAGES[found[i]].0);
            }
            return None;
        }
        if self.back_button().contains(x, y) {
            self.show(Page::Home);
            return None;
        }
        match self.page {
            Page::Network => self.network.click(x - SIDE_W, y, now),
            Page::Sound => self.click_sound(x, y),
            Page::About => {
                if self.update_button(self.body()).contains(x, y) {
                    self.click_update();
                }
            }
            Page::Display => {
                let modes = display::modes();
                let (size, _, has_second) = display::choice();
                let last = modes.len() + display::on_card() as usize; // แถวสุดท้าย = ตามขนาดหน้าต่าง
                if !display::can_change() {
                } else if let Some(i) = (0..last).find(|&i| self.mode_rect(i).contains(x, y)) {
                    display::choose(modes.get(i).copied(), None);
                } else if let Some(i) = (0..3).find(|&i| has_second && self.second_rect(i).contains(x, y)) {
                    display::choose(size, Some(display::Second::ALL[i].0));
                }
            }
            Page::Bluetooth => {
                self.click_bluetooth(x, y);
            }
            Page::Personalization => {
                if let Some(i) = (0..=CUSTOM).find(|&i| self.paper_rect(i).contains(x, y)) {
                    // ช่องรูปของตัวเอง: ยังไม่มีรูป หรือใช้อยู่แล้ว (= อยากเปลี่ยน) ไปเลือกไฟล์
                    if i == CUSTOM && (self.wallpaper == CUSTOM || !wallpaper::has_copy()) {
                        return Some(Action::PickPicture);
                    }
                    self.wallpaper = i;
                    return Some(Action::Wallpaper(i));
                }
                if let Some(i) = (0..2).find(|&i| self.wallpaper == CUSTOM && self.look_rect(5, i).contains(x, y)) {
                    wallpaper::set_whole(i == 1);
                    return Some(Action::Wallpaper(CUSTOM));
                }
                if let Some(i) = (0..2).find(|&i| self.look_rect(0, i).contains(x, y)) {
                    crate::letters::choose(i == 0);
                    return Some(Action::LookChanged);
                }
                if let Some(i) = (0..2).find(|&i| self.look_rect(1, i).contains(x, y)) {
                    crate::theme_choice::choose(i == 1);
                    return Some(Action::LookChanged);
                }
                if let Some(i) = (0..2).find(|&i| self.look_rect(4, i).contains(x, y)) {
                    crate::anim::choose_wobble(i == 0);
                    return Some(Action::Wobble);
                }
                for closing in [false, true] {
                    if let Some(i) = (0..MOTIONS.len()).find(|&i| self.look_rect(2 + closing as i32, i).contains(x, y)) {
                        crate::anim::choose(closing, i);
                        return Some(Action::Motion(closing));
                    }
                }
            }
            Page::Language => {
                if let Some(i) = (0..2).find(|&i| self.language_rect(i).contains(x, y)) {
                    if keyboard::thai_mode() != (i == 1) {
                        keyboard::toggle_thai();
                        return Some(Action::LanguageChanged);
                    }
                }
            }
            Page::Accounts if self.waiting.is_none() => self.click_accounts(x, y),
            Page::Storage if self.waiting.is_none() => self.click_storage(x, y),
            _ => {}
        }
        None
    }

    fn click_accounts(&mut self, x: i32, y: i32) {
        if self.form.is_none() {
            if self.account_button(0).contains(x, y) {
                let name = self.user.as_ref().map(|u| u.name.clone()).unwrap_or_default();
                let mut fields = alloc::vec![("New password", true, String::new()), ("New password again", true, String::new())];
                if users::has_password(&name) {
                    fields.insert(0, ("Current password", true, String::new()));
                }
                self.form = Some(Form { kind: Kind::MyPassword, fields, admin: false, focus: 0 });
                self.message = None;
            } else if self.is_admin && self.account_button(1).contains(x, y) {
                let fields = alloc::vec![
                    ("New user name (a-z, 0-9)", false, String::new()),
                    ("Their password", true, String::new()),
                    ("Their password again", true, String::new()),
                    ("Your own password", true, String::new()),
                ];
                self.form = Some(Form { kind: Kind::AddAccount, fields, admin: false, focus: 0 });
                self.message = None;
            } else if self.account_button(1 + self.is_admin as usize).contains(x, y) {
                crate::autolock::next();
            }
            return;
        }
        self.click_form(x, y);
    }

    // ปุ่มหน้า Storage ที่แสดงตอนนี้
    fn disk_buttons(&self) -> Vec<(DiskButton, String)> {
        use crate::storage::Encrypted;
        let mut out = Vec::new();
        let Some((state, spare, _)) = self.disk.filter(|_| self.is_admin) else { return out };
        if spare > 0 {
            out.push((DiskButton::Grow, format!("Use {} more", size(spare as usize))));
        }
        match state {
            Encrypted::No => out.push((DiskButton::Open(Kind::Encrypt), String::from("Encrypt this disk"))),
            Encrypted::Yes => {
                out.push((DiskButton::Open(Kind::DiskPassword), String::from("Change password")));
                out.push((DiskButton::Open(Kind::Decrypt), String::from("Turn off")));
            }
            Encrypted::Working { .. } => {}
        }
        out
    }

    fn disk_button(&self, i: usize) -> Rect {
        let b = self.body();
        Rect::new(b.x + i as i32 * 170, b.y + 142, 158, 30)
    }

    fn click_storage(&mut self, x: i32, y: i32) {
        if self.recovery.is_some() {
            if self.disk_button(0).contains(x, y - 60) {
                self.recovery = None;
            }
            return;
        }
        if self.form.is_some() {
            self.click_form(x, y);
            return;
        }
        let pressed = self.disk_buttons().into_iter().enumerate().find(|(i, _)| self.disk_button(*i).contains(x, y));
        match pressed.map(|(_, (b, _))| b) {
            Some(DiskButton::Grow) => {
                self.message = Some((true, String::from("Working...")));
                self.start(|| crate::storage::grow().map(|n| format!("The disk now has {}", size(n as usize))).map_err(String::from));
            }
            Some(DiskButton::Open(kind)) => {
                let mut fields = alloc::vec![];
                if kind != Kind::Encrypt {
                    fields.push(("Disk password (or recovery key)", true, String::new()));
                }
                if kind != Kind::Decrypt {
                    fields.push(("New disk password (8 or more)", true, String::new()));
                    fields.push(("New disk password again", true, String::new()));
                }
                if kind != Kind::DiskPassword {
                    fields.push(("Your own password", true, String::new()));
                }
                self.form = Some(Form { kind, fields, admin: false, focus: 0 });
                self.message = None;
            }
            None => {}
        }
    }

    fn update_button(&self, b: Rect) -> Rect {
        Rect::new(b.right() - 158, b.y + 60, 158, 30)
    }

    // ปุ่มเดียวเปลี่ยนหน้าที่ตามขั้น (None = กดไม่ได้ตอนนี้)
    fn update_label(&self) -> Option<&'static str> {
        use crate::update::Stage;
        match &self.stage {
            Stage::Busy(_) => None,
            Stage::Found(_) => self.is_admin.then_some("Download and install"),
            Stage::Ready(_) => Some("Restart now"),
            _ => Some("Check for updates"),
        }
    }

    fn click_update(&mut self) {
        use crate::update::{self, Stage};
        if self.update_label().is_none() {
            return;
        }
        let install = match &self.stage {
            Stage::Ready(_) => return crate::power::restart(),
            Stage::Found(_) => true,
            _ => false,
        };
        let work = move || {
            if install { update::install() } else { update::check() };
            String::new()
        };
        if let Some(task) = tasks::spawn("update", false, work) {
            tasks::release(task);
        }
    }

    // ทำในงานเบื้องหลัง ผลกลับมาทาง update
    fn start(&mut self, work: impl FnOnce() -> Result<String, String> + Send + 'static) {
        let answer: Answer = Arc::new(SpinLock::new(None));
        let result = answer.clone();
        let spawned = tasks::spawn("settings", false, move || {
            let outcome = work();
            *result.lock() = Some(outcome);
            String::new()
        });
        match spawned {
            Some(task) => {
                tasks::release(task);
                self.waiting = Some(answer);
            }
            None => self.message = Some((false, String::from("Too many tasks running"))),
        }
    }

    fn click_form(&mut self, x: i32, y: i32) {
        let count = self.form.as_ref().map_or(0, |f| f.fields.len());
        if let Some(i) = (0..count).find(|&i| self.field_rect(i).contains(x, y)) {
            self.form.as_mut().unwrap().focus = i;
        } else if self.form_button(0).contains(x, y) {
            self.submit();
        } else if self.form_button(1).contains(x, y) {
            self.form = None;
            self.message = None;
        } else if self.admin_rect().contains(x, y) {
            if let Some(f) = self.form.as_mut().filter(|f| f.kind == Kind::AddAccount) {
                f.admin = !f.admin;
            }
        }
    }

    pub fn key(&mut self, key: Key) {
        if self.waiting.is_some() {
            return;
        }
        if let Some(form) = &mut self.form {
            let n = form.fields.len();
            match key {
                Key::Escape => {
                    self.form = None;
                    self.message = None;
                }
                Key::Char('\t') | Key::Down => form.focus = (form.focus + 1) % n,
                Key::Up => form.focus = (form.focus + n - 1) % n,
                Key::Char('\n') if form.focus + 1 < n => form.focus += 1,
                Key::Char('\n') => self.submit(),
                Key::Char('\u{8}') => {
                    form.fields[form.focus].2.pop();
                }
                Key::Char(c) if !c.is_control() => {
                    let (_, secret, text) = &mut form.fields[form.focus];
                    if text.len() + c.len_utf8() <= if *secret { users::MAX_PASSWORD } else { 16 } {
                        text.push(c);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.page == Page::Home {
            let found = self.found();
            let last = found.len().saturating_sub(1);
            let n = self.columns() as usize;
            match key {
                Key::Char('\n') => {
                    if let Some(&i) = found.get(self.picked) {
                        self.show(PAGES[i].0);
                    }
                }
                Key::Right | Key::Char('\t') => self.picked = (self.picked + 1).min(last),
                Key::Left => self.picked = self.picked.saturating_sub(1),
                Key::Down => self.picked = (self.picked + n).min(last),
                Key::Up => self.picked = self.picked.saturating_sub(n),
                Key::Escape => self.show(Page::Home),
                Key::Char('\u{8}') => {
                    self.search.pop();
                    self.picked = 0;
                }
                Key::Char(c) if !c.is_control() && self.search.len() < 60 => {
                    self.search.push(c);
                    self.picked = 0;
                }
                _ => {}
            }
            return;
        }
        match (self.page, key) {
            (_, Key::Escape) => self.show(Page::Home),
            (Page::Language, Key::Char('\u{8}')) => {
                self.sample.pop();
            }
            (Page::Language, Key::Char(c)) if !c.is_control() && self.sample.len() < 90 => self.sample.push(c),
            (Page::Network, Key::Char(c)) if c != '\n' && c != '\t' => self.network.key(c),
            _ => {}
        }
    }

    fn submit(&mut self) {
        let (Some(form), Some(user)) = (&mut self.form, &self.user) else { return };
        let texts: Vec<String> = form.fields.iter().map(|f| f.2.clone()).collect();
        let admin = form.admin;
        // รหัสสองช่องที่ต้องตรงกันอยู่ก่อนช่องสุดท้าย (เพิ่มบัญชี) หรือเป็นสองช่องท้าย (เปลี่ยนรหัส)
        let (first, second) = match form.kind {
            Kind::AddAccount | Kind::DiskPassword => (1, 2),
            Kind::Encrypt => (0, 1),
            Kind::Decrypt => (0, 0),
            Kind::MyPassword => (texts.len() - 2, texts.len() - 1),
        };
        if texts[first] != texts[second] {
            self.message = Some((false, String::from("The two passwords are not the same")));
            form.focus = first;
            return;
        }
        let me = user.name.clone();
        let kind = form.kind;
        for f in form.fields.iter_mut().filter(|f| f.1) {
            f.2.clear(); // ไม่ทิ้งรหัสค้างไว้ในฟอร์ม
        }
        form.focus = 0;
        self.message = None;
        self.start(move || match kind {
            Kind::AddAccount => add_account(&me, &texts[0], &texts[1], &texts[3], admin),
            Kind::MyPassword => change_password(&me, &texts),
            _ => change_disk(&me, kind, &texts),
        });
    }

    // ---------- วาด ----------

    pub fn draw(&self, c: &mut Canvas, x: i32, y: i32) {
        c.fill_rect(Rect::new(x, y, self.width, self.height), PAGE.now());
        if self.page == Page::Home {
            self.draw_home(c, x, y);
            return;
        }
        c.fill_rect(Rect::new(x, y, SIDE_W - 14, self.height), SIDE.now());
        let back = self.back_button();
        let back = Rect::new(back.x + x, back.y + y, back.w, back.h);
        c.blend_round(Rect::new(back.x - 7, back.y, back.w, back.h), 8, if self.hot == Some(BACK) { crate::theme::CARD_HOVER.now() } else { crate::theme::CARD.now() }, 255);
        for i in 0..7 {
            // ลูกศรย้อนกลับ
            c.fill_rect(Rect::new(back.x + 8 + i, back.y + 16 - i, 2, 2), TEXT.now());
            c.fill_rect(Rect::new(back.x + 8 + i, back.y + 16 + i, 2, 2), TEXT.now());
        }
        if self.page == Page::Network {
            self.network.draw(c, x + SIDE_W, y);
            return;
        }
        let b = self.body();
        let b = Rect::new(b.x + x, b.y + y, b.w, b.h);
        let title = PAGES.iter().find(|p| p.0 == self.page).map_or("", |p| p.1);
        c.draw_text_scaled(b.x, b.y, title, TEXT.now(), 2);
        match self.page {
            Page::Sound => self.draw_sound(c, x, y, b),
            Page::Bluetooth => self.draw_bluetooth(c, x, y, b),
            Page::Display => self.draw_display(c, x, y, b),
            Page::Personalization => {
                self.draw_papers(c, x, y, b);
                self.draw_looks(c, x, y, b);
            }
            Page::Language => self.draw_language(c, x, y, b),
            Page::Storage => self.draw_storage(c, x, y, b),
            Page::Accounts => self.draw_accounts(c, x, y, b),
            _ => self.draw_about(c, b),
        }
    }

    fn draw_home(&self, c: &mut Canvas, x: i32, y: i32) {
        let s = self.search_box();
        let s = Rect::new(s.x + x, s.y + y, s.w, s.h);
        c.blend_round(s, 8, crate::theme::BUTTON.now(), 255);
        if self.search.is_empty() {
            let left = s.x + (s.w - text_width("Search") - 24) / 2;
            crate::desktop::draw_magnifier(c, left, s.y + 8, crate::theme::BUTTON.now());
            c.draw_text(left + 24, s.y + 7, "Search", DIM.now());
        } else {
            let n = c.draw_text(s.x + 14, s.y + 7, &crate::desktop::fit_text(&self.search, s.w - 30), TEXT.now());
            c.fill_rect(Rect::new(s.x + 15 + n, s.y + 7, 1, 16), TEXT.now());
        }
        let found = self.found();
        for (i, &page) in found.iter().enumerate() {
            let r = self.tile(i);
            let r = Rect::new(r.x + x, r.y + y, r.w, r.h);
            let picked = self.hot.map_or(self.picked == i && (self.picked > 0 || !self.search.is_empty()), |h| h == i);
            c.blend_round(r, 10, if picked { crate::theme::CARD_HOVER.now() } else { crate::theme::CARD.now() }, 255);
            let (_, name, icon, _) = PAGES[page];
            icon.draw(c, r.x + (r.w - 56) / 2, r.y + 32, 56);
            let name = crate::desktop::fit_text(name, r.w - 10);
            c.draw_text(r.x + (r.w - text_width(&name)) / 2, r.bottom() - 28, &name, TEXT.now());
        }
        if found.is_empty() {
            let text = "Nothing found";
            c.draw_text(x + (self.width - text_width(text)) / 2, y + 120, text, DIM.now());
        }
    }

    fn draw_papers(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        c.draw_text(b.x, b.y + 42, "Wallpaper (each user has their own)", DIM.now());
        for (i, name) in WALLPAPERS.iter().map(|w| w.name).chain(["Your picture"]).enumerate() {
            let r = self.paper_rect(i);
            let r = Rect::new(r.x + x, r.y + y, r.w, r.h);
            wallpaper::preview(c, i, r);
            if i == self.wallpaper {
                c.stroke_rect(Rect::new(r.x - 3, r.y - 3, r.w + 6, r.h + 6), ACCENT);
                c.stroke_rect(Rect::new(r.x - 2, r.y - 2, r.w + 4, r.h + 4), ACCENT);
            }
            c.draw_text(r.x + 2, r.bottom() + 6, name, if i == self.wallpaper { ACCENT } else { TEXT.now() });
        }
    }

    fn draw_looks(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        let motion = |closing: bool| MOTIONS.map(|(m, name)| (name, crate::anim::chosen(closing) == m));
        let (smooth, light, wobbly) = (crate::smooth::on(), crate::theme::light(), crate::wobble::on());
        let whole = wallpaper::whole();
        let rows: [(&str, &[(&str, bool)], &str); 6] = [
            ("Text", &[("Smooth", smooth), ("Pixel", !smooth)], "Terminal and Editor: pixels"),
            ("Theme", &[("Dark", !light), ("Light", light)], "Terminal: always dark"),
            ("Opening an app", &motion(false), ""),
            ("Closing an app", &motion(true), ""),
            ("Dragging", &[("Wobbly", wobbly), ("Plain", !wobbly)], "Windows bend like jelly"),
            ("Your picture", &[("Fill", !whole), ("Whole", whole)], "Whole: nothing is cut off"),
        ];
        let shown = if self.wallpaper == CUSTOM { 6 } else { 5 };
        for (row, (label, choices, note)) in rows.into_iter().take(shown).enumerate() {
            let at = |i: usize| {
                let r = self.look_rect(row as i32, i);
                Rect::new(r.x + x, r.y + y, r.w, r.h)
            };
            c.draw_text(b.x, at(0).y + 9, label, DIM.now());
            for (i, (name, on)) in choices.iter().enumerate() {
                radio(c, at(i), name, *on);
            }
            c.draw_text(at(choices.len()).x + 6, at(0).y + 9, note, DIM.now());
        }
    }

    fn draw_language(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        c.draw_text(b.x, b.y + 42, "The ` key (left of 1) switches any time", DIM.now());
        for (i, name) in ["English (US)", "Thai (Kedmanee)"].iter().enumerate() {
            let r = self.language_rect(i);
            let on = keyboard::thai_mode() == (i == 1);
            radio(c, Rect::new(r.x + x, r.y + y, r.w, r.h), name, on);
        }
        c.draw_text(b.x, b.y + 166, "Try it here", DIM.now());
        let r = self.sample_rect();
        field(c, Rect::new(r.x + x, r.y + y, r.w, r.h), &self.sample, true);
    }

    fn draw_storage(&self, c: &mut Canvas, left: i32, top: i32, b: Rect) {
        let at = |r: Rect| Rect::new(r.x + left, r.y + top, r.w, r.h);
        if let Some(key) = &self.recovery {
            c.draw_text(b.x, b.y + 46, "Your recovery key", TEXT.now());
            c.draw_text(b.x, b.y + 66, "Write it on paper and keep it safe. It opens the disk if you forget the password.", DIM.now());
            c.draw_text(b.x, b.y + 84, "Without the password or this key, nobody can get the files back.", BAD.now());
            // สองแถว ให้อ่านและจดง่าย
            let (a, z) = key.split_at((key.len() + 1) / 2);
            c.fill_rect(Rect::new(b.x, b.y + 112, 400, 68), crate::theme::FIELD.now());
            c.draw_text_scaled(b.x + 16, b.y + 118, a, TEXT.now(), 2);
            c.draw_text_scaled(b.x + 16, b.y + 148, z, TEXT.now(), 2);
            let r = self.disk_button(0);
            button(c, at(Rect::new(r.x, r.y + 60, r.w, r.h)), "I wrote it down", true);
            return;
        }
        if self.form.is_some() {
            self.draw_form(c, left, top, b);
            self.draw_message(c, b);
            return;
        }
        for (i, (_, label)) in self.disk_buttons().iter().enumerate() {
            button(c, at(self.disk_button(i)), label, false);
        }
        self.draw_message(c, b);
        let mut y = b.y + 48;
        match crate::storage::info() {
            Some(d) => {
                c.draw_text(b.x, y, &format!("Your files - {}", d.place), TEXT.now());
                let bar = Rect::new(b.x, y + 24, b.w, 16);
                c.fill_rect(bar, BUTTON.now());
                let w = (bar.w as u64 * d.used as u64 / d.capacity.max(1) as u64) as i32;
                c.fill_rect(Rect::new(bar.x, bar.y, w.clamp(2, bar.w), bar.h), ACCENT);
                let text = format!("{} used of {}  ({}%)", size(d.used), size(d.capacity), d.used * 100 / d.capacity.max(1));
                c.draw_text(b.x, y + 46, &text, DIM.now());
                if crate::storage::almost_full().is_some() {
                    // มีที่ให้บรรทัดเดียว (ปุ่มอยู่ติดข้างล่าง): เรื่องนี้สำคัญกว่าชนิดของระบบไฟล์
                    c.draw_text(b.x, y + 66, if crate::storage::spare() > 0 {
                        "Almost full: apps may stop. The disk has unused room, press the button below."
                    } else {
                        "Almost full: apps may stop. Delete files, or make disk.img bigger (grow-disk.ps1)."
                    }, BAD.now());
                } else {
                    c.draw_text(b.x, y + 66, &match d.encrypted {
                    crate::storage::Encrypted::No => String::from("ext4 with a journal: your files survive a power cut"),
                    crate::storage::Encrypted::Yes => String::from("ext4, encrypted (LUKS): nobody can read it without the password"),
                    crate::storage::Encrypted::Working { on, percent } => format!("{} the disk: {}%  (you can keep working)", if on { "Encrypting" } else { "Decrypting" }, percent),
                }, DIM.now());
                }
            }
            None if crate::storage::problem().is_some() => {
                let why = crate::storage::problem().unwrap_or("");
                c.draw_text(b.x, y, &crate::desktop::fit_text(&format!("Not saved: {}", why), b.w), TEXT.now());
                c.draw_text(b.x, y + 20, "Files are in RAM only and are lost on restart", BAD.now());
            }
            None => {
                c.draw_text(b.x, y, "No disk found", TEXT.now());
                c.draw_text(b.x, y + 20, "Files are in RAM only and are lost on restart", BAD.now());
            }
        }
        y += 144;
        c.draw_text(b.x, y, "USB sticks and other FAT disks", TEXT.now());
        let volumes = crate::fat::summary();
        if volumes.is_empty() {
            c.draw_text(b.x, y + 24, "None found (plug one in and it shows up here)", DIM.now());
        }
        for (i, (name, detail)) in volumes.iter().take(4).enumerate() {
            let row = y + 26 + i as i32 * 40;
            c.draw_text(b.x, row, name, TEXT.now());
            c.draw_text(b.x, row + 17, &crate::desktop::fit_text(detail, b.w), DIM.now());
        }
        if !volumes.is_empty() {
            c.draw_text(b.x, b.bottom() - 16, "To allow writing: sudo mount -w NAME in Terminal", DIM.now());
        }
    }

    fn draw_accounts(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        let at = |r: Rect| Rect::new(r.x + x, r.y + y, r.w, r.h);
        if self.form.is_some() {
            self.draw_form(c, x, y, b);
        } else {
            for (i, (u, admin, used)) in self.users.iter().take(7).enumerate() {
                let row = b.y + 48 + i as i32 * 36;
                c.fill_circle(b.x + 14, row + 14, 13, Rgb(222, 99, 52));
                c.draw_char(b.x + 10, row + 6, u.name.as_bytes().first().copied().unwrap_or(b'?').to_ascii_uppercase(), WHITE, None);
                let you = self.user.as_ref().map_or(false, |me| me.uid == u.uid);
                c.draw_text(b.x + 38, row, &format!("{}{}", u.name, if you { "  (you)" } else { "" }), TEXT.now());
                c.draw_text(b.x + 38, row + 16, &format!("{} - {}", if *admin { "Administrator" } else { "Standard user" }, used), DIM.now());
            }
            button(c, at(self.account_button(0)), "Change password", false);
            if self.is_admin {
                button(c, at(self.account_button(1)), "Add an account", false);
            }
            let lock = match crate::autolock::minutes() {
                0 => String::from("Lock by itself: never"),
                m => format!("Lock after {} minutes", m),
            };
            button(c, at(self.account_button(1 + self.is_admin as usize)), &lock, false);
        }
        self.draw_message(c, b);
    }

    fn draw_message(&self, c: &mut Canvas, b: Rect) {
        if let Some((ok, text)) = &self.message {
            c.draw_text(b.x, b.bottom() - 16, &crate::desktop::fit_text(text, b.w), if *ok { GOOD.now() } else { BAD.now() });
        }
    }

    fn draw_form(&self, c: &mut Canvas, x: i32, y: i32, b: Rect) {
        let at = |r: Rect| Rect::new(r.x + x, r.y + y, r.w, r.h);
        let busy = self.waiting.is_some();
        if let Some(form) = &self.form {
            c.draw_text(b.x, b.y + 38, match form.kind {
                Kind::AddAccount => "Add an account",
                Kind::MyPassword => "Change your password",
                Kind::Encrypt => "Encrypt the whole disk (you can keep working)",
                Kind::DiskPassword => "Change the disk password",
                Kind::Decrypt => "Turn off encryption (you can keep working)",
            }, DIM.now());
            for (i, (label, secret, text)) in form.fields.iter().enumerate() {
                let r = at(self.field_rect(i));
                c.draw_text(r.x, r.y - 18, label, DIM.now());
                let shown = if *secret { "*".repeat(text.chars().count().min(34)) } else { text.clone() };
                field(c, r, &shown, form.focus == i && !busy);
            }
            if form.kind == Kind::AddAccount {
                let r = at(self.admin_rect());
                let square = Rect::new(r.x, r.y + 3, 16, 16);
                c.fill_rect(square, if form.admin { ACCENT } else { crate::theme::FIELD.now() });
                c.stroke_rect(square, ACCENT);
                if form.admin {
                    c.draw_char(square.x + 4, square.y, b'x', WHITE, None);
                }
                c.draw_text(r.x + 24, r.y + 3, "Administrator (can use sudo)", TEXT.now());
            }
            button(c, at(self.form_button(0)), if busy { "Working..." } else { "Save" }, !busy);
            button(c, at(self.form_button(1)), "Cancel", false);
        }
    }

    fn draw_about(&self, c: &mut Canvas, b: Rect) {
        c.fill_circle(b.x + 28, b.y + 76, 26, Rgb(222, 99, 52));
        c.draw_text_scaled(b.x + 20, b.y + 60, "R", WHITE, 2);
        c.draw_text(b.x + 72, b.y + 58, &format!("My Rust OS {}", crate::update::VERSION), TEXT.now());
        c.draw_text(b.x + 72, b.y + 78, "A Unix-like hobby OS written in Rust", DIM.now());
        let heap = crate::heap::stats();
        let up = self.up;
        let (sw, sh) = crate::framebuffer::screen_size();
        let lines = [
            ("Processor", format!("{} core{}, x86_64", tasks::cores(), if tasks::cores() == 1 { "" } else { "s" })),
            ("Memory", format!("{} for the system and programs", size(heap.size))),
            ("Screen", format!("{} x {}, 32-bit color", sw, sh)),
            ("Graphics", crate::gpu::cards().first().map_or(String::from("unknown"), |c| c.summary())),
            ("Network", String::from(crate::net::status().text())),
            ("Files", String::from(if crate::fs::on_disk() { "saved on disk" } else { "in RAM only" })),
            ("Up time", format!("{}:{:02}:{:02}", up / 3600, up / 60 % 60, up % 60)),
            ("Fonts", String::from("Inter, Noto Sans Thai (OFL; Terminal: licenses)")),
        ];
        // อัปเดต: ปุ่มขวาบน ข้อความกับรายการของใหม่อยู่ล่างสุด
        let r = self.update_button(b);
        match self.update_label() {
            Some(label) => button(c, r, label, matches!(self.stage, crate::update::Stage::Found(_) | crate::update::Stage::Ready(_))),
            None => button(c, r, "Working...", false),
        }
        let status = crate::update::text(&self.stage);
        let color = if matches!(self.stage, crate::update::Stage::Failed(_)) { BAD.now() } else { TEXT.now() };
        c.draw_text(b.x, b.y + 350, &status, color);
        if let crate::update::Stage::Found(info) = &self.stage {
            for (i, note) in info.notes.iter().take(5).enumerate() {
                c.draw_text(b.x + 12, b.y + 374 + i as i32 * 20, &format!("- {}", note), DIM.now());
            }
        }
        for (i, (label, text)) in lines.iter().enumerate() {
            let y = b.y + 128 + i as i32 * 26;
            c.draw_text(b.x, y, label, DIM.now());
            c.draw_text(b.x + 110, y, text, TEXT.now());
        }
    }
}

fn size(bytes: usize) -> String {
    netsettings::size(bytes as u64)
}

#[derive(Clone, Copy)]
enum BlueRow {
    Title(&'static str),
    Mine(usize), // ลำดับใน Info.mine
    Near(usize), // ลำดับใน Info.devices
}

fn blue_button(row: Rect, k: usize) -> Rect {
    Rect::new(row.right() - 92 - k as i32 * 100, row.y, 92, 28)
}

// Other = อุปกรณ์ที่ไม่บอกชนิด: ให้ลองได้ ถ้าไม่ใช่แป้น/เมาส์จะบอกเอง
fn can_connect(kind: bluetooth::DeviceKind) -> bool {
    use bluetooth::DeviceKind::*;
    matches!(kind, Keyboard | Mouse | Audio | Other)
}

fn button(c: &mut Canvas, r: Rect, label: &str, primary: bool) {
    c.blend_round(r, 6, if primary { ACCENT } else { BUTTON.now() }, 255);
    c.draw_text(r.x + (r.w - text_width(label)) / 2, r.y + (r.h - 16) / 2, label, if primary { WHITE } else { TEXT.now() });
}

fn field(c: &mut Canvas, r: Rect, text: &str, focused: bool) {
    c.fill_rect(r, crate::theme::FIELD.now());
    c.stroke_rect(r, if focused { ACCENT } else { LINE.now() });
    // ยาวเกินช่อง = แสดงแค่ท้าย ๆ
    let mut shown = text;
    while text_width(shown) > r.w - 18 {
        let mut chars = shown.chars();
        chars.next();
        shown = chars.as_str();
    }
    c.draw_text(r.x + 8, r.y + (r.h - 16) / 2, shown, TEXT.now());
    if focused {
        c.fill_rect(Rect::new(r.x + 9 + text_width(shown), r.y + 5, 1, r.h - 10), TEXT.now());
    }
}

fn radio(c: &mut Canvas, r: Rect, label: &str, on: bool) {
    if on {
        c.fill_rect(r, SELECT.now());
    }
    let (cx, cy) = (r.x + 16, r.y + r.h / 2);
    c.fill_circle(cx, cy, 8, if on { ACCENT } else { DIM.now() });
    c.fill_circle(cx, cy, if on { 3 } else { 6 }, if on { WHITE } else { PAGE.now() });
    c.draw_text(r.x + 34, r.y + (r.h - 16) / 2, label, TEXT.now());
}

// ---------- งานเบื้องหลัง ----------

// texts = [รหัสเดิม (ถ้ามี), รหัสใหม่, รหัสใหม่อีกครั้ง]
fn change_password(me: &str, texts: &[String]) -> Result<String, String> {
    let old = if texts.len() == 3 { texts[0].as_str() } else { "" };
    if !users::verify(me, old) {
        return Err(String::from("The current password is wrong"));
    }
    users::set_password(me, &texts[texts.len() - 1]).map_err(|e| format!("{}", e))?;
    Ok(String::from("Your password is changed"))
}

enum DiskButton {
    Grow,
    Open(Kind),
}

fn change_disk(me: &str, kind: Kind, texts: &[String]) -> Result<String, String> {
    let user = users::find(me).ok_or("no such user")?;
    if !users::is_admin(&user) {
        return Err(String::from("Only an administrator can change the disk"));
    }
    // เข้ารหัส/เลิกเข้ารหัส: ต้องเป็นเจ้าของเครื่องจริง ไม่ใช่คนที่เดินผ่านมาตอนเปิดจอทิ้งไว้
    if kind != Kind::DiskPassword && !users::verify(me, texts.last().map_or("", |t| t.as_str())) {
        return Err(String::from("Your own password is wrong"));
    }
    let _root = AsUser::root();
    match kind {
        Kind::Encrypt => crate::storage::encrypt(&texts[0]),
        Kind::DiskPassword => crate::storage::change_password(&texts[0], &texts[1]).map(|_| String::from("The disk password is changed")),
        _ => crate::storage::decrypt(&texts[0]).map(|_| String::from("Turning off encryption...")),
    }
    .map_err(String::from)
}

fn add_account(me: &str, name: &str, password: &str, my_password: &str, admin: bool) -> Result<String, String> {
    // ตรวจซ้ำที่นี่ (ไม่เชื่อแค่ว่าปุ่มถูกซ่อน): ต้องเป็นผู้ดูแล และเป็นเจ้าของรหัสจริง
    let user = users::find(me).ok_or("no such user")?;
    if !users::is_admin(&user) {
        return Err(String::from("Only an administrator can add accounts"));
    }
    if !users::verify(me, my_password) {
        return Err(String::from("Your own password is wrong"));
    }
    let _root = AsUser::root();
    users::add_user(name, admin)?;
    users::set_password(name, password).map_err(|e| format!("{}", e))?;
    Ok(format!("{} can now log in", name))
}
