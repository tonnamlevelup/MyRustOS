// desktop.rs — desktop แบบ Windows: taskbar ด้านล่าง, ปุ่ม Start + เมนู Start, หน้าต่างย่อ/ขยาย/ปรับขนาด/snap, Alt+Tab
//
// แนวคิด (ตัวจัดการหน้าต่าง หรือ window manager):
// - เก็บหน้าต่างไว้ในช่อง (slot) และเก็บ "ลำดับซ้อน" (z-order) แยกไว้: ตัวท้ายสุดอยู่บนสุด
//   หน้าต่างที่ "ย่อ" (minimize) ยังอยู่ในรายการ แค่ไม่วาด และถูกย้ายไปล่างสุดของลำดับ
//   หน้าต่างที่รับแป้นพิมพ์ (focus) = ตัวบนสุดที่ไม่ได้ย่อ
// - ลากแถบชื่อ = ย้าย, ลากขอบ/มุม = ปรับขนาด, ลากไปชนขอบจอ = snap ครึ่งจอ/เต็มจอ
// - ทุกครั้งที่มีอะไรเปลี่ยน จดพื้นที่ที่ต้องวาดใหม่ไว้ใน dirty แล้วค่อยวาดทีเดียวตอน present()
//   และวาดเฉพาะในกรอบ dirty (Canvas clip) ส่วนอื่นของจอไม่แตะ = ลื่น

use crate::apps::{self, AppInfo};
use crate::art::{self, Icon};
use crate::appstore::{self, Store};
use crate::viewer::{self, Viewer};
use crate::audio;
use crate::player::{self, Player};
use crate::video::{self, Video};
use crate::login::Login;
use crate::users::{self, User};
use crate::usergfx::{self, UserWin};
use crate::compose::Item;
use crate::virtio_gpu;
use crate::editor::{self, Editor};
use crate::framebuffer::Screen;
use crate::files::{self, Files};
use crate::fs::FS;
use crate::anim::{Anim, Meter, Motion};
use crate::wobble::{self, Wobble};
use crate::gfx::{text_width, Canvas, PixelFormat, Rect, Rgb, ARROW, ARROW_HEIGHT, ARROW_WIDTH};
use crate::theme::Tone;
use crate::keyboard::Key;
use crate::settings::{self, Page, Settings};
use crate::taskman::{self, TaskManager, WindowInfo};
use crate::mouse::MouseEvent;
use crate::net;
use crate::rtc::{self, DateTime};
use crate::spin::SpinLock;
use crate::strbuf::StrBuf;
use crate::terminal::{self, Request, Terminal};
use crate::wallpaper;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

// แถบเมนูบาง ๆ ด้านบน + Dock ลอยด้านล่าง (แบบ Mac)
const BAR_H: i32 = 28; // แถบเมนูบนสุดของจอ
const DOCK_H: i32 = 62;
const DOCK_GAP: i32 = 8; // Dock ลอยห่างจากขอบล่าง
const DOCK_SPACE: i32 = DOCK_H + DOCK_GAP + 6; // ความสูงที่หน้าต่างขยายเต็มจอต้องเว้นไว้
const LOGO_MENU: usize = usize::MAX;
const DOCK_GROW: i32 = 26; // ไอคอนใต้เมาส์ใหญ่ขึ้นได้กี่พิกเซล
const DOCK_REACH: i32 = 130; // ไอคอนไกลจากเมาส์เท่านี้ไม่ขยาย
const DOCK_SPLIT: i32 = 14; // ช่องที่มีเส้นคั่นก่อนถังขยะ
const DOCK_ICON: i32 = 44;
const DOCK_PAD: i32 = 8; // ช่องว่างรอบไอคอนใน Dock
const DOCK_STEP: i32 = DOCK_ICON + 8; // ระยะจากไอคอนหนึ่งถึงไอคอนถัดไป
const DOCK_HELD: i32 = 52; // ไอคอนแอปที่กำลังลากอยู่
const DOCK_PULL: i32 = 46; // ลากขึ้นเหนือ Dock เกินเท่านี้ = เอาออก
const DOCK_GLIDE: i32 = 14; // ไอคอนเลื่อนหลีกทางกัน: จาก 256 ถึง 0 ลดทีละเท่านี้ต่อ tick (~0.18 วินาที)
const FLIGHT_STEP: i32 = 18; // ไอคอนที่ปล่อยแล้วบินไปที่ของมัน (~0.14 วินาที)
const TITLE_HEIGHT: i32 = 32;
const BORDER: i32 = 1;
const CAPTION_W: i32 = 20; // ปุ่มกลมแดง เหลือง เขียว มุมซ้ายบนแบบ macOS ห่างกันปุ่มละ 20 พิกเซล
const GRAB: i32 = 5; // ระยะจากขอบหน้าต่างที่จับลากปรับขนาดได้
const MIN_W: i32 = 300; // หน้าต่างเล็กสุดที่ปรับได้
const MIN_H: i32 = 180;
const MENU_ITEM_HEIGHT: i32 = 30;

// ---------- สี (หน้าต่างสว่าง taskbar เข้มโปร่งแสง แบบ Windows 11) ----------
const TASKBAR: Tone = Tone(Rgb(24, 32, 52), Rgb(236, 238, 244));
const TASKBAR_TEXT: Tone = Tone(Rgb(240, 240, 244), Rgb(24, 24, 28));
const TASKBAR_DIM: Tone = Tone(Rgb(160, 162, 170), Rgb(96, 98, 108));
const PANEL: Tone = Tone(Rgb(36, 38, 44), Rgb(250, 250, 252)); // เมนู Start, เมนูเน็ต, Alt+Tab, แจ้งเตือน
const PANEL_EDGE: Tone = Tone(Rgb(70, 72, 82), Rgb(200, 202, 210));
const HOVER_DARK: Tone = crate::theme::HOVER; // ไฮไลต์ตรงที่ชี้ (ผสมแบบโปร่งแสง: ขาวบนพื้นเข้ม ดำบนพื้นสว่าง)
const TITLE_ACTIVE: Tone = Tone(Rgb(40, 40, 44), Rgb(232, 232, 236));
const TITLE_INACTIVE: Tone = Tone(Rgb(48, 48, 52), Rgb(243, 243, 246));
const TITLE_TEXT_ACTIVE: Tone = Tone(Rgb(238, 238, 244), Rgb(36, 36, 40));
const TITLE_TEXT_INACTIVE: Tone = Tone(Rgb(140, 140, 148), Rgb(150, 150, 158));
const BORDER_ACTIVE: Tone = Tone(Rgb(82, 82, 90), Rgb(170, 172, 180));
const BORDER_INACTIVE: Tone = Tone(Rgb(66, 66, 72), Rgb(198, 200, 206));
const LIGHTS: [(Caption, Rgb); 3] =
    [(Caption::Close, Rgb(255, 95, 87)), (Caption::Minimize, Rgb(254, 188, 46)), (Caption::Maximize, Rgb(40, 200, 64))];
const LIGHT_OFF: Tone = Tone(Rgb(92, 92, 100), Rgb(200, 200, 206)); // หน้าต่างที่ไม่ได้ใช้อยู่ หรือปุ่มที่กดไม่ได้
const WHITE: Rgb = Rgb(255, 255, 255);
const BLACK: Rgb = Rgb(0, 0, 0);
const PAGE_TEXT: Rgb = Rgb(30, 30, 36);
const ACCENT: Rgb = crate::theme::ACCENT; // สีน้ำเงินหลัก

// แอปที่เปิดในหน้าต่างได้ แต่ละแอปพกสถานะของตัวเองไปด้วย
// Files { selected } = แบบ enum ที่มีชื่อ field (เหมือน struct เล็ก ๆ อยู่ข้างใน)
enum App {
    Terminal(Terminal),
    Files(Files),
    Editor(Editor),
    Store(Store),
    TaskManager(TaskManager),
    Settings(Settings),
    Viewer(Viewer),
    Player(Player),
    Video(Video),
    User(UserWin), // หน้าต่างของโปรแกรมผู้ใช้ (ring 3) ภาพมาจาก usergfx
}

#[derive(Clone, Copy, PartialEq)]
enum AppKind {
    Terminal,
    Files,
    Editor,
    Store,
    App(u16), // แอปที่ติดตั้งจาก App Store (ลำดับใน apps::LOOKS)
    TaskManager,
    NetSurf, // เว็บเบราว์เซอร์: โปรแกรม ring 3 จาก programs.pak
    Settings,
    Viewer,
    Player,
    Video,
    User,
    Linux(u16), // โปรแกรม Linux ที่บอกชื่อตัวเอง (ลำดับใน art::program)
}

impl AppKind {
    // แอปที่ปรับขนาดได้ (วาดตามขนาดหน้าต่าง) ตัวอื่นขนาดตายตัว เช่นเกม เครื่องคิดเลข
    // ปุ่มขยายของแอปขนาดตายตัวเป็นสีเทากดไม่ได้ เหมือนกล่องโต้ตอบใน Windows
    fn resizable(self) -> bool {
        matches!(self, AppKind::Terminal | AppKind::Files | AppKind::Editor | AppKind::NetSurf | AppKind::Viewer | AppKind::Player | AppKind::Video | AppKind::User | AppKind::Linux(_) | AppKind::TaskManager | AppKind::Settings | AppKind::Store | AppKind::App(_))
    }

    // เปิดหน้าต่างใหม่จากเมนูได้ไหม: โปรแกรมที่สั่งจาก Terminal ไม่ได้ (ไม่รู้ว่าสั่งด้วยอะไร) รูปกับเพลงต้องมีไฟล์ก่อน
    fn opens_again(self) -> bool {
        match self {
            AppKind::Linux(i) => art::program_command(i).is_some(),
            _ => !matches!(self, AppKind::User | AppKind::Viewer | AppKind::Player | AppKind::Video),
        }
    }

    // ชนิดของหน้าต่างโปรแกรม Linux ตามชื่อที่มันบอก
    fn of_program(window: u32) -> AppKind {
        usergfx::app(window).and_then(|name| art::program(&name)).map_or(AppKind::User, AppKind::Linux)
    }

    fn name(self) -> &'static str {
        match self {
            AppKind::Terminal => "Terminal",
            AppKind::Files => "Files",
            AppKind::Editor => "Text Editor",
            AppKind::Store => "App Store",
            AppKind::App(i) => apps::look(i).name,
            AppKind::TaskManager => "Task Manager",
            AppKind::NetSurf => "NetSurf",
            AppKind::Settings => "Settings",
            AppKind::Viewer => "Image Viewer",
            AppKind::Player => "Music",
            AppKind::Video => "Video",
            AppKind::User => "Program",
            AppKind::Linux(i) => art::program_name(i),
        }
    }

    // ไอคอนของแอป: สีพื้น + ตัวอักษรหนึ่งตัว (วาดเองทั้งหมด ไม่ได้ใช้รูปของ Windows)
    fn icon(self) -> (Rgb, char) {
        match self {
            AppKind::Terminal => Icon::Terminal,
            AppKind::NetSurf => Icon::NetSurf,
            AppKind::Files => Icon::Files,
            AppKind::Editor => Icon::Editor,
            AppKind::Store => Icon::Store,
            AppKind::App(i) => return apps::icon(i),
            AppKind::TaskManager => Icon::Tasks,
            AppKind::Settings => Icon::Settings,
            AppKind::Viewer => Icon::Viewer,
            AppKind::Player => Icon::Music,
            AppKind::Video => Icon::Video,
            AppKind::User => Icon::Program,
            AppKind::Linux(i) => return art::program_look(i),
        }
        .look()
    }
}

// ตำแหน่งรายการไฟล์ในแอป Files (ใช้ทั้งตอนวาดและตอนคลิก ต้องตรงกัน)
const DOUBLE_CLICK_TICKS: u64 = 50; // คลิกสองครั้งห่างกันไม่เกิน 0.5 วินาที = ดับเบิลคลิก

#[derive(Clone, Copy)]
enum MenuAction {
    Open(AppKind),
    NextWallpaper,
}

// รายการในเมนู Start (ชื่อสั้นให้พอดีช่องในตาราง)
const START_APPS: [(&str, MenuAction); 8] = [
    ("Terminal", MenuAction::Open(AppKind::Terminal)),
    ("NetSurf", MenuAction::Open(AppKind::NetSurf)),
    ("Files", MenuAction::Open(AppKind::Files)),
    ("Editor", MenuAction::Open(AppKind::Editor)),
    ("App Store", MenuAction::Open(AppKind::Store)),
    ("Tasks", MenuAction::Open(AppKind::TaskManager)),
    ("Settings", MenuAction::Open(AppKind::Settings)),
    ("Wallpaper", MenuAction::NextWallpaper),
];

fn action_icon(action: MenuAction) -> (Rgb, char) {
    match action {
        MenuAction::Open(kind) => kind.icon(),
        MenuAction::NextWallpaper => Icon::Palette.look(),
    }
}

// หน้าต่างวางแบบไหน: ปกติ, เต็มจอ, ครึ่งซ้าย, ครึ่งขวา
#[derive(Clone, Copy, PartialEq)]
enum Placement {
    Normal,
    Maximized,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq)]
enum Caption {
    Minimize,
    Maximize,
    Close,
}

// ขอบที่กำลังลาก เก็บเป็นบิตรวมกันได้ เช่น มุมขวาล่าง = RIGHT | BOTTOM
const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const TOP: u8 = 4;
const BOTTOM: u8 = 8;

struct Window {
    rect: Rect,    // กรอบนอกทั้งหมด (รวมแถบชื่อ)
    title: String, // ชื่อหน้าต่างเปลี่ยนได้ตามไฟล์ที่เปิด เช่น "todo.txt - Text Editor"
    app: App,
    kind: AppKind,
    minimized: bool,
    placement: Placement,
    fixed: bool,       // แอปบอกว่าปรับขนาดไม่ได้
    normal_rect: Rect, // ขนาด/ตำแหน่งก่อนขยายหรือ snap (คืนกลับเมื่อ restore)
    // เมื่อการ์ดประกอบฉาก (compose.rs): ภาพของหน้าต่างนี้อยู่ในการ์ดด้วยเลขนี้ และส่วน stale (นับจากมุมหน้าต่าง) ยังไม่ได้วาดใหม่
    id: u64,
    stale: Rect,
    drawn: (i32, i32), // ขนาดที่วาดไว้ล่าสุด
    style: usergfx::Style, // ใครวาดแถบชื่อ หรือเป็นเมนูลอยของหน้าต่างไหน (โปรแกรม Linux)
    owner: Option<usergfx::Owner>, // เป็นหน้าต่างโต้ตอบของบานไหน
    shape: ProgramShape,
}

// สิ่งที่ต้องจำเรื่องขนาดของหน้าต่างโปรแกรม Linux: โปรแกรมเป็นคนเลือกขนาดภาพ เราแค่เสนอ
#[derive(Clone, Copy, Default)]
struct ProgramShape {
    size: (i32, i32),       // ขนาดภาพล่าสุดของโปรแกรม
    settle: Option<u64>,    // ผู้ใช้เลิกลากขอบแล้ว: ถึงเวลานี้ให้กรอบตามขนาดที่โปรแกรมเลือกจริง
    maximized: bool,        // บอกโปรแกรมไปแล้วว่าขยายอยู่
    asked: Option<u64>,     // ขอให้ปิดตัวเองไปเมื่อไร
}

impl Window {
    // เนื้อในกรอบ r (พิกัดฉาก) เปลี่ยน: การ์ดประกอบฉาก = จำไว้ที่หน้าต่างนี้บานเดียว, CPU วาด = ทุกอย่างในกรอบต้องวาดใหม่
    fn touch(&mut self, r: Rect, layered: bool, changed: &mut Rect) {
        if layered {
            let r = r.intersect(self.rect);
            if !r.is_empty() {
                self.stale = self.stale.union(Rect::new(r.x - self.rect.x, r.y - self.rect.y, r.w, r.h));
            }
        } else {
            *changed = changed.union(r);
        }
    }

    fn resizable(&self) -> bool {
        self.kind.resizable() && !self.fixed
    }

    fn popup(&self) -> bool {
        matches!(self.style, usergfx::Style::Popup { .. })
    }

    // ส่วนที่รับเมาส์ (เงาที่โปรแกรมวาดรอบเมนูไม่นับ)
    fn reach(&self) -> Rect {
        match self.style {
            usergfx::Style::Popup { inner, .. } => Rect::new(self.rect.x + inner.x, self.rect.y + inner.y, inner.w, inner.h),
            _ => self.rect,
        }
    }

    fn see_through(&self) -> bool {
        matches!(&self.app, App::User(u) if u.see_through)
    }

    // (ขอบซ้าย/ขวา/ล่าง, แถบชื่อ)
    fn frame(&self) -> (i32, i32) {
        if self.style == usergfx::Style::Framed { (BORDER, TITLE_HEIGHT) } else { (0, 0) }
    }

    fn title_bar(&self) -> Rect {
        if self.style != usergfx::Style::Framed {
            return NO_RECT;
        }
        Rect::new(self.rect.x, self.rect.y, self.rect.w, TITLE_HEIGHT)
    }

    fn caption_button(&self, which: Caption) -> Rect {
        if self.style != usergfx::Style::Framed {
            return NO_RECT; // โปรแกรมมีปุ่มของตัวเอง
        }
        let i = match which {
            Caption::Close => 0,
            Caption::Minimize => 1,
            Caption::Maximize => 2,
        };
        // กรอบที่กดได้ใหญ่กว่าวงกลม (12 พิกเซล) จะได้กดง่าย
        Rect::new(self.rect.x + 8 + CAPTION_W * i, self.rect.y + BORDER, CAPTION_W, TITLE_HEIGHT - BORDER)
    }

    // กรอบรวมของสามปุ่ม: ชี้ปุ่มไหนก็ขึ้นสัญลักษณ์ครบทั้งสามแบบ macOS
    fn lights(&self) -> Rect {
        self.caption_button(Caption::Close).union(self.caption_button(Caption::Maximize))
    }

    fn content(&self) -> Rect {
        let r = self.rect;
        let (side, top) = self.frame();
        Rect::new(r.x + side, r.y + top, r.w - 2 * side, r.h - top - side)
    }

    // พื้นที่ที่หน้าต่างกินบนจอ รวมเงา (ใช้บอกว่าต้องวาดใหม่ตรงไหนตอนย้าย)
    fn area(&self) -> Rect {
        shadow_area(self.rect)
    }

    // ตำแหน่ง (x, y) อยู่บนขอบไหนบ้าง (0 = ไม่อยู่บนขอบ) ขอบนอกกรอบ GRAB พิกเซลก็จับได้ เหมือน Windows
    fn resize_edges(&self, x: i32, y: i32) -> u8 {
        if !self.resizable() || self.placement == Placement::Maximized || self.minimized {
            return 0;
        }
        let r = self.rect;
        if x < r.x - GRAB || x >= r.right() + GRAB || y < r.y - GRAB || y >= r.bottom() + GRAB {
            return 0;
        }
        let mut edges = 0;
        if x < r.x + GRAB {
            edges |= LEFT;
        } else if x >= r.right() - GRAB {
            edges |= RIGHT;
        }
        if y < r.y + GRAB {
            edges |= TOP;
        } else if y >= r.bottom() - GRAB {
            edges |= BOTTOM;
        }
        edges
    }

    // เปลี่ยนขนาด/ตำแหน่ง แล้วบอกแอปให้จัดตัวเองตามขนาดใหม่
    fn set_rect(&mut self, r: Rect) {
        let old_size = (self.rect.w, self.rect.h);
        self.rect = r;
        if old_size == (r.w, r.h) {
            return; // แค่ย้าย ขนาดเท่าเดิม แอปไม่ต้องรู้
        }
        let c = self.content();
        match &mut self.app {
            App::Terminal(t) => t.resize(c.w, c.h),
            App::Editor(e) => e.resize(c.w, c.h),
            App::TaskManager(t) => t.resize(c.w, c.h),
            App::Store(s) => s.resize(c.w, c.h),
            App::Settings(s) => s.resize(c.w, c.h),
            App::Files(f) => f.resize(c.w, c.h),
            App::Viewer(v) => v.resize(c.w, c.h),
            App::Player(p) => p.resize(c.w, c.h),
            App::Video(v) => v.resize(c.w, c.h),
            App::User(u) => u.resize(c.w, c.h),
        }
    }
}

#[derive(Clone, Copy)]
enum Drag {
    // ย้ายหน้าต่าง: จุดที่จับห่างจากมุมเท่าไร + จุดที่เริ่มกด (ใช้ดูว่าลากหน้าต่างที่ขยายอยู่ออกมาหรือยัง)
    Move { slot: usize, offset_x: i32, offset_y: i32, start_x: i32, start_y: i32 },
    // ปรับขนาด: ขอบไหน + กรอบตอนเริ่ม + จุดที่เริ่มกด
    Resize { slot: usize, edges: u8, start: Rect, start_x: i32, start_y: i32 },
    // ลากไอคอนบน desktop: ghost = กรอบที่วาดไอคอนตามเมาส์ (ว่าง = ยังไม่ขยับพอจะนับว่าลาก)
    Icon { index: usize, offset_x: i32, offset_y: i32, start_x: i32, start_y: i32, ghost: Rect },
    // ลากแถวในแอป Files (หน้าต่าง slot แถวที่ row) ghost = ป้ายชื่อที่ลอยตามเมาส์
    Row { slot: usize, row: usize, start_x: i32, start_y: i32, ghost: Rect },
    // กดไอคอนแอปใน Dock (หรือในเมนูแอป: from_menu) ปล่อยเลย = เปิด ลาก = ย้าย/ใส่/เอาออกจาก Dock
    // home = กรอบที่หยิบมา, ghost = ไอคอนที่ลอยตามเมาส์ (ว่าง = ยังไม่ขยับพอจะนับว่าลาก)
    App { kind: AppKind, home: Rect, start_x: i32, start_y: i32, from_menu: bool, ghost: Rect },
    // ลากกรอบเลือกไอคอนบนพื้นหลัง (กรอบ = จากจุดเริ่มถึงเมาส์)
    Band { start_x: i32, start_y: i32, rect: Rect },
    // ลากเลือกข้อความใน Text Editor / Terminal
    Select { slot: usize },
    // ลากแถบความดังในเมนูเสียง
    Volume,
}

// สิ่งที่คลิกได้บน taskbar
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Logo,  // มุมซ้ายบน: เมนูของระบบ
    Menu(usize), // ชื่อแอป, File, Edit ... บนแถบเมนู (ลำดับใน bar_titles)
    Start, // ตัวแรกใน Dock: เปิดเมนูแอป
    Language,
    Sound,
    Net,
    Clock,
    Downloads, // มีเฉพาะตอนกำลังโหลดไฟล์
    Dock(AppKind), // ไอคอนแอปใน Dock
    Trash,         // ถังขยะท้าย Dock (แบบ Mac)
}

// ผลค้นหาในเมนูแอป (คำนวณตอนพิมพ์ ไม่ใช่ตอนวาด)
struct Found {
    icon: (Rgb, char),
    label: String,
    detail: String,
    action: FoundAction,
}

#[derive(Clone)]
enum FoundAction {
    Menu(MenuAction),
    Page(Page),
    File(String, bool), // path, เป็นโฟลเดอร์ไหม
    Web(String),
}

const MAX_FOUND: usize = 9;
const FOUND_H: i32 = 38;

// สิ่งที่คลิกได้ในเมนู Start
#[derive(Clone, Copy, PartialEq)]
enum StartTarget {
    App(usize),
    Found(usize), // ผลค้นหาแถวที่เท่าไร
    LogOut,
    Restart,
    ShutDown,
}

// ---------- ไอคอนบน desktop ----------
// แต่ละไอคอนอยู่ในช่องตาราง (col, row) เรียงจากบนลงล่างแล้วขึ้นคอลัมน์ใหม่ แบบ Windows
const ICON_W: i32 = 92;
const ROW_GHOST_W: i32 = 180;
const DESKTOP_CFG: &str = "desktop.cfg";

// อ่านตำแหน่งไอคอนที่จำไว้: (ชื่อ, col, row)
fn saved_positions(home: &str) -> Vec<(String, i32, i32)> {
    let fs = FS.lock();
    let Ok(data) = fs.read(&crate::fs::join(home, DESKTOP_CFG)) else { return Vec::new() };
    let text = String::from_utf8_lossy(&data);
    text.lines()
        .filter_map(|line| {
            // splitn(3, ' ') = แบ่งที่ช่องว่างไม่เกิน 3 ท่อน
            let mut parts = line.splitn(3, ' ');
            let col = parts.next()?.parse().ok()?;
            let row = parts.next()?.parse().ok()?;
            Some((String::from(parts.next()?), col, row))
        })
        .collect()
}
const ICON_H: i32 = 90;
const ICON_MARGIN: i32 = 8;

// ไอคอนบน desktop = ไฟล์ (ยกเว้นไฟล์ตั้งค่า .cfg) แอปอยู่ใน Dock แบบ Mac
struct DesktopIcon {
    name: String,
    col: i32, // คอลัมน์นับจากขวา (0 = ชิดขวาสุด)
    row: i32,
    is_dir: bool,
}

// แอปที่มากับ OS กับชื่อที่ใช้จำใน dock.cfg (แอปที่ติดตั้งเพิ่มดูที่ Desktop::dock_name)
const DOCK_NAMES: [(&str, AppKind); 7] = [
    ("files", AppKind::Files),
    ("terminal", AppKind::Terminal),
    ("netsurf", AppKind::NetSurf),
    ("editor", AppKind::Editor),
    ("store", AppKind::Store),
    ("tasks", AppKind::TaskManager),
    ("settings", AppKind::Settings),
];

// ของใน Dock อยู่ตรงไหนบ้าง (หรือเลื่อนไปจากที่จริงกี่จุด ระหว่างที่กำลังเลื่อนหลีกทางกัน)
#[derive(Default, PartialEq)]
struct DockPlaces {
    left: i32,
    right: i32,
    icons: Vec<(AppKind, i32)>,
    ends: (i32, i32), // ปุ่มเมนูแอป, ถังขยะ
}

// ไอคอนที่เพิ่งปล่อยจากมือ กำลังบินไปที่ของมัน
struct Flight {
    kind: AppKind,
    from: Rect,
    at: Rect, // อยู่ตรงไหนตอนนี้ (คำนวณก่อนวาด: ทุกคอร์ที่ช่วยกันวาดต้องเห็นตรงกัน)
    left: i32, // 256 → 0
    to: Landing,
}

#[derive(Clone, Copy, PartialEq)]
enum Landing {
    Dock,       // ลงช่องของมันใน Dock
    Away,       // เอาออกแล้ว: หดหายไปตรงนั้น
    Back(Rect), // กลับไปที่เมนูแอป
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// ---------- เมนูคลิกขวา ----------
// คำสั่งในเมนู ตัวเลขข้างในคือไอคอนที่เท่าไร หรือหน้าต่าง slot ไหน
#[derive(Clone, Copy, PartialEq)]
enum MenuCmd {
    Program(u32), // รายการในเมนูที่โปรแกรมส่งมาเอง (usergfx::set_menus)
    Key(Key), // เหมือนกดแป้นนี้ในหน้าต่างที่ใช้อยู่ (เมนูบนแถบ: คำสั่งที่แอปมีเป็นแป้นลัดอยู่แล้ว)
    Power(StartTarget), // Restart, Shut down, Log out
    Open(usize),
    OpenInBrowser(usize),
    Rename(usize),
    Delete(usize),
    Properties(usize),
    NewTextFile,
    NewFolder,
    Copy(usize),
    Cut(usize),
    Zip(usize),
    Unzip(usize),
    FilesZip(usize),
    FilesUnzip(usize),
    Paste,
    OpenTrash,
    EmptyTrash,
    FilesCopy(usize),
    FilesCut(usize),
    FilesPaste(usize),
    FilesRestore(usize),
    FilesEmptyTrash(usize),
    FilesOpen(usize),      // คำสั่งในแอป Files ของหน้าต่าง slot นี้ (ทำกับแถวที่เลือก)
    FilesRename(usize),
    FilesDelete(usize),
    FilesProperties(usize),
    FilesNewFolder(usize),
    FilesNewFile(usize),
    SortByName,
    Refresh,
    OpenTerminal,
    NextWallpaper,
    UsePicture(usize),       // ไอคอนรูปบน desktop → พื้นหลัง
    FilesUsePicture(usize),  // แถวที่เลือกใน Files
    ViewerUsePicture(usize), // รูปที่เปิดอยู่ใน Image Viewer
    SwitchTheme, // มืด <-> สว่าง
    About,
    Restore(usize),
    Minimize(usize),
    Maximize(usize),
    Close(usize),
    Focus(usize),        // ยกหน้าต่างนี้ขึ้นมา (เมนูของไอคอนใน Dock)
    NewWindow(AppKind),
    Quit(AppKind),       // ปิดทุกหน้าต่างของแอปนี้
    DockAdd(AppKind),
    DockRemove(AppKind),
    CancelDownload(u32),
    OpenDownloads,
    Label,     // หัวเมนู กดไม่ได้
    Separator, // เส้นคั่น
}

struct MenuItem {
    label: String,
    hint: String, // แป้นลัดที่แสดงชิดขวา เช่น "Del"
    cmd: MenuCmd,
    enabled: bool,
}

fn item(label: &str, hint: &str, cmd: MenuCmd, enabled: bool) -> MenuItem {
    MenuItem { label: String::from(label), hint: String::from(hint), cmd, enabled }
}

fn separator() -> MenuItem {
    item("", "", MenuCmd::Separator, false)
}

struct ContextMenu {
    x: i32, // จุดที่คลิกขวา (เมนูกางออกจากตรงนี้ ถ้าล้นจอก็พลิกไปอีกด้าน)
    y: i32,
    items: Vec<MenuItem>,
    pick: Option<usize>, // รายการที่เลือกด้วยแป้นลูกศร
}

const MENU_W: i32 = 256;
const CTX_ITEM_H: i32 = 28;
const SEP_H: i32 = 9;

// รูปลูกศรเมาส์ (เปลี่ยนเป็นลูกศรสองหัวเมื่อชี้ขอบหน้าต่าง)
#[derive(Clone, Copy, PartialEq)]
enum Cursor {
    Arrow,
    Horizontal,
    Vertical,
    DiagonalDown, // ↖↘
    DiagonalUp,   // ↙↗
    Text,         // ตัวไอ: ชี้ข้อความ
    Hand,         // มือ: ชี้ของที่กดได้
    Hidden,
    Program(u32), // รูปที่โปรแกรมส่งมา (usergfx::pointer_picture)
}

pub struct Desktop {
    touched: u64,          // แตะแป้นหรือเมาส์ครั้งล่าสุดเมื่อไร (autolock.rs)
    shot: Option<Rect>,    // ขอถ่ายภาพส่วนนี้ของจอหลังวาดเสร็จ
    login: Option<Login>, // Some = ยังไม่มีใครล็อกอิน: เห็นแค่หน้าล็อกอิน
    user: String,         // ชื่อคนที่ล็อกอินอยู่
    home: String,         // บ้านของเขา (path เต็ม): ไอคอนบน desktop = ของในนี้
    linux_apps: Vec<(&'static str, u16)>, // โปรแกรมในห้อง Debian ที่เปิดจากเมนูได้ (linux_apps.rs)
    linux_version: u32,
    apps: Vec<(u16, AppInfo)>,   // แอปที่ผู้ใช้คนนี้ติดตั้งไว้ (อยู่ใน Dock และเมนู)
    launched: Vec<(u32, AppKind)>, // แอปที่เปิดจาก desktop และยังรันอยู่: (pid, แอปไหน)
    windows: Vec<Option<Window>>, // ช่องที่ปิดไปแล้วเป็น None (เอากลับมาใช้ใหม่ได้ เลข slot ของบานอื่นจึงไม่เปลี่ยน)
    order: Vec<usize>,            // ลำดับซ้อน: order[0] ล่างสุด, ตัวสุดท้ายบนสุด
    width: i32,
    height: i32,
    pointer_x: i32,
    pointer_y: i32,
    drawn_pointer: Option<(Rect, Cursor)>, // ลูกศรที่วาดอยู่บนจอตอนนี้ (ตำแหน่ง + รูป)
    left_down: bool,
    drag: Option<Drag>,
    snap: Option<Placement>, // ระหว่างลาก: ปล่อยตอนนี้จะ snap แบบไหน (วาดกรอบตัวอย่าง)
    start_open: bool,
    bar_menu: Option<usize>, // เมนูไหนของแถบบนที่กางอยู่ (LOGO_MENU = โลโก้)
    anim: Option<Anim>,
    wobbles: Vec<Wobble>, // หน้าต่างที่กำลังแกว่งจากการลาก
    meter: Meter,
    disk_warned: usize,       // เตือนว่าดิสก์ใกล้เต็มไปแล้วตอนเหลือเท่านี้
    dock: crate::dock::Dock,  // รายชื่อที่ผู้ใช้คนนี้ปักไว้
    pinned: Vec<AppKind>,     // รายชื่อเดียวกัน เฉพาะตัวที่ติดตั้งอยู่จริง (หาไว้ก่อน ตอนวาดไม่ต้องล็อกตารางไหน)
    dock_goal: DockPlaces,    // ที่ของทุกอย่างใน Dock เมื่อหยุดเลื่อนแล้ว
    dock_shift: DockPlaces,   // ตอนเริ่มเลื่อนอยู่ห่างจากที่นั้นเท่าไร
    dock_new: Vec<AppKind>,   // ตัวที่เพิ่งโผล่มา: โตขึ้นจากจุดเล็ก ๆ
    dock_glide: i32,          // 256 = เพิ่งเริ่มเลื่อน, 0 = ถึงแล้ว
    flight: Option<Flight>,
    dock_zoom: i32, // Dock กำลังขยายแค่ไหน 0-256 (ค่อย ๆ เปลี่ยนตอนเมาส์เข้า/ออก)
    dock_x: i32,    // เมาส์อยู่ตรงไหนของ Dock
    dock_slow: u32,
    wobble_slow: u32,
    dock_time: u64,
    pixel_format: Option<PixelFormat>, // แบบสีของจอ (รู้หลังวาดครั้งแรก)
    start_search: String,
    start_found: Vec<Found>,
    start_pick: usize, // แถวที่ Enter จะเปิด
    clock: Option<DateTime>,
    second: Option<Rect>,     // จอที่สอง ต่อทางขวาของจอหลัก (width, height = จอหลัก ที่มีแถบเมนูกับ Dock)
    card_pointer: Option<(Cursor, i32, i32)>, // การ์ดจอวาดลูกศรให้อยู่: รูปและตำแหน่งที่บอกมันล่าสุด
    dirty: Rect,
    // ใช้เมื่อการ์ดประกอบฉาก (layered): แต่ละชั้นจำเองว่าส่วนไหนต้องวาดใหม่
    layered: bool,
    recompose: bool,        // แค่ของย้ายที่ เนื้อไม่เปลี่ยน
    sheet_dirty: Rect,      // แถบ Dock เมนู
    base_stale: Rect,       // พื้นหลังกับไอคอน
    drawn_focus: Option<u64>,
    shot_sent: bool,        // ภาพของแอนิเมชันอยู่ในการ์ดแล้ว
    opened: i32, // นับหน้าต่างที่เคยเปิด ใช้วางหน้าต่างใหม่แบบเหลื่อมกัน
    last_title_click: Option<(usize, u64)>,  // คลิกแถบชื่อล่าสุด: ดับเบิลคลิก = ขยาย/คืนขนาด
    right_down: bool,
    wallpaper: usize, // ลำดับใน wallpaper::WALLPAPERS
    downloads: Vec<crate::downloads::Item>, // ที่กำลังโหลดอยู่ (สำเนาไว้วาด)
    net_status: net::Status, // สถานะเน็ตที่วาดไอคอนไว้ (เปลี่ยนเมื่อไรวาดไอคอนใหม่)
    net_menu_open: bool,
    sound: audio::Info,    // สถานะเสียงที่วาดอยู่ (อ่านจาก audio.rs ใน tick)
    sound_menu_open: bool,
    toast: Option<(String, u64)>, // แจ้งเตือนมุมขวาล่าง: (ข้อความ, หายไปตอน tick ที่เท่าไร)
    hot: Option<Rect>,            // ปุ่มที่เมาส์ชี้อยู่ (วาดไฮไลต์)
    switcher: Option<(Vec<usize>, usize)>, // Alt+Tab: (รายการหน้าต่าง, ตัวที่เลือก)
    icons: Vec<DesktopIcon>,
    trash_full: bool,                      // ถังขยะมีของไหม (รูปใน Dock)
    sync_due: u64,                         // จัดไอคอนครั้งต่อไปได้เมื่อไร (tick)
    fs_version: u64,                       // รุ่นของระบบไฟล์ที่ไอคอนตรงอยู่ (ไม่ตรง = ไฟล์เปลี่ยน ต้องจัดไอคอนใหม่)
    selected_icon: Option<usize>,
    last_icon_click: Option<(usize, u64)>, // ใช้จับดับเบิลคลิกไอคอน
    menu: Option<ContextMenu>,             // เมนูคลิกขวาที่เปิดอยู่
    renaming: Option<(usize, String)>,     // กำลังเปลี่ยนชื่อไอคอนไหน + ข้อความที่พิมพ์อยู่
    rename_fresh: bool,                    // ชื่อเดิมยังถูกเลือกทั้งหมด: พิมพ์ตัวแรก = แทนทั้งชื่อ (แบบ Mac/Windows)
    clipboard: Option<(Vec<String>, bool)>, // ไฟล์ที่ Copy/Cut ไว้: (path เต็ม, true = Cut ย้ายตอน Paste)
    chosen_icons: Vec<String>,             // ไอคอนที่เลือกไว้หลายตัว (Ctrl+คลิก / ลากกรอบ) เก็บเป็นชื่อ เพราะลำดับไอคอนเปลี่ยนได้
    told_focus: Option<u32>,   // หน้าต่างโปรแกรม Linux ที่บอกไปแล้วว่ารับแป้นอยู่
    pointer_on: Option<u32>,   // และที่บอกไปแล้วว่าเมาส์อยู่ข้างบน
    raw_down: Vec<u32>,        // แป้นที่ส่งว่า "กด" ไปแล้วยังไม่ได้ส่งว่า "ปล่อย"
    middle_down: bool,
    foreground: u32, // โปรแกรมที่บอก scheduler ไปแล้วว่าใช้อยู่
    chosen: Option<usize>, // บานที่ผู้ใช้เลือกล่าสุด (มีหน้าต่างโต้ตอบลอยอยู่เหนือมันได้ ดู focused)
    desktop_focus: bool,                   // คลิกที่พื้นหลังล่าสุด: แป้นพิมพ์มาที่ desktop (Enter เปิด, Delete ลบ) ไม่ใช่หน้าต่าง
}

// Desktop มีขนาดใหญ่ (หน้าต่างละหลาย KB) จึงเก็บใน static แทนการสร้างบน stack
pub static DESKTOP: SpinLock<Desktop> = SpinLock::new(Desktop::new());

const NO_RECT: Rect = Rect::new(0, 0, 0, 0);
static WINDOW_IDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
// แผงและเมนูเป็นกระจก (การ์ดเบลอของข้างหลังและทำเงาให้) ไม่งั้นทึบเหมือนเดิม
static GLASS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

impl Desktop {
    const fn new() -> Desktop {
        Desktop {
            touched: 0,
            shot: None,
            login: None,
            user: String::new(),
            home: String::new(),
            apps: Vec::new(),
            linux_apps: Vec::new(),
            linux_version: 0,
            launched: Vec::new(),
            told_focus: None,
            pointer_on: None,
            raw_down: Vec::new(),
            middle_down: false,
            windows: Vec::new(),
            order: Vec::new(),
            width: 0,
            height: 0,
            pointer_x: 0,
            pointer_y: 0,
            drawn_pointer: None,
            left_down: false,
            drag: None,
            snap: None,
            start_open: false,
            bar_menu: None,
            anim: None,
            wobbles: Vec::new(),
            meter: Meter::new(),
            disk_warned: usize::MAX,
            dock: crate::dock::Dock::new(),
            pinned: Vec::new(),
            dock_goal: DockPlaces { left: 0, right: 0, icons: Vec::new(), ends: (0, 0) },
            dock_shift: DockPlaces { left: 0, right: 0, icons: Vec::new(), ends: (0, 0) },
            dock_new: Vec::new(),
            dock_glide: 0,
            flight: None,
            dock_zoom: 0,
            dock_x: 0,
            dock_slow: 0,
            wobble_slow: 0,
            dock_time: 0,
            pixel_format: None,
            start_search: String::new(),
            start_found: Vec::new(),
            start_pick: 0,
            clock: None,
            dirty: NO_RECT,
            opened: 0,
            last_title_click: None,
            right_down: false,
            wallpaper: 0,
            net_status: net::Status::Starting,
            downloads: Vec::new(),
            net_menu_open: false,
            sound: audio::Info { card: String::new(), wireless: None, outputs: Vec::new(), choice: 0, volume: 60, muted: false, streams: Vec::new() },
            sound_menu_open: false,
            toast: None,
            hot: None,
            switcher: None,
            icons: Vec::new(),
            trash_full: false,
            sync_due: 0,
            fs_version: u64::MAX,
            selected_icon: None,
            last_icon_click: None,
            menu: None,
            renaming: None,
            rename_fresh: false,
            clipboard: None,
            chosen_icons: Vec::new(),
            foreground: 0,
            chosen: None,
            desktop_focus: false,
            second: None,
            card_pointer: None,
            layered: false,
            recompose: false,
            sheet_dirty: NO_RECT,
            base_stale: NO_RECT,
            drawn_focus: None,
            shot_sent: false,
        }
    }

    pub fn init(&mut self, width: usize, height: usize) {
        self.width = width as i32;
        self.height = height as i32;
        self.pointer_x = self.width / 2;
        self.pointer_y = self.height / 2;
        self.clock = Some(rtc::now());
        // ตั้งแต่นี้ desktop ไม่ใช่ root แล้ว: เป็น "ไม่มีใคร" จนกว่าจะล็อกอิน
        crate::tasks::set_cred(users::Cred::NOBODY);
        self.login = Some(Login::new());
        art::load_lake(width, height);
        self.mark_all();
    }

    // จอเปลี่ยนขนาด: จัดหน้าต่างและไอคอนให้อยู่ในจอใหม่ทั้งหมด
    pub fn screen_resized(&mut self, layout: crate::display::Layout) {
        let (width, height) = layout.main;
        self.wobbles.clear();
        self.anim = None;
        // หน้าต่างที่อยู่บนจอที่สองยังอยู่บนจอที่สอง ถ้ายังมีจอนั้น
        let on_second: Vec<bool> = self.windows.iter().map(|w| w.as_ref().is_some_and(|w| self.monitor_of(w.rect) == 1)).collect();
        self.width = width as i32;
        self.height = height as i32;
        self.second = layout.second.map(|(w, h)| Rect::new(self.width, 0, w as i32, h as i32));
        self.card_pointer = None;
        self.prepare_wallpaper();
        self.move_pointer(0, 0);
        self.dock_goal = DockPlaces::default();
        self.flight = None;
        self.drag = None;
        self.snap = None;
        self.drawn_pointer = None; // ลูกศรเก่าอยู่บนภาพของโหมดเก่า ไม่ต้องลบ
        let fit = |r: Rect, resizable: bool, work: Rect| {
            let (w, h) = if resizable { (r.w.min(work.w), r.h.min(work.h)) } else { (r.w, r.h) };
            Rect::new(r.x.clamp(work.x, (work.right() - w).max(work.x)), r.y.clamp(work.y, (work.bottom() - h).max(work.y)), w, h)
        };
        for slot in 0..self.windows.len() {
            let Some(win) = &self.windows[slot] else { continue };
            let (placement, resizable) = (win.placement, win.resizable());
            let monitor = (on_second[slot] && self.second.is_some()) as usize;
            let (placed, work) = (self.placement_rect(placement, monitor), self.work_on(monitor));
            let Some(win) = &mut self.windows[slot] else { continue };
            win.normal_rect = fit(win.normal_rect, resizable, work);
            win.set_rect(if placement == Placement::Normal { fit(win.rect, resizable, work) } else { placed });
        }
        // ไอคอนที่ตกขอบจอ: หาช่องว่างให้ใหม่
        let cols = ((self.width - ICON_MARGIN) / ICON_W).max(1);
        for i in 0..self.icons.len() {
            if self.icons[i].row >= self.icon_rows() || self.icons[i].col >= cols {
                (self.icons[i].col, self.icons[i].row) = self.free_cell();
            }
        }
        self.mark_all();
    }

    // ล็อกอินสำเร็จ: desktop (และทุกอย่างที่เปิดจากมัน) ทำในนามของผู้ใช้คนนี้
    fn start_session(&mut self, user: User) {
        crate::tasks::set_cred(users::cred_of(&user));
        serial_println!("login: {} (uid {})", user.name, user.uid);
        self.login = None;
        crate::linux::log_in(user.uid);
        self.user = user.name;
        self.home = user.home;
        wallpaper::forget(); // รูปของคนก่อน
        self.wallpaper = wallpaper::load();
        self.prepare_wallpaper();
        crate::letters::load();
        crate::theme_choice::load();
        crate::anim::load();
        crate::autolock::load();
        audio::load_settings();
        crate::display::load();
        self.disk_warned = usize::MAX;
        self.dock = crate::dock::Dock::load();
        self.dock_goal = DockPlaces::default();
        self.sync_icons();
        self.refresh_pins();
        self.open(AppKind::Terminal);
        self.mark_all();
    }

    // ล็อกหน้าจอ: โปรแกรมทำงานต่อ แต่ไม่มีใครเห็นหรือกดอะไรได้จนกว่าจะใส่รหัส
    fn lock(&mut self) {
        if self.login.is_some() || self.user.is_empty() {
            return;
        }
        if !users::has_password(&self.user) {
            self.show_toast(String::from("Set a password first (Settings > Accounts)"));
            return;
        }
        self.close_menu();
        self.finish_switch();
        self.start_open = false;
        self.net_menu_open = false;
        self.sound_menu_open = false;
        self.drag = None;
        self.flight = None;
        self.snap = None;
        self.wobbles.clear();
        self.anim = None;
        self.login = Some(Login::lock(&self.user));
        self.mark_all();
    }

    // ---------- ถ่ายภาพหน้าจอ ----------

    pub fn take_shot(&mut self) -> Option<Rect> {
        self.shot.take()
    }

    // บีบและบันทึกในงานเบื้องหลัง หน้าจอไม่ต้องรอ
    pub fn save_shot(&mut self, picture: Vec<u8>, area: Rect) {
        let folder = crate::fs::join(&self.home, "Pictures");
        let t = rtc::now();
        let name = alloc::format!("Screenshot {}-{:02}-{:02} {:02}.{:02}.{:02}.png", t.year, t.month, t.day, t.hour, t.minute, t.second);
        let work = move || {
            let data = crate::png::encode(area.w as usize, area.h as usize, &picture);
            drop(picture);
            let _ = crate::fs::mkdir_any(&folder); // มีอยู่แล้วก็ไม่เป็นไร
            let path = crate::fs::FS.lock().free_name(&folder, &name);
            let text = match crate::fs::store_any(&path, alloc::sync::Arc::new(data)) {
                Ok(()) => alloc::format!("Saved in Pictures: {}", crate::fs::base_name(&path)),
                Err(e) => alloc::format!("The picture was not saved: {}", e),
            };
            *crate::vm::NOTICE.lock() = Some(text);
            String::new()
        };
        match crate::tasks::spawn("screenshot", false, work) {
            Some(task) => crate::tasks::release(task),
            None => self.show_toast(String::from("The system is too busy, try again")),
        }
    }

    // ออกจากระบบ: ปิดทุกหน้าต่าง (terminal ปิด = โปรแกรมและงานที่สั่งจากมันหยุดด้วย) แล้วกลับไปหน้าล็อกอิน
    fn log_out(&mut self) {
        self.sound_menu_open = false;
        let unsaved = self.windows.iter().flatten().any(|w| matches!(&w.app, App::Editor(e) if e.is_modified()));
        if unsaved {
            self.show_toast(String::from("Save or close your open text files first"));
            return;
        }
        self.windows.clear();
        self.order.clear();
        crate::linux::log_out();
        for (pid, _) in &self.launched {
            let _ = crate::tasks::stop(*pid); // reap_apps เก็บกวาดให้ใน tick ถัดไป
        }
        self.apps.clear();
        self.pinned.clear();
        self.flight = None;
        self.icons.clear();
        self.chosen_icons.clear();
        self.selected_icon = None;
        self.renaming = None;
        self.menu = None;
        self.drag = None;
        self.snap = None;
        self.switcher = None;
        self.start_open = false;
        self.net_menu_open = false;
        self.clipboard = None; // ของที่คัดลอกไว้เป็นของคนเก่า คนใหม่ต้องไม่เห็น
        crate::clipboard::set("");
        crate::tasks::set_cred(users::Cred::NOBODY);
        let mut login = Login::new();
        login.choose(&self.user);
        self.login = Some(login);
        self.user.clear();
        self.home.clear();
        self.wallpaper = 0;
        wallpaper::forget();
        crate::smooth::set(true);
        self.wobbles.clear();
        self.anim = None; // ภาพหน้าต่างของคนเก่า
        self.mark_all();
    }

    // path เต็มของไอคอน
    fn icon_path(&self, i: usize) -> Option<String> {
        self.icons.get(i).map(|icon| crate::fs::join(&self.home, &icon.name))
    }

    // ชื่อโฟลเดอร์สำหรับแสดงในข้อความแจ้งเตือน
    fn place_name(&self, dir: &str) -> String {
        if dir == self.home { String::from("Home") } else if dir.is_empty() { String::from("Computer") } else { String::from(crate::fs::base_name(dir)) }
    }

    fn mark(&mut self, r: Rect) {
        self.dirty = self.dirty.union(r);
        self.sheet_dirty = self.sheet_dirty.union(r);
    }

    // เปลี่ยนเฉพาะของที่ลอยอยู่บนสุด (แถบเมนู Dock เมนู แจ้งเตือน): ของข้างใต้ยังเหมือนเดิม
    fn mark_sheet(&mut self, r: Rect) {
        if self.layered {
            self.sheet_dirty = self.sheet_dirty.union(r);
            self.recompose = true;
        } else {
            self.mark(r);
        }
    }

    // ของย้ายที่ (r = ที่เก่ารวมที่ใหม่) เนื้อของทุกอย่างเหมือนเดิม
    fn mark_moved(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        self.recompose = true;
        // ส่วนที่รอวาดจดไว้เป็นพิกัดฉาก ถ้าหน้าต่างย้ายไปแล้วจะไม่ตรงบาน: จดที่ใหม่เพิ่ม
        if !self.layered || !self.dirty.is_empty() {
            self.mark(r);
        }
    }

    // ลำดับหรือจำนวนหน้าต่างเปลี่ยน: การ์ดประกอบใหม่เอง ที่ต้องวาดมีแค่แถบเมนู (ชื่อแอป) กับ Dock (จุดใต้ไอคอน)
    fn mark_windows(&mut self) {
        if self.layered {
            self.mark_sheet(self.menu_bar().union(self.dock_area()));
        } else {
            self.mark_all();
        }
    }

    fn mark_all(&mut self) {
        self.mark(self.canvas());
    }

    // ทั้งฉาก (ทุกจอรวมกัน)
    fn canvas(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height).union(self.second.unwrap_or(NO_RECT))
    }

    // จอที่จุดนี้อยู่ (0 = จอหลัก, 1 = จอที่สอง)
    fn monitor_at(&self, x: i32) -> usize {
        (self.second.is_some() && x >= self.width) as usize
    }

    fn monitor_of(&self, r: Rect) -> usize {
        self.monitor_at(r.x + r.w / 2)
    }

    fn monitor(&self, index: usize) -> Rect {
        match self.second {
            Some(second) if index == 1 => second,
            _ => Rect::new(0, 0, self.width, self.height),
        }
    }

    // ที่วางหน้าต่างของจอนี้: จอที่สองไม่มีแถบเมนูกับ Dock จึงใช้ได้เต็มจอ
    fn work_on(&self, monitor: usize) -> Rect {
        if monitor == 1 && self.second.is_some() { self.monitor(1) } else { self.work() }
    }

    // ขยับลูกศร ให้อยู่บนจอใดจอหนึ่งเสมอ (สองจอสูงไม่เท่ากันได้)
    fn move_pointer(&mut self, dx: i32, dy: i32) {
        self.pointer_x = (self.pointer_x + dx).clamp(0, self.canvas().w - 1);
        let screen = self.monitor(self.monitor_at(self.pointer_x));
        self.pointer_y = (self.pointer_y + dy).clamp(0, screen.h - 1);
    }

    // พื้นที่ทำงาน = ใต้แถบเมนู เหนือ Dock (หน้าต่างที่ขยายเต็มจอใช้กรอบนี้)
    fn work(&self) -> Rect {
        Rect::new(0, BAR_H, self.width, self.height - BAR_H - DOCK_SPACE)
    }

    // แถบล่าง: ปุ่มเมนู | แอป | สถานะ เวลา ถังขยะ
    fn menu_bar(&self) -> Rect {
        Rect::new(0, 0, self.width, BAR_H)
    }

    // ใส่ได้กี่แอป (เต็มความกว้างจอแล้วพอ)
    fn dock_room(&self) -> usize {
        ((self.width - 40) / DOCK_STEP - 3).max(1) as usize
    }

    // แอปที่กำลังถูกลากอยู่ในมือ: (แอป, หยิบมาจากเมนูแอปไหม)
    fn held_app(&self) -> Option<(AppKind, bool)> {
        match self.drag {
            Some(Drag::App { kind, from_menu, ghost, .. }) if !ghost.is_empty() => Some((kind, from_menu)),
            _ => None,
        }
    }

    // กดไอคอนแอปค้างไว้แต่ยังไม่ได้ลาก (ยังเป็นแค่คลิก: Dock ไม่ต้องหุบ ป้ายชื่อไม่ต้องหาย)
    fn pressing_app(&self) -> bool {
        matches!(self.drag, Some(Drag::App { ghost, .. }) if ghost.is_empty())
    }

    // แอปใน Dock: ที่ปักไว้ + แอปอื่นที่มีหน้าต่างเปิดอยู่
    // None = ช่องว่างที่เปิดรอแอปที่กำลังลากมาวาง
    fn dock_items(&self) -> Vec<Option<AppKind>> {
        let row = |without: Option<AppKind>| {
            let mut row: Vec<Option<AppKind>> = self.pinned.iter().filter(|k| Some(**k) != without).map(|k| Some(*k)).collect();
            let pins = row.len();
            for win in self.windows.iter().flatten().filter(|w| !w.popup()) {
                if Some(win.kind) != without && !row.contains(&Some(win.kind)) {
                    row.push(Some(win.kind));
                }
            }
            (row, pins)
        };
        let mut items = match self.held_app() {
            Some((kind, from_menu)) => {
                let (mut rest, pins) = row(Some(kind));
                match self.dock_gap(pins, rest.len(), from_menu) {
                    Some(at) => rest.insert(at, None),
                    None if from_menu => rest = row(None).0, // ยังไม่ถึง Dock: ของเดิมอยู่ครบ
                    None => {}
                }
                rest
            }
            None => row(None).0,
        };
        items.truncate(self.dock_room());
        items
    }

    // เมาส์อยู่เหนือช่องที่เท่าไรของส่วนที่ปักไว้ (pins ตัว จากทั้งหมด count ตัว) None = อยู่นอก Dock
    // คิดจาก Dock ที่มีช่องว่างแล้วเสมอ ไม่งั้นพอช่องเปิด Dock กว้างขึ้น คำตอบจะเปลี่ยนไปมา
    fn dock_gap(&self, pins: usize, count: usize, from_menu: bool) -> Option<usize> {
        let (x, y) = (self.pointer_x, self.pointer_y);
        let rest = self.dock_rest(count as i32 + 3);
        let above = if from_menu { 8 } else { DOCK_PULL }; // เมนูแอปลอยอยู่ติด Dock
        if y < rest.y - above || x < rest.x - 40 || x >= rest.right() + 40 {
            return None;
        }
        Some(((x - rest.x - 4 - DOCK_STEP) / DOCK_STEP).clamp(0, pins as i32) as usize)
    }

    // ชื่อที่ใช้จำแอปนี้ใน dock.cfg (None = ปักไม่ได้: ไม่รู้ว่าจะเปิดมันอีกครั้งยังไง)
    fn dock_name(&self, kind: AppKind) -> Option<String> {
        match kind {
            AppKind::App(i) => Some(alloc::format!("app:{}", apps::look(i).id)),
            AppKind::Linux(i) if kind.opens_again() => crate::linux_apps::id_of(i).map(|id| alloc::format!("linux:{}", id)),
            _ => DOCK_NAMES.iter().find(|(_, k)| *k == kind).map(|(name, _)| String::from(*name)),
        }
    }

    fn dock_kind(&self, name: &str) -> Option<AppKind> {
        if let Some(id) = name.strip_prefix("app:") {
            return self.apps.iter().find(|(_, a)| a.id == id).map(|(i, _)| AppKind::App(*i));
        }
        if let Some(id) = name.strip_prefix("linux:") {
            return crate::linux_apps::find(id).map(AppKind::Linux);
        }
        DOCK_NAMES.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
    }

    // รายชื่อหรือของที่ติดตั้งเปลี่ยน: แอปใหม่ได้ที่ใน Dock แล้วหาว่าแต่ละชื่อคือแอปไหน
    fn refresh_pins(&mut self) {
        if self.user.is_empty() {
            return;
        }
        let mut installed: Vec<String> = self.apps.iter().map(|(_, a)| alloc::format!("app:{}", a.id)).collect();
        installed.extend(crate::linux_apps::from_store().into_iter().map(|id| alloc::format!("linux:{}", id)));
        self.dock.welcome(&installed);
        let mut pinned: Vec<AppKind> = Vec::new();
        for kind in self.dock.pins().iter().filter_map(|name| self.dock_kind(name)) {
            if !pinned.contains(&kind) {
                pinned.push(kind);
            }
        }
        if pinned != self.pinned {
            self.pinned = pinned;
            self.mark_sheet(self.dock_area());
        }
    }

    // ปักไว้หน้าแอป before (None = ท้ายของที่ปักไว้) คืน false = ใส่ไม่ได้
    fn dock_add(&mut self, kind: AppKind, before: Option<AppKind>) -> bool {
        let Some(name) = self.dock_name(kind) else { return false };
        if !self.pinned.contains(&kind) && self.pinned.len() >= self.dock_room() {
            self.show_toast(String::from("The Dock is full"));
            return false;
        }
        let before = before.and_then(|k| self.dock_name(k));
        self.dock.put(&name, before.as_deref());
        self.refresh_pins();
        true
    }

    fn dock_remove(&mut self, kind: AppKind) {
        let Some(name) = self.dock_name(kind) else { return };
        self.dock.take_out(&name);
        self.refresh_pins();
        if !self.windows_of(kind).is_empty() {
            // ไอคอนยังอยู่เพราะแอปเปิดอยู่ (จุดใต้ไอคอน) ไม่บอก = ดูเหมือนเอาออกไม่ได้
            self.show_toast(alloc::format!("{} leaves the Dock when you close it", kind.name()));
        }
    }

    // แผ่นของ Dock ตอนไม่มีเมาส์: กลางจอ กว้างตามจำนวนไอคอน (เมนูแอป + แอป + ถังขยะ)
    fn dock_rest(&self, count: i32) -> Rect {
        let w = count * DOCK_STEP + DOCK_SPLIT + 8;
        Rect::new(((self.width - w) / 2).max(4), self.height - DOCK_GAP - DOCK_H, w, DOCK_H)
    }

    // แผ่นของ Dock ตอนนี้ + (x, ขนาด) ของไอคอนทุกตัว
    // ไอคอนใกล้เมาส์ใหญ่ขึ้นและดันตัวอื่นออกไปสองข้าง โดยจุดที่เมาส์ชี้อยู่กับที่เสมอ:
    //   ส่วนที่งอกของไอคอนทางซ้ายดันไปทางซ้าย ทางขวาดันไปทางขวา ตัวที่ชี้อยู่แบ่งตามตำแหน่งเมาส์ในตัวมัน
    fn dock_layout(&self) -> (Rect, Vec<(i32, i32)>) {
        let count = self.dock_items().len() as i32 + 2;
        let rest = self.dock_rest(count);
        let (mut icons, mut grown, mut left) = (Vec::with_capacity(count as usize), 0, 0);
        for i in 0..count {
            let start = rest.x + 4 + i * DOCK_STEP + if i == count - 1 { DOCK_SPLIT } else { 0 };
            let far = (self.dock_x - start - DOCK_STEP / 2).abs();
            // ใกล้ = 256 ไกล = 0 แล้วทำให้โค้งนุ่ม (smoothstep: 3t² - 2t³)
            let t = (256 - far * 256 / DOCK_REACH).max(0);
            let extra = DOCK_GROW * (t * t / 256 * (768 - 2 * t) / 256) * self.dock_zoom / 65536;
            left += extra * (self.dock_x - start).clamp(0, DOCK_STEP) / DOCK_STEP;
            icons.push((start + (DOCK_STEP - DOCK_ICON) / 2 + grown, DOCK_ICON + extra));
            grown += extra;
        }
        for (x, _) in &mut icons {
            *x -= left;
        }
        let mut plate = Rect::new(rest.x - left, rest.y, rest.w + grown, rest.h);
        if self.dock_glide > 0 {
            // ยังเลื่อนไม่ถึงที่: บวกระยะที่เหลือ
            let (still, items, last) = (self.dock_left(), self.dock_items(), icons.len() - 1);
            let part = |all: i32| all * still / 256;
            for (i, (x, size)) in icons.iter_mut().enumerate() {
                let kind = i.checked_sub(1).and_then(|i| items.get(i)).copied().flatten();
                *x += part(match kind {
                    Some(kind) => self.dock_shift.icons.iter().find(|(k, _)| *k == kind).map_or(0, |(_, by)| *by),
                    None if i == 0 => self.dock_shift.ends.0,
                    None if i == last => self.dock_shift.ends.1,
                    None => 0,
                });
                if kind.is_some_and(|k| self.dock_new.contains(&k)) {
                    let small = part(*size);
                    (*x, *size) = (*x + small / 2, *size - small);
                }
            }
            let right = plate.right() + part(self.dock_shift.right);
            plate.x += part(self.dock_shift.left);
            plate.w = right - plate.x;
        }
        (plate, icons)
    }

    // ระยะที่ยังเหลือต้องเลื่อน จาก 256: เร็วตอนแรกแล้วค่อย ๆ หยุด
    fn dock_left(&self) -> i32 {
        self.dock_glide * self.dock_glide / 256
    }

    // ที่ของทุกอย่างเมื่อไม่มีเมาส์และหยุดเลื่อนแล้ว
    fn dock_places(&self) -> DockPlaces {
        let items = self.dock_items();
        let rest = self.dock_rest(items.len() as i32 + 2);
        let at = |i: usize| rest.x + 4 + i as i32 * DOCK_STEP;
        DockPlaces {
            left: rest.x,
            right: rest.right(),
            icons: items.iter().enumerate().filter_map(|(i, kind)| kind.map(|k| (k, at(i + 1)))).collect(),
            ends: (at(0), at(items.len() + 1)),
        }
    }

    // เรียกทุกรอบก่อนวาด: ของใน Dock เปลี่ยน (ใส่ เอาออก สลับที่ เปิดแอป) = เลื่อนจากที่ที่ตาเห็นอยู่ไปที่ใหม่
    // เคล็ด: จัดของลงที่ใหม่ทันที แล้วบวกระยะห่างจากที่เดิมที่ค่อย ๆ หดเป็นศูนย์
    fn glide_dock(&mut self, ticks: i32) -> bool {
        let places = self.dock_places();
        if places != self.dock_goal {
            let was = core::mem::replace(&mut self.dock_goal, places);
            let still = if self.dock_glide > 0 { self.dock_left() } else { 0 };
            let (goal, shift) = (&self.dock_goal, &self.dock_shift);
            let by = |was: i32, shift: i32, goal: i32| was + shift * still / 256 - goal;
            let landing = self.flight.as_ref().map(|f| f.kind);
            let (mut icons, mut new) = (Vec::new(), Vec::new());
            for (kind, x) in &goal.icons {
                let seen = |all: &[(AppKind, i32)]| all.iter().find(|(k, _)| k == kind).map(|(_, x)| *x);
                match seen(&was.icons) {
                    Some(old) => icons.push((*kind, by(old, seen(&shift.icons).unwrap_or(0), *x))),
                    None if landing != Some(*kind) => new.push(*kind),
                    None => {}
                }
            }
            let next = DockPlaces {
                left: by(was.left, shift.left, goal.left),
                right: by(was.right, shift.right, goal.right),
                icons,
                ends: (by(was.ends.0, shift.ends.0, goal.ends.0), by(was.ends.1, shift.ends.1, goal.ends.1)),
            };
            // ครั้งแรกหลังล็อกอิน/เปลี่ยนขนาดจอ หรือเครื่องวาดไม่ทัน: ไปที่ใหม่เลย
            let moves = was.right != 0 && self.login.is_none() && self.meter.allowed();
            (self.dock_shift, self.dock_new, self.dock_glide) = (next, new, if moves { 256 } else { 0 });
            self.mark_sheet(self.dock_area());
        }
        if self.dock_glide == 0 || ticks == 0 {
            return false;
        }
        let old = self.dock_paint();
        self.dock_glide = (self.dock_glide - ticks * DOCK_GLIDE).max(0);
        self.mark_sheet(old.union(self.dock_paint()));
        true
    }

    // กรอบของไอคอนแอปนี้ใน Dock (target_rect ยาวลงไปถึงขอบจอ)
    fn dock_icon_rect(&self, kind: AppKind) -> Option<Rect> {
        let r = self.target_rect(Target::Dock(kind));
        (!r.is_empty()).then(|| Rect::new(r.x, self.dock_rect().y + DOCK_PAD + DOCK_ICON - r.w, r.w, r.w))
    }

    fn fly(&mut self, kind: AppKind, from: Rect, to: Landing) {
        if from.is_empty() || !self.meter.allowed() {
            return;
        }
        self.flight = Some(Flight { kind, from, at: from, left: 256, to });
        self.mark_sheet(held_area(from));
    }

    fn step_flight(&mut self, ticks: i32) {
        let Some(mut f) = self.flight.take() else { return };
        self.mark_sheet(held_area(f.at));
        f.left -= ticks * FLIGHT_STEP;
        let (from, still) = (f.from, (f.left * f.left / 256).clamp(0, 256));
        let to = match f.to {
            Landing::Dock => self.dock_icon_rect(f.kind).unwrap_or(from),
            Landing::Away => Rect::new(from.x + from.w / 2, from.y + from.h / 2, 0, 0),
            Landing::Back(home) => home,
        };
        if f.left <= 0 {
            self.mark_sheet(self.dock_area()); // ถึงแล้ว: Dock วาดไอคอนตัวจริงแทน
            return;
        }
        let mix = |from: i32, to: i32| to + (from - to) * still / 256;
        f.at = Rect::new(mix(from.x, to.x), mix(from.y, to.y), mix(from.w, to.w), mix(from.h, to.h));
        self.mark_sheet(held_area(f.at));
        self.flight = Some(f);
    }

    // มีอะไรของ Dock ขยับอยู่ไหม (ใช้จับเวลาว่าเครื่องวาดทันไหม)
    fn dock_moving(&self) -> bool {
        self.dock_zoom > 0 || self.dock_glide > 0 || self.flight.is_some() || self.held_app().is_some()
    }

    // ปล่อยไอคอนแอปที่กดหรือลากอยู่
    fn drop_app(&mut self) {
        let Some(Drag::App { kind, home, start_x, start_y, from_menu, ghost }) = self.drag else { return };
        let (px, py) = (self.pointer_x, self.pointer_y);
        if ghost.is_empty() {
            self.drag = None;
            // ไม่ได้ลาก = คลิก (แอปที่ปักไม่ได้ลากออกไปแล้วปล่อยที่อื่น = เปลี่ยนใจ)
            if (px - start_x).abs() + (py - start_y).abs() < 8 || home.contains(px, py) {
                if from_menu {
                    self.start_open = false;
                    self.mark_sheet(shadowed(self.start_rect()));
                    self.mark_sheet(self.dock_area());
                    self.open(kind);
                } else {
                    self.dock_click(kind);
                }
            }
            return;
        }
        let row = self.dock_items();
        self.drag = None;
        self.mark_sheet(held_area(ghost).union(self.dock_area()));
        let to = match row.iter().position(|k| k.is_none()) {
            Some(at) => {
                // วางหน้าตัวถัดไปที่ปักไว้ (ตัวถัดไปเป็นแค่แอปที่เปิดอยู่ = ท้ายของที่ปักไว้)
                let next = row.get(at + 1).copied().flatten().filter(|k| self.pinned.contains(k));
                if self.dock_add(kind, next) || !from_menu { Landing::Dock } else { Landing::Back(home) }
            }
            None if from_menu => Landing::Back(home),
            None => {
                if self.pinned.contains(&kind) {
                    self.dock_remove(kind);
                }
                if self.windows_of(kind).is_empty() { Landing::Away } else { Landing::Dock }
            }
        };
        self.fly(kind, ghost, to);
    }

    // Esc ระหว่างลาก: เหมือนไม่เคยลาก
    fn cancel_app_drag(&mut self) -> bool {
        let Some(Drag::App { kind, home, from_menu, ghost, .. }) = self.drag else { return false };
        if ghost.is_empty() {
            return false;
        }
        self.drag = None;
        self.mark_sheet(held_area(ghost).union(self.dock_area()));
        self.fly(kind, ghost, if from_menu { Landing::Back(home) } else { Landing::Dock });
        true
    }

    // แอปที่จุดนี้ของเมนูแอป (ตารางหรือผลค้นหา) พร้อมกรอบของไอคอน
    fn start_app_at(&self, x: i32, y: i32) -> Option<(AppKind, Rect)> {
        let (r, target) = self.start_targets().into_iter().find(|(r, _)| r.contains(x, y))?;
        match target {
            StartTarget::App(i) => match self.start_items().get(i) {
                Some((_, MenuAction::Open(kind))) => Some((*kind, Rect::new(r.x + (r.w - 44) / 2, r.y + 8, 44, 44))),
                _ => None,
            },
            StartTarget::Found(i) => match self.start_found.get(i).map(|f| &f.action) {
                Some(FoundAction::Menu(MenuAction::Open(kind))) => Some((*kind, Rect::new(r.x + 8, r.y + 5, 28, 28))),
                _ => None,
            },
            _ => None,
        }
    }

    // เมาส์ขยับหรือเวลาเดิน: Dock ควรขยายไหม (ticks = ผ่านมากี่ tick, 0 = แค่เมาส์ขยับ)
    fn update_dock(&mut self, ticks: i32) {
        let rest = self.dock_rest(self.dock_items().len() as i32 + 2);
        let (x, y) = (self.pointer_x, self.pointer_y);
        let top = rest.y - if self.dock_zoom > 0 { DOCK_GROW - DOCK_PAD } else { 0 };
        let quiet = self.login.is_none() && (self.drag.is_none() || self.pressing_app()) && self.menu.is_none() && self.switcher.is_none() && !self.start_open;
        let near = quiet && self.meter.allowed() && y >= top && x >= rest.x && x < rest.right();
        if !near && self.dock_zoom == 0 {
            return;
        }
        let old = (self.dock_paint(), self.dock_zoom, self.dock_x);
        if near {
            if self.dock_zoom == 0 {
                self.dock_slow = 0;
            }
            self.dock_x = x;
        }
        self.dock_zoom = (self.dock_zoom + if near { 32 } else { -32 } * ticks).clamp(0, 256);
        if (old.1, old.2) != (self.dock_zoom, self.dock_x) {
            let area = old.0.union(self.dock_paint());
            self.mark_sheet(area);
        }
    }

    // ส่วนที่ต้องวาดใหม่ตอน Dock ขยาย: แผ่น + ไอคอนที่โผล่พ้นขึ้นไป + ป้ายชื่อ
    fn dock_paint(&self) -> Rect {
        let bar = self.dock_rect();
        let y = bar.y - 56;
        Rect::new(bar.x - 70, y, bar.w + 140, self.height - y)
    }

    fn dock_rect(&self) -> Rect {
        self.dock_layout().0
    }

    // ส่วนล่างของจอที่ต้องวาดใหม่เมื่อ Dock เปลี่ยน (รวมเงาและป้ายชื่อที่ลอยอยู่ข้างบน)
    // กว้างเต็มจอ เพราะ Dock ที่เพิ่งแคบลงทิ้งรอยเดิมไว้ข้าง ๆ
    fn dock_area(&self) -> Rect {
        let y = self.dock_rect().y - 56;
        Rect::new(0, y, self.width, self.height - y)
    }

    // คลิก/ชี้ตรงนี้ = แถบเมนูหรือ Dock (ไม่ใช่หน้าต่าง) ใต้ Dock จนสุดขอบจอก็นับ
    fn on_bars(&self, x: i32, y: i32) -> bool {
        let dock = self.dock_rect();
        self.menu_bar().contains(x, y) || Rect::new(dock.x, dock.y, dock.w, self.height - dock.y).contains(x, y)
            || (self.dock_zoom > 0 && y >= BAR_H && self.taskbar_targets().iter().any(|(r, _)| r.contains(x, y))) // ไอคอนที่ขยายพ้นแผ่น
    }

    // บอก scheduler ว่าผู้ใช้กำลังใช้โปรแกรมไหน (เรียกทุกรอบ จึงล็อกตารางงานเฉพาะตอนเปลี่ยน)
    pub fn mark_foreground(&mut self) {
        let pid = match self.active_window().and_then(|s| self.windows[s].as_ref()).map(|w| &w.app) {
            Some(App::User(u)) => u.pid,
            Some(App::Terminal(t)) => t.running(),
            _ => 0,
        };
        if pid != self.foreground {
            self.foreground = pid;
            crate::tasks::set_foreground(pid);
        }
    }

    // หน้าต่างที่รับแป้นพิมพ์: ตัวบนสุดที่ไม่ได้ย่อ
    // rev() = ไล่จากท้าย, find = หาตัวแรกที่เงื่อนไขเป็นจริง
    fn focused(&self) -> Option<usize> {
        let top = self.order.iter().rev().copied().find(|&s| matches!(&self.windows[s], Some(w) if !w.minimized && !w.popup()))?;
        // หน้าต่างโต้ตอบ (เช่นค้นหา) ลอยเหนือแม่เสมอ แต่ผู้ใช้อาจกำลังพิมพ์ในหน้าต่างแม่
        self.chosen.filter(|&c| self.belongs(top, c) && matches!(&self.windows[c], Some(w) if !w.minimized)).or(Some(top))
    }

    // เจ้าของของหน้าต่างโต้ตอบ
    fn owner_of(&self, slot: usize) -> Option<usize> {
        let owner = self.windows.get(slot)?.as_ref()?.owner?;
        self.windows.iter().position(|w| matches!(w, Some(Window { app: App::User(u), .. }) if u.id == owner.id)).filter(|&s| s != slot)
    }

    // slot คือ top เอง หรือเป็นเมนูลอย/หน้าต่างโต้ตอบของมัน (กี่ชั้นก็ได้)
    fn belongs(&self, slot: usize, top: usize) -> bool {
        let mut at = self.root_of(slot);
        for _ in 0..8 {
            if at == top {
                return true;
            }
            let Some(up) = self.owner_of(at) else { return false };
            at = self.root_of(up);
        }
        false
    }

    // ทุกบานที่ต้องยกขึ้นด้วยกัน เรียงจากล่างขึ้นบน: หน้าต่างแม่ ลูกอื่น ๆ แล้วบานที่เลือกกับของของมันอยู่บนสุด
    fn family(&self, slot: usize) -> Vec<usize> {
        let mut top = self.root_of(slot);
        for _ in 0..8 {
            let Some(up) = self.owner_of(top) else { break };
            top = self.root_of(up);
        }
        let all: Vec<usize> = self.order.iter().copied().filter(|&s| self.belongs(s, top)).collect();
        let (mine, others): (Vec<usize>, Vec<usize>) = all.into_iter().partition(|&s| self.belongs(s, slot));
        others.into_iter().chain(mine).collect()
    }

    // เมนูลอย → หน้าต่างที่เป็นเจ้าของ (เมนูซ้อนเมนูก็ไล่ขึ้นไปจนสุด)
    fn root_of(&self, slot: usize) -> usize {
        let mut at = slot;
        for _ in 0..8 {
            let Some(Some(Window { style: usergfx::Style::Popup { parent, .. }, .. })) = self.windows.get(at) else { break };
            match self.windows.iter().position(|w| matches!(w, Some(Window { app: App::User(u), .. }) if u.id == *parent)) {
                Some(up) => at = up,
                None => break,
            }
        }
        at
    }

    // ปิดเมนูลอยทุกอัน ยกเว้นของหน้าต่าง keep (ผู้ใช้คลิกที่อื่น)
    fn dismiss_popups(&mut self, keep: Option<usize>) {
        for &slot in &self.order {
            if keep.is_some_and(|k| self.root_of(slot) == k) {
                continue;
            }
            if let Some(w @ Window { app: App::User(u), .. }) = &self.windows[slot] {
                if w.popup() {
                    u.tell(usergfx::CLOSE, 0);
                }
            }
        }
    }

    // หน้าต่างที่ "ใช้อยู่" จริง: ถ้าผู้ใช้คลิกพื้นหลังล่าสุด ไม่มีหน้าต่างไหนใช้อยู่ (แถบชื่อทุกบานเป็นสีจาง)
    fn active_window(&self) -> Option<usize> {
        if self.desktop_focus { None } else { self.focused() }
    }

    // หน้าต่างบนสุดที่ (x, y) อยู่ในกรอบ (ไม่นับที่ย่อไว้)
    fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.order.iter().rev().copied().find(|&s| matches!(&self.windows[s], Some(w) if !w.minimized && w.reach().contains(x, y)))
    }

    // ---------- จัดการหน้าต่าง ----------

    fn open(&mut self, kind: AppKind) {
        match kind {
            AppKind::Terminal => {
                let mut t = Terminal::new();
                t.start();
                self.open_window(kind, "Terminal", App::Terminal(t), terminal::PIXEL_WIDTH, terminal::PIXEL_HEIGHT);
            }
            AppKind::Files => {
                let home = self.home.clone();
                self.open_files(&home)
            }
            AppKind::Editor => {
                let path = crate::fs::join(&self.home, "untitled.txt");
                self.open_editor(&path)
            }
            AppKind::Store => self.open_store(""),
            AppKind::App(i) => self.launch(i),
            AppKind::TaskManager => {
                // หน้าต่างเดียวพอ: เปิดอยู่แล้ว = ยกขึ้นมา
                match self.windows_of(kind).first() {
                    Some(&slot) => self.bring_to_front(slot),
                    None => self.open_window(kind, "Task Manager", App::TaskManager(TaskManager::new()), taskman::PIXEL_WIDTH, taskman::PIXEL_HEIGHT),
                }
            }
            AppKind::Settings => self.open_settings(Page::Home),
            AppKind::NetSurf => self.open_browser(None),
            AppKind::Linux(i) if kind.opens_again() => self.launch_linux(i),
            AppKind::User | AppKind::Linux(_) => self.open_terminal_app(),
            AppKind::Viewer | AppKind::Player | AppKind::Video => self.open(AppKind::Files), // เลือกรูปจาก Files ก่อน
        }
    }

    // ---------- App Store และแอปที่ติดตั้ง ----------

    fn open_store(&mut self, search: &str) {
        match self.windows_of(AppKind::Store).first().copied() {
            Some(slot) => {
                if let Some(Some(Window { app: App::Store(s), .. })) = self.windows.get_mut(slot) {
                    s.show(search);
                }
                self.bring_to_front(slot);
                self.mark_all();
            }
            None => self.open_window(AppKind::Store, "App Store", App::Store(Store::new(search)), appstore::PIXEL_WIDTH, appstore::PIXEL_HEIGHT),
        }
    }

    // เปิดแอปตามชื่อ ยังไม่ได้ติดตั้ง = พาไปที่ร้านพร้อมค้นชื่อไว้ให้
    fn open_app(&mut self, id: &str) {
        if let Some(i) = id.strip_prefix(appstore::DEBIAN).and_then(crate::linux_apps::find) {
            return self.launch_linux(i);
        }
        match self.apps.iter().find(|(_, a)| a.id == id).map(|(i, _)| *i) {
            Some(i) => self.launch(i),
            // ชุดเครื่องมือไม่มีหน้าต่างของตัวเอง: เปิด Terminal แล้วแสดงรายชื่อคำสั่งให้
            None if apps::installed().iter().any(|a| a.id == id && a.tools) => {
                self.open(AppKind::Terminal);
                "tools\n".chars().for_each(|c| self.key(Key::Char(c)));
            }
            None => {
                self.open_store(id);
                self.show_toast(alloc::format!("{} is not installed yet", id));
            }
        }
    }

    // รันแอปเป็นโปรแกรม ring 3 ในงานของตัวเอง หน้าต่างจะโผล่เองตอนแอปขอ (sync_program_windows)
    fn launch(&mut self, index: u16) {
        let look = apps::look(index);
        let elf = match apps::program(look.id) {
            Ok(elf) => elf,
            Err(e) => {
                self.show_toast(alloc::format!("Can't open {}: {}", look.name, e));
                return;
            }
        };
        self.start_task(AppKind::App(index), look.id, String::from(look.id), move || elf);
    }

    // โปรแกรมที่มีหน้าต่างของตัวเอง: load เตรียมไฟล์โปรแกรมในงานใหม่ (desktop ไม่ต้องรอ)
    fn start_task(&mut self, kind: AppKind, id: &'static str, args: String, load: impl FnOnce() -> Vec<u8> + Send + 'static) {
        let cwd = self.home.clone();
        match crate::tasks::spawn(id, true, move || crate::process::run(load(), String::from(id), cwd, args, (22, 72))) {
            Some(pid) => self.launched.push((pid, kind)),
            None => self.show_toast(String::from("Too many tasks running")),
        }
        self.start_open = false;
        self.mark_all();
    }

    // โปรแกรมในห้อง Debian ที่เลือกจากเมนู (ไม่มี Terminal): เตรียมทุกอย่างในงานของมันเอง
    fn launch_linux(&mut self, index: u16) {
        let Some(command) = art::program_command(index) else { return };
        let home = self.home.clone();
        let started = crate::tasks::spawn(art::program_name(index), true, move || match crate::debian::enter(command, &home) {
            Ok((elf, path, args, cwd, root)) => {
                let mut cred = crate::tasks::cred();
                cred.root = root; // เห็น /debian เป็น / ตั้งแต่คำสั่งแรก
                crate::tasks::set_cred(cred);
                crate::process::run(elf, path, cwd, args, (24, 80))
            }
            Err(why) => why,
        });
        match started {
            Some(pid) => {
                self.launched.push((pid, AppKind::Linux(index)));
                self.show_toast(alloc::format!("Opening {}...", art::program_name(index)));
            }
            None => self.show_toast(String::from("Too many tasks running")),
        }
        self.start_open = false;
        self.mark_all();
    }

    // แอปไหนจบแล้ว: คืนทรัพยากรของมัน พังก็บอกผู้ใช้
    fn reap_apps(&mut self) {
        let mut i = 0;
        while i < self.launched.len() {
            let (pid, kind) = self.launched[i];
            let _ = crate::process::take_output(pid); // ไม่มี terminal ให้พิมพ์ออก
            match crate::tasks::collect(pid) {
                crate::tasks::Outcome::Running => i += 1,
                outcome => {
                    self.launched.remove(i);
                    crate::process::forget(pid, false);
                    if let crate::tasks::Outcome::Ended { exit: crate::tasks::Exit::Crashed, note, .. } = outcome {
                        serial_println!("{} crashed: {}", kind.name(), note.as_str());
                        let text = match crate::storage::almost_full() {
                            Some(left) => alloc::format!("{} stopped: the disk is almost full ({} left)", kind.name(), files::size_text(left)),
                            None => alloc::format!("{} stopped working (the rest is fine)", kind.name()),
                        };
                        self.show_long_toast(text);
                    }
                }
            }
        }
    }

    fn store_action(&mut self, action: Option<appstore::Action>) {
        match action {
            Some(appstore::Action::Open(id)) => self.open_app(&id),
            Some(appstore::Action::Toast(text)) => self.show_toast(text),
            Some(appstore::Action::Terminal(line)) => {
                let here = crate::fs::join(&self.home, "x");
                self.run_in_terminal(Some((here, line)));
            }
            Some(appstore::Action::Remove(id)) => {
                // ปิดหน้าต่างของมันก่อน แล้วค่อยลบไฟล์
                for (pid, kind) in self.launched.clone() {
                    if matches!(kind, AppKind::App(index) if apps::look(index).id == id) {
                        let _ = crate::tasks::stop(pid);
                    }
                }
                let name = apps::installed().into_iter().find(|a| a.id == id).map_or(id.clone(), |a| a.name);
                match apps::remove(&id) {
                    Ok(()) => self.show_toast(alloc::format!("{} is uninstalled", name)),
                    Err(e) => self.show_toast(alloc::format!("Can't uninstall {}: {}", name, e)),
                }
            }
            None => {}
        }
    }

    // เปิด Settings ที่หน้านี้ (หน้าต่างเดียวพอ)
    fn open_settings(&mut self, page: Page) {
        match self.windows_of(AppKind::Settings).first().copied() {
            Some(slot) => {
                if let Some(Some(Window { app: App::Settings(s), .. })) = self.windows.get_mut(slot) {
                    s.show(page);
                }
                self.bring_to_front(slot);
                self.mark_all();
            }
            None => self.open_window(AppKind::Settings, "Settings", App::Settings(Settings::new(page)), settings::PIXEL_WIDTH, settings::PIXEL_HEIGHT),
        }
    }

    // สิ่งที่ Task Manager สั่ง
    fn task_action(&mut self, action: Option<taskman::Action>) {
        match action {
            Some(taskman::Action::Close(slot)) => {
                let unsaved = matches!(self.windows.get(slot), Some(Some(Window { app: App::Editor(e), .. })) if e.is_modified());
                if unsaved {
                    self.show_toast(String::from("That text file has unsaved changes"));
                } else if matches!(self.windows.get(slot), Some(Some(_))) {
                    self.close(slot);
                }
            }
            Some(taskman::Action::Kill(id)) => {
                if let Err(why) = crate::tasks::stop(id) {
                    self.show_toast(alloc::format!("Can't end task {}: {}", id, why));
                }
            }
            None => {}
        }
    }

    fn settings_action(&mut self, action: Option<settings::Action>) {
        match action {
            Some(settings::Action::Wallpaper(i)) => self.set_wallpaper(i),
            Some(settings::Action::LookChanged) => self.mark_all(),
            Some(settings::Action::PickPicture) => self.pick_picture(),
            Some(settings::Action::Motion(closing)) => self.show_motion(closing),
            Some(settings::Action::Wobble) => {
                self.stop_wobbles();
                if let Some(id) = self.top_of_order().and_then(|s| self.windows[s].as_ref()).map(|w| (w.id, w.rect)).filter(|_| wobble::on()) {
                    // แกว่งให้ดูหนึ่งที
                    let mut w = Wobble::new(id.0, id.1);
                    w.push();
                    self.wobbles.push(w);
                }
            }
            Some(settings::Action::LanguageChanged) => self.mark_sheet(self.target_rect(Target::Language)),
            None => {}
        }
    }

    // เพิ่งรู้ว่าวิดีโอขนาดเท่าไร: หน้าต่างพอดีกับภาพ ไม่มีขอบดำ
    fn fit_video(&mut self) {
        for slot in self.windows_of(AppKind::Video) {
            let work = self.work_on(self.windows[slot].as_ref().map_or(0, |w| self.monitor_of(w.rect)));
            let most = ((work.w * 3 / 4).max(480) as usize, (work.h * 3 / 4).max(270) as usize);
            let Some(Some(win)) = self.windows.get_mut(slot) else { continue };
            let App::Video(v) = &win.app else { continue };
            let Some((w, h)) = v.natural(most) else { continue };
            let (old, c) = (win.area(), win.content());
            let r = win.rect;
            let (nw, nh) = (r.w - c.w + w, r.h - c.h + h);
            let x = (r.x + (r.w - nw) / 2).clamp(work.x, (work.right() - nw).max(work.x));
            let y = (r.y + (r.h - nh) / 2).clamp(work.y, (work.bottom() - nh).max(work.y));
            win.set_rect(Rect::new(x, y, nw, nh));
            let new = win.area();
            self.mark(old.union(new));
        }
    }

    // เปิดแอป Files ที่โฟลเดอร์นี้
    fn open_files(&mut self, dir: &str) {
        let f = Files::new(dir);
        let title = f.title();
        self.open_window(AppKind::Files, &title, App::Files(f), files::PIXEL_WIDTH, files::PIXEL_HEIGHT);
    }

    // เปิดไฟล์ด้วยแอปที่เหมาะ: หน้าเว็บ → NetSurf, ที่เหลือ → Text Editor
    fn open_path(&mut self, path: &str) {
        if path.ends_with(".html") || path.ends_with(".htm") {
            self.open_browser(Some(file_url(path)));
        } else if crate::image::is_image_name(path) {
            let v = Viewer::open(path);
            let title = v.title();
            self.open_window(AppKind::Viewer, &title, App::Viewer(v), viewer::PIXEL_WIDTH, viewer::PIXEL_HEIGHT);
        } else if crate::music::is_music_name(path) {
            // เครื่องเล่นเดียวพอ (สองเพลงดังพร้อมกันไม่มีใครอยากได้)
            match self.windows_of(AppKind::Player).first().copied() {
                Some(slot) => {
                    if let Some(Some(Window { app: App::Player(p), title, .. })) = self.windows.get_mut(slot) {
                        p.play(path);
                        *title = p.title();
                    }
                    self.bring_to_front(slot);
                    self.mark_all();
                }
                None => {
                    let p = Player::open(path);
                    let title = p.title();
                    self.open_window(AppKind::Player, &title, App::Player(p), player::PIXEL_WIDTH, player::PIXEL_HEIGHT);
                }
            }
        } else if video::is_video_name(path) {
            // วิดีโอเดียวพอ: เปิดเรื่องใหม่ = ปิดเรื่องเดิม
            for slot in self.windows_of(AppKind::Video) {
                self.close(slot);
            }
            let v = Video::open(path);
            let title = v.title();
            self.open_window(AppKind::Video, &title, App::Video(v), video::PIXEL_WIDTH, video::PIXEL_HEIGHT);
        } else if crate::archive::is_zip(path) {
            self.unzip(vec![String::from(path)]); // แบบ Mac: เปิด zip = แตกไว้ข้าง ๆ
        } else {
            self.open_editor(path);
        }
    }

    // แตก zip ไว้ในโฟลเดอร์เดียวกับมัน / บีบของพวกนี้เป็น zip: ในงานเบื้องหลัง เสร็จแล้วแจ้งเตือน
    fn unzip(&mut self, paths: Vec<String>) {
        self.archive_task("Extracting", paths, |path| {
            let name = crate::fs::base_name(path);
            match crate::archive::extract(path, crate::fs::parent(path)) {
                Ok((target, n)) => alloc::format!("{}: {} in {}", name, files::items_text(n), crate::fs::base_name(&target)),
                Err(e) => alloc::format!("Can't extract {}: {}", name, e),
            }
        });
    }

    fn compress(&mut self, paths: Vec<String>) {
        let Some(first) = paths.first() else { return };
        let out = FS.lock().free_name(crate::fs::parent(first), &crate::archive::name_for(&paths));
        self.archive_task("Compressing", vec![out], move |out| match crate::archive::create(&paths, out) {
            Ok(n) => alloc::format!("{}: {}", crate::fs::base_name(out), files::items_text(n)),
            Err(e) => alloc::format!("Can't make {}: {}", crate::fs::base_name(out), e),
        });
    }

    fn archive_task(&mut self, doing: &str, paths: Vec<String>, work: impl Fn(&str) -> String + Send + 'static) {
        let Some(first) = paths.first() else { return };
        self.show_toast(alloc::format!("{} {}...", doing, crate::fs::base_name(first)));
        let task = crate::tasks::spawn("zip", true, move || {
            crate::tasks::set_nice(0, 5);
            for path in &paths {
                crate::downloads::tell(work(path));
            }
            String::new()
        });
        match task {
            Some(task) => crate::tasks::release(task), // release = ไม่รอผล (detach = สั่งหยุดด้วย)
            None => self.show_toast(String::from("Too many tasks running")),
        }
    }

    fn files_action(&mut self, action: Option<files::Action>) {
        match action {
            Some(files::Action::Open(path)) => self.open_path(&path),
            Some(files::Action::Toast(text)) => self.show_toast(text),
            None => {}
        }
    }

    // address: ที่อยู่เว็บ คำค้น หรือ file:///... (NetSurf แยกเอง ดู address_myos.c) None = หน้าแรก
    fn open_browser(&mut self, address: Option<String>) {
        let Some(elf) = crate::programs::find("netsurf") else {
            self.show_toast(String::from("NetSurf is not in this copy of the OS"));
            return;
        };
        // ครอบด้วย "..." ให้เป็น argument เดียวแม้มีช่องว่าง
        let args = match address {
            Some(a) => alloc::format!("netsurf \"{}\"", a.replace('"', "%22")),
            None => String::from("netsurf"),
        };
        self.start_task(AppKind::NetSurf, "netsurf", args, move || elf.to_vec());
    }

    // หน้าต่างของโปรแกรมผู้ใช้: เปิดอันที่โปรแกรมเพิ่งสร้าง, วาดส่วนที่โปรแกรมส่งภาพมา, ปิดอันที่โปรแกรมเลิกใช้
    fn sync_program_windows(&mut self) {
        usergfx::set_screen((self.width, self.height), self.work(), self.second);
        let mut opened = false;
        for new in usergfx::take_new() {
            opened = true;
            let title = if new.title.is_empty() { String::from("Program") } else { new.title };
            // หน้าต่างของแอปที่ติดตั้ง ได้ไอคอนและที่ใน Dock ของแอปนั้น
            let kind = self.launched.iter().find(|(pid, _)| *pid == new.pid).map(|(_, kind)| *kind);
            let kind = kind.unwrap_or_else(|| if new.raw { AppKind::of_program(new.id) } else { AppKind::User });
            let mut user = UserWin::new(new.id, new.pid, new.w, new.h);
            (user.raw, user.see_through) = (new.raw, new.see_through);
            if let usergfx::Style::Popup { .. } = new.style {
                self.open_popup(kind, user, new.style, (new.w, new.h));
                continue;
            }
            self.open_styled(kind, &title, App::User(user), new.w, new.h, new.style, new.owner);
            let work = self.work();
            if let Some(Some(win)) = self.order.last().map(|&slot| &mut self.windows[slot]) {
                win.fixed = new.fixed;
                win.shape.size = (new.w, new.h);
                // โปรแกรมเลือกขนาดโดยไม่รู้ว่ามีแถบเมนูกับ Dock: ใหญ่เกินที่ว่างก็ขอให้เล็กลง
                if new.raw && !new.fixed && new.owner.is_none() && (win.rect.w > work.w || win.rect.h > work.h) {
                    win.set_rect(Rect::new(win.rect.x, work.y, win.rect.w.min(work.w), win.rect.h.min(work.h)));
                }
            }
        }
        let mut gone = Vec::new();
        let mut changed = NO_RECT;
        let mut moved = NO_RECT;
        let (mut new_menus, mut renamed) = (false, false);
        let mut wants = Vec::new();
        let layered = self.layered;
        let (now, drag) = (crate::pic::ticks(), self.drag);
        let origins: Vec<(u32, Rect)> = self.windows.iter().flatten().filter_map(|w| if let App::User(u) = &w.app { Some((u.id, w.content())) } else { None }).collect();
        for (slot, win) in self.windows.iter_mut().enumerate() {
            let Some(win) = win else { continue };
            let (hidden, place) = (win.minimized, win.content());
            let App::User(u) = &mut win.app else { continue };
            let Some(change) = usergfx::take_change(u.id, hidden, place) else {
                gone.push(slot);
                continue;
            };
            let raw = u.raw;
            new_menus |= change.menus;
            if change.menus && matches!(win.kind, AppKind::User | AppKind::Linux(_)) {
                let kind = AppKind::of_program(u.id);
                renamed |= kind != win.kind;
                win.kind = kind;
            }
            wants.extend(change.wants.into_iter().map(|w| (slot, w)));
            if raw {
                win.fixed = change.fixed || matches!(change.style, usergfx::Style::Popup { .. });
                // โปรแกรมเป็นคนเลือกขนาดภาพจริง: กรอบตามมันไป เว้นแต่ผู้ใช้กำลังลากขอบอยู่
                let resizing = matches!(drag, Some(Drag::Resize { slot: s, .. }) if s == slot);
                let settled = win.shape.settle.is_some_and(|t| now >= t);
                if resizing {
                    win.shape.settle = Some(now + 30);
                } else if settled {
                    win.shape.settle = None;
                }
                let old = win.area();
                let content = win.content();
                let new_size = change.size != win.shape.size;
                win.shape.size = change.size;
                if !resizing && win.placement == Placement::Normal && (new_size && win.shape.settle.is_none() || settled) && change.size != (content.w, content.h) {
                    let (side, top) = win.frame();
                    if let App::User(u) = &mut win.app {
                        u.follow(change.size.0, change.size.1);
                    }
                    win.set_rect(Rect::new(win.rect.x, win.rect.y, change.size.0 + 2 * side, change.size.1 + top + side));
                    moved = moved.union(old).union(win.area());
                }
                // เมนูลอยอยู่ตรงไหนขึ้นกับหน้าต่างของมัน (ลากหน้าต่างแล้วเมนูไปด้วย)
                win.style = change.style;
                win.owner = change.owner;
                if let usergfx::Style::Popup { parent, x, y, .. } = win.style {
                    if let Some((_, c)) = origins.iter().find(|o| o.0 == parent) {
                        if (win.rect.x, win.rect.y) != (c.x + x, c.y + y) {
                            (win.rect.x, win.rect.y) = (c.x + x, c.y + y);
                            moved = moved.union(old).union(win.area());
                        }
                    }
                }
                let maximized = win.placement == Placement::Maximized;
                if maximized != win.shape.maximized {
                    win.shape.maximized = maximized;
                    if let App::User(u) = &win.app {
                        u.tell(usergfx::STATE, maximized as i32);
                    }
                }
            }
            if let Some(t) = change.title {
                win.title = t;
                win.touch(win.area(), layered, &mut changed);
            }
            let r = change.area;
            if !r.is_empty() && !win.minimized {
                let c = win.content();
                win.touch(Rect::new(c.x + r.x, c.y + r.y, r.w, r.h).intersect(c), layered, &mut changed);
            }
        }
        if !moved.is_empty() {
            self.mark_moved(moved);
        }
        for (slot, want) in wants {
            self.grant(slot, want);
        }
        let reopened = opened || !gone.is_empty();
        for slot in gone {
            self.close(slot);
        }
        if reopened && self.drag.is_none() {
            self.pointer_over_program(); // เมนูลอยโผล่ใต้เมาส์ หรือหายไปแล้ว: คนข้างใต้ต้องรู้แม้เมาส์ไม่ขยับ
        }
        self.tell_focus();
        if new_menus {
            // เมนูที่กางอยู่อาจไม่ตรงกับของใหม่แล้ว
            if self.bar_menu.is_some() {
                self.close_menu();
            }
            self.mark_sheet(Rect::new(0, 0, self.width / 2, BAR_H));
        }
        if renamed {
            self.mark_sheet(self.dock_area());
        }
        self.mark(changed);
    }

    // บอกโปรแกรม Linux ว่าหน้าต่างของมันได้/เสียแป้นพิมพ์
    fn tell_focus(&mut self) {
        let locked = self.login.is_some();
        let now = self.active_window().filter(|_| !locked).and_then(|s| self.windows[s].as_ref()).and_then(|w| match &w.app {
            App::User(u) if u.raw => Some(u.id),
            _ => None,
        });
        if now == self.told_focus {
            return;
        }
        self.raw_down.clear();
        for (id, on) in [(self.told_focus, 0), (now, 1)] {
            if let Some(id) = id {
                usergfx::push(id, usergfx::Event { kind: usergfx::FOCUS, x: on, ..usergfx::Event::default() });
            }
        }
        self.told_focus = now;
    }

    // แป้นดิบให้โปรแกรม Linux ที่ใช้อยู่ (key = สิ่งที่ desktop แปลได้จากแป้นเดียวกัน)
    pub fn raw_key(&mut self, raw: Option<(u32, bool)>, key: Option<Key>) {
        let Some((code, down)) = raw else { return };
        self.tell_focus(); // Alt+Tab เพิ่งเปลี่ยนหน้าต่าง: แป้นนี้ต้องไปถูกบาน
        let Some(id) = self.told_focus else { return };
        let busy = self.menu.is_some() || self.start_open || self.net_menu_open || self.sound_menu_open || self.switcher.is_some() || self.renaming.is_some();
        // แป้นของ desktop เอง: สลับหน้าต่าง, เสียง, ภาษา, ถ่ายจอ ฯลฯ
        let ours = matches!(key, Some(Key::AltTab(_) | Key::AltF4 | Key::Super | Key::SuperArrow(_) | Key::LanguageChanged | Key::VolumeUp | Key::VolumeDown | Key::VolumeMute | Key::Media(_) | Key::PrintScreen(_) | Key::Lock | Key::F(11)));
        let held = self.raw_down.contains(&code);
        if down && (held || busy || ours) || !down && !held {
            return; // กดค้าง = แป้นพิมพ์ส่งซ้ำเอง แต่โปรแกรม Linux ทำซ้ำเองอยู่แล้ว
        }
        if down { self.raw_down.push(code) } else { self.raw_down.retain(|&c| c != code) }
        usergfx::push(id, usergfx::Event { kind: usergfx::RAW_KEY, key: code, x: down as i32, ..usergfx::Event::default() });
    }

    // โปรแกรมขอให้ทำอะไรกับหน้าต่างของมัน
    fn grant(&mut self, slot: usize, want: usergfx::Want) {
        use usergfx::Want;
        let Some(Some(win)) = self.windows.get(slot) else { return };
        let (rect, x, y) = (win.rect, self.pointer_x, self.pointer_y);
        match want {
            // ลากได้เฉพาะเมื่อผู้ใช้กดปุ่มเมาส์ค้างอยู่จริง (โปรแกรมขยับหน้าต่างเองไม่ได้)
            Want::Move if self.left_down => {
                self.leave_program();
                self.drag = Some(Drag::Move { slot, offset_x: x - rect.x, offset_y: y - rect.y, start_x: x, start_y: y });
            }
            Want::Resize(edges) if self.left_down && win.resizable() && win.placement == Placement::Normal => {
                self.leave_program();
                self.drag = Some(Drag::Resize { slot, edges, start: rect, start_x: x, start_y: y });
            }
            Want::Maximize(on) => {
                let big = win.placement == Placement::Maximized;
                if on != big {
                    self.place(slot, if on { Placement::Maximized } else { Placement::Normal });
                }
            }
            Want::Minimize => self.minimize(slot),
            _ => {}
        }
    }

    // เมาส์ไม่ได้อยู่เหนือโปรแกรม Linux แล้ว
    fn leave_program(&mut self) {
        if let Some(id) = self.pointer_on.take() {
            usergfx::push(id, usergfx::Event { kind: usergfx::LEAVE, ..usergfx::Event::default() });
        }
    }

    // เมนูลอยของโปรแกรม: ไม่มีกรอบ ไม่แย่งการใช้งาน อยู่เหนือหน้าต่างของมัน
    fn open_popup(&mut self, kind: AppKind, user: UserWin, style: usergfx::Style, size: (i32, i32)) {
        let usergfx::Style::Popup { parent, x, y, .. } = style else { return };
        let owner = self.windows.iter().flatten().find(|w| matches!(&w.app, App::User(u) if u.id == parent));
        let corner = owner.map_or((0, 0), |w| (w.content().x, w.content().y));
        let rect = Rect::new(corner.0 + x, corner.1 + y, size.0, size.1);
        self.add_window(Window {
            rect,
            title: String::new(),
            app: App::User(user),
            kind,
            minimized: false,
            placement: Placement::Normal,
            fixed: true,
            normal_rect: rect,
            id: WINDOW_IDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            stale: NO_RECT,
            drawn: (0, 0),
            style,
            owner: None,
            shape: ProgramShape { size, ..ProgramShape::default() },
        });
        self.mark_moved(shadow_area(rect));
        self.mark_windows();
    }

    // เมาส์ขยับเหนือหน้าต่างโปรแกรมผู้ใช้ (ไม่ได้กดลาก): บอกโปรแกรม เช่น เว็บเปลี่ยนสีลิงก์ที่ชี้
    fn pointer_over_program(&mut self) {
        let (x, y) = (self.pointer_x, self.pointer_y);
        // แอปในเคอร์เนลที่มีการ์ดสว่างตามเมาส์
        let over = self.window_at(x, y).filter(|_| !self.on_bars(x, y));
        let mut changed = NO_RECT;
        for (slot, win) in self.windows.iter_mut().enumerate() {
            let Some(win) = win else { continue };
            let c = win.content();
            let at = (over == Some(slot) && c.contains(x, y)).then_some((x - c.x, y - c.y));
            if let App::Video(v) = &mut win.app {
                if v.hover(at) {
                    win.touch(c, self.layered, &mut changed);
                }
            }
            if let App::Settings(s) = &mut win.app {
                if s.hover(at) {
                    win.touch(c, self.layered, &mut changed);
                }
            }
        }
        self.mark(changed);
        let covered = self.on_bars(x, y) || self.menu.is_some() || self.start_open;
        let hit = self.window_at(x, y).filter(|_| !covered).and_then(|slot| self.windows[slot].as_ref()).and_then(|win| {
            let c = win.content();
            match &win.app {
                App::User(u) if c.contains(x, y) => Some((u, x - c.x, y - c.y)),
                _ => None,
            }
        });
        let now = hit.as_ref().filter(|h| h.0.raw).map(|h| h.0.id);
        if let Some((u, x, y)) = hit {
            u.mouse(usergfx::MOVE, x, y, 0);
        }
        if self.pointer_on != now {
            self.leave_program();
            self.pointer_on = now;
        }
    }

    // App::User จาก Dock/เมนู: ไม่มีโปรแกรมให้เปิดเอง เปิด Terminal แทน (รันโปรแกรมจากที่นั่น)
    fn open_terminal_app(&mut self) {
        let mut t = Terminal::new();
        t.start();
        self.open_window(AppKind::Terminal, "Terminal", App::Terminal(t), terminal::PIXEL_WIDTH, terminal::PIXEL_HEIGHT);
    }

    fn open_editor(&mut self, name: &str) {
        let title = alloc::format!("{} - Text Editor", crate::fs::base_name(name));
        self.open_window(AppKind::Editor, &title, App::Editor(Editor::open(name)), editor::PIXEL_WIDTH, editor::PIXEL_HEIGHT);
    }

    fn open_window(&mut self, kind: AppKind, title: &str, app: App, content_w: i32, content_h: i32) {
        self.open_styled(kind, title, app, content_w, content_h, usergfx::Style::Framed, None);
    }

    fn open_styled(&mut self, kind: AppKind, title: &str, app: App, content_w: i32, content_h: i32, style: usergfx::Style, owner: Option<usergfx::Owner>) {
        let (side, top) = if style == usergfx::Style::Framed { (BORDER, TITLE_HEIGHT) } else { (0, 0) };
        let w = content_w + 2 * side;
        let h = content_h + top + side;
        // วางกลางพื้นที่ทำงาน แล้วเหลื่อมบานถัดไปลงขวาทีละ 30 พิกเซล
        let work = self.work();
        let step = (self.opened % 5) * 30 - 60;
        let x = ((work.w - w) / 2 + step).clamp(0, (work.w - w).max(0));
        let y = work.y + ((work.h - h) / 2 + step).clamp(0, (work.h - h).max(0));
        let (mut x, mut y) = (x, y);
        let parent = owner.and_then(|o| self.windows.iter().flatten().find(|w| matches!(&w.app, App::User(u) if u.id == o.id))).map(|w| w.rect);
        match parent {
            // หน้าต่างโต้ตอบ: กลางหน้าต่างแม่
            Some(p) => {
                x = (p.x + (p.w - w) / 2).clamp(0, (self.canvas().w - w).max(0));
                y = (p.y + (p.h - h) / 2).clamp(work.y, (work.bottom() - h).max(work.y));
            }
            None => self.opened += 1,
        }

        let rect = Rect::new(x, y, w, h);
        let slot = self.add_window(Window {
            rect,
            title: String::from(title),
            app,
            kind,
            minimized: false,
            placement: Placement::Normal,
            fixed: false,
            normal_rect: rect,
            id: WINDOW_IDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            stale: NO_RECT,
            drawn: (0, 0),
            style,
            owner,
            shape: ProgramShape::default(),
        });
        self.start_open = false;
        self.desktop_focus = false;
        self.mark_sheet(shadowed(self.start_rect()));
        self.mark_windows();
        self.appear(slot, crate::anim::chosen(false));
    }

    fn add_window(&mut self, window: Window) -> usize {
        // ใช้ช่องว่างเดิมถ้ามี ไม่มีก็ต่อท้าย Vec (Vec ขอที่เพิ่มจาก heap เอง)
        let slot = match self.windows.iter().position(|w| w.is_none()) {
            Some(slot) => {
                self.windows[slot] = Some(window);
                slot
            }
            None => {
                self.windows.push(Some(window));
                self.windows.len() - 1
            }
        };
        self.order.push(slot);
        if matches!(&self.windows[slot], Some(w) if !w.popup()) {
            self.chosen = Some(slot);
        }
        slot
    }

    // ภาพของหน้าต่างบนสุด ไว้ใช้ทำแอนิเมชัน (None = ไม่ทำ: ไม่ใช่บานบนสุด, เครื่องช้า, หน่วยความจำเหลือน้อย)
    fn picture_of(&mut self, slot: usize) -> Option<(Vec<u32>, (usize, usize))> {
        if self.login.is_some() || self.top_of_order() != Some(slot) || !self.meter.allowed() {
            return None;
        }
        self.photograph(slot, true)
    }

    fn photograph(&mut self, slot: usize, focused: bool) -> Option<(Vec<u32>, (usize, usize))> {
        let format = self.pixel_format?;
        let win = self.windows.get_mut(slot)?.as_mut().filter(|w| !w.minimized && !w.popup())?;
        let real = (win.rect, win.placement);
        let (w, h) = (real.0.w.max(1) as usize, real.0.h.max(1) as usize);
        if crate::heap::free_bytes() < w * h * 4 + 48 * 1024 * 1024 {
            return None;
        }
        let mut pixels = alloc::vec![0u32; w * h];
        // วาดที่มุม (0, 0) ของภาพ แบบไม่มีเงาและมุมโค้ง (สองอย่างนั้นวาดสดทุกเฟรม) แล้วคืนค่าเดิม
        win.rect = Rect::new(0, 0, real.0.w, real.0.h);
        win.placement = Placement::Maximized;
        draw_window(&mut Canvas::new(&mut pixels, w, h, w, format), win, focused, None, true);
        (win.rect, win.placement) = real;
        Some((pixels, (w, h)))
    }

    fn start_anim(&mut self, anim: Option<Anim>) {
        self.anim = anim;
        self.shot_sent = false;
        self.mark_windows();
    }

    // หน้าต่างที่เพิ่งเปิดหรือคืนจากแถบ: ขึ้นมาตามแบบที่ผู้ใช้เลือก
    fn appear(&mut self, slot: usize, motion: Motion) {
        if motion == Motion::Off {
            return;
        }
        if let (Some(picture), Some(Some(win))) = (self.picture_of(slot), self.windows.get(slot)) {
            let (rect, spot) = (win.rect, self.dock_spot(win.kind));
            self.start_anim(Anim::window(Some(slot), picture, motion, rect, spot, false));
        }
    }

    // หน้าต่างที่กำลังจะปิดหรือย่อ: ถ่ายภาพแล้วให้ภาพหายไปแทน (เรียกก่อนเอาหน้าต่างออก ไอคอนใน Dock อาจหายไปด้วย)
    fn vanish(&mut self, slot: usize, motion: Motion) -> Option<Anim> {
        if motion == Motion::Off {
            return None;
        }
        let picture = self.picture_of(slot)?;
        let win = self.windows[slot].as_ref()?;
        Anim::window(None, picture, motion, win.rect, self.dock_spot(win.kind), true)
    }

    // ผู้ใช้เพิ่งเลือกแบบใหม่ใน Settings: เล่นให้ดูกับหน้าต่าง Settings เอง
    fn show_motion(&mut self, closing: bool) {
        self.end_anim();
        let motion = crate::anim::chosen(closing);
        let Some(slot) = self.top_of_order() else { return };
        if closing {
            let mut anim = self.vanish(slot, motion);
            if let Some(a) = &mut anim {
                a.slot = Some(slot); // จบแล้วหน้าต่างจริงกลับมา
                self.start_anim(anim);
            }
        } else {
            self.appear(slot, motion);
        }
    }

    // จบทันที: แสดงของจริง
    fn end_anim(&mut self) {
        if let Some(anim) = self.anim.take() {
            self.mark_moved(shadow_area(anim.area()));
            if let Some(Some(win)) = anim.slot.and_then(|s| self.windows.get(s)) {
                self.mark_moved(win.area());
            }
        }
    }

    fn step_anim(&mut self) {
        let Some(anim) = &mut self.anim else { return };
        // ความเบลอ = วางภาพซ้อนกันหลายใบ: การ์ดจอทำได้สบาย CPU ทำได้ตามจำนวนคอร์และขนาดของหน้าต่าง
        let most = if self.layered { 14 } else { (500_000 * crate::tasks::cores().min(4) / (anim.size.0 * anim.size.1).max(1)).min(5) };
        let old = anim.area();
        if !anim.step(most) {
            self.end_anim();
        } else {
            let area = shadow_area(old).union(shadow_area(anim.area()));
            self.mark_moved(area);
        }
    }

    // ที่ที่หน้าต่างย่อลงไป: ไอคอนของแอปบนแถบล่าง
    fn dock_spot(&self, kind: AppKind) -> Rect {
        let r = self.target_rect(Target::Dock(kind));
        // กรอบของไอคอนยาวลงไปถึงขอบจอ ตัวไอคอนเองเป็นสี่เหลี่ยมจัตุรัส
        if r.is_empty() { Rect::new(self.width / 2 - 24, self.dock_rect().y, 48, DOCK_H) } else { Rect::new(r.x, r.y, r.w, r.w.min(r.h)) }
    }

    fn close(&mut self, slot: usize) {
        if matches!(&self.windows[slot], Some(w) if w.popup()) {
            // เมนูลอย: หายไปเงียบ ๆ ไม่กระทบสิ่งที่ผู้ใช้กำลังทำอยู่
            let area = self.windows[slot].take().map_or(NO_RECT, |w| w.area());
            self.order.retain(|&s| s != slot);
            self.mark_moved(area);
            self.mark_windows();
            return;
        }
        self.end_anim();
        let anim = self.vanish(slot, crate::anim::chosen(true));
        self.start_anim(anim);
        if let Some(i) = self.order.iter().position(|&s| s == slot) {
            self.order.remove(i); // เอาออกจากลำดับ ตัวที่อยู่เหนือเลื่อนลงมาเอง
        }
        self.windows[slot] = None; // Window (รวม Terminal ข้างใน) ถูก drop คืนหน่วยความจำให้ heap
        self.drag = None;
        self.snap = None;
        self.switcher = None;
        self.mark_all();
    }

    // ยกขึ้นบนสุด (ถ้าย่ออยู่ก็คืนกลับมาด้วย)
    fn bring_to_front(&mut self, slot: usize) {
        let slot = self.root_of(slot);
        let mut changed = core::mem::take(&mut self.desktop_focus); // หน้าต่างได้ focus แทน desktop
        let was_minimized = matches!(&self.windows[slot], Some(w) if w.minimized);
        let family = self.family(slot);
        for &s in &family {
            if let Some(win) = self.windows[s].as_mut().filter(|w| w.minimized) {
                win.minimized = false;
                changed = true;
            }
        }
        // มีหน้าต่างที่ต้องตอบก่อนค้างอยู่ = บานนั้นได้แป้นพิมพ์
        let modal = family.iter().rev().copied().find(|&s| self.belongs(s, slot) && matches!(&self.windows[s], Some(Window { owner: Some(o), .. }) if o.modal));
        let chosen = modal.unwrap_or(slot);
        changed |= self.chosen.replace(chosen) != Some(chosen);
        if !self.order.ends_with(&family) {
            self.order.retain(|s| !family.contains(s));
            self.order.extend(family); // ย้ายไปท้ายสุด = บนสุด
            changed = true;
        }
        if changed {
            self.mark_windows();
        }
        if was_minimized {
            self.end_anim();
            match crate::anim::chosen(true) {
                Motion::Off => {}
                Motion::Genie => self.appear(slot, Motion::Genie), // ไหลกลับออกมาทางเดิม
                _ => {
                    if let (Some(picture), Some(Some(win))) = (self.picture_of(slot), self.windows.get(slot)) {
                        let (rect, spot) = (win.rect, self.dock_spot(win.kind));
                        self.start_anim(Some(Anim::straight(Some(slot), picture, (spot, 0), (rect, 256), 180)));
                    }
                }
            }
        }
    }

    fn top_of_order(&self) -> Option<usize> {
        self.order.last().copied()
    }

    // ย่อลง taskbar: ซ่อนไว้ แล้วย้ายไปล่างสุด หน้าต่างถัดไปจะได้ focus แทน (แบบเดียวกับ Windows)
    fn minimize(&mut self, slot: usize) {
        self.dismiss_popups(None);
        self.end_anim();
        // ย่อ = ลงไปอยู่ในไอคอนเสมอ (แบบ Genie ไหลลงไป แบบอื่นย่อลงไปตรง ๆ)
        let motion = crate::anim::chosen(true);
        let anim = match motion {
            Motion::Off => None,
            Motion::Genie => self.vanish(slot, motion),
            _ => match (self.picture_of(slot), &self.windows[slot]) {
                (Some(picture), Some(win)) => Some(Anim::straight(None, picture, (win.rect, 256), (self.dock_spot(win.kind), 0), 200)),
                _ => None,
            },
        };
        for other in self.family(slot) {
            if other != slot && self.belongs(other, slot) {
                if let Some(win) = &mut self.windows[other] {
                    win.minimized = true; // หน้าต่างโต้ตอบของมันไปด้วยกัน
                }
            }
        }
        if let Some(win) = &mut self.windows[slot] {
            win.minimized = true;
            self.start_anim(anim);
        }
        if let Some(i) = self.order.iter().position(|&s| s == slot) {
            self.order.remove(i);
            self.order.insert(0, slot);
        }
        self.drag = None;
        self.mark_windows();
    }

    // กรอบของการวางแต่ละแบบ (Normal ใช้ขนาดเดิมของหน้าต่าง จึงไม่มีในนี้)
    fn placement_rect(&self, p: Placement, monitor: usize) -> Rect {
        let work = self.work_on(monitor);
        match p {
            Placement::Left => Rect::new(work.x, work.y, work.w / 2, work.h),
            Placement::Right => Rect::new(work.x + work.w / 2, work.y, work.w - work.w / 2, work.h),
            _ => work,
        }
    }

    // เปลี่ยนการวาง: ขยายเต็มจอ, snap ครึ่งจอ, หรือคืนขนาดเดิม
    fn place(&mut self, slot: usize, p: Placement) {
        // ลากมาวาง = จอที่เมาส์อยู่, สั่งด้วยปุ่มหรือแป้น = จอที่หน้าต่างอยู่
        let monitor = match (&self.drag, &self.windows[slot]) {
            (Some(Drag::Move { .. }), _) => self.monitor_at(self.pointer_x),
            (_, Some(win)) => self.monitor_of(win.rect),
            _ => 0,
        };
        let target = self.placement_rect(p, monitor);
        let Some(win) = &mut self.windows[slot] else { return };
        if !win.resizable() {
            return; // แอปขนาดตายตัวขยายไม่ได้
        }
        if win.placement == Placement::Normal {
            win.normal_rect = win.rect; // จำขนาดเดิมไว้คืนทีหลัง
        }
        let rect = if p == Placement::Normal { win.normal_rect } else { target };
        let (old, visible, program) = (win.rect, !win.minimized, matches!(win.app, App::User(_)));
        self.end_anim();
        // โปรแกรม user วาดขนาดใหม่เองทีหลัง: ใช้ภาพเก่ายืดไปก่อน แอปในเคอร์เนลใช้ภาพใหม่ได้เลย
        let before = if visible && program { self.picture_of(slot) } else { None };
        let Some(win) = &mut self.windows[slot] else { return };
        win.placement = p;
        win.minimized = false;
        win.set_rect(rect);
        win.stale = Rect::new(0, 0, rect.w, rect.h);
        self.mark_windows();
        let still = crate::anim::chosen(false) == Motion::Off && crate::anim::chosen(true) == Motion::Off;
        if visible && old != rect && !still {
            if let Some(picture) = if program { before } else { self.picture_of(slot) } {
                self.start_anim(Some(Anim::straight(Some(slot), picture, (old, 256), (rect, 256), 160)));
            }
        }
    }

    fn toggle_maximize(&mut self, slot: usize) {
        let Some(win) = &self.windows[slot] else { return };
        let p = if win.placement == Placement::Maximized { Placement::Normal } else { Placement::Maximized };
        self.place(slot, p);
    }

    fn activate(&mut self, action: MenuAction) {
        match action {
            MenuAction::Open(kind) => self.open(kind),
            MenuAction::NextWallpaper => {
                let count = wallpaper::WALLPAPERS.len() + wallpaper::has_copy() as usize; // รูปของตัวเองอยู่ท้ายสุด ถ้ามี
                self.set_wallpaper((self.wallpaper + 1) % count)
            }
        }
    }

    fn set_wallpaper(&mut self, index: usize) {
        self.wallpaper = index;
        wallpaper::save(index); // เขียน settings.cfg แล้วงาน disksync บันทึกลงดิสก์ให้
        self.prepare_wallpaper();
        for win in self.windows.iter_mut().flatten() {
            if let App::Settings(s) = &mut win.app {
                s.wallpaper_is(index);
            }
        }
        self.mark_all();
    }

    // ภาพต้องพอดีจอตอนนี้ (พร้อมอยู่แล้ว = ไม่ทำอะไร)
    fn prepare_wallpaper(&mut self) {
        let size = (self.width as usize, self.height as usize);
        art::load_lake(size.0, size.1);
        if self.wallpaper == wallpaper::CUSTOM { wallpaper::prepare(size) } else { wallpaper::rest() }
    }

    fn use_picture(&mut self, path: Option<String>) {
        if let Some(path) = path {
            wallpaper::use_file(path, (self.width as usize, self.height as usize));
        }
    }

    // ช่อง "Your picture" ใน Settings: เปิดโฟลเดอร์ที่น่าจะมีรูป แล้วบอกว่าทำยังไงต่อ
    fn pick_picture(&mut self) {
        let has = |name: &str| {
            let dir = crate::fs::join(&self.home, name);
            FS.lock().list_dir(&dir).iter().any(|e| crate::image::is_image_name(&e.name)).then_some(dir)
        };
        let dir = has("Downloads").or_else(|| has("Pictures")).unwrap_or_else(|| self.home.clone());
        self.open_files(&dir);
        self.show_toast(String::from("Right-click a picture, then Set as wallpaper"));
    }

    // เรื่องที่ผู้ใช้ต้องได้อ่าน: อยู่นานกว่าปกติ
    fn show_long_toast(&mut self, text: String) {
        self.show_toast(text);
        self.toast = self.toast.take().map(|(text, until)| (text, until + 600));
    }

    // ดิสก์ใกล้เต็ม: เตือนครั้งหนึ่งหลังล็อกอิน แล้วเตือนอีกเมื่อเหลือน้อยลงครึ่งหนึ่ง
    fn watch_disk(&mut self) {
        let Some(left) = crate::storage::almost_full() else {
            self.disk_warned = usize::MAX;
            return;
        };
        if self.login.is_some() || self.toast.is_some() || left > self.disk_warned / 2 {
            return;
        }
        self.disk_warned = left;
        let text = match crate::storage::spare() {
            0 => alloc::format!("The disk is almost full: {} left. See Settings > Storage", files::size_text(left)),
            more => alloc::format!("The disk is almost full, but it can use {} more: Settings > Storage", files::size_text(more as usize)),
        };
        self.show_long_toast(text);
    }

    fn show_toast(&mut self, text: String) {
        self.mark_sheet(shadowed(self.toast_rect()));
        self.toast = Some((text, crate::pic::ticks() + 400));
        self.mark_sheet(shadowed(self.toast_rect()));
    }

    // ---------- เมาส์ ----------

    pub fn mouse(&mut self, event: &MouseEvent) {
        self.touched = crate::pic::ticks();
        self.move_pointer(event.dx, -event.dy); // dy บวก = ขึ้น

        if let Some(login) = &mut self.login {
            // หน้าล็อกอิน: มีแค่คลิกซ้าย
            if event.buttons.left && !self.left_down {
                login.click(self.pointer_x, self.pointer_y, self.width, self.height);
                self.mark_all();
            }
            self.left_down = event.buttons.left;
            self.right_down = event.buttons.right;
            return;
        }
        self.update_drag();
        if (event.dx != 0 || event.dy != 0) && self.drag.is_none() {
            self.pointer_over_program();
        }

        let left = event.buttons.left;
        if left && !self.left_down {
            self.click(); // เพิ่งกดลง (เมื่อกี้ยังไม่กด)
        }
        if !left && self.left_down {
            self.release(); // เพิ่งปล่อย
        }
        self.left_down = left;
        self.follow_bar();
        self.update_dock(0);
        self.update_hot();

        if event.wheel != 0 {
            self.wheel(event.wheel);
        }

        let right = event.buttons.right;
        if right && !self.right_down {
            self.right_click();
        }
        self.right_down = right;
        // ปุ่มกลาง: มีแต่โปรแกรมที่ใช้ (ปิดแท็บ, วางข้อความ)
        let middle = event.buttons.middle;
        if middle != self.middle_down {
            self.middle_down = middle;
            let (x, y) = (self.pointer_x, self.pointer_y);
            if let Some(win) = self.window_at(x, y).and_then(|s| self.windows[s].as_ref()) {
                let c = win.content();
                if let (App::User(u), true) = (&win.app, c.contains(x, y) && !self.on_bars(x, y)) {
                    if u.raw {
                        u.mouse(if middle { usergfx::DOWN } else { usergfx::UP }, x - c.x, y - c.y, 3);
                    }
                }
            }
        }
    }

    // เมาส์ที่บอกตำแหน่งตรง ๆ (แท็บเล็ตของเครื่องเสมือน): x, y เป็นส่วนใน 32768 ของจอนั้น
    pub fn mouse_at(&mut self, monitor: usize, x: i32, y: i32, wheel: i32, buttons: crate::mouse::Buttons) {
        if monitor > 0 && virtio_gpu::parked() {
            return;
        }
        let screen = self.monitor(monitor);
        let (x, y) = (screen.x + x * screen.w / 32768, screen.y + y * screen.h / 32768);
        self.mouse(&MouseEvent { dx: x - self.pointer_x, dy: self.pointer_y - y, wheel, buttons });
    }

    // ปุ่มที่เมาส์ชี้อยู่เปลี่ยนไหม เปลี่ยนก็วาดปุ่มเก่าและใหม่ (ไฮไลต์ตามเมาส์ แบบ Windows)
    fn update_hot(&mut self) {
        let hot = self.hot_at(self.pointer_x, self.pointer_y);
        if hot != self.hot {
            if let Some(r) = self.hot {
                self.mark(self.hot_area(r));
            }
            if let Some(r) = hot {
                self.mark(self.hot_area(r));
            }
            self.hot = hot;
        }
    }

    fn hot_at(&self, x: i32, y: i32) -> Option<Rect> {
        if (self.drag.is_some() && !self.pressing_app()) || self.switcher.is_some() {
            return None;
        }
        if self.menu.is_some() {
            // เมนูคลิกขวาเปิดอยู่: ไฮไลต์ได้แค่รายการในเมนู
            return self.menu_targets().into_iter().map(|(r, _)| r).find(|r| r.contains(x, y));
        }
        if self.start_open && self.start_rect().contains(x, y) {
            return self.start_targets().into_iter().map(|(r, _)| r).find(|r| r.contains(x, y));
        }
        if self.net_menu_open && self.net_menu_rect().contains(x, y) {
            return self.net_menu_items().into_iter().find(|r| r.contains(x, y));
        }
        if self.sound_menu_open && self.sound_menu_rect().contains(x, y) {
            return self.sound_menu_items().into_iter().find(|r| r.contains(x, y));
        }
        if self.on_bars(x, y) {
            return self.taskbar_targets().into_iter().map(|(r, _)| r).find(|r| r.contains(x, y));
        }
        let Some(slot) = self.window_at(x, y) else {
            // ไม่มีหน้าต่างตรงนี้ = ชี้พื้นหลัง: ไอคอนที่ชี้อยู่สว่างขึ้น
            return self.icon_at(x, y).map(|i| self.icon_rect(i));
        };
        let win = self.windows[slot].as_ref()?; // ? = ถ้าเป็น None ก็คืน None ออกจากฟังก์ชันเลย
        Some(win.lights()).filter(|r| r.contains(x, y))
    }

    fn update_drag(&mut self) {
        let Some(drag) = self.drag else { return };
        let (px, py) = (self.pointer_x, self.pointer_y);
        let here = self.monitor_at(px);
        let work = self.work_on(here);
        let width = self.canvas().w;
        let mut changed = NO_RECT;
        let mut shifted = NO_RECT;
        let mut new_drag = None;
        let mut snap = None;
        let mut shaken = None;
        match drag {
            Drag::Volume => {
                self.slide_volume();
                return;
            }
            Drag::App { kind, home, start_x, start_y, from_menu, ghost } => {
                if ghost.is_empty() && ((px - start_x).abs() + (py - start_y).abs() < 6 || self.dock_name(kind).is_none()) {
                    return; // ยังนับเป็นคลิก หรือปักไม่ได้จึงลากไม่ได้
                }
                let r = Rect::new(px - DOCK_HELD / 2, py - DOCK_HELD / 2, DOCK_HELD, DOCK_HELD);
                if r != ghost {
                    if ghost.is_empty() {
                        self.dock_slow = 0;
                        self.mark_sheet(self.dock_area());
                    }
                    self.drag = Some(Drag::App { kind, home, start_x, start_y, from_menu, ghost: r });
                    self.mark_sheet(held_area(r).union(held_area(ghost)));
                }
                return;
            }
            Drag::Move { slot, offset_x, offset_y, start_x, start_y } => {
                let Some(win) = &mut self.windows[slot] else { return };
                let old = win.area();
                if win.placement != Placement::Normal {
                    // ลากหน้าต่างที่ขยาย/snap อยู่: คืนขนาดเดิมก่อน (จุดที่จับอยู่ตามสัดส่วนเดิม)
                    if (px - start_x).abs() + (py - start_y).abs() < 5 {
                        return;
                    }
                    let normal = win.normal_rect;
                    let offset_x = (offset_x * normal.w / win.rect.w.max(1)).clamp(10, (normal.w - 10).max(10));
                    win.placement = Placement::Normal;
                    win.set_rect(Rect::new(px - offset_x, (py - offset_y).max(work.y), normal.w, normal.h));
                    new_drag = Some(Drag::Move { slot, offset_x, offset_y, start_x, start_y });
                    shifted = old.union(win.area()); // หน้าต่างเต็มจอหดลง
                } else {
                    // ไม่ให้ลากจนแถบชื่อหลุดจอ จะได้ลากกลับมาได้เสมอ
                    let x = (px - offset_x).clamp(-(win.rect.w - 80), width - 80);
                    let y = (py - offset_y).clamp(work.y, work.bottom() - TITLE_HEIGHT);
                    if x != win.rect.x || y != win.rect.y {
                        let (id, from) = (win.id, win.rect);
                        win.set_rect(Rect::new(x, y, win.rect.w, win.rect.h));
                        shifted = old.union(win.area());
                        shaken = Some((id, from, offset_x, offset_y));
                    }
                }
                // ชนขอบจอ = เตรียม snap (ปล่อยเมาส์แล้วค่อยวาง)
                if win.resizable() {
                    snap = if px <= 0 {
                        Some(Placement::Left)
                    } else if px >= width - 1 {
                        Some(Placement::Right)
                    } else if py < work.y.max(1) {
                        Some(Placement::Maximized)
                    } else {
                        None
                    };
                }
            }
            Drag::Resize { slot, edges, start, start_x, start_y } => {
                let Some(win) = &mut self.windows[slot] else { return };
                let (dx, dy) = (px - start_x, py - start_y);
                let mut r = start;
                if edges & LEFT != 0 {
                    r.x = (start.x + dx).min(start.right() - MIN_W);
                    r.w = start.right() - r.x;
                }
                if edges & RIGHT != 0 {
                    r.w = (start.w + dx).max(MIN_W);
                }
                if edges & TOP != 0 {
                    r.y = (start.y + dy).clamp(work.y, start.bottom() - MIN_H);
                    r.h = start.bottom() - r.y;
                }
                if edges & BOTTOM != 0 {
                    r.h = (start.h + dy).max(MIN_H);
                }
                if let App::User(u) = &win.app {
                    // โปรแกรม Linux บอกไว้ว่าเล็กสุด/ใหญ่สุดเท่าไร
                    let (side, top) = win.frame();
                    let (w, h) = usergfx::within_limits(u.id, r.w - 2 * side, r.h - top - side);
                    let (w, h) = (w + 2 * side, h + top + side);
                    if edges & LEFT != 0 {
                        r.x = r.right() - w;
                    }
                    if edges & TOP != 0 {
                        r.y = r.bottom() - h;
                    }
                    (r.w, r.h) = (w, h);
                }
                if r != win.rect {
                    let old = win.area();
                    win.placement = Placement::Normal;
                    win.set_rect(r);
                    shifted = old.union(win.area());
                }
            }
            Drag::Icon { index, offset_x, offset_y, start_x, start_y, ghost } => {
                if ghost.is_empty() && (px - start_x).abs() + (py - start_y).abs() < 5 {
                    return; // ขยับนิดเดียว ยังนับเป็นคลิก ไม่ใช่ลาก
                }
                let r = Rect::new(px - offset_x, py - offset_y, ICON_W - 4, ICON_H - 4);
                if r != ghost {
                    changed = icon_paint_area(ghost).union(icon_paint_area(r)).union(self.icon_area(index));
                    new_drag = Some(Drag::Icon { index, offset_x, offset_y, start_x, start_y, ghost: r });
                }
            }
            Drag::Select { slot } => {
                let Some(win) = &mut self.windows[slot] else { return };
                let c = win.content();
                match &mut win.app {
                    App::Editor(e) => e.drag_to(px - c.x, py - c.y),
                    App::Terminal(t) => t.drag_to(px - c.x, py - c.y),
                    App::User(u) => u.mouse(usergfx::MOVE, px - c.x, py - c.y, 1),
                    _ => {}
                }
                win.touch(c, self.layered, &mut changed);
            }
            Drag::Band { start_x, start_y, rect } => {
                let (x0, y0) = (start_x.min(px), start_y.min(py).max(work.y));
                let r = Rect::new(x0, y0, (start_x - px).abs() + 1, (start_y.max(py) - y0 + 1).max(1));
                if r != rect {
                    // ไอคอนที่กรอบแตะ = ถูกเลือก (ทำแค่ตอนกรอบเปลี่ยน)
                    let names: Vec<String> =
                        (0..self.icons.len()).filter(|&i| !self.icon_rect(i).intersect(r).is_empty()).map(|i| self.icons[i].name.clone()).collect();
                    self.set_chosen(names);
                    changed = if rect.is_empty() { r } else { rect.union(r) };
                    new_drag = Some(Drag::Band { start_x, start_y, rect: r });
                }
            }
            Drag::Row { slot, row, start_x, start_y, ghost } => {
                if ghost.is_empty() && (px - start_x).abs() + (py - start_y).abs() < 5 {
                    return;
                }
                let r = Rect::new(px + 10, py + 8, ROW_GHOST_W, 24);
                if r != ghost {
                    changed = if ghost.is_empty() { r } else { ghost.union(r) };
                    new_drag = Some(Drag::Row { slot, row, start_x, start_y, ghost: r });
                }
            }
        }
        if new_drag.is_some() {
            self.drag = new_drag;
        }
        if let Some((id, from, x, y)) = shaken {
            self.wobble(id, from, x, y);
        }
        if self.drag_carries_files() {
            // ถังขยะใน Dock สว่างขึ้นตอนลากของมาชี้ (วาดใหม่แค่ส่วนถัง + ป้าย)
            let trash = self.target_rect(Target::Trash);
            self.mark_sheet(self.hot_area(trash));
        }
        if snap != self.snap {
            for p in [self.snap, snap].into_iter().flatten() {
                self.mark(self.placement_rect(p, 0).union(self.placement_rect(p, 1)));
            }
            self.snap = snap;
        }
        self.mark_moved(shifted);
        self.mark(changed);
    }

    // หน้าต่างเพิ่งถูกลากออกจากกรอบ from โดยจับที่ (x, y) ของมัน: เริ่มแกว่ง (หรือแกว่งต่อ)
    fn wobble(&mut self, id: u64, from: Rect, x: i32, y: i32) {
        if !wobble::on() || !self.meter.allowed() {
            return;
        }
        let at = self.wobbles.iter().position(|w| w.id == id).unwrap_or_else(|| {
            if self.wobbles.is_empty() {
                self.wobble_slow = 0;
            }
            self.wobbles.push(Wobble::new(id, from));
            self.wobbles.len() - 1
        });
        self.wobbles[at].grab(x, y);
    }

    fn stop_wobbles(&mut self) {
        for w in core::mem::take(&mut self.wobbles) {
            self.mark_moved(shadow_area(w.bend().bounds()));
        }
    }

    // ทุก tick: สปริงเดินไปตามเวลา
    fn step_wobbles(&mut self) {
        if self.wobbles.is_empty() {
            return;
        }
        if !self.meter.allowed() {
            return self.stop_wobbles(); // เครื่องวาดไม่ทัน
        }
        let mut area = NO_RECT;
        for mut w in core::mem::take(&mut self.wobbles) {
            area = area.union(shadow_area(w.bend().bounds()));
            let slot = self.windows.iter().position(|win| matches!(win, Some(win) if win.id == w.id && !win.minimized && win.placement == Placement::Normal));
            let Some((slot, rect)) = slot.and_then(|s| Some((s, self.windows[s].as_ref()?.rect))) else { continue };
            area = area.union(shadow_area(rect));
            if !w.step(rect) {
                continue; // นิ่งแล้ว: กลับไปวาดแบบปกติ
            }
            area = area.union(shadow_area(w.bend().bounds()));
            // CPU วาดเอง: บิดจากภาพถ่าย ถ่ายใหม่ 10 ครั้งต่อวินาทีเผื่อเนื้อข้างในเปลี่ยน (การ์ดจอมีภาพสดอยู่แล้ว)
            let now = crate::pic::ticks();
            if !self.layered && (w.picture.is_empty() || now >= w.taken + 10) {
                let focused = self.active_window() == Some(slot);
                let Some(picture) = self.photograph(slot, focused) else { continue };
                (w.picture, w.taken) = (picture.0, now);
            }
            self.wobbles.push(w);
        }
        self.mark_moved(area);
    }

    fn wobble_of(&self, win: &Window) -> Option<&Wobble> {
        self.wobbles.iter().find(|w| w.id == win.id)
    }

    // กำลังลากไฟล์อยู่ (ไอคอนหรือแถวใน Files) และขยับพ้นระยะคลิกแล้ว
    fn drag_carries_files(&self) -> bool {
        match self.drag {
            Some(Drag::Icon { ghost, .. }) | Some(Drag::Row { ghost, .. }) => !ghost.is_empty(),
            _ => false,
        }
    }

    fn release(&mut self) {
        if let Some(Drag::Volume) = self.drag {
            self.drag = None;
            audio::save_settings();
            audio::blip();
            return;
        }
        if let Some(Drag::App { .. }) = self.drag {
            return self.drop_app();
        }
        let (px, py) = (self.pointer_x, self.pointer_y);
        // ปล่อยปุ่มหลังกดในหน้าต่างของโปรแกรม = บอกโปรแกรมว่าปล่อยแล้ว
        if let Some(Drag::Select { slot }) = self.drag {
            if let Some(Some(win)) = self.windows.get_mut(slot) {
                let c = win.content();
                if let App::User(u) = &win.app {
                    u.mouse(usergfx::UP, px - c.x, py - c.y, 1);
                }
            }
        }
        if self.drag_carries_files() {
            self.mark_sheet(self.hot_area(self.target_rect(Target::Trash)));
        }
        match self.drag {
            Some(Drag::Band { rect, .. }) => self.mark(rect),
            Some(Drag::Icon { index, ghost, .. }) if !ghost.is_empty() && self.over_trash(px, py) => {
                self.mark(icon_paint_area(ghost));
                let names = self.icon_group(index);
                self.trash_paths(&names);
            }
            Some(Drag::Row { slot, row, ghost, .. }) if !ghost.is_empty() && self.over_trash(px, py) => {
                self.mark(ghost);
                let paths = self.row_group(slot, row);
                self.trash_paths(&paths);
            }
            Some(Drag::Icon { index, ghost, .. }) if !ghost.is_empty() => {
                self.mark(icon_paint_area(ghost));
                // ปล่อยบนหน้าต่าง Files = ย้ายเข้าโฟลเดอร์นั้น, บนพื้นหลัง = วางช่องใหม่/ใส่โฟลเดอร์
                match self.files_drop_dir(px, py) {
                    Some(Some(dir)) => {
                        let names = self.icon_group(index);
                        self.move_all_into(&names, &dir);
                    }
                    Some(None) => {}
                    None => self.drop_icon(index, ghost),
                }
            }
            Some(Drag::Row { slot, row, ghost, .. }) if !ghost.is_empty() => {
                self.mark(ghost);
                let paths = self.row_group(slot, row);
                if let Some(path) = paths.first().cloned() {
                    match self.files_drop_dir(px, py) {
                        Some(Some(dir)) => self.move_all_into(&paths, &dir),
                        Some(None) => {}
                        None if !self.on_bars(px, py) => {
                            // ปล่อยบน desktop: บนไอคอนโฟลเดอร์ = ใส่โฟลเดอร์นั้น, ที่ว่าง = ย้ายมาที่ราก (โผล่บน desktop ตรงนั้น)
                            let folder = self.icon_at(px, py).filter(|&i| self.icons[i].is_dir).and_then(|i| self.icon_path(i));
                            let home = self.home.clone();
                            match folder {
                                Some(f) => self.move_all_into(&paths, &f),
                                None if paths.len() > 1 => self.move_all_into(&paths, &home),
                                None => {
                                    self.move_into(&path, &home);
                                    self.sync_icons();
                                    let name = String::from(crate::fs::base_name(&path));
                                    let (col, row) = self.cell_at(px, py);
                                    if let Some(i) = self.find_icon(&name).filter(|_| !self.cell_taken(col, row)) {
                                        self.icons[i].col = col;
                                        self.icons[i].row = row;
                                        self.save_icons();
                                    }
                                    self.mark(self.work());
                                }
                            }
                        }
                        None => {}
                    }
                }
            }
            _ => {}
        }
        if let (Some(Drag::Move { slot, .. }), Some(p)) = (self.drag, self.snap) {
            self.place(slot, p);
        }
        if self.snap.take().is_some() {
            self.mark_all();
        }
        self.drag = None;
    }

    fn click(&mut self) {
        self.end_anim(); // คลิกแล้ว: ต้องเห็นของจริงทันที
        let (x, y) = (self.pointer_x, self.pointer_y);
        if self.switcher.is_some() {
            // คลิกระหว่าง Alt+Tab = เลือกตัวที่ไฮไลต์อยู่ (กันแผงค้างถ้าแป้นปล่อย Alt หายไป)
            self.finish_switch();
            return;
        }

        // เมนูคลิกขวาเปิดอยู่: คลิกรายการ = ทำคำสั่ง, คลิกที่อื่น = ปิดเมนูเฉย ๆ
        if let Some(menu) = &self.menu {
            let (ox, oy) = (menu.x, menu.y);
            let inside = self.menu_rect().contains(x, y);
            let cmd = self
                .menu_targets()
                .into_iter()
                .find(|(r, _)| r.contains(x, y))
                .and_then(|(_, i)| menu.items.get(i))
                .filter(|it| it.enabled) // filter บน Option = เก็บไว้ถ้าเงื่อนไขจริง ไม่งั้นกลายเป็น None
                .map(|it| it.cmd);
            if inside && cmd.is_none() {
                return; // คลิกเส้นคั่นหรือรายการที่กดไม่ได้
            }
            let from_bar = self.bar_menu.is_some();
            self.close_menu();
            if let Some(cmd) = cmd {
                self.menu_chosen(cmd, ox, oy, from_bar);
            }
            return;
        }

        // กำลังเปลี่ยนชื่อไอคอน: คลิกในกล่องไม่ทำอะไร คลิกที่อื่น = ใช้ชื่อใหม่
        if let Some((i, _)) = &self.renaming {
            if self.rename_rect(*i).contains(x, y) {
                return;
            }
            self.commit_rename();
        }

        // เมนู Start เปิดอยู่: คลิกรายการ = ทำตามนั้น, คลิกที่อื่น = ปิดเมนู
        if self.start_open {
            if let Some((kind, home)) = self.start_app_at(x, y) {
                // เปิดแอปตอนปล่อยปุ่ม (drop_app): กดค้างแล้วลากลง Dock ได้
                self.drag = Some(Drag::App { kind, home, start_x: x, start_y: y, from_menu: true, ghost: NO_RECT });
                return;
            }
            let item = self.start_targets().into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, t)| t);
            let inside = self.start_rect().contains(x, y);
            let on_start = self.target_rect(Target::Start).contains(x, y);
            if inside && item.is_none() {
                return; // คลิกที่ว่างในเมนู: ไม่ทำอะไร
            }
            self.start_open = false;
            self.mark_sheet(shadowed(self.start_rect()));
            self.mark_sheet(self.dock_area());
            match item {
                Some(StartTarget::App(i)) => {
                    if let Some((_, action)) = self.start_items().get(i) {
                        self.activate(*action);
                    }
                }
                Some(StartTarget::Found(i)) => self.open_found(i),
                Some(StartTarget::LogOut) => {
                    self.log_out();
                    return;
                }
                Some(StartTarget::Restart) => crate::power::restart(),
                Some(StartTarget::ShutDown) => crate::power::off(),
                None => {}
            }
            if inside || on_start {
                return;
            }
        }

        // เมนูไอคอนเน็ตเปิดอยู่: คลิกรายการ = ทำตามนั้น, ที่อื่น = ปิดเมนู
        if self.net_menu_open {
            let menu = self.net_menu_rect();
            let items = self.net_menu_items();
            self.net_menu_open = false;
            self.mark_sheet(shadowed(menu).union(self.target_rect(Target::Net)));
            if items[0].contains(x, y) {
                net::set_enabled(!net::enabled());
            } else if items[1].contains(x, y) {
                self.open_settings(Page::Network);
            }
            if menu.contains(x, y) || self.target_rect(Target::Net).contains(x, y) {
                return;
            }
        }

        // เมนูเสียง: ลากแถบ, ปิดเสียง, เปิดหน้าตั้งค่า ที่อื่น = ปิดเมนู
        if self.sound_menu_open {
            let menu = self.sound_menu_rect();
            let slider = self.volume_slider();
            if Rect::new(slider.x - 6, slider.y - 10, slider.w + 12, slider.h + 20).contains(x, y) {
                self.drag = Some(Drag::Volume);
                self.slide_volume();
                return;
            }
            let items = self.sound_menu_items();
            if items[0].contains(x, y) {
                self.change_volume(0, true);
                return;
            }
            self.close_sound_menu();
            if items[1].contains(x, y) {
                self.open_settings(Page::Sound);
            }
            if menu.contains(x, y) || self.target_rect(Target::Sound).contains(x, y) {
                return;
            }
        }

        if self.on_bars(x, y) {
            self.click_taskbar(x, y);
            return;
        }

        let hit = self.window_at(x, y).filter(|&s| self.windows[s].as_ref().is_some_and(|w| w.content().contains(x, y)));
        self.dismiss_popups(hit.map(|s| self.root_of(s)));

        // ไล่จากหน้าต่างบนสุดลงล่าง หาบานแรกที่ถูกคลิก (รวมขอบนอกที่ใช้จับปรับขนาด)
        for i in (0..self.order.len()).rev() {
            let slot = self.order[i];
            let Some(win) = &self.windows[slot] else { continue };
            if win.minimized {
                continue;
            }
            let edges = win.resize_edges(x, y);
            if edges == 0 && !win.rect.contains(x, y) {
                continue;
            }
            let caption = [Caption::Close, Caption::Maximize, Caption::Minimize]
                .into_iter()
                .find(|&b| win.caption_button(b).contains(x, y));
            let on_title = win.title_bar().contains(x, y);
            let rect = win.rect;
            let offset = (x - rect.x, y - rect.y);
            let content = win.content();
            self.bring_to_front(slot);

            if edges != 0 && (caption.is_none() || edges & (TOP | LEFT) != TOP | LEFT) {
                self.drag = Some(Drag::Resize { slot, edges, start: rect, start_x: x, start_y: y });
                return;
            }
            match caption {
                Some(Caption::Close) => self.close_safely(slot),
                Some(Caption::Minimize) => self.minimize(slot),
                Some(Caption::Maximize) => self.toggle_maximize(slot),
                None if on_title => {
                    let now = crate::pic::ticks();
                    if matches!(self.last_title_click, Some((s, t)) if s == slot && now - t <= DOUBLE_CLICK_TICKS) {
                        self.last_title_click = None;
                        self.toggle_maximize(slot);
                    } else {
                        self.last_title_click = Some((slot, now));
                        self.drag = Some(Drag::Move { slot, offset_x: offset.0, offset_y: offset.1, start_x: x, start_y: y });
                    }
                }
                None if content.contains(x, y) => {
                    // คลิกในแอปอื่น: ส่งตำแหน่ง (นับจากมุมแอป) ให้แอปที่รับคลิกได้
                    let (cx, cy) = (x - content.x, y - content.y);
                    let mut action = None;
                    let mut settings_action = None;
                    let mut store_action = None;
                    let mut task_action = None;
                    let mut select = false; // กดในข้อความ = เริ่มลากเลือก
                    let mut run = None; // ปุ่ม Run ของ Text Editor
                    if let Some(Some(win)) = self.windows.get_mut(slot) {
                        match &mut win.app {
                            App::Editor(e) => {
                                select = e.press(cx, cy);
                                run = e.run.take().map(|line| (e.name.clone(), line));
                            }
                            App::Terminal(t) => {
                                t.press(cx, cy);
                                select = true;
                            }
                            App::Files(f) => {
                                action = f.click(cx, cy, crate::pic::ticks());
                                win.title = f.title();
                                // กดบนแถว (ไม่ได้เปิด) = อาจจะเริ่มลาก ต้องขยับเกิน 5 จุดก่อนถึงนับ
                                if action.is_none() && !f.is_renaming() {
                                    if let Some(row) = f.row_at(cx, cy) {
                                        self.drag = Some(Drag::Row { slot, row, start_x: x, start_y: y, ghost: NO_RECT });
                                    }
                                }
                            }
                            App::Store(s) => store_action = s.click(cx, cy),
                            App::Settings(s) => settings_action = s.click(cx, cy, crate::pic::ticks()),
                            App::TaskManager(t) => task_action = t.click(cx, cy),
                            App::User(u) => {
                                u.mouse(usergfx::DOWN, cx, cy, 1);
                                select = true; // ลากต่อ = MOVE กดค้าง, ปล่อย = UP (ใน release)
                            }
                            App::Player(p) => {
                                p.click(cx, cy);
                                win.title = p.title();
                            }
                            App::Video(v) => v.click(cx, cy),
                            App::Viewer(v) => {
                                v.click(cx, cy);
                                win.title = v.title();
                            }
                        }
                    }
                    if select {
                        self.drag = Some(Drag::Select { slot });
                    }
                    self.mark_window(slot);
                    self.files_action(action);
                    self.settings_action(settings_action);
                    self.store_action(store_action);
                    self.task_action(task_action);
                    self.run_in_terminal(run);
                }
                None => {}
            }
            return;
        }

        // ไม่โดนหน้าต่างไหนเลย = คลิกพื้นหลัง (ไอคอน)
        self.click_desktop(x, y);
    }

    // หัวข้อบนแถบเมนู: ชื่อแอปที่ใช้อยู่ก่อน แล้วตามด้วยเมนูที่แอปนั้นมี
    fn bar_titles(&self) -> Vec<String> {
        let win = self.active_window().and_then(|s| self.windows[s].as_ref());
        let kind = win.map(|w| w.kind);
        let mut titles = vec![String::from(kind.map_or("My Rust OS", |k| k.name())), String::from("File")];
        if let Some(Window { app: App::User(u), .. }) = win {
            if let Some(name) = usergfx::app(u.id) {
                titles[0] = name;
            }
            titles.extend(usergfx::menus(u.id).iter().map(|m| m.title.clone()));
        }
        let own: &[&str] = match kind {
            None => &["Edit", "View"],
            Some(AppKind::Terminal | AppKind::Editor) => &["Edit"],
            Some(AppKind::Files) => &["Edit", "Go"],
            Some(AppKind::Viewer) => &["View"],
            Some(AppKind::Player | AppKind::Video) => &["Controls"],
            Some(_) => &[],
        };
        titles.extend(own.iter().map(|t| String::from(*t)));
        titles.push(String::from("Window"));
        titles
    }

    // เมนูกางจากแถบบน: จำไว้ว่าอันไหน จะได้เลื่อนเมาส์หรือกดลูกศรไปอันข้าง ๆ ได้
    fn open_bar_menu(&mut self, which: usize) {
        let target = if which == LOGO_MENU { Target::Logo } else { Target::Menu(which) };
        let items = self.bar_items(which);
        self.open_menu(self.target_rect(target).x, BAR_H + 2, items);
        self.bar_menu = Some(which);
        self.mark_sheet(Rect::new(0, 0, self.width / 2, BAR_H));
    }

    // เมนูจากแถบบนเปิดอยู่ แล้วเมาส์เลื่อนไปหัวข้ออื่น = เปลี่ยนเมนูตามโดยไม่ต้องคลิก
    fn follow_bar(&mut self) {
        if self.menu.is_none() || self.bar_menu.is_none() || self.pointer_y >= BAR_H {
            return;
        }
        let (x, y) = (self.pointer_x, self.pointer_y);
        let which = match self.taskbar_targets().into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, t)| t) {
            Some(Target::Logo) => LOGO_MENU,
            Some(Target::Menu(i)) => i,
            _ => return,
        };
        if self.bar_menu != Some(which) {
            self.open_bar_menu(which);
        }
    }

    // แป้นขณะเมนูเปิดอยู่ คืน true = เมนูใช้แป้นนี้แล้ว
    fn menu_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else { return false };
        let count = menu.items.len();
        let can = |i: usize, items: &[MenuItem]| items[i].enabled && items[i].cmd != MenuCmd::Separator;
        match key {
            Key::Down | Key::Up if count > 0 => {
                // ไล่ไปจนเจอรายการที่กดได้ (ข้ามเส้นคั่นและรายการสีจาง) วนรอบได้
                let mut i = menu.pick.unwrap_or(if key == Key::Down { count - 1 } else { 0 });
                for _ in 0..count {
                    i = if key == Key::Down { (i + 1) % count } else { (i + count - 1) % count };
                    if can(i, &menu.items) {
                        menu.pick = Some(i);
                        break;
                    }
                }
                self.hot = None;
                self.mark_sheet(self.menu_rect());
            }
            Key::Char('\n') => {
                let picked = menu.pick.filter(|&i| can(i, &menu.items)).map(|i| menu.items[i].cmd);
                let (x, y) = (menu.x, menu.y);
                let from_bar = self.bar_menu.is_some();
                self.close_menu();
                if let Some(cmd) = picked {
                    self.menu_chosen(cmd, x, y, from_bar);
                }
            }
            Key::Left | Key::Right => {
                let Some(which) = self.bar_menu else { return true };
                // โลโก้อยู่ก่อนหัวข้อแรก: นับเป็นตำแหน่ง 0
                let total = self.bar_titles().len() + 1;
                let at = if which == LOGO_MENU { 0 } else { which + 1 };
                let next = if key == Key::Right { (at + 1) % total } else { (at + total - 1) % total };
                self.open_bar_menu(if next == 0 { LOGO_MENU } else { next - 1 });
            }
            _ => return false,
        }
        true
    }

    // (x, y) = จุดที่เปิดเมนู ไฟล์ใหม่จะวางตรงนั้น แต่เมนูจากแถบบนไม่มีจุดแบบนั้น: ใช้ช่องว่างช่องแรก
    fn menu_chosen(&mut self, cmd: MenuCmd, x: i32, y: i32, from_bar: bool) {
        if from_bar && matches!(cmd, MenuCmd::NewTextFile | MenuCmd::NewFolder) {
            let (col, row) = self.free_cell();
            let r = self.cell_rect(col, row);
            self.run_menu(cmd, r.x + r.w / 2, r.y + r.h / 2);
        } else {
            self.run_menu(cmd, x, y);
        }
    }

    fn bar_items(&self, which: usize) -> Vec<MenuItem> {
        if which == LOGO_MENU {
            return vec![
                item("About My Rust OS", "", MenuCmd::About, true),
                separator(),
                item("Settings", "", MenuCmd::NewWindow(AppKind::Settings), true),
                item("App Store", "", MenuCmd::NewWindow(AppKind::Store), true),
                item("Task Manager", "Ctrl+Shift+Esc", MenuCmd::NewWindow(AppKind::TaskManager), true),
                separator(),
                item("Restart", "", MenuCmd::Power(StartTarget::Restart), true),
                item("Shut down", "", MenuCmd::Power(StartTarget::ShutDown), true),
                separator(),
                item("Lock screen", "Win+L", MenuCmd::Key(Key::Lock), true),
                item("Log out", "", MenuCmd::Power(StartTarget::LogOut), true),
            ];
        }
        let titles = self.bar_titles();
        let title = titles.get(which).map_or("", |t| t.as_str());
        let key = |label: &str, hint: &str, key: Key, enabled: bool| item(label, hint, MenuCmd::Key(key), enabled);
        let text_to_paste = !crate::clipboard::get().is_empty();
        let Some((slot, win)) = self.active_window().and_then(|s| self.windows[s].as_ref().map(|w| (s, w))) else {
            // ไม่มีหน้าต่างที่ใช้อยู่: เมนูของ desktop
            return match title {
                "File" => vec![
                    item("New folder", "", MenuCmd::NewFolder, true),
                    item("New text file", "", MenuCmd::NewTextFile, true),
                    separator(),
                    item("Open Terminal", "", MenuCmd::OpenTerminal, true),
                    item("Open Trash", "", MenuCmd::OpenTrash, true),
                    item("Empty Trash", "", MenuCmd::EmptyTrash, self.trash_full),
                ],
                "Edit" => vec![
                    item("Paste", "", MenuCmd::Paste, self.clipboard.is_some()),
                    key("Select all", "Ctrl+A", Key::Ctrl('a'), !self.icons.is_empty()),
                ],
                "View" => vec![
                    item("Sort by name", "", MenuCmd::SortByName, true),
                    item("Refresh", "", MenuCmd::Refresh, true),
                    separator(),
                    item("Next wallpaper", "", MenuCmd::NextWallpaper, true),
                    item(if crate::theme::light() { "Dark theme" } else { "Light theme" }, "", MenuCmd::SwitchTheme, true),
                ],
                "Window" => self.window_items(),
                _ => vec![item("About My Rust OS", "", MenuCmd::About, true), item("Settings", "", MenuCmd::NewWindow(AppKind::Settings), true)],
            };
        };
        let kind = win.kind;
        let again = kind.opens_again();
        if which == 0 {
            return vec![
                item("New window", "", MenuCmd::NewWindow(kind), again),
                item("Hide", "", MenuCmd::Minimize(slot), true),
                separator(),
                item("Quit", "", MenuCmd::Quit(kind), true),
            ];
        }
        // เมนูของโปรแกรมเองอยู่ระหว่าง File กับ Window (ดูจากลำดับ ไม่ใช่ชื่อ: โปรแกรมตั้งชื่อซ้ำกับของเราได้)
        if let App::User(u) = &win.app {
            if let Some(menu) = which.checked_sub(2).and_then(|i| usergfx::menus(u.id).get(i).map(|m| {
                m.items.iter().map(|line| match line {
                    Some(l) => item(&l.label, &l.hint, MenuCmd::Program(l.id), l.enabled),
                    None => separator(),
                }).collect::<Vec<_>>()
            })) {
                return menu;
            }
        }
        match (title, &win.app) {
            ("File", App::Editor(e)) => vec![
                item("New window", "", MenuCmd::NewWindow(kind), true),
                key("Save", "Ctrl+S", Key::Ctrl('s'), e.is_modified()),
                key("Run", "Ctrl+R", Key::Ctrl('r'), e.can_run()),
                separator(),
                item("Close", "Ctrl+Q", MenuCmd::Close(slot), true),
            ],
            ("File", App::Files(f)) => {
                let (one, bin) = (f.selected_path().is_some(), f.in_trash());
                let mut items = vec![
                    item("New window", "", MenuCmd::NewWindow(kind), true),
                    item("New folder", "", MenuCmd::FilesNewFolder(slot), !bin),
                    item("New text file", "", MenuCmd::FilesNewFile(slot), !bin),
                    separator(),
                    item("Open", "Enter", MenuCmd::FilesOpen(slot), one && !bin),
                    item("Rename", "", MenuCmd::FilesRename(slot), one && !bin),
                    item("Properties", "", MenuCmd::FilesProperties(slot), one),
                    separator(),
                ];
                if bin {
                    items.push(item("Restore", "", MenuCmd::FilesRestore(slot), one));
                    items.push(item("Empty Trash", "", MenuCmd::FilesEmptyTrash(slot), true));
                } else {
                    items.push(item("Move to Trash", "Del", MenuCmd::FilesDelete(slot), one));
                }
                items.push(separator());
                items.push(item("Close", "Alt+F4", MenuCmd::Close(slot), true));
                items
            }
            ("File", _) => vec![item("New window", "", MenuCmd::NewWindow(kind), again), separator(), item("Close", "Alt+F4", MenuCmd::Close(slot), true)],
            ("Edit", App::Terminal(t)) => vec![
                key("Copy", "Ctrl+C", Key::Ctrl('c'), t.has_selection()),
                key("Paste", "Ctrl+V", Key::Ctrl('v'), text_to_paste),
                separator(),
                key("Clear screen", "Ctrl+L", Key::Ctrl('l'), true),
            ],
            ("Edit", App::Editor(e)) => {
                let (undo, redo, selected) = e.can_edit();
                vec![
                    key("Undo", "Ctrl+Z", Key::Ctrl('z'), undo),
                    key("Redo", "Ctrl+Y", Key::Ctrl('y'), redo),
                    separator(),
                    key("Cut", "Ctrl+X", Key::Ctrl('x'), selected),
                    key("Copy", "Ctrl+C", Key::Ctrl('c'), selected),
                    key("Paste", "Ctrl+V", Key::Ctrl('v'), text_to_paste),
                    separator(),
                    key("Select all", "Ctrl+A", Key::Ctrl('a'), true),
                    separator(),
                    key("Find...", "Ctrl+F", Key::Ctrl('f'), true),
                    key("Replace...", "Ctrl+H", Key::Ctrl('h'), true),
                ]
            }
            ("Edit", App::Files(f)) => {
                let some = !f.chosen_paths().is_empty() && !f.in_trash();
                vec![
                    item("Cut", "Ctrl+X", MenuCmd::FilesCut(slot), some),
                    item("Copy", "Ctrl+C", MenuCmd::FilesCopy(slot), some),
                    item("Paste", "Ctrl+V", MenuCmd::FilesPaste(slot), self.clipboard.is_some() && !f.in_trash()),
                    separator(),
                    key("Select all", "Ctrl+A", Key::Ctrl('a'), true),
                ]
            }
            ("Go", _) => vec![
                key("Up one folder", "Backspace", Key::Char('\u{8}'), true),
                item("Trash", "", MenuCmd::OpenTrash, true),
            ],
            ("View", App::Viewer(_)) => vec![
                key("Next picture", "Right", Key::Right, true),
                key("Previous picture", "Left", Key::Left, true),
                separator(),
                item("Set as wallpaper", "", MenuCmd::ViewerUsePicture(slot), true),
            ],
            ("Controls", _) => vec![
                key("Play / Pause", "Space", Key::Char(' '), true),
                separator(),
                key("Forward 5 seconds", "Right", Key::Right, true),
                key("Back 5 seconds", "Left", Key::Left, true),
            ],
            _ => self.window_items(),
        }
    }

    // เมนู Window: จัดหน้าต่างที่ใช้อยู่ + รายชื่อหน้าต่างทั้งหมด (รวมที่ย่อไว้)
    fn window_items(&self) -> Vec<MenuItem> {
        let active = self.active_window();
        let mut items = Vec::new();
        if let Some((slot, w)) = active.and_then(|s| self.windows[s].as_ref().map(|w| (s, w))) {
            let big = w.placement == Placement::Maximized;
            let snap = |label: &str, hint: &str, dir: u8| item(label, hint, MenuCmd::Key(Key::SuperArrow(dir)), w.resizable());
            items.push(item("Minimize", "", MenuCmd::Minimize(slot), true));
            items.push(item(if big { "Restore" } else { "Zoom" }, "", if big { MenuCmd::Restore(slot) } else { MenuCmd::Maximize(slot) }, w.resizable()));
            items.push(snap("Left half", "Win+Left", b'L'));
            items.push(snap("Right half", "Win+Right", b'R'));
            items.push(separator());
        }
        let all: Vec<usize> = (0..self.windows.len()).filter(|&s| self.windows[s].is_some()).collect();
        for &slot in all.iter().take(12) {
            if let Some(w) = &self.windows[slot] {
                items.push(item(&fit_text(&w.title, MENU_W - 60), if active == Some(slot) { "now" } else { "" }, MenuCmd::Focus(slot), true));
            }
        }
        if all.is_empty() {
            items.push(item("No open windows", "", MenuCmd::Label, false));
        }
        items
    }

    // ปิดหน้าต่าง แต่ไฟล์ที่ยังไม่บันทึกต้องเตือนก่อน (Editor บอกในแถบล่าง กดปิดอีกครั้ง = ทิ้งจริง)
    fn close_safely(&mut self, slot: usize) {
        if matches!(self.windows.get(slot), Some(Some(Window { app: App::Editor(e), .. })) if e.is_modified()) {
            self.bring_to_front(slot);
            self.key(Key::Ctrl('q'));
            return;
        }
        // โปรแกรม Linux ปิดตัวเอง (อาจถามว่าจะบันทึกไหม) กดซ้ำหลังจากนั้น 2 วินาทีแล้วยังอยู่ = ปิดให้เลย
        let now = crate::pic::ticks();
        if let Some(Some(Window { app: App::User(u), shape, .. })) = self.windows.get_mut(slot) {
            if u.raw && shape.asked.is_none_or(|t| now < t + 200) {
                shape.asked.get_or_insert(now);
                u.tell(usergfx::CLOSE, 0);
                return;
            }
        }
        self.close(slot);
    }

    // บรรทัดในเมนู: ใส่หรือเอาออกจาก Dock แล้วแต่ว่าตอนนี้อยู่ไหม
    fn dock_choice(&self, kind: AppKind, add: &str) -> MenuItem {
        if self.pinned.contains(&kind) {
            item("Remove from Dock", "", MenuCmd::DockRemove(kind), true)
        } else {
            item(add, "", MenuCmd::DockAdd(kind), self.dock_name(kind).is_some())
        }
    }

    // เมนูที่ลอยเหนือ Dock (รู้ความสูงของเมนูก่อน แล้วค่อยวาง)
    fn open_menu_above_dock(&mut self, x: i32, items: Vec<MenuItem>) {
        self.open_menu(x, 0, items);
        let y = (self.dock_rect().y - 8 - self.menu_rect().h).max(0);
        self.mark_sheet(shadowed(self.menu_rect()));
        if let Some(m) = &mut self.menu {
            m.y = y;
        }
        self.mark_sheet(shadowed(self.menu_rect()));
    }

    fn click_taskbar(&mut self, x: i32, y: i32) {
        let Some(target) = self.taskbar_targets().into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, t)| t) else { return };
        match target {
            Target::Logo => self.open_bar_menu(LOGO_MENU),
            Target::Menu(i) => self.open_bar_menu(i),
            Target::Start => {
                self.start_open = true;
                self.search_start(String::new());
                self.mark_sheet(shadowed(self.start_rect()));
                self.mark_sheet(self.dock_area());
            }
            Target::Dock(kind) => {
                let home = self.target_rect(target);
                self.drag = Some(Drag::App { kind, home, start_x: x, start_y: y, from_menu: false, ghost: NO_RECT });
            }
            Target::Language => {
                crate::keyboard::toggle_thai();
                self.mark_sheet(self.target_rect(Target::Language));
            }
            Target::Sound => {
                self.sound = audio::info();
                self.sound_menu_open = true;
                self.mark_sheet(shadowed(self.sound_menu_rect()).union(self.target_rect(Target::Sound)));
            }
            Target::Net => {
                self.net_menu_open = true;
                self.mark_sheet(shadowed(self.net_menu_rect()).union(self.target_rect(Target::Net)));
            }
            Target::Clock => self.open_app("calendar"),
            Target::Downloads => {
                let mut items: Vec<MenuItem> = Vec::new();
                for d in &self.downloads {
                    let state = match d.total {
                        Some(_) => alloc::format!("{}%", crate::downloads::percent(core::slice::from_ref(d)).unwrap_or(0)),
                        None => files::size_text(d.got as usize),
                    };
                    let short: String = if d.name.chars().count() > 22 { d.name.chars().take(20).chain("..".chars()).collect() } else { d.name.clone() };
                    items.push(item(&short, &state, MenuCmd::Label, false));
                    items.push(item("Cancel", "", MenuCmd::CancelDownload(d.id), true));
                    items.push(separator());
                }
                items.push(item("Open Downloads folder", "", MenuCmd::OpenDownloads, true));
                self.open_menu(self.target_rect(Target::Downloads).x, BAR_H + 2, items);
            }
            Target::Trash => self.open_trash(),
        }
    }

    // เปิดถังขยะ: มีหน้าต่าง Files ที่ดูถังอยู่แล้ว = ยกขึ้นมา ไม่งั้นเปิดใหม่
    fn open_trash(&mut self) {
        let bin = crate::fs::join(&self.home, crate::fs::TRASH);
        let existing = self.windows_of(AppKind::Files).into_iter().find(|&s| {
            matches!(&self.windows[s], Some(Window { app: App::Files(f), .. }) if f.dir == bin)
        });
        match existing {
            Some(slot) => self.bring_to_front(slot),
            None => self.open_files(&bin),
        }
    }

    // จุดนี้คือถังขยะใน Dock ไหม (ใช้ตอนลากของมาทิ้ง)
    fn over_trash(&self, x: i32, y: i32) -> bool {
        self.target_rect(Target::Trash).contains(x, y)
    }

    // ล้อเมาส์: เลื่อนหน้าต่างที่อยู่ใต้ลูกศร (ไม่ต้องคลิกให้มาอยู่บนสุดก่อน แบบ Windows สมัยใหม่)
    // หมุนหนึ่งคลิก = 3 บรรทัด
    fn wheel(&mut self, notches: i32) {
        // หมุนล้อบนไอคอนลำโพงหรือในเมนูเสียง = ปรับความดัง
        let (px, py) = (self.pointer_x, self.pointer_y);
        if self.target_rect(Target::Sound).contains(px, py) || (self.sound_menu_open && self.sound_menu_rect().contains(px, py)) {
            self.change_volume(-notches * 4, false);
            return;
        }
        let Some(slot) = self.window_at(self.pointer_x, self.pointer_y) else { return };
        let Some(win) = &mut self.windows[slot] else { return };
        let lines = notches * 3;
        let c = win.content();
        let (wx, wy) = (self.pointer_x - c.x, self.pointer_y - c.y);
        let moved = match &mut win.app {
            App::Terminal(t) => {
                t.wheel(lines);
                true
            }
            App::User(u) => {
                push_wheel(u, wx, wy, lines);
                false
            }
            App::Editor(e) => {
                e.scroll(lines);
                true
            }
            App::Files(f) => {
                f.wheel(lines);
                true
            }
            App::TaskManager(t) => {
                t.wheel(lines);
                true
            }
            App::Store(s) => {
                s.wheel(lines);
                true
            }
            _ => false,
        };
        if moved {
            self.mark_window(slot);
        }
    }

    // คลิกขวา: เปิดเมนูตามสิ่งที่ชี้ (พื้นหลัง, ไอคอน, แถบชื่อหน้าต่าง, ปุ่มบน taskbar)
    fn right_click(&mut self) {
        let (x, y) = (self.pointer_x, self.pointer_y);
        if self.switcher.is_some() || self.drag.is_some() {
            return;
        }
        self.close_menu();
        if let Some((kind, _)) = self.start_app_at(x, y).filter(|_| self.start_open) {
            // เมนูแอปเปิดค้างไว้ข้างหลัง: ใส่ Dock ได้หลายตัวติดกัน
            let mut items = vec![item(kind.name(), "", MenuCmd::Label, false), separator(), item("Open", "", MenuCmd::NewWindow(kind), true)];
            items.push(self.dock_choice(kind, "Add to Dock"));
            self.open_menu(x, y, items);
            return;
        }
        if self.start_open || self.net_menu_open || self.sound_menu_open {
            self.close_sound_menu();
            self.start_open = false;
            self.net_menu_open = false;
            self.mark_all();
            return;
        }
        if self.renaming.is_some() {
            self.commit_rename();
        }

        let hit = self.window_at(x, y);
        self.dismiss_popups(hit.map(|s| self.root_of(s)));

        // คลิกขวาบนหน้าต่างของโปรแกรมผู้ใช้: ส่งให้โปรแกรม (ปุ่ม 2) ไม่เปิดเมนูของ desktop
        if let Some(slot) = self.window_at(x, y) {
            if let Some(win) = &self.windows[slot] {
                let c = win.content();
                if let (App::User(u), true) = (&win.app, c.contains(x, y)) {
                    u.mouse(usergfx::DOWN, x - c.x, y - c.y, 2);
                    u.mouse(usergfx::UP, x - c.x, y - c.y, 2);
                    if u.raw {
                        self.bring_to_front(slot);
                    }
                    return;
                }
            }
        }
        if self.on_bars(x, y) {
            let target = self.taskbar_targets().into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, t)| t);
            if target == Some(Target::Trash) {
                self.open_menu_above_dock(x, vec![
                    item("Open", "", MenuCmd::OpenTrash, true),
                    separator(),
                    item("Empty Trash", "", MenuCmd::EmptyTrash, true),
                ]);
                return;
            }
            if let Some(Target::Dock(kind)) = target {
                // เมนูของแอปใน Dock: รายการหน้าต่างที่เปิดอยู่ + เปิดใหม่ + ปิดทั้งหมด
                let mut items = vec![item(kind.name(), "", MenuCmd::Label, false), separator()];
                let slots = self.windows_of(kind);
                for &slot in slots.iter() {
                    if let Some(w) = &self.windows[slot] {
                        items.push(item(&fit_text(&w.title, MENU_W - 24), "", MenuCmd::Focus(slot), true));
                    }
                }
                if !slots.is_empty() {
                    items.push(separator());
                }
                items.push(item("New window", "", MenuCmd::NewWindow(kind), kind.opens_again()));
                items.push(self.dock_choice(kind, "Keep in Dock"));
                if !slots.is_empty() {
                    items.push(separator());
                    items.push(item("Quit", "", MenuCmd::Quit(kind), true));
                }
                self.open_menu_above_dock(x, items);
            } else if y < BAR_H {
                self.open_bar_menu(LOGO_MENU);
            }
            return;
        }

        if let Some(slot) = self.window_at(x, y) {
            let Some(win) = &self.windows[slot] else { return };
            let on_title = win.title_bar().contains(x, y);
            let content = win.content();
            let (placement, resizable) = (win.placement, win.resizable());
            self.bring_to_front(slot);
            if on_title {
                // เมนูของหน้าต่าง (แบบคลิกขวาแถบชื่อใน Windows)
                let items = vec![
                    item("Restore", "", MenuCmd::Restore(slot), placement != Placement::Normal),
                    item("Minimize", "", MenuCmd::Minimize(slot), true),
                    item("Maximize", "", MenuCmd::Maximize(slot), resizable && placement != Placement::Maximized),
                    separator(),
                    item("Close", "Alt+F4", MenuCmd::Close(slot), true),
                ];
                self.open_menu(x, y, items);
            } else if content.contains(x, y) {
                let mut files_menu = None;
                match self.windows.get_mut(slot) {
                    Some(Some(Window { app: App::Files(f), .. })) => files_menu = f.right_click(x - content.x, y - content.y),
                    _ => {}
                }
                self.mark_window(slot);
                // เมนูของแอป Files: บนแถว = ทำกับแถวนั้น, ที่ว่าง = สร้างใหม่
                let in_trash = matches!(self.windows.get(slot), Some(Some(Window { app: App::Files(f), .. })) if f.in_trash());
                let can_paste = self.clipboard.is_some() && !in_trash;
                let zips = matches!(self.windows.get(slot), Some(Some(Window { app: App::Files(f), .. })) if f.chosen_paths().iter().all(|p| crate::archive::is_zip(p)));
                let picture = matches!(self.windows.get(slot), Some(Some(Window { app: App::Files(f), .. })) if matches!(f.chosen_paths().as_slice(), [one] if crate::image::is_image_name(one)));
                match files_menu {
                    Some(Some(_)) if in_trash => self.open_menu(x, y, vec![
                        item("Restore", "", MenuCmd::FilesRestore(slot), true),
                        item("Delete forever", "Del", MenuCmd::FilesDelete(slot), true),
                        separator(),
                        item("Properties", "", MenuCmd::FilesProperties(slot), true),
                    ]),
                    Some(Some(_)) => self.open_menu(x, y, vec![
                        item("Open", "Enter", MenuCmd::FilesOpen(slot), true),
                        if picture { item("Set as wallpaper", "", MenuCmd::FilesUsePicture(slot), true) } else if zips { item("Extract", "", MenuCmd::FilesUnzip(slot), true) } else { item("Compress to zip", "", MenuCmd::FilesZip(slot), true) },
                        separator(),
                        item("Copy", "", MenuCmd::FilesCopy(slot), true),
                        item("Cut", "", MenuCmd::FilesCut(slot), true),
                        item("Rename", "", MenuCmd::FilesRename(slot), true),
                        item("Move to Trash", "Del", MenuCmd::FilesDelete(slot), true),
                        separator(),
                        item("Properties", "", MenuCmd::FilesProperties(slot), true),
                    ]),
                    Some(None) if in_trash => self.open_menu(x, y, vec![item("Empty Trash", "", MenuCmd::FilesEmptyTrash(slot), true)]),
                    Some(None) => self.open_menu(x, y, vec![
                        item("New folder", "", MenuCmd::FilesNewFolder(slot), true),
                        item("New text file", "", MenuCmd::FilesNewFile(slot), true),
                        separator(),
                        item("Paste", "", MenuCmd::FilesPaste(slot), can_paste),
                    ]),
                    None => {}
                }
            }
            return;
        }

        // พื้นหลัง: บนไอคอน = เมนูของไอคอน, ที่ว่าง = เมนูของ desktop
        self.focus_desktop();
        let hit = self.icon_at(x, y);
        self.select_icon(hit);
        let hit_dir = hit.and_then(|i| self.icons.get(i)).map_or(false, |icon| icon.is_dir);
        let items = match hit {
            Some(i) => vec![
                item("Open", "Enter", MenuCmd::Open(i), true),
                if matches!(self.icon_group(i).as_slice(), [one] if crate::image::is_image_name(one)) {
                    item("Set as wallpaper", "", MenuCmd::UsePicture(i), !hit_dir)
                } else {
                    item("Open in NetSurf", "", MenuCmd::OpenInBrowser(i), !hit_dir)
                },
                if self.icon_group(i).iter().all(|p| crate::archive::is_zip(p)) { item("Extract", "", MenuCmd::Unzip(i), true) } else { item("Compress to zip", "", MenuCmd::Zip(i), true) },
                separator(),
                item("Copy", "", MenuCmd::Copy(i), true),
                item("Cut", "", MenuCmd::Cut(i), true),
                item("Rename", "", MenuCmd::Rename(i), true),
                item("Move to Trash", "Del", MenuCmd::Delete(i), true),
                separator(),
                item("Properties", "", MenuCmd::Properties(i), true),
            ],
            None => vec![
                item("Refresh", "", MenuCmd::Refresh, true),
                item("Sort by name", "", MenuCmd::SortByName, true),
                separator(),
                item("New folder", "", MenuCmd::NewFolder, true),
                item("New text file", "", MenuCmd::NewTextFile, true),
                item("Paste", "", MenuCmd::Paste, self.clipboard.is_some()),
                separator(),
                item("Open Terminal", "", MenuCmd::OpenTerminal, true),
                item("Open Trash", "", MenuCmd::OpenTrash, true),
                item("Next wallpaper", "", MenuCmd::NextWallpaper, true),
                separator(),
                item("About My Rust OS", "", MenuCmd::About, true),
            ],
        };
        self.open_menu(x, y, items);
    }

    // ---------- แป้นพิมพ์ ----------

    pub fn key(&mut self, key: Key) {
        self.touched = crate::pic::ticks();
        if let Some(login) = &mut self.login {
            login.key(key);
            self.mark_all();
            return;
        }
        // ใช้ได้ทุกเมื่อ แม้เมนูเปิดอยู่ (จะได้ถ่ายภาพเมนูได้)
        match key {
            Key::PrintScreen(window) => {
                if crate::heap::free_bytes() < 48 << 20 {
                    self.show_toast(String::from("Not enough memory for a picture of the screen"));
                    return;
                }
                let area = self.active_window().filter(|_| window).and_then(|s| self.windows[s].as_ref()).map(|w| w.rect);
                self.shot = Some(area.unwrap_or(self.canvas()));
                return;
            }
            Key::Lock => return self.lock(),
            Key::Escape if self.cancel_app_drag() => return,
            _ => {}
        }
        // เมนูคลิกขวาเปิดอยู่: แป้นอะไรก็ปิดเมนู (Esc ปิดแล้วจบ)
        if self.menu.is_some() && self.menu_key(key) {
            return;
        }
        if self.menu.is_some() && !matches!(key, Key::LanguageChanged) {
            self.close_menu();
            if matches!(key, Key::Escape) {
                return;
            }
        }
        // กำลังพิมพ์ชื่อไอคอนใหม่: แป้นมาที่กล่องชื่อก่อน
        if self.renaming.is_some() && !matches!(key, Key::LanguageChanged) && self.rename_key(key) {
            return;
        }

        // แป้นของตัวจัดการหน้าต่างเอง (ไม่ส่งให้แอป)
        match key {
            Key::Escape if crate::keyboard::ctrl_held() && crate::keyboard::shift_held() => {
                self.open(AppKind::TaskManager);
                return;
            }
            Key::LanguageChanged => {
                self.mark_sheet(self.target_rect(Target::Language)); // วาดป้ายภาษาใหม่ แอปไม่ต้องรู้
                return;
            }
            // ปุ่มเล่น/ข้ามเพลง (คีย์บอร์ดมัลติมีเดีย ปุ่มบนหูฟัง): ไปที่ Music ไม่ว่าหน้าต่างไหนใช้อยู่
            Key::Media(what) => {
                let slot = self.windows_of(AppKind::Player).first().copied();
                if let Some(Some(Window { app: App::Player(p), title, .. })) = slot.and_then(|s| self.windows.get_mut(s)) {
                    p.key(match what { b'N' => Key::Down, b'B' => Key::Up, _ => Key::Char(' ') });
                    *title = p.title();
                    self.mark_all();
                }
                return;
            }
            Key::VolumeUp | Key::VolumeDown | Key::VolumeMute => {
                match key {
                    Key::VolumeUp => self.change_volume(5, false),
                    Key::VolumeDown => self.change_volume(-5, false),
                    _ => self.change_volume(0, true),
                }
                audio::blip();
                let text = if audio::muted() { String::from("Sound is muted") } else { alloc::format!("Volume {}%", audio::volume()) };
                self.show_toast(text);
                return;
            }
            Key::Super => {
                self.start_open = !self.start_open;
                self.search_start(String::new());
                self.net_menu_open = false;
                self.mark_all();
                return;
            }
            Key::SuperArrow(dir) => {
                if let Some(slot) = self.active_window() {
                    let placement = self.windows[slot].as_ref().map(|w| w.placement);
                    match dir {
                        b'L' => self.place(slot, Placement::Left),
                        b'R' => self.place(slot, Placement::Right),
                        b'U' => self.place(slot, Placement::Maximized),
                        _ if placement != Some(Placement::Normal) => self.place(slot, Placement::Normal),
                        _ => self.minimize(slot),
                    }
                }
                return;
            }
            Key::AltTab(back) => {
                self.alt_tab(back);
                return;
            }
            Key::F(11) => {
                // เต็มพื้นที่ / กลับขนาดเดิม
                if let Some(slot) = self.active_window().filter(|&s| self.windows[s].as_ref().is_some_and(|w| w.resizable())) {
                    let big = matches!(&self.windows[slot], Some(w) if w.placement == Placement::Maximized);
                    self.place(slot, if big { Placement::Normal } else { Placement::Maximized });
                }
                return;
            }
            Key::AltReleased => {
                self.finish_switch();
                return;
            }
            Key::Escape if self.switcher.is_some() => {
                self.switcher = None; // Esc = ยกเลิกการสลับ
                self.mark_all();
                return;
            }
            _ if self.switcher.is_some() => self.finish_switch(), // แป้นอื่นระหว่างสลับ = เลือกแล้วส่งแป้นต่อ
            Key::AltF4 => {
                if let Some(slot) = self.active_window() {
                    self.close_safely(slot);
                }
                return;
            }
            Key::Escape if self.start_open || self.net_menu_open || self.sound_menu_open => {
                self.sound_menu_open = false;
                self.start_open = false;
                self.net_menu_open = false;
                self.mark_all();
                return;
            }
            _ => {}
        }

        if self.start_open {
            self.start_key(key);
            return;
        }
        if self.desktop_focus {
            // desktop รับแป้นเอง: Enter = เปิดไอคอนที่เลือก, Delete = ลบไฟล์
            if let Some(i) = self.selected_icon {
                match key {
                    Key::Char('\n') => self.open_icon(i),
                    Key::Delete => self.delete_icon(i),
                    _ => {}
                }
            } else if key == Key::Delete && !self.chosen_icons.is_empty() {
                let names = self.chosen_paths();
                self.trash_paths(&names);
                self.chosen_icons.clear();
            }
            if key == Key::Ctrl('a') {
                // เลือกไอคอนทั้งหมด
                let names = self.icons.iter().map(|icon| icon.name.clone()).collect();
                self.set_chosen(names);
            }
            return;
        }

        let Some(slot) = self.focused() else { return };
        let mut close = false; // แอปขอปิดหน้าต่าง
        let mut files_changed = false; // ไฟล์เปลี่ยน แอป Files ต้องวาดใหม่
        let mut request_cred = crate::tasks::cred(); // คนที่สั่ง (sudo edit = root)
        let mut request = None; // terminal ขอให้เปิดแอปอื่น
        let mut run = None; // Text Editor ขอให้รันไฟล์
        let mut area = NO_RECT;
        let mut action = None;
        let mut task_action = None;
        let mut files_command: Option<MenuCmd> = None;
        if let Some(win) = &mut self.windows[slot] {
            area = win.area();
            // match กับ &mut = ยืมของข้างใน enum มาแก้ไข
            match &mut win.app {
                App::Terminal(t) => {
                    t.key(key);
                    close = t.wants_close;
                    files_changed = core::mem::take(&mut t.files_changed); // อ่านแล้วตั้งกลับเป็น false
                    request_cred = t.request_cred;
                    request = t.request.take(); // take = เอาค่าออกจาก Option ทิ้ง None ไว้แทน
                }
                App::Editor(e) => {
                    e.key(key);
                    run = e.run.take().map(|line| (e.name.clone(), line));
                    close = e.wants_close;
                    files_changed = core::mem::take(&mut e.saved);
                }
                App::Store(s) => s.key(key),
                App::Video(v) => v.key(key),
                App::Player(p) => {
                    p.key(key);
                    win.title = p.title();
                }
                App::Viewer(v) => {
                    v.key(key);
                    let title = v.title();
                    if title != win.title {
                        win.title = title;
                    }
                }
                App::User(u) => u.key(if win.kind == AppKind::NetSurf && key == Key::F(5) { Key::Ctrl('r') } else { key }),
                App::Settings(s) => s.key(key),
                App::TaskManager(t) => task_action = t.key(key),
                App::Files(f) => {
                    // Ctrl+C / Ctrl+X / Ctrl+V = คัดลอก / ตัด / วาง (แบบ Windows/Mac) ยกเว้นตอนพิมพ์ชื่อใหม่
                    match key {
                        Key::Ctrl(c @ ('c' | 'x' | 'v')) if !f.is_renaming() => {
                            files_command = Some(match c {
                                'c' => MenuCmd::FilesCopy(slot),
                                'x' => MenuCmd::FilesCut(slot),
                                _ => MenuCmd::FilesPaste(slot),
                            });
                        }
                        _ => action = f.key(key),
                    }
                    win.title = f.title();
                }
            }
        }
        if let Some(cmd) = files_command {
            self.run_menu(cmd, 0, 0);
        }
        if close {
            self.close(slot);
        } else if files_changed {
            self.mark(self.work());
        } else {
            self.mark(area);
        }
        match request {
            Some(Request::Edit(name)) => {
                let _as = crate::tasks::AsUser::new(request_cred); // Editor จำไว้ว่าเปิดในนามใคร
                self.open_editor(&name)
            }
            Some(Request::View(path)) => self.open_path(&path),
            Some(Request::App(id)) => self.open_app(&id),
            Some(Request::Store) => self.open_store(""),
            Some(Request::TaskManager) => self.open(AppKind::TaskManager),
            Some(Request::Wallpaper(index)) => self.set_wallpaper(index),
            Some(Request::Picture(path)) => self.use_picture(Some(path)),
            Some(Request::Browser(address)) => self.open_browser(address),
            Some(Request::Settings(page)) => self.open_settings(page),
            Some(Request::Files(dir)) => self.open_files(&dir),
            None => {}
        }
        self.files_action(action);
        self.task_action(task_action);
        self.run_in_terminal(run);
    }

    // รันไฟล์จาก Text Editor: (ไฟล์, คำสั่ง) ใช้ Terminal ที่ว่างอยู่ก่อน ไม่มีค่อยเปิดใหม่
    fn run_in_terminal(&mut self, run: Option<(String, String)>) {
        let Some((file, line)) = run else { return };
        let dir = String::from(crate::fs::parent(&file));
        let idle = |s: &usize| matches!(&self.windows[*s], Some(Window { app: App::Terminal(t), .. }) if t.is_idle());
        match self.windows_of(AppKind::Terminal).into_iter().find(idle) {
            Some(slot) => self.bring_to_front(slot),
            None => self.open(AppKind::Terminal),
        }
        let Some(slot) = self.focused() else { return };
        if let Some(Some(Window { app: App::Terminal(t), .. })) = self.windows.get_mut(slot) {
            t.type_command(&dir, &line);
        }
        self.mark(self.work());
    }

    // Alt+Tab: กดครั้งแรกเปิดแผงรายการหน้าต่าง (เรียงตามที่ใช้ล่าสุด) กด Tab ซ้ำเลื่อนไปตัวถัดไป ปล่อย Alt = เลือก
    fn alt_tab(&mut self, back: bool) {
        if self.switcher.is_none() {
            let list: Vec<usize> = self.order.iter().rev().copied().filter(|&s| self.windows[s].as_ref().is_some_and(|w| !w.popup())).collect();
            if list.is_empty() {
                return;
            }
            self.start_open = false;
            self.net_menu_open = false;
            self.mark_all();
            self.switcher = Some((list, 0));
        }
        if let Some((list, i)) = &mut self.switcher {
            let n = list.len();
            *i = if back { (*i + n - 1) % n } else { (*i + 1) % n };
        }
        self.mark_sheet(shadowed(self.switcher_rect()));
    }

    fn finish_switch(&mut self) {
        let Some((list, i)) = self.switcher.take() else { return };
        self.mark_all();
        let slot = list[i];
        if matches!(self.windows.get(slot), Some(Some(_))) {
            self.bring_to_front(slot);
        }
    }

    // ---------- แอปที่ขยับเองตามเวลา ----------

    pub fn animate(&mut self, now: u64) {
        self.step_anim();
        self.step_wobbles();
        let ticks = now.saturating_sub(self.dock_time).min(4) as i32;
        self.dock_time = now;
        if ticks > 0 {
            self.sync_program_windows(); // ภาพใหม่จากโปรแกรม: ดูทุก tick (อยู่ใน tick ที่เดินช้าเคยทำให้ทุกโปรแกรมได้แค่ 10 ภาพ/วินาที)
        }
        // หน้าต่างใหม่จากข้างบนอาจเพิ่มไอคอนใน Dock: ดูหลังจากนั้นเสมอ และทุกรอบ (ไม่งั้นมีหนึ่งภาพที่ไอคอนกระโดดไปที่ใหม่ก่อน)
        let moved = self.glide_dock(ticks);
        if ticks > 0 {
            let before = self.dock_zoom;
            self.update_dock(ticks);
            if self.dock_zoom != before || moved {
                self.update_hot(); // ไอคอนขยับไปใต้เมาส์แล้ว ทั้งที่เมาส์อยู่กับที่
            }
            self.step_flight(ticks);
        }
        let mut changed = NO_RECT;
        // Task Manager ต้องรู้ว่ามีหน้าต่างอะไรบ้าง: รวบรวมก่อน (ข้างในลูปยืม windows แบบแก้ไขอยู่ ถามซ้อนไม่ได้)
        let mut open_windows = Vec::new();
        let mut news = None;
        let mut video_sized = None;
        let (layered, mut recompose) = (self.layered, false);
        if self.windows.iter().flatten().any(|w| matches!(&w.app, App::TaskManager(t) if t.due(now))) {
            for (slot, w) in self.windows.iter().enumerate() {
                if let Some(w) = w.as_ref().filter(|w| !matches!(w.kind, AppKind::User | AppKind::Linux(_) | AppKind::App(_) | AppKind::NetSurf)) {
                    open_windows.push(WindowInfo { slot, title: w.title.clone(), icon: w.kind.icon() });
                }
            }
        }
        // iter_mut = ไล่ดูทุกตัวแบบแก้ไขได้ (ช่องที่เป็น None คือหน้าต่างที่ปิดไปแล้ว ข้ามไป)
        for win in self.windows.iter_mut() {
            let Some(win) = win else { continue };
            let moved = match &mut win.app {
                App::Store(s) => {
                    let (changed, text) = s.update();
                    news = text.or(news);
                    changed
                }
                App::TaskManager(t) => {
                    let due = t.due(now);
                    if due {
                        t.update(now, core::mem::take(&mut open_windows));
                    }
                    due
                }
                App::Settings(s) => s.update(now),
                App::Viewer(v) => v.update(now),
                App::Video(v) => {
                    let (changed, sized) = v.update(now);
                    if sized && win.placement == Placement::Normal {
                        video_sized = Some(win.kind);
                    }
                    changed
                }
                App::Player(p) => {
                    let changed = p.update(now);
                    if changed && p.title() != win.title {
                        win.title = p.title();
                    }
                    changed
                }
                _ => false,
            };
            if moved && !win.minimized {
                if let (true, App::Video(v)) = (layered, &win.app) {
                    if v.only_picture() {
                        recompose = true; // ภาพใหม่ขึ้นการ์ดตรง ๆ เนื้อหน้าต่างไม่เปลี่ยน
                        continue;
                    }
                }
                win.touch(win.area(), layered, &mut changed);
            }
        }
        if let Some(text) = news {
            self.show_toast(text);
        }
        self.mark(changed);
        self.recompose |= recompose;
        if video_sized.is_some() {
            self.fit_video();
        }
    }

    // ---------- นาฬิกาและงานเป็นระยะ (10 ครั้งต่อวินาที) ----------

    pub fn tick(&mut self) {
        crate::sound::tick(crate::pic::ticks()); // ถึงเวลาปิดเสียง beep แล้วหรือยัง
        if let Some(login) = &mut self.login {
            let (changed, user) = login.update();
            if changed {
                self.mark_all();
            }
            if let Some(user) = user {
                if self.login.as_ref().is_some_and(|l| l.is_lock()) {
                    self.login = None; // กลับมาที่หน้าต่างเดิม
                    self.mark_all();
                } else {
                    self.start_session(user);
                }
                self.touched = crate::pic::ticks();
            }
        } else if crate::autolock::due(self.touched) {
            self.touched = crate::pic::ticks();
            self.lock();
        }
        if let Some(text) = crate::vm::NOTICE.lock().take() {
            self.show_toast(text);
        }
        if let Some(text) = crate::power::message() {
            if self.toast.as_ref().is_none_or(|(shown, _)| shown != text) {
                self.show_toast(String::from(text));
            }
        }
        let (ready, chosen) = wallpaper::news();
        if chosen && self.login.is_none() {
            self.set_wallpaper(wallpaper::CUSTOM);
        }
        if art::take_changed() || ready {
            self.prepare_wallpaper(); // จอเปลี่ยนขนาดระหว่างที่ทำภาพอยู่ (ขนาดตรงแล้ว = ไม่ทำอะไร)
            self.mark_all();
        }
        self.reap_apps();
        if self.login.is_some() && crate::pic::ticks() >= self.sync_due {
            // อ่านชื่อกับไอคอนของโปรแกรม Linux รอไว้ตั้งแต่หน้าล็อกอิน: เข้ามาแล้ว Dock ครบเลย ไม่ใช่โผล่ทีหลัง
            self.sync_due = crate::pic::ticks() + 100;
            crate::linux_apps::refresh();
        }
        if crate::linux_apps::version() != self.linux_version {
            self.linux_version = crate::linux_apps::version();
            self.linux_apps = crate::linux_apps::list();
            self.refresh_pins();
            for win in self.windows.iter_mut().flatten() {
                if let App::Store(s) = &mut win.app {
                    s.files_changed();
                }
            }
            self.mark_all();
        }
        // งานเบื้องหลังที่จบแล้ว: terminal ที่สั่งงานแจ้งผล, คืน stack ของงานที่จบ
        let mut changed = NO_RECT;
        for win in self.windows.iter_mut().flatten() {
            // flatten บน iterator ของ Option = ข้ามช่องที่เป็น None
            if let App::Terminal(t) = &mut win.app {
                if t.poll_jobs() && !win.minimized {
                    win.touch(win.content(), self.layered, &mut changed);
                }
            }
        }
        self.mark(changed);
        crate::tasks::reap();
        crate::linux::ring_alarms();

        // ไฟล์เปลี่ยน (สร้าง/ลบ/เปลี่ยนชื่อ จาก terminal, editor, wget ...) = จัดไอคอนบน desktop ใหม่
        // (ไม่เกิน 4 ครั้งต่อวินาที: ไฟล์ที่กำลังดาวน์โหลดเปลี่ยนตลอดเวลา)
        let tick = crate::pic::ticks();
        if self.login.is_none() && tick >= self.sync_due && FS.lock().version() != self.fs_version {
            self.sync_due = tick + 25;
            self.sync_icons();
        }

        // เน็ต: สถานะเปลี่ยน = วาดไอคอนใหม่, มีข่าว = แสดงแจ้งเตือน 4 วินาที
        let status = net::status();
        if status != self.net_status {
            self.net_status = status;
            self.mark_sheet(self.target_rect(Target::Net));
            if self.net_menu_open {
                self.mark_sheet(shadowed(self.net_menu_rect()));
            }
        }
        // เสียง: ความดัง/รูเสียบเปลี่ยน = วาดไอคอนและเมนูใหม่
        let sound = audio::info();
        if (sound.volume, sound.muted, &sound.card, &sound.outputs) != (self.sound.volume, self.sound.muted, &self.sound.card, &self.sound.outputs) {
            self.mark_sheet(self.target_rect(Target::Sound));
            if self.sound_menu_open {
                self.mark_sheet(shadowed(self.sound_menu_rect()));
            }
            self.sound = sound;
        }
        let ticks = crate::pic::ticks();
        let uid = crate::tasks::cred().uid;
        let downloads = if self.login.is_none() { crate::downloads::active(uid) } else { Vec::new() };
        let look = |d: &[crate::downloads::Item]| (d.len(), crate::downloads::percent(d));
        if look(&downloads) != look(&self.downloads) {
            self.mark_sheet(self.target_rect(Target::Downloads));
            self.downloads = downloads;
            self.mark_sheet(self.target_rect(Target::Downloads));
        }
        if let Some(text) = (if self.login.is_none() { crate::downloads::take_news(uid) } else { Vec::new() }).pop().or_else(|| net::take_events().pop()) {
            // pop = เอาตัวท้าย (ข่าวล่าสุด) ข่าวเก่ากว่าที่ค้างไม่ต้องโชว์
            self.show_toast(text);
        } else if matches!(self.toast, Some((_, until)) if ticks >= until) {
            self.mark_sheet(shadowed(self.toast_rect()));
            self.toast = None;
        }

        // นาฬิกาบน taskbar แสดงแค่ชั่วโมง:นาที วาดใหม่เมื่อนาทีเปลี่ยนเท่านั้น
        // อ่านชิป RTC วินาทีละครั้งพอ (อ่านแต่ละครั้งต้องเคาะ I/O port หลายสิบครั้ง ช้า)
        static CLOCK_CHECKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        let second = ticks / crate::pic::TIMER_HZ;
        let due = CLOCK_CHECKED.swap(second, core::sync::atomic::Ordering::Relaxed) != second;
        if due {
            self.watch_disk();
        }
        let now = if due { rtc::now() } else { self.clock.unwrap_or_else(rtc::now) };
        let shown = self.clock.map(|c| (c.minute, c.hour, c.day));
        if shown != Some((now.minute, now.hour, now.day)) {
            self.mark_sheet(self.target_rect(Target::Clock));
        }
        self.clock = Some(now);
    }

    // ---------- วาด ----------

    // วาดส่วนที่เปลี่ยน แล้ววาดลูกศรเมาส์ทับบนจอจริง
    pub fn present(&mut self, screen: &Screen) {
        if crate::framebuffer::BENCH_WANTED.swap(false, core::sync::atomic::Ordering::AcqRel) {
            let scene: &Desktop = self;
            let mut text = screen.benchmark(&|canvas| scene.draw(canvas));
            text.push_str(&self.bench_drag(screen));
            let m = &self.meter;
            text.push_str(&alloc::format!("\nwindow animations: {} frames, {} late, slowest {} us", m.frames, m.late, m.worst));
            *crate::framebuffer::BENCH_RESULT.lock() = Some(text);
            self.mark_all();
        }
        if self.layered && crate::compose::check_wanted() {
            self.check(screen);
        }
        let cursor = self.cursor_shape();
        let (bitmap, w, h, hot_x, hot_y) = cursor_bitmap(cursor);
        let pointer = Rect::new(self.pointer_x - hot_x, self.pointer_y - hot_y, w, h);
        // เมาส์แบบบอกตำแหน่งตรง + การ์ด virtio: ให้การ์ดวาดลูกศรเอง ขยับได้ทันทีโดยไม่แตะฉากเลย
        let by_card = screen.is_card() && crate::virtio_input::found();
        if by_card {
            self.point_card(cursor);
        }
        if screen.is_layered() != self.layered {
            self.layered = screen.is_layered();
            GLASS.store(self.layered, core::sync::atomic::Ordering::Relaxed);
            self.mark_all();
        }
        if self.layered {
            return self.present_card(screen, if by_card { None } else { Some((pointer, cursor)) });
        }
        let pointer_moved = if by_card { self.drawn_pointer.is_some() } else { self.drawn_pointer != Some((pointer, cursor)) };
        if self.dirty.is_empty() && !pointer_moved {
            return; // ไม่มีอะไรเปลี่ยน ไม่ต้องวาด
        }
        if !self.dirty.is_empty() {
            let dirty = self.dirty;
            self.dirty = NO_RECT;
            let scene: &Desktop = self; // ยืมแบบอ่านอย่างเดียว: หลายคอร์อ่านฉากพร้อมกันได้
            let began = crate::anim::cycles();
            screen.render(dirty, &|canvas| scene.draw(canvas));
            if self.pixel_format.is_none() {
                self.pixel_format = Some(screen.format());
                self.meter.start();
            }
            if self.anim.is_some() || self.dock_moving() || !self.wobbles.is_empty() {
                let late = self.meter.frame(crate::anim::cycles() - began);
                let slow = match &mut self.anim {
                    Some(anim) => &mut anim.slow,
                    None if !self.wobbles.is_empty() => &mut self.wobble_slow,
                    None => &mut self.dock_slow,
                };
                *slow += late as u32;
                if late && *slow >= 2 {
                    self.meter.pause();
                }
            }
        }
        // ลบลูกศรตัวเก่า (ก๊อปฉากเดิมจาก back buffer กลับมา) แล้ววาดตัวใหม่
        if let Some((old, _)) = self.drawn_pointer {
            if pointer_moved {
                screen.restore(old);
            }
        }
        self.drawn_pointer = None;
        if !by_card {
            match cursor {
                Cursor::Program(_) => screen.draw_pointer_picture(pointer, &pointer_picture(cursor)),
                _ => screen.draw_pointer(pointer, bitmap, BLACK, WHITE),
            }
            self.drawn_pointer = Some((pointer, cursor));
        }
        screen.show();
    }

    // ลากหน้าต่างบนสุดไปกลับ 100 ครั้ง: CPU ทำงานเท่าไร และกว่าจะขึ้นจอเท่าไร ต่อเฟรม
    fn bench_drag(&mut self, screen: &Screen) -> String {
        let Some(slot) = self.focused() else { return String::new() };
        let (mut cpu, start) = (0, crate::anim::cycles());
        for i in 0..100 {
            let Some(win) = &mut self.windows[slot] else { break };
            let old = win.area();
            let r = win.rect;
            win.set_rect(Rect::new(r.x + if i < 50 { 4 } else { -4 }, r.y, r.w, r.h));
            let moved = old.union(win.area());
            let began = crate::anim::cycles();
            self.mark_moved(moved);
            if self.layered {
                let before = crate::compose::CPU_TIME.load(core::sync::atomic::Ordering::Relaxed);
                self.present_card(screen, None);
                cpu += crate::compose::CPU_TIME.load(core::sync::atomic::Ordering::Relaxed) - before;
            } else {
                let dirty = core::mem::replace(&mut self.dirty, NO_RECT);
                let scene: &Desktop = self;
                screen.render(dirty, &|c| scene.draw(c));
                screen.show();
                cpu += crate::anim::cycles() - began;
            }
        }
        if screen.is_card() {
            virtio_gpu::finish();
        }
        let all = crate::anim::cycles() - start;
        alloc::format!("\ndrag a window: {} us of CPU, {} us per frame", crate::anim::micros(cpu) / 100, crate::anim::micros(all) / 100)
    }

    fn check(&mut self, screen: &Screen) {
        self.present_card(screen, self.drawn_pointer); // ที่ค้างอยู่ก่อน
        let before = crate::compose::picture(screen.bounds());
        self.mark_all();
        self.present_card(screen, self.drawn_pointer);
        let after = crate::compose::picture(screen.bounds());
        crate::compose::check_done(&before, &after, screen.width() as i32);
    }

    // การ์ดประกอบฉาก: วาดเฉพาะเนื้อของชั้นที่เปลี่ยนและมองเห็น แล้วบอกการ์ดว่าอะไรอยู่ตรงไหน
    // pointer = ลูกศรที่ต้องวาดเอง (None = การ์ดวาดแยกชั้นให้แล้ว)
    fn present_card(&mut self, screen: &Screen, pointer: Option<(Rect, Cursor)>) {
        let pointer_moved = self.drawn_pointer != pointer;
        let waiting = self.windows.iter().flatten().any(|w| !w.stale.is_empty() && !w.minimized);
        if self.dirty.is_empty() && self.sheet_dirty.is_empty() && !self.recompose && !pointer_moved && !waiting {
            return;
        }
        let mut guard = crate::compose::COMPOSER.lock();
        let Some(composer) = guard.as_mut() else { return };
        composer.begin();
        let began = crate::anim::cycles();
        self.recompose = false;
        let dirty = core::mem::replace(&mut self.dirty, NO_RECT);
        self.base_stale = self.base_stale.union(dirty);
        let locked = self.login.is_some();

        // หน้าต่างที่ใช้อยู่เปลี่ยน: แถบชื่อของทั้งสองบาน (และเคอร์เซอร์ข้างใน) เปลี่ยนสี
        let active = if locked { None } else { self.active_window() };
        let focus = active.and_then(|s| self.windows[s].as_ref()).map(|w| w.id);
        let before = core::mem::replace(&mut self.drawn_focus, focus);
        for win in self.windows.iter_mut().flatten() {
            let mut unused = NO_RECT;
            win.touch(dirty, true, &mut unused);
            if win.drawn != (win.rect.w, win.rect.h) || (before != focus && (Some(win.id) == before || Some(win.id) == focus)) {
                win.stale = Rect::new(0, 0, win.rect.w, win.rect.h);
            }
        }
        if before != focus {
            self.sheet_dirty = self.sheet_dirty.union(self.menu_bar()).union(self.dock_area());
        }

        let hidden = self.anim.as_ref().and_then(|a| a.slot); // กำลังเคลื่อนไหวอยู่: วางภาพนิ่งแทน
        let shown: Vec<usize> = if locked { Vec::new() } else { self.order.iter().copied().filter(|&s| Some(s) != hidden && matches!(&self.windows[s], Some(w) if !w.minimized)).collect() };
        let bent: Vec<u64> = self.wobbles.iter().map(|w| w.id).collect(); // บานที่กำลังแกว่งบังไม่มิด: รูปร่างไม่ตรงกรอบ
        // ส่วนนี้มีหน้าต่างบานเดียวบังมิดไหม (ตั้งแต่ลำดับ above ขึ้นไป): ยังไม่ต้องวาด รอจนโผล่
        let covered = |windows: &[Option<Window>], r: Rect, above: usize| {
            shown[above..].iter().filter_map(|&s| windows[s].as_ref()).any(|w| {
                !w.see_through() && !bent.contains(&w.id) && w.rect.intersect(r) == r && (w.placement != Placement::Normal || crate::gfx::corners(w.rect).iter().all(|q| q.intersect(r).is_empty()))
            })
        };
        let base = self.base_stale;
        if !base.is_empty() && !covered(&self.windows, base.intersect(screen.bounds()), 0) {
            self.base_stale = NO_RECT;
            let scene: &Desktop = self;
            composer.paint_base(screen, base, &|c| scene.draw_base(c));
        }

        let mut items = Vec::new();
        for (i, &slot) in shown.iter().enumerate() {
            let Some(win) = &mut self.windows[slot] else { continue };
            let (id, rect) = (win.id, win.rect);
            if composer.window(id, rect.w, rect.h, win.see_through()) {
                win.stale = Rect::new(0, 0, rect.w, rect.h);
            }
            win.drawn = (rect.w, rect.h);
            let part = Rect::new(rect.x + win.stale.x, rect.y + win.stale.y, win.stale.w, win.stale.h).intersect(rect);
            let focused = active == Some(slot);
            if !part.is_empty() && !covered(&self.windows, part.intersect(screen.bounds()), i + 1) {
                let Some(win) = &self.windows[slot] else { continue };
                composer.paint_window(id, rect, part, |c| draw_window(c, win, focused, self.hot, true));
                if let Some(win) = &mut self.windows[slot] {
                    win.stale = NO_RECT;
                }
            }
            let Some(win) = &self.windows[slot] else { continue };
            if win.popup() {
                if win.reach() == rect {
                    items.push(Item::Shadow { rect, radius: 9, blur: 16, down: 5, alpha: 0.30 });
                }
                items.push(if win.see_through() { Item::Float { id, rect } } else { Item::Window { id, rect, radius: 6 } });
                continue;
            }
            let radius = if win.placement == Placement::Normal { crate::gfx::ROUND } else { 0 };
            let bend = self.wobble_of(win).map(|w| w.bend());
            if bend.is_some() {
                items.push(Item::Bend(bend));
            }
            if radius > 0 {
                let (blur, down, alpha) = if focused { (34, 14, 0.46) } else { (20, 7, 0.32) };
                items.push(Item::Shadow { rect, radius, blur, down, alpha });
            }
            items.push(Item::Window { id, rect, radius });
            if let App::Video(v) = &win.app {
                if let Some((film, serial, area)) = v.film() {
                    let c = win.content();
                    let at = |r: Rect| Rect::new(c.x + r.x, c.y + r.y, r.w, r.h);
                    composer.set_video(id, serial, &film);
                    items.push(Item::Video { id, rect: at(area), window: rect, radius });
                    items.extend(v.over_picture().into_iter().map(|r| Item::Patch { id, window: rect, rect: at(r), radius: 12 }));
                }
            }
            if bend.is_some() {
                items.push(Item::Bend(None));
            }
        }
        match &self.anim {
            Some(a) => {
                if !core::mem::replace(&mut self.shot_sent, true) {
                    composer.set_shot(&a.picture, a.size);
                }
                items.push(Item::ShotShadow { place: a.shadow.0, alpha: a.shadow.1 });
                items.extend(a.copies.iter().map(|&(place, alpha)| Item::Shot { place, alpha }));
            }
            None => composer.drop_shot(),
        }
        if let Some(p) = self.snap {
            let r = self.placement_rect(p, self.monitor_at(self.pointer_x));
            items.push(Item::Flat { rect: Rect::new(r.x + 6, r.y + 6, r.w - 12, r.h - 12), radius: 12, color: Rgb(200, 220, 255), alpha: 0.36 });
        }
        let mut over = Vec::new();
        if let Some(Drag::Band { rect, .. }) = self.drag {
            over.push(Item::Flat { rect, radius: 2, color: ACCENT, alpha: 0.28 });
        }

        let sheet = core::mem::replace(&mut self.sheet_dirty, NO_RECT);
        let (areas, glass) = if locked { (Vec::new(), Vec::new()) } else { (self.sheet_areas(), self.glass()) };
        if !sheet.is_empty() {
            let scene: &Desktop = self;
            composer.paint_sheet(sheet, areas, &|c| scene.draw_sheet(c));
        }
        if let Some((_, cursor)) = pointer.filter(|p| self.drawn_pointer.map(|d| d.1) != Some(p.1)) {
            composer.set_pointer(&pointer_picture(cursor));
        }
        self.drawn_pointer = pointer;
        composer.keep_only(|id| self.windows.iter().flatten().any(|w| w.id == id));
        composer.show(&items, &glass, &over, pointer.map(|(r, _)| (r.x, r.y)));

        let used = crate::anim::cycles() - began;
        crate::compose::CPU_TIME.fetch_add(used, core::sync::atomic::Ordering::Relaxed);
        if self.pixel_format.is_none() {
            self.pixel_format = Some(screen.format());
            self.meter.start();
        }
        if self.anim.is_some() || self.dock_moving() || !self.wobbles.is_empty() {
            let late = self.meter.frame(used);
            let slow = match &mut self.anim {
                Some(anim) => &mut anim.slow,
                None if !self.wobbles.is_empty() => &mut self.wobble_slow,
                None => &mut self.dock_slow,
            };
            *slow += late as u32;
            if late && *slow >= 2 {
                self.meter.pause();
            }
        }
    }

    // ตรงไหนมีของลอยอยู่บนสุดบ้าง (ต้องครอบทุกอย่างที่ draw_sheet วาด)
    fn sheet_areas(&self) -> Vec<Rect> {
        let mut out = vec![self.menu_bar(), self.dock_paint()];
        let panels = [
            (self.start_open, self.start_rect()),
            (self.net_menu_open, self.net_menu_rect()),
            (self.sound_menu_open, self.sound_menu_rect()),
            (self.toast.is_some(), self.toast_rect()),
            (self.switcher.is_some(), self.switcher_rect()),
            (self.menu.is_some(), self.menu_rect()),
        ];
        out.extend(panels.iter().filter(|p| p.0).map(|p| shadowed(p.1)));
        match self.drag {
            Some(Drag::Icon { ghost, .. }) => out.push(icon_paint_area(ghost)),
            Some(Drag::Row { ghost, .. }) => out.push(ghost),
            Some(Drag::App { ghost, .. }) => out.push(held_area(ghost)),
            _ => {}
        }
        out.extend(self.flight.as_ref().map(|f| held_area(f.at)));
        out.retain(|r| !r.is_empty());
        out
    }

    // แผ่นที่เป็นกระจก: (กรอบ, รัศมีมุม)
    fn glass(&self) -> Vec<(Rect, i32)> {
        let mut out = vec![(self.menu_bar(), 0), (self.dock_rect(), 18)];
        let panels = [
            (self.start_open, self.start_rect()),
            (self.net_menu_open, self.net_menu_rect()),
            (self.sound_menu_open, self.sound_menu_rect()),
            (self.toast.is_some(), self.toast_rect()),
            (self.switcher.is_some(), self.switcher_rect()),
            (self.menu.is_some(), self.menu_rect()),
        ];
        out.extend(panels.iter().filter(|p| p.0).map(|p| (p.1, 12)));
        out
    }

    fn mark_window(&mut self, slot: usize) {
        let mut changed = NO_RECT;
        if let Some(Some(win)) = self.windows.get_mut(slot) {
            win.touch(win.rect, self.layered, &mut changed);
        }
        self.mark(changed);
    }

    // บอกการ์ดว่าลูกศรอยู่ไหน รูปอะไร (เฉพาะเมื่อเปลี่ยน)
    fn point_card(&mut self, cursor: Cursor) {
        let now = (cursor, self.pointer_x, self.pointer_y);
        if self.card_pointer == Some(now) {
            return;
        }
        let output = self.monitor_at(self.pointer_x);
        let (x, y) = (self.pointer_x - self.monitor(output).x, self.pointer_y);
        let before = self.card_pointer.replace(now);
        let old_output = before.map(|b| self.monitor_at(b.1));
        if before.is_some_and(|b| b.0 == cursor) && old_output == Some(output) {
            return virtio_gpu::move_pointer(output, x, y);
        }
        if let Some(old) = old_output.filter(|&o| o != output) {
            virtio_gpu::hide_pointer(old);
        }
        let (_, _, _, hot_x, hot_y) = cursor_bitmap(cursor);
        virtio_gpu::set_pointer(&pointer_picture(cursor), (hot_x as u32, hot_y as u32), output, x, y);
    }

    // รูปลูกศรตามสิ่งที่ชี้: ขอบหน้าต่าง = ลูกศรสองหัวบอกทิศที่ปรับได้
    fn cursor_shape(&self) -> Cursor {
        let edges = match self.drag {
            Some(Drag::Resize { edges, .. }) => edges,
            Some(Drag::Volume) | Some(Drag::App { .. }) | Some(Drag::Move { .. }) | Some(Drag::Icon { .. }) | Some(Drag::Row { .. }) | Some(Drag::Band { .. }) | Some(Drag::Select { .. }) => 0,
            None if self.login.is_some() => 0,
            None if self.start_open || self.net_menu_open || self.sound_menu_open || self.menu.is_some() || self.on_bars(self.pointer_x, self.pointer_y) => 0,
            None => {
                let (x, y) = (self.pointer_x, self.pointer_y);
                // หน้าต่างบนสุดที่ตำแหน่งนี้อยู่ในกรอบ (รวมขอบนอก)
                let hit = self.order.iter().rev().find_map(|&s| {
                    let w = self.windows[s].as_ref()?;
                    if w.minimized {
                        return None;
                    }
                    let e = w.resize_edges(x, y);
                    if e != 0 || w.rect.contains(x, y) { Some(e) } else { None }
                });
                hit.unwrap_or(0)
            }
        };
        match edges {
            0 => self.program_cursor().unwrap_or(Cursor::Arrow),
            e if e == LEFT | TOP || e == RIGHT | BOTTOM => Cursor::DiagonalDown,
            e if e == RIGHT | TOP || e == LEFT | BOTTOM => Cursor::DiagonalUp,
            e if e & (LEFT | RIGHT) != 0 => Cursor::Horizontal,
            _ => Cursor::Vertical,
        }
    }

    // เหนือโปรแกรม Linux: มันเป็นคนเลือกรูปลูกศร (ตัวไอเหนือข้อความ, มือเหนือลิงก์)
    fn program_cursor(&self) -> Option<Cursor> {
        let slot = match self.drag {
            Some(Drag::Select { slot }) => slot,
            Some(_) => return None,
            None if self.login.is_some() || self.menu.is_some() || self.start_open || self.on_bars(self.pointer_x, self.pointer_y) => return None,
            None => self.window_at(self.pointer_x, self.pointer_y)?,
        };
        let win = self.windows.get(slot)?.as_ref()?;
        let App::User(u) = &win.app else { return None };
        if !u.raw || self.drag.is_none() && !win.content().contains(self.pointer_x, self.pointer_y) {
            return None;
        }
        Some(match usergfx::pointer(u.id) {
            usergfx::Pointer::Arrow => Cursor::Arrow,
            usergfx::Pointer::Text => Cursor::Text,
            usergfx::Pointer::Hand => Cursor::Hand,
            usergfx::Pointer::Hidden => Cursor::Hidden,
            usergfx::Pointer::Picture(id) => Cursor::Program(id),
            usergfx::Pointer::Edge(e) if e == LEFT | TOP || e == RIGHT | BOTTOM => Cursor::DiagonalDown,
            usergfx::Pointer::Edge(e) if e == RIGHT | TOP || e == LEFT | BOTTOM => Cursor::DiagonalUp,
            usergfx::Pointer::Edge(e) if e & (LEFT | RIGHT) != 0 => Cursor::Horizontal,
            usergfx::Pointer::Edge(_) => Cursor::Vertical,
        })
    }

    fn draw_wallpaper(&self, c: &mut Canvas) {
        wallpaper::draw(c, self.wallpaper, Rect::new(0, 0, self.width, self.height));
        if let Some(second) = self.second {
            wallpaper::draw(c, self.wallpaper, second);
        }
    }

    // ชั้นล่างสุด: พื้นหลังกับไอคอน (หรือหน้าล็อกอิน)
    fn draw_base(&self, c: &mut Canvas) {
        self.draw_wallpaper(c);
        match &self.login {
            Some(login) => login.draw(c, self.width, self.height),
            None => self.draw_icons(c),
        }
    }

    // ทั้งฉากในภาพเดียว (เครื่องที่การ์ดประกอบให้ไม่ได้)
    fn draw(&self, c: &mut Canvas) {
        if self.login.is_some() {
            return self.draw_base(c);
        }
        // หน้าต่างบนสุดที่บังส่วนนี้มิด: เริ่มวาดจากบานนั้นเลย ของข้างใต้มองไม่เห็นอยู่แล้ว
        let area = c.clip();
        let covers = |&&slot: &&usize| {
            matches!(&self.windows[slot], Some(w) if !w.minimized && !w.see_through() && w.rect.intersect(area) == area && self.wobble_of(w).is_none()
                && (w.placement != Placement::Normal || crate::gfx::corners(w.rect).iter().all(|q| q.intersect(area).is_empty())))
        };
        let hidden = self.anim.as_ref().and_then(|a| a.slot); // กำลังเคลื่อนไหวอยู่: วาดเป็นภาพแทน
        let first = self.order.iter().rposition(|slot| Some(*slot) != hidden && covers(&slot));
        if first.is_none() {
            self.draw_wallpaper(c);
            self.draw_icons(c);
        }

        let focused = self.active_window();
        for &slot in self.order[first.unwrap_or(0)..].iter() {
            if let Some(win) = &self.windows[slot] {
                if win.minimized || Some(slot) == hidden {
                    continue;
                }
                match self.wobble_of(win).filter(|w| !w.picture.is_empty()) {
                    Some(w) => {
                        let bend = w.bend();
                        wobble::shadow(c, &bend);
                        wobble::draw(c, &bend, &w.picture);
                    }
                    None => draw_window(c, win, focused == Some(slot), self.hot, false),
                }
            }
        }
        if let Some(a) = self.anim.as_ref().filter(|a| !shadow_area(a.area()).intersect(area).is_empty()) {
            draw_shadow(c, a.shadow.0.bounds(), (a.shadow.1 * 256.0) as u32);
            a.draw(c);
        }
        // กรอบตัวอย่างตอนลากไปชนขอบจอ (ปล่อยแล้วหน้าต่างจะไปอยู่ตรงนี้)
        if let Some(p) = self.snap {
            let r = self.placement_rect(p, self.monitor_at(self.pointer_x));
            let r = Rect::new(r.x + 6, r.y + 6, r.w - 12, r.h - 12);
            c.blend_rect(r, Rgb(200, 220, 255), 90);
            c.stroke_rect(r, Rgb(220, 232, 255));
        }
        // กรอบเลือกไอคอน: ฟ้าโปร่ง + ขอบ
        if let Some(Drag::Band { rect, .. }) = self.drag {
            if !rect.is_empty() {
                c.blend_rect(rect, ACCENT, 50);
                c.stroke_rect(rect, Rgb(120, 180, 240));
            }
        }
        self.draw_sheet(c);
    }

    // ชั้นบนสุด: แถบเมนู Dock เมนู แจ้งเตือน ของที่กำลังลาก
    fn draw_sheet(&self, c: &mut Canvas) {
        self.draw_taskbar(c);
        if self.start_open {
            self.draw_start(c);
        }
        if self.net_menu_open {
            self.draw_net_menu(c);
        }
        if self.sound_menu_open {
            self.draw_sound_menu(c);
        }
        if let Some((text, _)) = &self.toast {
            let r = self.toast_rect();
            draw_panel(c, r);
            c.fill_rect(Rect::new(r.x + 1, r.y + 1, 4, r.h - 2), net_color(self.net_status));
            c.draw_text(r.x + 18, r.y + 12, "Notification", TASKBAR_DIM.now());
            c.draw_text(r.x + 18, r.y + 34, text, TASKBAR_TEXT.now());
        }
        if self.switcher.is_some() {
            self.draw_switcher(c);
        }
        // ไอคอนที่กำลังลาก วาดทับทุกอย่างตามเมาส์
        if let Some(Drag::Icon { index, ghost, .. }) = self.drag {
            if let Some(icon) = self.icons.get(index).filter(|_| !ghost.is_empty()) {
                draw_desktop_icon(c, ghost, icon, true, false, None);
            }
        }
        // แถวจากแอป Files ที่กำลังลาก: ป้ายไอคอน + ชื่อ
        if let Some(Drag::Row { slot, row, ghost, .. }) = self.drag {
            if let (false, Some(Some(Window { app: App::Files(f), .. }))) = (ghost.is_empty(), self.windows.get(slot)) {
                if let Some(e) = f.entry(row) {
                    c.blend_rect(ghost, Rgb(0, 120, 212), 200);
                    if e.is_dir {
                        files::draw_folder(c, ghost.x + 6, ghost.y + 6, 16, false);
                    } else {
                        Icon::File.draw(c, ghost.x + 5, ghost.y + 3, 18);
                    }
                    let n = if f.is_chosen(row) { f.chosen_paths().len() } else { 1 };
                    let label = if n > 1 { files::items_text(n) } else { e.name.clone() };
                    c.draw_text(ghost.x + 28, ghost.y + 4, &fit_text(&label, ghost.w - 34), WHITE);
                }
            }
        }
        // แอปที่อยู่ในมือ และตัวที่เพิ่งปล่อยกำลังบินไปที่ของมัน
        if let Some(f) = &self.flight {
            draw_dock_icon(c, f.at, f.kind.icon());
        }
        if let (Some(Drag::App { kind, ghost, .. }), Some((_, from_menu))) = (self.drag, self.held_app()) {
            draw_dock_icon(c, ghost, kind.icon());
            if !from_menu && self.pinned.contains(&kind) && !self.dock_items().contains(&None) {
                draw_tooltip(c, ghost, ghost.y, "Remove from Dock");
            }
        }
        if self.menu.is_some() {
            self.draw_menu(c);
        }
    }

    // แถวที่ลากในแอป Files: ถ้าอยู่ในกลุ่มที่เลือก = ทั้งกลุ่ม
    fn row_group(&self, slot: usize, row: usize) -> Vec<String> {
        match self.windows.get(slot) {
            Some(Some(Window { app: App::Files(f), .. })) if f.is_chosen(row) => f.chosen_paths(),
            Some(Some(Window { app: App::Files(f), .. })) => f.path_at(row).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    // ปล่อยของที่ลากที่จุดนี้: None = ไม่ได้อยู่บนหน้าต่าง, Some(None) = บนหน้าต่างอื่น/ที่วางไม่ได้,
    // Some(Some(dir)) = บนแอป Files ได้โฟลเดอร์ที่จะรับ
    fn files_drop_dir(&self, x: i32, y: i32) -> Option<Option<String>> {
        let slot = self.window_at(x, y)?;
        let win = self.windows[slot].as_ref()?;
        let c = win.content();
        match &win.app {
            App::Files(f) if c.contains(x, y) => Some(f.drop_dir_at(x - c.x, y - c.y)),
            _ => Some(None),
        }
    }

    // ---------- แถบเมนูด้านบน + Dock ----------

    // ทุกอย่างที่คลิกได้บนแถบเมนูและใน Dock พร้อมกรอบ ใช้ทั้งตอนวาด ตอนชี้ และตอนคลิก (คำนวณที่เดียว ไม่มีทางไม่ตรงกัน)
    fn taskbar_targets(&self) -> Vec<(Rect, Target)> {
        let mut out = Vec::new();
        // แถบเมนู: โลโก้ชิดซ้าย จากขวาไปซ้าย = วันเวลา, เน็ต, เสียง, ภาษา
        out.push((Rect::new(8, 0, 36, BAR_H), Target::Logo));
        let mut x = 46;
        for (i, title) in self.bar_titles().into_iter().enumerate() {
            let w = if i == 0 { crate::gfx::text_width_bold(&title) } else { text_width(&title) } + 16;
            out.push((Rect::new(x, 0, w, BAR_H), Target::Menu(i)));
            x += w;
        }
        let clock = Rect::new(self.width - 8 - 136, 0, 136, BAR_H);
        let small = |right: i32, w: i32| Rect::new(right - 2 - w, 0, w, BAR_H);
        let net = small(clock.x, 36);
        let sound = small(net.x, 36);
        let lang = small(sound.x, 42);
        out.extend([(clock, Target::Clock), (net, Target::Net), (sound, Target::Sound), (lang, Target::Language)]);
        if !self.downloads.is_empty() {
            out.push((small(lang.x, 62), Target::Downloads));
        }
        // Dock: แต่ละไอคอนกินลงไปถึงขอบล่างของจอ (ลากเมาส์ลงสุดแล้วคลิกได้เลย ไม่ต้องเล็ง)
        let (dock, icons) = self.dock_layout();
        let at = |i: usize| {
            let (x, size) = icons[i];
            let y = dock.y + (DOCK_PAD + DOCK_ICON - size).min(0);
            Rect::new(x, y, size, self.height - y)
        };
        out.push((at(0), Target::Start));
        let apps = self.dock_items();
        out.push((at(apps.len() + 1), Target::Trash));
        for (i, kind) in apps.into_iter().enumerate() {
            out.extend(kind.map(|kind| (at(i + 1), Target::Dock(kind))));
        }
        out
    }

    fn target_rect(&self, t: Target) -> Rect {
        self.taskbar_targets().into_iter().find(|(_, x)| *x == t).map(|(r, _)| r).unwrap_or(NO_RECT)
    }

    // พื้นที่ที่ต้องวาดใหม่เมื่อไฮไลต์เปลี่ยน: ไอคอนใน Dock มีป้ายชื่อลอยอยู่ข้างบน ต้องรวมไปด้วย
    fn hot_area(&self, r: Rect) -> Rect {
        if r.bottom() == self.height { // มีแต่ไอคอนใน Dock ที่กรอบยาวถึงขอบล่างของจอ
            Rect::new(r.x - 90, r.y - 34, r.w + 180, r.h + 34)
        } else {
            r
        }
    }

    // หน้าต่างของแอปนี้ เรียงจากบนสุดลงล่าง
    fn windows_of(&self, kind: AppKind) -> Vec<usize> {
        self.order.iter().rev().copied().filter(|&s| matches!(&self.windows[s], Some(w) if w.kind == kind && !w.popup())).collect()
    }

    // คลิกไอคอนใน Dock: ยังไม่เปิด = เปิด, เปิดอยู่ = ยกขึ้นมา (ย่ออยู่ก็คืน), ใช้อยู่แล้ว = ย่อลง
    fn dock_click(&mut self, kind: AppKind) {
        let slots = self.windows_of(kind);
        let Some(&top) = slots.first() else {
            self.open(kind);
            return;
        };
        if self.active_window() == Some(top) {
            self.minimize(top);
        } else {
            // map_or(ค่าเมื่อ None, ฟังก์ชัน) = ดูค่าใน Option ถ้าไม่มีใช้ค่าแรก
            let visible = slots.iter().copied().find(|&s| !self.windows[s].as_ref().map_or(true, |w| w.minimized));
            self.bring_to_front(visible.unwrap_or(top));
        }
    }

    fn draw_taskbar(&self, c: &mut Canvas) {
        let (top, bar) = (self.menu_bar(), self.dock_rect());
        let (see_top, see_dock) = (!top.intersect(c.clip()).is_empty(), !self.dock_area().intersect(c.clip()).is_empty());
        if !see_top && !see_dock {
            return;
        }
        if see_top {
            // กระจกบาง ๆ (ธีมสว่างทึบกว่า ตัวหนังสือเข้มจะได้อ่านออกบนภาพมืด)
            let alpha = match (self.layered, crate::theme::light()) {
                (false, true) => 214,
                (false, false) => 176,
                (true, true) => 150, // หลังกระจกเบลอแล้ว ใสกว่าเดิมได้โดยยังอ่านออก
                (true, false) => 104,
            };
            c.blend_rect(top, TASKBAR.now(), alpha);
        }
        if see_dock {
            // แผ่นกระจกลอย: เงา ขอบสว่าง แล้วเนื้อกระจก
            if !self.layered {
                c.blend_round(Rect::new(bar.x - 3, bar.y, bar.w + 6, bar.h + 5), 20, BLACK, 46);
            }
            c.blend_round(bar, 18, WHITE, 60);
            c.blend_round(Rect::new(bar.x + 1, bar.y + 1, bar.w - 2, bar.h - 2), 17, TASKBAR.now(), if self.layered { 92 } else { 150 });
        }
        for (r, target) in self.taskbar_targets() {
            if !(if r.y == 0 { see_top } else { see_dock }) {
                continue;
            }
            let hover = self.hot == Some(r);
            // ไอคอนใหญ่ที่เมาส์ชี้อยู่ยกขึ้น + ป้ายชื่อลอยข้างบน
            let icon = |c: &mut Canvas, look: (Rgb, char), lifted: bool, name: &str| {
                // ขยายอยู่แล้วไม่ต้องยกอีก (ยก = ทางสำรองของเครื่องที่ช้า)
                let y = bar.y + DOCK_PAD + DOCK_ICON - r.w - if lifted && self.dock_zoom == 0 { 5 } else { 0 };
                if r.w == DOCK_ICON || !art::draw_scaled(c, r.x, y, r.w, look.1) {
                    draw_icon(c, r.x, y, r.w, look);
                }
                if hover && !self.start_open {
                    draw_tooltip(c, r, y.min(bar.y), name);
                }
            };
            let glow = |c: &mut Canvas, on: bool| {
                if on {
                    c.blend_round(Rect::new(r.x, r.y + 3, r.w, r.h - 6), 6, HOVER_DARK.now(), 40);
                }
            };
            match target {
                Target::Menu(i) => {
                    glow(c, self.bar_menu == Some(i) || (hover && self.menu.is_none()));
                    let titles = self.bar_titles();
                    let Some(title) = titles.get(i) else { continue }; // โปรแกรมเพิ่งเปลี่ยนเมนู รอบหน้าวาดใหม่
                    if i == 0 {
                        c.draw_text_bold(r.x + 8, 6, title, TASKBAR_TEXT.now());
                    } else {
                        c.draw_text(r.x + 8, 6, title, TASKBAR_TEXT.now());
                    }
                }
                Target::Logo => {
                    glow(c, hover || self.bar_menu == Some(LOGO_MENU));
                    // โลโก้แบบสีเดียว: สี่จุดเรียงเป็นรูปเพชร (รูปเดียวกับไอคอนเมนูแอป)
                    let (x, y) = (r.x + r.w / 2, r.h / 2);
                    for (dx, dy) in [(0, -5), (5, 0), (0, 5), (-5, 0)] {
                        c.blend_round(Rect::new(x + dx - 3, y + dy - 3, 6, 6), 3, TASKBAR_TEXT.now(), 255);
                    }
                }
                Target::Start => icon(c, Icon::Start.look(), hover || self.start_open, "Apps"),
                Target::Dock(kind) => {
                    // ตัวที่กำลังบินมาลงช่องนี้: รอให้ถึงก่อน
                    if !self.flight.as_ref().is_some_and(|f| f.kind == kind && f.to == Landing::Dock) {
                        icon(c, kind.icon(), hover, kind.name());
                    }
                    if self.windows.iter().flatten().any(|w| w.kind == kind) {
                        // จุดใต้ไอคอน = เปิดอยู่
                        c.blend_round(Rect::new(r.x + r.w / 2 - 2, bar.bottom() - 7, 4, 4), 2, TASKBAR_TEXT.now(), 230);
                    }
                }
                Target::Trash => {
                    // ลากของมาวาง = ทิ้ง (ยกขึ้นตอนลากมาชี้)
                    let over = self.drag_carries_files() && self.over_trash(self.pointer_x, self.pointer_y);
                    if over {
                        c.blend_round(Rect::new(r.x - 2, bar.y + 4, r.w + 4, bar.h - 8), 8, WHITE, 60);
                    }
                    icon(c, if self.trash_full { Icon::TrashFull } else { Icon::Trash }.look(), hover || over, "Trash");
                }
                Target::Language => {
                    glow(c, hover);
                    let label = if crate::keyboard::thai_mode() { "ไทย" } else { "ENG" };
                    c.draw_text(r.x + (r.w - text_width(label)) / 2, r.y + 6, label, TASKBAR_TEXT.now());
                }
                Target::Downloads => {
                    glow(c, hover);
                    // ลูกศรลงถาด + กี่ %
                    let (x, y, color) = (r.x + 8, r.y + 7, TASKBAR_TEXT.now());
                    c.fill_rect(Rect::new(x + 5, y, 2, 7), color);
                    for i in 0..4 {
                        c.fill_rect(Rect::new(x + 2 + i, y + 5 + i, 8 - 2 * i, 1), color);
                    }
                    c.fill_rect(Rect::new(x, y + 12, 12, 2), color);
                    let text = crate::downloads::percent(&self.downloads).map_or(String::from("..."), |p| alloc::format!("{}%", p));
                    c.draw_text(x + 17, r.y + 6, &text, color);
                }
                Target::Sound => {
                    glow(c, hover || self.sound_menu_open);
                    draw_speaker(c, r.x + 8, r.y + 6, &self.sound);
                }
                Target::Net => {
                    glow(c, hover || self.net_menu_open);
                    self.draw_net_icon(c, Rect::new(r.x + 3, r.y + 1, 30, 24));
                }
                Target::Clock => {
                    glow(c, hover);
                    if let Some(t) = self.clock {
                        let mut text: StrBuf<32> = StrBuf::new();
                        let month = MONTHS[(t.month as usize).clamp(1, 12) - 1];
                        let _ = write!(text, "{} {} {}  {:02}:{:02}", &t.weekday_name()[..3.min(t.weekday_name().len())], t.day, month, t.hour, t.minute);
                        c.draw_text(r.x + (r.w - text_width(text.as_str())) / 2, r.y + 6, text.as_str(), TASKBAR_TEXT.now());
                    }
                }
            }
        }
        if see_dock {
            let trash = self.target_rect(Target::Trash);
            c.blend_rect(Rect::new(trash.x - (DOCK_SPLIT + DOCK_STEP - DOCK_ICON) / 2, bar.y + 12, 1, bar.h - 24), HOVER_DARK.now(), if crate::theme::light() { 40 } else { 90 });
        }
    }

    // ไอคอนเน็ต: แท่งสัญญาณ 4 แท่ง สีตามสถานะ ไม่มีเน็ต = แท่งเทา + ขีดกากบาท
    fn draw_net_icon(&self, c: &mut Canvas, r: Rect) {
        let color = net_color(self.net_status);
        let ready = self.net_status == net::Status::Ready;
        for i in 0..4 {
            let h = 3 + i * 3;
            let bar = Rect::new(r.x + 7 + i * 4, r.y + r.h - 5 - h, 3, h);
            c.fill_rect(bar, if ready || i == 0 { color } else { Rgb(90, 92, 100) });
        }
        if matches!(self.net_status, net::Status::NoCard | net::Status::NoCable | net::Status::Disabled) {
            c.draw_char(r.x + 20, r.y + 2, b'x', color, None);
        }
    }

    // ---------- เมนู Start ----------

    fn start_rect(&self) -> Rect {
        let (w, h) = (552, 480);
        let dock = self.dock_rect();
        Rect::new(((self.width - w) / 2).max(0), dock.y - 10 - h, w, h) // ลอยกลางจอเหนือ Dock
    }

    // แอปในเมนู: ที่มากับระบบ + ที่ติดตั้งเพิ่ม (เท่าที่ช่องพอ)
    fn start_items(&self) -> Vec<(&str, MenuAction)> {
        let own = self.apps.iter().map(|(i, a)| (a.name.as_str(), MenuAction::Open(AppKind::App(*i))));
        let linux = self.linux_apps.iter().map(|(name, i)| (*name, MenuAction::Open(AppKind::Linux(*i))));
        START_APPS.iter().copied().chain(own).chain(linux).take(24).collect()
    }

    fn start_targets(&self) -> Vec<(Rect, StartTarget)> {
        let m = self.start_rect();
        let mut out = Vec::new();
        if self.start_search.is_empty() {
            // ตาราง 6 คอลัมน์ ช่องละ 84x84
            for i in 0..self.start_items().len() {
                let (col, row) = ((i % 6) as i32, (i / 6) as i32);
                out.push((Rect::new(m.x + 24 + col * 84, m.y + 70 + row * 88, 80, 84), StartTarget::App(i)));
            }
        } else {
            for i in 0..self.start_found.len() {
                out.push((Rect::new(m.x + 16, m.y + 66 + i as i32 * (FOUND_H + 2), m.w - 32, FOUND_H), StartTarget::Found(i)));
            }
        }
        let y = m.bottom() - 48;
        out.push((Rect::new(m.right() - 24 - 116, y + 8, 116, 32), StartTarget::ShutDown));
        out.push((Rect::new(m.right() - 24 - 116 - 8 - 96, y + 8, 96, 32), StartTarget::Restart));
        out.push((Rect::new(m.right() - 24 - 116 - 8 - 96 - 8 - 92, y + 8, 92, 32), StartTarget::LogOut));
        out
    }

    // คำค้นเปลี่ยน: แอป → หน้า Settings → ไฟล์ในบ้าน → ค้นเว็บ
    fn search_start(&mut self, word: String) {
        let mut found: Vec<Found> = Vec::new();
        let low = word.trim().to_lowercase();
        if !low.is_empty() {
            let mut kinds: Vec<(String, AppKind)> = self.start_items().into_iter().filter_map(|(_, a)| match a {
                MenuAction::Open(kind) => Some((String::from(kind.name()), kind)),
                MenuAction::NextWallpaper => None,
            }).collect();
            // ชื่อที่ขึ้นต้นด้วยคำนี้มาก่อนชื่อที่แค่มีคำนี้อยู่ข้างใน
            // พิมพ์ web หรือ browser ก็เจอ NetSurf
            kinds.retain(|(name, kind)| name.to_lowercase().contains(&low) || (*kind == AppKind::NetSurf && "web browser".contains(&low)));
            kinds.sort_by_key(|(name, _)| !name.to_lowercase().starts_with(&low));
            found.extend(kinds.into_iter().take(4).map(|(label, kind)| Found { icon: kind.icon(), label, detail: String::from("App"), action: FoundAction::Menu(MenuAction::Open(kind)) }));
            found.extend(settings::search(&low).take(2).map(|(page, name, icon)| Found { icon: icon.look(), label: String::from(name), detail: String::from("Settings"), action: FoundAction::Page(page) }));
            let room = MAX_FOUND - 1 - found.len();
            let mut files = FS.lock().search(&self.home, &low, 200);
            files.sort_by_key(|(path, _)| !crate::fs::base_name(path).to_lowercase().starts_with(&low));
            for (path, is_dir) in files.into_iter().take(room) {
                let icon = if is_dir { Icon::Folder } else { file_icon(&path) };
                let place = self.place_name(crate::fs::parent(&path));
                found.push(Found { icon: icon.look(), label: String::from(crate::fs::base_name(&path)), detail: place, action: FoundAction::File(path, is_dir) });
            }
            let text = String::from(word.trim());
            found.push(Found { icon: Icon::NetSurf.look(), label: alloc::format!("Search the web for \"{}\"", text), detail: String::from("NetSurf"), action: FoundAction::Web(text) });
        }
        self.start_found = found;
        self.start_search = word;
        self.start_pick = 0;
        self.mark_sheet(shadowed(self.start_rect()));
        self.hot = None; // แถวใต้เมาส์เปลี่ยนไปแล้ว
    }

    fn open_found(&mut self, i: usize) {
        let Some(action) = self.start_found.get(i).map(|f| f.action.clone()) else { return };
        self.start_open = false;
        match action {
            FoundAction::Menu(a) => self.activate(a),
            FoundAction::Page(p) => self.open_settings(p),
            FoundAction::File(path, true) => self.open_files(&path),
            FoundAction::File(path, false) => self.open_path(&path),
            FoundAction::Web(words) => self.open_browser(Some(words)),
        }
        self.mark_all();
    }

    // แป้นขณะเมนูแอปเปิดอยู่ ไปที่ช่องค้นหาทั้งหมด
    fn start_key(&mut self, key: Key) {
        let last = self.start_found.len().saturating_sub(1);
        match key {
            Key::Char('\n') => return self.open_found(self.start_pick),
            Key::Down | Key::Char('\t') => self.start_pick = if self.start_pick >= last { 0 } else { self.start_pick + 1 },
            Key::Up => self.start_pick = if self.start_pick == 0 { last } else { self.start_pick - 1 },
            Key::Char('\u{8}') => {
                let mut word = self.start_search.clone();
                word.pop();
                self.search_start(word);
            }
            Key::Char(ch) if !ch.is_control() && self.start_search.len() < 90 => {
                let mut word = self.start_search.clone();
                word.push(ch);
                self.search_start(word);
            }
            _ => return,
        }
        self.mark_sheet(self.start_rect());
    }

    fn draw_start(&self, c: &mut Canvas) {
        let m = self.start_rect();
        draw_panel(c, m);
        let s = Rect::new(m.x + 24, m.y + 18, m.w - 48, 34);
        c.blend_round(s, 8, crate::theme::FIELD.now(), 255);
        draw_magnifier(c, s.x + 12, s.y + 10, crate::theme::FIELD.now());
        let n = if self.start_search.is_empty() {
            c.draw_text(s.x + 38, s.y + 9, "Search apps, files and the web", TASKBAR_DIM.now());
            0
        } else {
            c.draw_text(s.x + 36, s.y + 9, &fit_text(&self.start_search, s.w - 60), TASKBAR_TEXT.now())
        };
        c.fill_rect(Rect::new(s.x + 36 + n, s.y + 8, 1, 18), TASKBAR_TEXT.now());
        let items = self.start_items();
        for (r, target) in self.start_targets() {
            let hover = self.hot == Some(r);
            let picked = target == StartTarget::Found(self.start_pick);
            if hover || picked {
                c.blend_round(r, 8, HOVER_DARK.now(), if picked { 38 } else { 24 });
            }
            match target {
                StartTarget::Found(i) => {
                    let f = &self.start_found[i];
                    draw_icon(c, r.x + 8, r.y + 5, 28, f.icon);
                    let side = text_width(&f.detail);
                    c.draw_text(r.x + 48, r.y + 11, &fit_text(&f.label, r.w - 48 - side - 30), TASKBAR_TEXT.now());
                    c.draw_text(r.right() - 12 - side, r.y + 11, &f.detail, TASKBAR_DIM.now());
                }
                StartTarget::App(i) => {
                    let (label, action) = items[i];
                    let label = &*fit_text(label, r.w - 2);
                    draw_icon(c, r.x + (r.w - 44) / 2, r.y + 8, 44, action_icon(action));
                    c.draw_text(r.x + (r.w - text_width(label)) / 2, r.y + 58, label, TASKBAR_TEXT.now());
                }
                StartTarget::LogOut => {
                    // ประตู + ลูกศรออก
                    let (x, y) = (r.x + 10, r.y + 9);
                    c.stroke_rect(Rect::new(x, y, 9, 14), TASKBAR_TEXT.now());
                    c.fill_rect(Rect::new(x + 6, y + 6, 10, 2), TASKBAR_TEXT.now());
                    c.fill_rect(Rect::new(x + 13, y + 4, 2, 6), TASKBAR_TEXT.now());
                    c.draw_text(r.x + 34, r.y + 8, "Log out", TASKBAR_TEXT.now());
                }
                StartTarget::Restart | StartTarget::ShutDown => {
                    let label = if target == StartTarget::Restart { "Restart" } else { "Shut down" };
                    // ไอคอนปุ่มเปิด/ปิด: วงกลมกลวง + ขีดตั้ง
                    let (cx, cy) = (r.x + 16, r.y + r.h / 2);
                    c.fill_circle(cx, cy, 7, TASKBAR_TEXT.now());
                    c.fill_circle(cx, cy, 5, PANEL.now());
                    c.fill_rect(Rect::new(cx - 2, cy - 9, 5, 8), PANEL.now());
                    c.fill_rect(Rect::new(cx - 1, cy - 9, 2, 8), TASKBAR_TEXT.now());
                    c.draw_text(r.x + 30, r.y + 8, label, TASKBAR_TEXT.now());
                }
            }
        }
        // แถบล่าง: ผู้ใช้
        let y = m.bottom() - 48;
        c.blend_rect(Rect::new(m.x + 1, y, m.w - 2, 47), BLACK, if crate::theme::light() { 14 } else { 50 });
        c.fill_circle(m.x + 40, y + 24, 13, Rgb(90, 96, 112));
        c.draw_char(m.x + 36, y + 16, self.user.bytes().next().unwrap_or(b'?'), WHITE, None);
        c.draw_text(m.x + 62, y + 16, &self.user, TASKBAR_TEXT.now());
    }

    // ---------- เมนูเน็ต ----------

    fn net_menu_rect(&self) -> Rect {
        let net = self.target_rect(Target::Net);
        let h = NET_MENU_ACTIONS_TOP + 2 * MENU_ITEM_HEIGHT + 8;
        Rect::new((net.right() - 270).max(0), BAR_H + 6, 270, h)
    }

    fn net_menu_items(&self) -> [Rect; 2] {
        let m = self.net_menu_rect();
        let item = |i: i32| Rect::new(m.x + 4, m.y + NET_MENU_ACTIONS_TOP + i * MENU_ITEM_HEIGHT, m.w - 8, MENU_ITEM_HEIGHT);
        [item(0), item(1)]
    }

    fn draw_net_menu(&self, c: &mut Canvas) {
        let menu = self.net_menu_rect();
        draw_panel(c, menu);
        let status = self.net_status;
        c.fill_circle(menu.x + 18, menu.y + 17, 5, net_color(status));
        c.draw_text(menu.x + 30, menu.y + 9, status.text(), TASKBAR_TEXT.now());
        let detail = match net::info() {
            Some(i) if status == net::Status::Ready => alloc::format!("{}  {}", i.card, i.main_address()),
            Some(i) => String::from(i.card),
            None => String::from("Wi-Fi is not supported"),
        };
        c.draw_text(menu.x + 14, menu.y + 29, &fit_text(&detail, menu.w - 28), TASKBAR_DIM.now());
        c.fill_rect(Rect::new(menu.x + 8, menu.y + NET_MENU_ACTIONS_TOP - 4, menu.w - 16, 1), PANEL_EDGE.now());
        let toggle = if net::enabled() { "Disconnect" } else { "Connect" };
        for (item, label) in self.net_menu_items().iter().zip([toggle, "Network settings"]) {
            // zip = จับคู่ตัวที่ i ของสองรายการ
            if self.hot == Some(*item) {
                c.blend_rect(*item, HOVER_DARK.now(), 24);
            }
            c.draw_text(item.x + 10, item.y + 7, label, TASKBAR_TEXT.now());
        }
    }

    // ---------- เมนูเสียง ----------

    fn sound_menu_rect(&self) -> Rect {
        let icon = self.target_rect(Target::Sound);
        Rect::new((icon.right() - 270).max(0), BAR_H + 6, 270, 146)
    }

    fn volume_slider(&self) -> Rect {
        let m = self.sound_menu_rect();
        Rect::new(m.x + 46, m.y + 62, 160, 8)
    }

    // 0 = ปุ่มลำโพง (ปิด/เปิดเสียง), 1 = เปิดหน้าตั้งค่า
    fn sound_menu_items(&self) -> [Rect; 2] {
        let m = self.sound_menu_rect();
        [Rect::new(m.x + 8, m.y + 52, 28, 28), Rect::new(m.x + 4, m.y + 108, m.w - 8, MENU_ITEM_HEIGHT)]
    }

    fn close_sound_menu(&mut self) {
        if self.sound_menu_open {
            self.sound_menu_open = false;
            self.mark_sheet(shadowed(self.sound_menu_rect()).union(self.target_rect(Target::Sound)));
        }
    }

    fn slide_volume(&mut self) {
        let s = self.volume_slider();
        let volume = ((self.pointer_x - s.x).clamp(0, s.w) * 100 / s.w) as u8;
        if volume != self.sound.volume || self.sound.muted {
            audio::set_volume(volume);
            self.sound_changed();
        }
    }

    fn change_volume(&mut self, by: i32, toggle_mute: bool) {
        if toggle_mute {
            audio::set_muted(!audio::muted());
        } else {
            audio::set_volume((audio::volume() as i32 + by).clamp(0, 100) as u8);
        }
        audio::save_settings();
        self.sound_changed();
    }

    fn sound_changed(&mut self) {
        self.sound = audio::info();
        self.mark_sheet(self.target_rect(Target::Sound));
        if self.sound_menu_open {
            self.mark_sheet(shadowed(self.sound_menu_rect()));
        }
    }

    fn draw_sound_menu(&self, c: &mut Canvas) {
        let menu = self.sound_menu_rect();
        draw_panel(c, menu);
        let card = if self.sound.card.is_empty() { "No sound card" } else { &self.sound.card };
        c.draw_text(menu.x + 14, menu.y + 9, &fit_text(card, menu.w - 28), TASKBAR_TEXT.now());
        let outputs: Vec<&str> = self.sound.outputs.iter().filter(|o| o.2).map(|o| o.0).collect();
        c.draw_text(menu.x + 14, menu.y + 29, &fit_text(&outputs.join(" + "), menu.w - 28), TASKBAR_DIM.now());
        let [mute, settings] = self.sound_menu_items();
        if self.hot == Some(mute) {
            c.blend_rect(mute, HOVER_DARK.now(), 24);
        }
        draw_speaker(c, mute.x + 4, mute.y + 6, &self.sound);
        let s = self.volume_slider();
        draw_slider(c, s, self.sound.volume, self.sound.muted);
        let text = alloc::format!("{}%", self.sound.volume);
        c.draw_text(menu.right() - 14 - text_width(&text), s.y - 4, &text, TASKBAR_TEXT.now());
        c.fill_rect(Rect::new(menu.x + 8, settings.y - 6, menu.w - 16, 1), PANEL_EDGE.now());
        if self.hot == Some(settings) {
            c.blend_rect(settings, HOVER_DARK.now(), 24);
        }
        c.draw_text(settings.x + 10, settings.y + 7, "Sound settings", TASKBAR_TEXT.now());
    }

    fn toast_rect(&self) -> Rect {
        let w = self.toast.as_ref().map(|(t, _)| text_width(t)).unwrap_or(0).max(text_width("Notification")) + 40;
        Rect::new(self.width - w - 14, BAR_H + 10, w, 60) // แจ้งเตือนมุมขวาบนแบบ Mac
    }

    // ---------- Alt+Tab ----------

    fn switcher_rect(&self) -> Rect {
        let n = self.switcher.as_ref().map(|(l, _)| l.len()).unwrap_or(0) as i32;
        let w = (n * 168 + 24).min(self.width - 40);
        let work = self.work();
        Rect::new((self.width - w) / 2, work.y + (work.h - 150) / 2, w, 150)
    }

    fn draw_switcher(&self, c: &mut Canvas) {
        let Some((list, selected)) = &self.switcher else { return };
        let r = self.switcher_rect();
        draw_panel(c, r);
        let fits = ((r.w - 24) / 168) as usize;
        // เลือกตัวที่เกินจอ: เลื่อนรายการให้ตัวที่เลือกยังเห็น
        let first = selected.saturating_sub(fits.saturating_sub(1));
        for (i, &slot) in list.iter().enumerate().skip(first).take(fits) {
            let Some(win) = &self.windows[slot] else { continue };
            let item = Rect::new(r.x + 12 + (i - first) as i32 * 168, r.y + 12, 160, 126);
            if i == *selected {
                c.blend_rect(item, HOVER_DARK.now(), 30);
                c.stroke_rect(item, Rgb(76, 160, 255));
                c.stroke_rect(Rect::new(item.x + 1, item.y + 1, item.w - 2, item.h - 2), Rgb(76, 160, 255));
            }
            draw_icon(c, item.x + 52, item.y + 18, 56, win.kind.icon());
            let label = fit_text(&win.title, item.w - 12);
            c.draw_text(item.x + (item.w - text_width(&label)) / 2, item.y + 90, &label, TASKBAR_TEXT.now());
        }
    }
}

// ---------- ไอคอนบน desktop + เมนูคลิกขวา ----------
// impl ของ type เดียวกันแยกเป็นหลายก้อนได้ (ช่วยแบ่งโค้ดเป็นหมวด)
impl Desktop {
    fn icon_rows(&self) -> i32 {
        ((self.work().h - ICON_MARGIN) / ICON_H).max(1)
    }

    // กรอบของช่อง (คอลัมน์ 0 = ชิดขวาสุด เหมือนไอคอนบน Mac)
    fn cell_rect(&self, col: i32, row: i32) -> Rect {
        let work = self.work();
        Rect::new(self.width - ICON_MARGIN - (col + 1) * ICON_W + 2, work.y + ICON_MARGIN + row * ICON_H, ICON_W - 4, ICON_H - 4)
    }

    // ช่องที่ (x, y) ตกอยู่ (ใช้ตอนวางไอคอนที่ลากมา)
    fn cell_at(&self, x: i32, y: i32) -> (i32, i32) {
        let cols = ((self.width - ICON_MARGIN) / ICON_W).max(1);
        // div_euclid = หารปัดลงเสมอ (ติดลบก็ปัดลง ต่างจาก / ที่ปัดเข้าหาศูนย์)
        let col = (self.width - ICON_MARGIN - x).div_euclid(ICON_W).clamp(0, cols - 1);
        let row = (y - self.work().y - ICON_MARGIN).div_euclid(ICON_H).clamp(0, self.icon_rows() - 1);
        (col, row)
    }

    fn icon_rect(&self, i: usize) -> Rect {
        let icon = &self.icons[i];
        self.cell_rect(icon.col, icon.row)
    }

    // พื้นที่ที่ไอคอนวาดทับได้จริง (พื้นสีน้ำเงินใต้ชื่อ/กล่องเปลี่ยนชื่อ ล้นช่องออกไปนิด) ใช้ตอนสั่งวาดใหม่
    fn icon_area(&self, i: usize) -> Rect {
        icon_paint_area(self.icon_rect(i))
    }

    fn icon_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.icons.len()).find(|&i| self.icon_rect(i).contains(x, y))
    }

    fn find_icon(&self, name: &str) -> Option<usize> {
        self.icons.iter().position(|icon| icon.name == name)
    }

    fn cell_taken(&self, col: i32, row: i32) -> bool {
        self.icons.iter().any(|icon| icon.col == col && icon.row == row)
    }

    // ช่องว่างช่องแรก: ไล่ลงทีละแถว เต็มคอลัมน์แล้วไปคอลัมน์ถัดไปทางซ้าย
    fn free_cell(&self) -> (i32, i32) {
        let rows = self.icon_rows();
        let mut n = 0;
        loop {
            let (col, row) = (n / rows, n % rows);
            if !self.cell_taken(col, row) {
                return (col, row);
            }
            n += 1;
        }
    }

    // ทำให้ไอคอนตรงกับไฟล์จริง: ไฟล์ที่หายไปเอาไอคอนออก ไฟล์ใหม่ลงช่องว่าง ไอคอนเดิมอยู่ที่เดิม
    fn sync_icons(&mut self) {
        let bin = crate::fs::join(&self.home, crate::fs::TRASH);
        let trash_was_full = self.trash_full;
        let (version, entries) = {
            let fs = FS.lock();
            // จำไว้ตอนนี้ ไม่ถามตอนวาด: การวาดเกิดพร้อมกันหลายคอร์ ต้องเห็นคำตอบเดียวกัน
            self.trash_full = fs.list_dir(&bin).iter().any(|e| !crate::fs::is_hidden(&e.name));
            // ของในบ้านของผู้ใช้ (ไฟล์ + โฟลเดอร์) ยกเว้นไฟล์ตั้งค่า
            let entries: Vec<crate::fs::Entry> = fs.list_dir(&self.home).into_iter().filter(|e| !crate::fs::is_hidden(&e.name)).collect();
            (fs.version(), entries)
        }; // ปลดล็อก FS ตรงนี้
        crate::linux_apps::refresh();
        let installed: Vec<(u16, AppInfo)> = apps::installed().into_iter().filter(|a| !a.tools).map(|a| (apps::register(&a), a)).collect();
        // เนื้อไฟล์เปลี่ยนแต่ชื่อเหมือนเดิมหมด (เช่นกำลังดาวน์โหลด): ไอคอน เมนู และการคลิกที่ค้างอยู่ไม่ต้องยุ่ง
        // วาดใหม่เฉพาะหน้าต่าง Files (ขนาดไฟล์เปลี่ยน) ไม่ใช่ทั้งจอ
        let same = entries.len() == self.icons.len() && entries.iter().all(|e| self.icons.iter().any(|i| i.name == e.name && i.is_dir == e.is_dir));
        if same && self.trash_full == trash_was_full && installed == self.apps {
            self.fs_version = version;
            let mut changed = NO_RECT;
            for win in self.windows.iter_mut().flatten() {
                match &mut win.app {
                    App::Files(f) => {
                        f.refresh();
                        win.title = f.title();
                    }
                    App::Store(s) => s.files_changed(), // ชุดคำสั่งที่ติดตั้งไม่มีไอคอน
                    _ => continue,
                }
                if !win.minimized {
                    changed = changed.union(win.area());
                }
            }
            self.mark(changed);
            return;
        }
        self.close_menu(); // เลขไอคอนในเมนูอาจไม่ตรงแล้ว
        let names: Vec<&String> = entries.iter().map(|e| &e.name).collect();
        let saved = saved_positions(&self.home);
        self.fs_version = version;
        // จำ "ชื่อ" ที่เลือก/กำลังเปลี่ยนชื่อไว้ เพราะเลขลำดับอาจเลื่อนหลังลบไอคอน
        let selected = self.selected_icon.and_then(|i| self.icons.get(i)).map(|icon| icon.name.clone());
        let renaming = self.renaming.take().and_then(|(i, text)| self.icons.get(i).map(|icon| (icon.name.clone(), text)));
        self.icons.retain(|icon| names.contains(&&icon.name));
        self.chosen_icons.retain(|n| names.contains(&n));
        let mut added = false;
        for crate::fs::Entry { name, is_dir, .. } in entries {
            if let Some(i) = self.find_icon(&name) {
                self.icons[i].is_dir = is_dir; // ลบไฟล์แล้วสร้างโฟลเดอร์ชื่อเดิม = รูปเปลี่ยน
            } else {
                // เคยจำตำแหน่งไว้ (และช่องยังว่าง) = กลับไปที่เดิม ไม่งั้นช่องว่างช่องแรก
                let remembered = saved.iter().find(|(n, ..)| *n == name).map(|&(_, c, r)| (c, r));
                let (col, row) = match remembered {
                    Some((c, r)) if !self.cell_taken(c, r) && r < self.icon_rows() => (c, r),
                    _ => self.free_cell(),
                };
                self.icons.push(DesktopIcon { name, col, row, is_dir });
                added = true;
            }
        }
        if added {
            self.save_icons();
        }
        self.selected_icon = selected.and_then(|n| self.find_icon(&n));
        self.renaming = renaming.and_then(|(n, text)| self.find_icon(&n).map(|i| (i, text)));
        self.last_icon_click = None;
        self.apps = installed;
        self.refresh_pins();
        for win in self.windows.iter_mut().flatten() {
            if let App::Store(s) = &mut win.app {
                s.files_changed();
            }
        }
        // แอป Files ทุกหน้าต่างอ่านรายการใหม่ (ที่นี่ = ทุกครั้งที่ระบบไฟล์เปลี่ยน ไม่ว่าใครเป็นคนเปลี่ยน)
        for win in self.windows.iter_mut().flatten() {
            if let App::Files(f) = &mut win.app {
                f.refresh();
                win.title = f.title(); // โฟลเดอร์ที่ดูอยู่หายไป = กลับไป Home ชื่อหน้าต่างเปลี่ยน
            }
        }
        self.mark(self.work());
        self.mark_sheet(self.dock_area()); // จำนวนไอคอนใน Dock อาจเปลี่ยน, ถังขยะใน Dock อาจเปลี่ยนรูป (ว่าง/มีของ)
    }

    // เรียงชื่อตามตัวอักษร แล้ววางใหม่ตั้งแต่ช่องแรก
    fn sort_icons(&mut self) {
        let selected = self.selected_icon.map(|i| self.icons[i].name.clone());
        self.renaming = None;
        self.icons.sort_by(|a, b| a.name.cmp(&b.name)); // sort_by = เรียงด้วยวิธีเทียบที่เราให้
        let rows = self.icon_rows();
        for (n, icon) in self.icons.iter_mut().enumerate() {
            icon.col = n as i32 / rows;
            icon.row = n as i32 % rows;
        }
        self.selected_icon = selected.and_then(|n| self.find_icon(&n));
        self.save_icons();
        self.mark(self.work());
    }

    // จำตำแหน่งไอคอนลง desktop.cfg (บรรทัดละ "col row ชื่อ") ให้รีบูตแล้วอยู่ที่เดิม
    // เขียนเฉพาะตอนเนื้อหาเปลี่ยน (ทุกครั้งที่เขียน FS เปลี่ยนรุ่น → desktop sync ใหม่ ไม่อยากให้วน)
    fn save_icons(&mut self) {
        let mut text = String::new();
        for icon in &self.icons {
            text.push_str(&alloc::format!("{} {} {}\n", icon.col, icon.row, icon.name));
        }
        let path = crate::fs::join(&self.home, DESKTOP_CFG);
        let mut fs = FS.lock();
        if fs.read(&path).map_or(true, |old| old.as_slice() != text.as_bytes()) {
            let _ = fs.write(&path, text.as_bytes(), false);
        }
    }

    // ปล่อยไอคอนที่ลากมา: ลงช่องใต้เมาส์ ถ้ามีไอคอนอื่นอยู่ก็สลับที่กัน
    fn drop_icon(&mut self, index: usize, ghost: Rect) {
        if index >= self.icons.len() {
            return;
        }
        let (col, row) = self.cell_at(ghost.x + ghost.w / 2, ghost.y + ghost.h / 2);
        // วางบนไอคอนโฟลเดอร์ (ที่ไม่ใช่ตัวเอง) = ย้ายเข้าไปในโฟลเดอร์นั้น
        if let Some(target) = self.icons.iter().position(|icon| icon.col == col && icon.row == row) {
            if target != index && self.icons[target].is_dir {
                let (Some(path), Some(folder)) = (self.icon_path(index), self.icon_path(target)) else { return };
                self.move_into(&path, &folder);
                self.mark(self.work());
                return; // ไอคอนหายจาก desktop ตอน sync_icons ใน tick ถัดไป
            }
        }
        let old = (self.icons[index].col, self.icons[index].row);
        if let Some(other) = self.icons.iter().position(|icon| icon.col == col && icon.row == row) {
            self.icons[other].col = old.0;
            self.icons[other].row = old.1;
        }
        self.icons[index].col = col;
        self.icons[index].row = row;
        self.save_icons();
        self.mark(self.work());
    }

    fn select_icon(&mut self, selected: Option<usize>) {
        if selected == self.selected_icon {
            return;
        }
        if let Some(i) = self.selected_icon {
            self.mark(self.icon_area(i));
        }
        if let Some(i) = selected {
            self.mark(self.icon_area(i));
        }
        self.selected_icon = selected;
    }

    // ผู้ใช้คลิกพื้นหลัง: หน้าต่างทุกบานกลายเป็นไม่ active (แถบชื่อจาง)
    fn focus_desktop(&mut self) {
        if !self.desktop_focus {
            self.desktop_focus = true;
            self.mark_all();
        }
    }

    // คลิกซ้ายบนพื้นหลัง: โดนไอคอน = เลือก (ดับเบิลคลิก = เปิด, กดค้างลาก = ย้าย), ที่ว่าง = ยกเลิกการเลือก
    fn click_desktop(&mut self, x: i32, y: i32) {
        self.focus_desktop();
        let hit = self.icon_at(x, y);
        if let (true, Some(i)) = (crate::keyboard::ctrl_held(), hit) {
            // Ctrl+คลิก = เพิ่ม/เอาออกจากกลุ่ม (ตัวที่เลือกอยู่เดิมก็เข้ากลุ่มด้วย)
            let mut names = self.chosen_icons.clone();
            if let Some(name) = self.selected_icon.and_then(|j| self.icons.get(j)).map(|icon| icon.name.clone()) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            let name = self.icons[i].name.clone();
            match names.iter().position(|n| *n == name) {
                Some(k) => {
                    names.remove(k);
                    self.select_icon(None);
                }
                None => {
                    names.push(name);
                    self.select_icon(Some(i));
                }
            }
            self.set_chosen(names);
            self.last_icon_click = None;
            return;
        }
        let in_group = hit.map_or(false, |i| self.chosen_icons.len() > 1 && self.chosen_icons.contains(&self.icons[i].name));
        if !in_group {
            // คลิกธรรมดา = เลือกตัวเดียว (คลิกตัวในกลุ่ม = คงกลุ่มไว้ เผื่อลากทั้งกลุ่ม)
            let names = hit.map(|i| vec![self.icons[i].name.clone()]).unwrap_or_default();
            self.set_chosen(names);
        }
        self.select_icon(hit);
        let Some(i) = hit else {
            self.last_icon_click = None;
            // พื้นที่ว่าง: เริ่มลากกรอบเลือก
            self.drag = Some(Drag::Band { start_x: x, start_y: y, rect: NO_RECT });
            return;
        };
        let now = crate::pic::ticks();
        if matches!(self.last_icon_click, Some((j, t)) if j == i && now - t <= DOUBLE_CLICK_TICKS) {
            self.last_icon_click = None;
            self.open_icon(i);
            return;
        }
        self.last_icon_click = Some((i, now));
        let r = self.icon_rect(i);
        self.drag = Some(Drag::Icon { index: i, offset_x: x - r.x, offset_y: y - r.y, start_x: x, start_y: y, ghost: NO_RECT });
    }

    // เปิดไฟล์: หน้าเว็บ (.html) เปิดใน NetSurf ที่เหลือเปิดใน Text Editor
    fn open_icon(&mut self, i: usize) {
        let Some(path) = self.icon_path(i) else { return };
        if self.icons[i].is_dir {
            self.open_files(&path); // โฟลเดอร์ = เปิดแอป Files ข้างใน
        } else {
            self.open_path(&path);
        }
    }

    fn delete_icon(&mut self, i: usize) {
        let names = self.icon_group(i);
        self.trash_paths(&names);
        self.selected_icon = None;
        self.chosen_icons.clear();
        self.sync_icons();
    }

    fn chosen_paths(&self) -> Vec<String> {
        self.chosen_icons.iter().map(|n| crate::fs::join(&self.home, n)).collect()
    }

    // path เต็มของไอคอนนี้ + ทุกตัวที่เลือกไว้ด้วยกัน (ถ้าไอคอนนี้อยู่ในกลุ่ม) ไม่งั้นแค่ตัวนี้
    fn icon_group(&self, i: usize) -> Vec<String> {
        let Some(name) = self.icons.get(i).map(|icon| icon.name.clone()) else { return Vec::new() };
        if self.chosen_icons.len() > 1 && self.chosen_icons.contains(&name) { self.chosen_paths() } else { vec![crate::fs::join(&self.home, &name)] }
    }

    fn icon_chosen(&self, i: usize) -> bool {
        self.selected_icon == Some(i) || self.icons.get(i).map_or(false, |icon| self.chosen_icons.contains(&icon.name))
    }

    // เลือกไอคอนชุดใหม่ (ทั้งกลุ่ม) วาดใหม่เฉพาะไอคอนที่สถานะเปลี่ยน
    fn set_chosen(&mut self, names: Vec<String>) {
        for i in 0..self.icons.len() {
            let before = self.chosen_icons.contains(&self.icons[i].name);
            let after = names.contains(&self.icons[i].name);
            if before != after {
                self.mark(self.icon_area(i));
            }
        }
        self.chosen_icons = names;
    }

    // ทิ้งหลายอย่างลงถังขยะ แจ้งผลครั้งเดียว
    fn trash_paths(&mut self, paths: &[String]) {
        let mut done = 0;
        let mut error = None;
        let bin = users::trash_dir();
        for path in paths {
            // ดิสก์ USB (/mnt) ไม่มีถังขยะ: ลบจริง
            let result = if crate::fs::is_mounted(path) { crate::fs::remove_tree_any(path).map(|_| String::new()) } else { FS.lock().trash(path, &bin) };
            match result {
                Ok(_) => done += 1,
                Err(e) => error = Some(alloc::format!("Can't delete {}: {}", crate::fs::base_name(path), e)),
            }
        }
        let what = if done == 1 && paths.len() == 1 { String::from(crate::fs::base_name(&paths[0])) } else { files::items_text(done) };
        self.show_toast(error.unwrap_or_else(|| alloc::format!("Moved {} to the Trash", what)));
    }

    // วางของจาก clipboard ลงโฟลเดอร์ dir: Copy = ก๊อปใหม่ (ชื่อชนได้ -2), Cut = ย้าย (แล้วล้าง clipboard)
    fn paste_into(&mut self, dir: &str) {
        let Some((list, cut)) = self.clipboard.clone() else { return };
        // ข้ามดิสก์ (RAM ↔ USB): ก๊อปข้อมูลจริง ทำในงานเบื้องหลัง
        if list.iter().any(|from| crate::fs::cross_disk(from, dir)) {
            self.transfer(&list, dir, cut);
            if cut {
                self.clipboard = None;
            }
            return;
        }
        let mut later: Vec<String> = Vec::new();
        for from in &list {
            let name = String::from(crate::fs::base_name(from));
            let big = !cut && crate::fs::size_of(from) > crate::fs::QUICK;
            let result = {
                let mut fs = FS.lock();
                if cut && crate::fs::parent(from) == dir {
                    Ok(()) // ย้ายไปที่เดิม ไม่ต้องทำอะไร
                } else {
                    let to = fs.free_name(dir, &name);
                    if crate::fs::is_mounted(from) {
                        // ภายในดิสก์ USB เดียวกัน
                        drop(fs);
                        if cut { crate::fs::rename_any(from, &to) } else { crate::fs::copy_any(from, &to).map(|_| ()) }
                    } else if cut {
                        fs.rename(from, &to)
                    } else if big {
                        later.push(from.clone()); // ใหญ่: ก๊อปในงานเบื้องหลัง
                        Ok(())
                    } else {
                        fs.copy(from, &to)
                    }
                }
            };
            if let Err(e) = result {
                self.show_toast(alloc::format!("Can't paste {}: {}", name, e));
            }
        }
        self.transfer(&later, dir, false);
        if cut {
            self.clipboard = None; // ย้ายแล้ว ของเดิมไม่อยู่ที่นั่นแล้ว
        }
    }

    // ก๊อป/ย้ายข้ามดิสก์ (RAM ↔ USB) ในงานเบื้องหลัง "copy": หน้าจอไม่ค้างระหว่างรอดิสก์
    // เสร็จแล้ว FS.version เปลี่ยน หน้าต่าง Files ทุกบานวาดใหม่เอง
    fn transfer(&mut self, paths: &[String], dir: &str, cut: bool) {
        let mut jobs: Vec<(String, String)> = Vec::new();
        for path in paths {
            if path == dir || dir.starts_with(&alloc::format!("{}/", path)) || dir == crate::fs::MOUNT_DIR {
                continue;
            }
            let to = FS.lock().free_name(dir, crate::fs::base_name(path));
            jobs.push((path.clone(), to));
        }
        if jobs.is_empty() {
            return;
        }
        let count = jobs.len();
        let spawned = crate::tasks::spawn("copy", true, move || {
            for (from, to) in &jobs {
                let result = crate::fs::copy_any(from, to).and_then(|n| if cut { crate::fs::remove_tree_any(from).map(|_| n) } else { Ok(n) });
                if let Err(e) = result {
                    crate::downloads::tell(alloc::format!("Can't {} {}: {}", if cut { "move" } else { "copy" }, crate::fs::base_name(from), e));
                    return String::new();
                }
            }
            crate::downloads::tell(alloc::format!("{} {}", if cut { "Moved" } else { "Copied" }, files::items_text(count)));
            String::new()
        });
        match spawned {
            Some(task) => {
                crate::tasks::release(task); // ไม่มีใครรอผล จบแล้วล้างเอง (detach = สั่งหยุดด้วย: เคยทำให้ก๊อปจากแฟลชไดรฟ์ไม่สำเร็จเงียบ ๆ)
                let verb = if cut { "Moving" } else { "Copying" };
                let place = self.place_name(dir);
                self.show_toast(alloc::format!("{} {} to {}...", verb, files::items_text(count), place));
            }
            None => self.show_toast(String::from("Too many tasks running")),
        }
    }

    // ย้ายหลายอย่าง (ลากทั้งกลุ่ม) แจ้งผลครั้งเดียวถ้ามากกว่าหนึ่ง
    fn move_all_into(&mut self, paths: &[String], dir: &str) {
        if crate::fs::in_trash(dir) {
            self.trash_paths(paths);
            return;
        }
        if paths.iter().any(|p| crate::fs::cross_disk(p, dir)) {
            self.transfer(paths, dir, true);
            return;
        }
        if paths.len() == 1 {
            self.move_into(&paths[0], dir);
            return;
        }
        let mut moved = 0;
        for path in paths {
            if crate::fs::parent(path) == dir || path == dir || dir.starts_with(&alloc::format!("{}/", path)) {
                continue; // ที่เดิม หรือย้ายโฟลเดอร์เข้าไปในตัวเอง
            }
            let to = FS.lock().free_name(dir, crate::fs::base_name(path));
            match crate::fs::rename_any(path, &to) {
                Ok(()) => moved += 1,
                Err(e) => self.show_toast(alloc::format!("Can't move {}: {}", crate::fs::base_name(path), e)),
            }
        }
        if moved > 0 {
            let place = self.place_name(dir);
            self.show_toast(alloc::format!("Moved {} to {}", files::items_text(moved), place));
        }
    }

    // ย้าย path ไปไว้ในโฟลเดอร์ dir (ใช้ตอนลากวาง)
    fn move_into(&mut self, path: &str, dir: &str) {
        if crate::fs::parent(path) == dir || path == dir {
            return; // ปล่อยที่เดิม
        }
        let name = String::from(crate::fs::base_name(path));
        if crate::fs::cross_disk(path, dir) && !crate::fs::in_trash(dir) {
            self.transfer(&[String::from(path)], dir, true);
            return;
        }
        let result = if crate::fs::in_trash(dir) {
            if crate::fs::is_mounted(path) { crate::fs::remove_tree_any(path).map(|_| ()) } else { let bin = users::trash_dir(); FS.lock().trash(path, &bin).map(|_| ()) }
        } else {
            let to = FS.lock().free_name(dir, &name);
            crate::fs::rename_any(path, &to)
        };
        let place = if crate::fs::in_trash(dir) { String::from("the Trash") } else { self.place_name(dir) };
        match result {
            Ok(()) => self.show_toast(alloc::format!("Moved {} to {}", name, place)),
            Err(e) => self.show_toast(alloc::format!("Can't move {}: {}", name, e)),
        }
    }

    // สร้างไฟล์ข้อความเปล่าหรือโฟลเดอร์ วางตรงจุดที่คลิกขวา แล้วให้พิมพ์ชื่อทันที (แบบ Windows/Mac)
    fn new_item(&mut self, x: i32, y: i32, folder: bool) {
        let (base, ext) = if folder { ("folder", "") } else { ("new", ".txt") };
        // (1..) = นับ 1, 2, 3, ... ไม่รู้จบ แล้ว find เอาชื่อแรกที่ยังไม่มีใครใช้
        let name = (1..)
            .map(|n| if n == 1 { alloc::format!("{}{}", base, ext) } else { alloc::format!("{}{}{}", base, n, ext) })
            .find(|n| !FS.lock().exists(&crate::fs::join(&self.home, n)))
            .unwrap_or_default();
        let path = crate::fs::join(&self.home, &name);
        let result = if folder { FS.lock().mkdir(&path) } else { FS.lock().create(&path).map(|_| ()) };
        if let Err(e) = result {
            self.show_toast(alloc::format!("Can't create file: {}", e));
            return;
        }
        self.sync_icons();
        let Some(i) = self.find_icon(&name) else { return };
        let (col, row) = self.cell_at(x, y);
        if !self.cell_taken(col, row) {
            self.icons[i].col = col;
            self.icons[i].row = row;
            self.save_icons();
        }
        self.focus_desktop();
        self.select_icon(Some(i));
        self.start_rename(i);
    }

    // ---------- เปลี่ยนชื่อ ----------

    // กล่องพิมพ์ชื่อใต้ไอคอน (กว้างกว่าช่องนิดหน่อย)
    fn rename_box(&self, i: usize) -> Rect {
        let r = self.icon_rect(i);
        Rect::new(r.x - 14, r.y + 50, r.w + 28, 20)
    }

    fn rename_rect(&self, i: usize) -> Rect {
        self.rename_box(i)
    }

    fn start_rename(&mut self, i: usize) {
        let Some(name) = self.icons.get(i).map(|icon| icon.name.clone()) else { return };
        self.renaming = Some((i, name));
        self.rename_fresh = true;
        self.mark(self.icon_area(i));
    }

    // แป้นระหว่างพิมพ์ชื่อ คืน true = ใช้แป้นนี้แล้ว (ไม่ต้องส่งต่อ)
    fn rename_key(&mut self, key: Key) -> bool {
        let Some((i, _)) = &self.renaming else { return false };
        let i = *i;
        self.mark(self.icon_area(i));
        // แป้นแรกหลังเริ่มเปลี่ยนชื่อ: พิมพ์ตัวอักษร/Backspace = ลบชื่อเดิมทั้งหมดก่อน, ลูกศร = ยกเลิกการเลือก
        let fresh = core::mem::replace(&mut self.rename_fresh, false);
        if fresh && matches!(key, Key::Char(c) if c != '\n') {
            if let Some((_, text)) = &mut self.renaming {
                text.clear();
            }
            if key == Key::Char('\u{8}') {
                return true;
            }
        }
        match key {
            Key::Char('\n') => self.commit_rename(),
            Key::Escape => self.renaming = None, // ยกเลิก ชื่อเดิม
            Key::Char('\u{8}') => {
                if let Some((_, text)) = &mut self.renaming {
                    text.pop(); // ลบตัวท้าย
                }
            }
            Key::Char(c) if !c.is_control() && !c.is_whitespace() && c != '/' && c != '>' => {
                if let Some((_, text)) = &mut self.renaming {
                    // ชื่อยาวได้จำกัดเป็นไบต์ (ไทยตัวละ 3 ไบต์) len_utf8 = ตัวนี้กินกี่ไบต์
                    if text.len() + c.len_utf8() <= crate::fs::MAX_NAME {
                        text.push(c);
                    }
                }
            }
            // แป้นของตัวจัดการหน้าต่าง (Alt+Tab, Win ...): ใช้ชื่อที่พิมพ์ไว้ แล้วให้แป้นทำงานต่อ
            Key::AltTab(_) | Key::AltReleased | Key::AltF4 | Key::Super | Key::SuperArrow(_) => {
                self.commit_rename();
                return false;
            }
            _ => {} // แป้นอื่น (ลูกศร, Ctrl ...) ไม่ทำอะไร
        }
        true
    }

    fn commit_rename(&mut self) {
        let Some((i, text)) = self.renaming.take() else { return };
        if i >= self.icons.len() {
            return;
        }
        self.mark(self.icon_area(i));
        let old = self.icons[i].name.clone();
        if text == old || text.is_empty() {
            return;
        }
        let result = FS.lock().rename(&crate::fs::join(&self.home, &old), &crate::fs::join(&self.home, &text));
        match result {
            Ok(()) => {
                self.icons[i].name = text; // เปลี่ยนชื่อไอคอนเลย จะได้อยู่ช่องเดิม
                self.sync_icons();
                self.save_icons();
            }
            Err(e) => self.show_toast(alloc::format!("Can't rename: {}", e)),
        }
    }

    // ---------- เมนูคลิกขวา ----------

    fn open_menu(&mut self, x: i32, y: i32, items: Vec<MenuItem>) {
        self.close_menu();
        self.menu = Some(ContextMenu { x, y, items, pick: None });
        self.mark_sheet(shadowed(self.menu_rect()));
    }

    fn close_menu(&mut self) {
        if self.menu.is_some() {
            self.mark_sheet(shadowed(self.menu_rect()));
            self.menu = None;
            if self.bar_menu.take().is_some() {
                self.mark_sheet(Rect::new(0, 0, self.width / 2, BAR_H));
            }
        }
    }

    // กรอบเมนู: กางลงขวาจากจุดคลิก ล้นจอก็พลิกไปซ้าย/ขึ้นบน
    fn menu_rect(&self) -> Rect {
        let Some(m) = &self.menu else { return NO_RECT };
        // sum::<i32>() = รวมเลขทั้งหมด (บอกชนิดผลรวมใน <>)
        let h = m.items.iter().map(|it| if it.cmd == MenuCmd::Separator { SEP_H } else { CTX_ITEM_H }).sum::<i32>() + 8;
        let screen = self.monitor(self.monitor_at(m.x));
        let x = if m.x + MENU_W > screen.right() { (m.x - MENU_W).max(screen.x) } else { m.x };
        let y = if m.y + h > screen.bottom() { (m.y - h).max(0) } else { m.y };
        Rect::new(x, y, MENU_W, h)
    }

    // กรอบของแต่ละรายการ + ลำดับในเมนู
    fn menu_targets(&self) -> Vec<(Rect, usize)> {
        let Some(m) = &self.menu else { return Vec::new() };
        let r = self.menu_rect();
        let mut y = r.y + 4;
        let mut out = Vec::new();
        for (i, it) in m.items.iter().enumerate() {
            let h = if it.cmd == MenuCmd::Separator { SEP_H } else { CTX_ITEM_H };
            out.push((Rect::new(r.x + 4, y, r.w - 8, h), i));
            y += h;
        }
        out
    }

    // ทำตามคำสั่งในเมนู (x, y) = จุดที่คลิกขวาตอนเปิดเมนู
    fn run_menu(&mut self, cmd: MenuCmd, x: i32, y: i32) {
        match cmd {
            MenuCmd::Open(i) => self.open_icon(i),
            MenuCmd::OpenInBrowser(i) => {
                if let Some(path) = self.icon_path(i) {
                    self.open_browser(Some(file_url(&path)));
                }
            }
            MenuCmd::Rename(i) => self.start_rename(i),
            MenuCmd::Delete(i) => self.delete_icon(i),
            MenuCmd::Properties(i) => {
                if let Some(path) = self.icon_path(i) {
                    let info = { let fs = FS.lock(); fs.stat(&path).map(|e| (e, fs.count_in(&path))) };
                    if let Ok((e, inside)) = info {
                        self.show_toast(files::describe(&e, inside));
                    }
                }
            }
            MenuCmd::NewTextFile => self.new_item(x, y, false),
            MenuCmd::NewFolder => self.new_item(x, y, true),
            MenuCmd::Copy(i) | MenuCmd::Cut(i) => {
                let names = self.icon_group(i);
                if !names.is_empty() {
                    self.clipboard = Some((names, matches!(cmd, MenuCmd::Cut(_))));
                }
            }
            MenuCmd::Zip(i) => self.compress(self.icon_group(i)),
            MenuCmd::Unzip(i) => self.unzip(self.icon_group(i)),
            MenuCmd::FilesZip(slot) | MenuCmd::FilesUnzip(slot) => {
                let Some(Some(Window { app: App::Files(f), .. })) = self.windows.get(slot) else { return };
                let paths = f.chosen_paths();
                if matches!(cmd, MenuCmd::FilesZip(_)) { self.compress(paths) } else { self.unzip(paths) }
            }
            MenuCmd::Paste => {
                let home = self.home.clone();
                self.paste_into(&home);
            }
            MenuCmd::OpenTrash => self.open_trash(),
            MenuCmd::EmptyTrash => {
                let bin = users::trash_dir();
                FS.lock().empty_trash(&bin);
                self.show_toast(String::from("Trash emptied"));
            }
            MenuCmd::FilesCopy(slot) | MenuCmd::FilesCut(slot) | MenuCmd::FilesPaste(slot) => {
                let (paths, dir) = match self.windows.get(slot) {
                    Some(Some(Window { app: App::Files(f), .. })) => (f.chosen_paths(), f.dir.clone()),
                    _ => return,
                };
                match cmd {
                    MenuCmd::FilesPaste(_) => self.paste_into(&dir),
                    _ if !paths.is_empty() => self.clipboard = Some((paths, matches!(cmd, MenuCmd::FilesCut(_)))),
                    _ => {}
                }
            }
            MenuCmd::FilesOpen(slot)
            | MenuCmd::FilesRename(slot)
            | MenuCmd::FilesDelete(slot)
            | MenuCmd::FilesRestore(slot)
            | MenuCmd::FilesEmptyTrash(slot)
            | MenuCmd::FilesProperties(slot)
            | MenuCmd::FilesNewFolder(slot)
            | MenuCmd::FilesNewFile(slot) => {
                let mut action = None;
                if let Some(Some(win)) = self.windows.get_mut(slot) {
                    if let App::Files(f) = &mut win.app {
                        action = match cmd {
                            MenuCmd::FilesOpen(_) => f.open_selected(),
                            MenuCmd::FilesRename(_) => {
                                f.start_rename();
                                None
                            }
                            MenuCmd::FilesDelete(_) => f.delete_selected(),
                            MenuCmd::FilesRestore(_) => f.restore_selected(),
                            MenuCmd::FilesEmptyTrash(_) => f.empty_trash(),
                            MenuCmd::FilesProperties(_) => f.properties(),
                            MenuCmd::FilesNewFolder(_) => f.new_folder(),
                            _ => f.new_file(),
                        };
                        win.title = f.title();
                    }
                    self.mark_window(slot);
                }
                self.files_action(action);
            }
            MenuCmd::SortByName => self.sort_icons(),
            MenuCmd::Refresh => {
                self.sync_icons();
                self.mark_all();
            }
            MenuCmd::OpenTerminal => self.open(AppKind::Terminal),
            MenuCmd::NextWallpaper => self.activate(MenuAction::NextWallpaper),
            MenuCmd::UsePicture(i) => self.use_picture(self.icon_path(i)),
            MenuCmd::FilesUsePicture(slot) => {
                let path = if let Some(Some(Window { app: App::Files(f), .. })) = self.windows.get(slot) { f.selected_path() } else { None };
                self.use_picture(path);
            }
            MenuCmd::ViewerUsePicture(slot) => {
                let path = if let Some(Some(Window { app: App::Viewer(v), .. })) = self.windows.get(slot) { Some(String::from(v.path())) } else { None };
                self.use_picture(path);
            }
            MenuCmd::SwitchTheme => {
                crate::theme_choice::choose(!crate::theme::light());
                self.mark_all();
            }
            MenuCmd::Power(StartTarget::Restart) => crate::power::restart(),
            MenuCmd::Power(StartTarget::ShutDown) => crate::power::off(),
            MenuCmd::Power(StartTarget::LogOut) => self.log_out(),
            MenuCmd::Power(_) => {}
            MenuCmd::CancelDownload(id) => crate::downloads::cancel(id),
            MenuCmd::OpenDownloads => {
                let dir = crate::fs::join(&self.home, crate::downloads::FOLDER);
                self.open_files(&dir);
            }
            MenuCmd::About => self.open_settings(Page::About),
            MenuCmd::Restore(slot) => self.place(slot, Placement::Normal),
            MenuCmd::Minimize(slot) => self.minimize(slot),
            MenuCmd::Maximize(slot) => self.place(slot, Placement::Maximized),
            MenuCmd::Key(key) => self.key(key),
            MenuCmd::Program(id) => {
                if let Some(Window { app: App::User(u), .. }) = self.active_window().and_then(|s| self.windows[s].as_ref()) {
                    u.menu(id);
                }
            }
            MenuCmd::Close(slot) => self.close_safely(slot),
            MenuCmd::Focus(slot) => self.bring_to_front(slot),
            MenuCmd::NewWindow(kind) => self.open(kind),
            MenuCmd::Quit(kind) => {
                for slot in self.windows_of(kind) {
                    self.close_safely(slot);
                }
            }
            MenuCmd::DockAdd(kind) => {
                // บินจากเมนูแอปลงมาที่ช่องของมัน (มีใน Dock อยู่แล้วเพราะเปิดอยู่ = แค่เลื่อนที่)
                let from = if self.start_open { self.start_app_at(x, y).filter(|(k, _)| *k == kind).map(|(_, r)| r) } else { None };
                if self.dock_add(kind, None) {
                    self.fly(kind, from.unwrap_or(NO_RECT), Landing::Dock);
                }
            }
            MenuCmd::DockRemove(kind) => {
                let from = self.dock_icon_rect(kind);
                self.dock_remove(kind);
                if self.windows_of(kind).is_empty() {
                    self.fly(kind, from.unwrap_or(NO_RECT), Landing::Away);
                }
            }
            MenuCmd::Label | MenuCmd::Separator => {}
        }
    }

    fn draw_menu(&self, c: &mut Canvas) {
        let Some(m) = &self.menu else { return };
        draw_panel(c, self.menu_rect());
        for (r, i) in self.menu_targets() {
            let it = &m.items[i];
            if it.cmd == MenuCmd::Separator {
                c.fill_rect(Rect::new(r.x + 6, r.y + SEP_H / 2, r.w - 12, 1), PANEL_EDGE.now());
                continue;
            }
            if it.enabled && (self.hot == Some(r) || (self.hot.is_none() && m.pick == Some(i))) {
                c.blend_rect(r, ACCENT, 200); // รายการที่ชี้อยู่: แถบสีน้ำเงินแบบ Mac
            }
            let color = if it.enabled { TASKBAR_TEXT.now() } else { TASKBAR_DIM.now() };
            c.draw_text(r.x + 12, r.y + 6, &it.label, color);
            if !it.hint.is_empty() {
                c.draw_text(r.right() - 10 - text_width(&it.hint), r.y + 6, &it.hint, TASKBAR_DIM.now());
            }
        }
    }

    fn draw_icons(&self, c: &mut Canvas) {
        if self.work().intersect(c.clip()).is_empty() {
            return;
        }
        for (i, icon) in self.icons.iter().enumerate() {
            let r = self.icon_rect(i);
            if icon_paint_area(r).intersect(c.clip()).is_empty() {
                continue; // ไอคอนนี้ไม่อยู่ในส่วนที่ต้องวาด
            }
            // filter บน Option: เอาข้อความที่พิมพ์อยู่ถ้ากำลังเปลี่ยนชื่อไอคอนนี้
            let rename = self.renaming.as_ref().filter(|(j, _)| *j == i).map(|(_, t)| (t.as_str(), self.rename_fresh));
            draw_desktop_icon(c, r, icon, self.icon_chosen(i), self.hot == Some(r), rename);
        }
    }
}

fn icon_paint_area(r: Rect) -> Rect {
    Rect::new(r.x - 14, r.y, r.w + 28, r.h + 4)
}

// วาดไอคอนไฟล์หนึ่งตัว: รูปกระดาษ + ชื่อสองบรรทัดใต้รูป
// เลือกอยู่ = กรอบเทารอบรูป + ชื่อมีพื้นน้ำเงิน (แบบ Mac)
fn draw_desktop_icon(c: &mut Canvas, r: Rect, icon: &DesktopIcon, selected: bool, hot: bool, rename: Option<(&str, bool)>) {
    let name = icon.name.as_str();
    let pic = Rect::new(r.x + (r.w - 48) / 2, r.y + 2, 48, 46);
    if selected {
        blend_round(c, pic, BLACK, 80);
    } else if hot {
        blend_round(c, pic, WHITE, 36);
    }
    if icon.is_dir {
        Icon::Folder.draw(c, pic.x + 2, pic.y + 1, 44);
    } else {
        draw_file_icon(c, pic.x + 2, pic.y + 1, name);
    }

    if let Some((text, fresh)) = rename {
        // กล่องพิมพ์ชื่อ: พื้นขาว ตัวดำ + เคอร์เซอร์ ยาวเกินกล่องแสดงแค่ท้าย ๆ
        let b = Rect::new(r.x - 14, r.y + 50, r.w + 28, 20);
        c.fill_rect(b, WHITE);
        c.stroke_rect(b, ACCENT);
        let mut shown = text;
        while text_width(shown) > b.w - 10 {
            let mut chars = shown.chars();
            chars.next(); // ตัดตัวแรกทิ้ง
            shown = chars.as_str();
        }
        if fresh {
            // ทั้งชื่อถูกเลือก: พื้นสีฟ้า ตัวขาว (พิมพ์แล้วแทนทั้งหมด)
            c.fill_rect(Rect::new(b.x + 3, b.y + 2, text_width(shown) + 2, 16), ACCENT);
            c.draw_text(b.x + 4, b.y + 2, shown, WHITE);
        } else {
            c.draw_text(b.x + 4, b.y + 2, shown, PAGE_TEXT);
            c.fill_rect(Rect::new(b.x + 4 + text_width(shown), b.y + 2, 1, 16), PAGE_TEXT);
        }
        return;
    }
    for (n, line) in wrap_label(name, r.w - 4, 2).iter().enumerate() {
        let w = text_width(line);
        let (x, y) = (r.x + (r.w - w) / 2, r.y + 50 + n as i32 * 16);
        if selected {
            c.fill_rect(Rect::new(x - 3, y, w + 6, 16), ACCENT);
        } else {
            c.draw_text(x + 1, y + 1, line, BLACK); // เงาดำให้อ่านออกบนพื้นหลังทุกสี
        }
        c.draw_text(x, y, line, WHITE);
    }
}

fn draw_file_icon(c: &mut Canvas, x: i32, y: i32, name: &str) {
    file_icon(name).draw(c, x, y, 44);
}

// ไอคอนตามชนิดไฟล์ (ดูจากนามสกุล)
pub(crate) fn file_icon(name: &str) -> Icon {
    if crate::image::is_image_name(name) {
        Icon::Viewer
    } else if crate::music::is_music_name(name) {
        Icon::Music
    } else if crate::video::is_video_name(name) {
        Icon::Video
    } else if name.ends_with(".html") || name.ends_with(".htm") {
        Icon::Page
    } else if crate::archive::is_zip(name) {
        Icon::Zip
    } else {
        Icon::File
    }
}

// แว่นขยาย 14x14: วงแหวน + ด้าม (hole = สีพื้นข้างใต้)
pub(crate) fn draw_magnifier(c: &mut Canvas, x: i32, y: i32, hole: Rgb) {
    let color = crate::theme::DIM.now();
    c.blend_round(Rect::new(x, y, 12, 12), 6, color, 255);
    c.blend_round(Rect::new(x + 2, y + 2, 8, 8), 4, hole, 255);
    for i in 0..5 {
        c.fill_rect(Rect::new(x + 9 + i, y + 9 + i, 2, 2), color);
    }
}

// ตัดชื่อเป็นหลายบรรทัด กว้างไม่เกิน max_px บรรทัดสุดท้ายยาวเกินเติม ...
fn wrap_label(text: &str, max_px: i32, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = text;
    while !rest.is_empty() && lines.len() < max_lines {
        if lines.len() == max_lines - 1 {
            lines.push(fit_text(rest, max_px));
            break;
        }
        // char_indices = (ตำแหน่งไบต์, ตัวอักษร) ทีละตัว
        let mut end = 0;
        for (i, ch) in rest.char_indices() {
            let next = i + ch.len_utf8();
            if text_width(&rest[..next]) > max_px {
                break;
            }
            end = next;
        }
        if end == 0 {
            end = rest.chars().next().map_or(rest.len(), |ch| ch.len_utf8());
        }
        lines.push(String::from(&rest[..end]));
        rest = &rest[end..];
    }
    lines
}

fn blend_round(c: &mut Canvas, r: Rect, color: Rgb, alpha: u32) {
    c.blend_round(r, 7, color, alpha);
}

// ลำโพง 20x16 + คลื่นเสียงตามความดัง (ปิดเสียง/ไม่มีการ์ด = กากบาท)
fn draw_speaker(c: &mut Canvas, x: i32, y: i32, sound: &audio::Info) {
    let off = sound.muted || sound.volume == 0 || sound.card.is_empty();
    let color = if off { TASKBAR_DIM.now() } else { TASKBAR_TEXT.now() };
    c.fill_rect(Rect::new(x, y + 5, 4, 6), color);
    for i in 0..5 {
        c.fill_rect(Rect::new(x + 4 + i, y + 5 - i, 1, 6 + 2 * i), color);
    }
    if off {
        c.draw_char(x + 11, y, b'x', Rgb(235, 90, 80), None);
        return;
    }
    for wave in 0..1 + (sound.volume as i32 > 33) as i32 + (sound.volume as i32 > 66) as i32 {
        c.fill_rect(Rect::new(x + 11 + wave * 3, y + 5 - wave * 2, 1, 6 + wave * 4), color);
    }
}

pub(crate) fn draw_slider(c: &mut Canvas, r: Rect, percent: u8, dim: bool) {
    let at = r.w * percent.min(100) as i32 / 100;
    c.fill_rect(r, Rgb(150, 154, 166));
    c.fill_rect(Rect::new(r.x, r.y, at, r.h), if dim { Rgb(110, 114, 126) } else { ACCENT });
    c.fill_rect(Rect::new(r.x + at - 4, r.y - 5, 8, r.h + 10), BLACK);
    c.fill_rect(Rect::new(r.x + at - 3, r.y - 4, 6, r.h + 8), WHITE);
}

const NET_MENU_ACTIONS_TOP: i32 = 54; // รายการกดได้ในเมนูเน็ตเริ่มที่ y นี้ (เหนือขึ้นไปเป็นสถานะ)

fn net_color(s: net::Status) -> Rgb {
    match s {
        net::Status::Ready => Rgb(90, 200, 120),
        net::Status::NoAddress | net::Status::Starting => Rgb(240, 160, 60),
        net::Status::Disabled => Rgb(150, 150, 160),
        net::Status::NoCable | net::Status::NoCard => Rgb(235, 90, 80),
    }
}

// กรอบแผง + เงาที่ยื่นออกไป (ต้องวาดใหม่ทั้งหมดตอนแผงหาย ไม่งั้นเงาค้าง)
fn shadowed(r: Rect) -> Rect {
    Rect::new(r.x - 4, r.y - 2, r.w + 8, r.h + 10)
}

// แผงเข้มโปร่งแสงขอบบาง + เงา (เมนู Start, เมนูเน็ต, แจ้งเตือน, Alt+Tab)
fn draw_panel(c: &mut Canvas, r: Rect) {
    if GLASS.load(core::sync::atomic::Ordering::Relaxed) {
        c.blend_round(r, 12, PANEL_EDGE.now(), 150);
        c.blend_round(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), 11, PANEL.now(), if crate::theme::light() { 176 } else { 158 });
        return;
    }
    c.blend_round(Rect::new(r.x - 2, r.y + 2, r.w + 4, r.h + 3), 14, BLACK, 60);
    c.blend_round(r, 12, PANEL_EDGE.now(), 255);
    c.blend_round(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), 11, PANEL.now(), 255);
}

// ไอคอนแอป: สี่เหลี่ยมสี + ตัวอักษร (ขนาดใหญ่ใช้ตัวอักษรขยาย 2-3 เท่า)
// ส่วนที่ต้องวาดใหม่ของไอคอนที่ลอยอยู่ รวมป้ายข้างบน
fn held_area(r: Rect) -> Rect {
    if r.is_empty() { NO_RECT } else { Rect::new(r.x - 60, r.y - 34, r.w + 120, r.h + 38) }
}

// ไอคอนแอปขนาดใดก็ได้ (ภาพที่มีหลายขนาดย่อจากตัวใหญ่ให้นุ่ม)
fn draw_dock_icon(c: &mut Canvas, r: Rect, look: (Rgb, char)) {
    if r.w >= 8 && (r.w == DOCK_ICON || !art::draw_scaled(c, r.x, r.y, r.w, look.1)) {
        draw_icon(c, r.x, r.y, r.w, look);
    }
}

// ป้ายชื่อลอยเหนือไอคอนใน Dock
fn draw_tooltip(c: &mut Canvas, r: Rect, dock_y: i32, name: &str) {
    let w = text_width(name) + 16;
    let tip = Rect::new(r.x + r.w / 2 - w / 2, dock_y - 30, w, 24);
    blend_round(c, tip, PANEL.now(), 235);
    c.draw_text(tip.x + 8, tip.y + 4, name, TASKBAR_TEXT.now());
}

pub(crate) fn draw_icon(c: &mut Canvas, x: i32, y: i32, size: i32, (color, letter): (Rgb, char)) {
    if art::draw(c, x, y, size, letter) {
        return;
    }
    c.fill_rect(Rect::new(x + 1, y, size - 2, size), color);
    c.fill_rect(Rect::new(x, y + 1, size, size - 2), color); // มุมมนนิด ๆ: ตัดมุมละ 1 พิกเซล
    if apps::draw_art(c, x, y, size, letter) {
        return; // แอปที่ติดตั้งมีรูปของตัวเอง
    }
    let scale = (size / 20).max(1);
    let mut buf = [0u8; 4];
    let text = letter.encode_utf8(&mut buf); // char → &str (UTF-8)
    let (gw, gh) = (8 * scale, 16 * scale);
    c.draw_text_scaled(x + (size - gw) / 2, y + (size - gh) / 2, text, WHITE, scale);
}

// ตัดข้อความให้กว้างไม่เกิน max_px พิกเซล (ยาวไปเติม ... ท้าย)
pub(crate) fn fit_text(text: &str, max_px: i32) -> String {
    if text_width(text) <= max_px {
        return String::from(text);
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if text_width(&out) + 24 > max_px {
            out.pop();
            break;
        }
    }
    out.push_str("...");
    out
}

// พื้นที่ของหน้าต่างรวมเงา
fn shadow_area(r: Rect) -> Rect {
    Rect::new(r.x - 10, r.y - 4, r.w + 20, r.h + 20)
}

// เงานุ่ม ๆ: ทาสีดำโปร่งแสงซ้อนกันหลายชั้น ตรงกลางเข้มกว่าขอบ (ต้องไม่เกิน shadow_area) strength 256 = เข้มเต็ม
fn draw_shadow(c: &mut Canvas, r: Rect, strength: u32) {
    for (grow, down, alpha) in [(8, 6, 12), (6, 5, 14), (4, 4, 18), (2, 3, 24), (1, 1, 30)] {
        c.blend_round(Rect::new(r.x - grow, r.y - grow + down, r.w + 2 * grow, r.h + 2 * grow), 10 + grow, BLACK, alpha * strength / 256);
    }
}

// plain = ไม่มีเงาและมุมโค้ง (การ์ดทำให้)
fn draw_window(c: &mut Canvas, win: &Window, focused: bool, hot: Option<Rect>, plain: bool) {
    let r = win.rect;
    if win.area().intersect(c.clip()).is_empty() {
        return; // หน้าต่างนี้ไม่อยู่ในส่วนที่ต้องวาด ข้ามทั้งบาน
    }
    if win.popup() {
        if !plain && win.reach() == r {
            draw_shadow(c, r, 200);
        }
        if let App::User(u) = &win.app {
            u.draw(c, r.x, r.y, plain);
        }
        return;
    }
    let rounded = win.placement == Placement::Normal && !plain;
    let mut under = [0; core::mem::size_of::<crate::gfx::Corners>() / 4];
    if rounded {
        draw_shadow(c, r, 256);
        under = c.grab_corners(r);
    }
    if win.style != usergfx::Style::Framed {
        // โปรแกรมวาดแถบชื่อเอง: ภาพของมันคือทั้งหน้าต่าง
        if let App::User(u) = &win.app {
            u.draw(c, r.x, r.y, plain);
        }
        if rounded {
            c.round_corners(r, &under);
        }
        return;
    }
    c.fill_rect(r, if focused { BORDER_ACTIVE.now() } else { BORDER_INACTIVE.now() });
    let title_bg = if focused { TITLE_ACTIVE.now() } else { TITLE_INACTIVE.now() };
    c.fill_rect(Rect::new(r.x + BORDER, r.y + BORDER, r.w - 2 * BORDER, TITLE_HEIGHT - BORDER), title_bg);

    // ไอคอน + ชื่อ อยู่กลางแถบแบบ macOS (หน้าต่างแคบ = ขยับขวาพอไม่ให้ทับปุ่ม)
    let lights = win.lights();
    let left = lights.right() + 10;
    let title = fit_text(&win.title, r.right() - 12 - left - 30); // ตัวหนากว้างกว่าที่ fit_text วัดเล็กน้อย
    let x = (r.x + (r.w - crate::gfx::text_width_bold(&title) - 26) / 2).max(left);
    draw_icon(c, x, r.y + 7, 18, win.kind.icon());
    c.draw_text_bold(x + 26, r.y + 8, &title, if focused { TITLE_TEXT_ACTIVE.now() } else { TITLE_TEXT_INACTIVE.now() });

    // ปุ่มกลม: สีเต็มเมื่อหน้าต่างใช้อยู่หรือเมาส์ชี้อยู่ สัญลักษณ์ขึ้นเฉพาะตอนชี้
    let hover = hot == Some(lights);
    for (which, color) in LIGHTS {
        let b = win.caption_button(which);
        let disabled = which == Caption::Maximize && !win.resizable();
        let (x, y) = (b.x + (b.w - 12) / 2, r.y + (TITLE_HEIGHT - 12) / 2);
        c.blend_round(Rect::new(x, y, 12, 12), 6, if (focused || hover) && !disabled { color } else { LIGHT_OFF.now() }, 255);
        if !hover || disabled {
            continue;
        }
        let mark = Rgb(color.0 / 3, color.1 / 3, color.2 / 3); // สีเดียวกับปุ่มแต่เข้ม
        match which {
            Caption::Minimize => c.fill_rect(Rect::new(x + 3, y + 5, 6, 2), mark),
            Caption::Close => {
                for i in 0..6 {
                    // เส้นทแยงสองเส้น หนาข้างละ 2 จุด
                    c.fill_rect(Rect::new(x + 3 + i, y + 3 + i, if i < 5 { 2 } else { 1 }, 1), mark);
                    c.fill_rect(Rect::new(x + 8 - i, y + 3 + i, if i > 0 { 2 } else { 1 }, 1), mark);
                }
            }
            Caption::Maximize => {
                // สามเหลี่ยมสองอัน: ชี้ออกมุม = ขยาย, ชี้เข้าหากัน = คืนขนาดเดิม
                let full = win.placement == Placement::Maximized;
                for i in 0..4 {
                    if full {
                        c.fill_rect(Rect::new(x + 5 - i, y + 2 + i, i + 1, 1), mark);
                        c.fill_rect(Rect::new(x + 6, y + 6 + i, 4 - i, 1), mark);
                    } else {
                        c.fill_rect(Rect::new(x + 3, y + 3 + i, 4 - i, 1), mark);
                        c.fill_rect(Rect::new(x + 8 - i, y + 5 + i, i + 1, 1), mark);
                    }
                }
            }
        }
    }

    // เนื้อหาแอป: จำกัดการวาดไว้ในกรอบเนื้อหา (แอปวาดเกินกรอบก็ไม่ทับแถบชื่อ/หน้าต่างอื่น)
    let content = win.content();
    let saved = c.clip();
    c.set_clip(saved.intersect(content));
    if !c.clip().is_empty() {
        match &win.app {
            App::Terminal(t) => t.draw(c, content.x, content.y, focused),
            App::Files(f) => f.draw(c, content),
            App::Editor(e) => e.draw(c, content.x, content.y, focused),
            App::Store(s) => s.draw(c, content.x, content.y),
            App::TaskManager(t) => t.draw(c, content.x, content.y),
            App::Settings(s) => s.draw(c, content.x, content.y),
            App::Viewer(v) => v.draw(c, content.x, content.y),
            App::Player(p) => p.draw(c, content.x, content.y),
            App::Video(v) => v.draw(c, content.x, content.y),
            App::User(u) => u.draw(c, content.x, content.y, plain),
        }
    }
    c.set_clip(saved);
    if rounded {
        c.round_corners(r, &under);
    }
}

// ---------- รูปลูกศรเมาส์ ----------
// '#' = ดำ, '.' = ขาว, ช่องว่าง = โปร่งใส คืนค่า (รูป, กว้าง, สูง, จุดชี้ x, จุดชี้ y)

const RESIZE_H: [&str; 9] = [
    "    .       .    ",
    "   .#.     .#.   ",
    "  .##.     .##.  ",
    " .###.......###. ",
    ".###############.",
    " .###.......###. ",
    "  .##.     .##.  ",
    "   .#.     .#.   ",
    "    .       .    ",
];

const RESIZE_V: [&str; 17] = [
    "    .    ",
    "   .#.   ",
    "  .###.  ",
    " .#####. ",
    ".#######.",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    ".#######.",
    " .#####. ",
    "  .###.  ",
    "   .#.   ",
    "    .    ",
];

const TEXT_BEAM: [&str; 17] = [
    ".... ....",
    ".##...##.",
    "....#....",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "   .#.   ",
    "....#....",
    ".##...##.",
    ".... ....",
];

const HAND: [&str; 17] = [
    "    ##        ",
    "   #..#       ",
    "   #..#       ",
    "   #..#       ",
    "   #..###     ",
    "   #..#..###  ",
    "   #..#..#..# ",
    " ###..#..#..##",
    "#..#........#.",
    "#...........#.",
    " #..........#.",
    "  #.........#.",
    "  #.........# ",
    "   #.......#  ",
    "    #......#  ",
    "    #......#  ",
    "    ########  ",
];

const RESIZE_DOWN: [&str; 13] = [
    "#######.     ",
    "#####.       ",
    "#####.       ",
    "###.##.      ",
    "##. .##.     ",
    "#.   .##.    ",
    ".     .##.   ",
    "       .##. #",
    "        .##.#",
    "         .###",
    "       .#####",
    "       .#####",
    "     .#######",
];

const RESIZE_UP: [&str; 13] = [
    "     .#######",
    "       .#####",
    "       .#####",
    "      .##.###",
    "     .##. .##",
    "    .##.   .#",
    "   .##.     .",
    "# .##.       ",
    "#.##.        ",
    "###.         ",
    "#####.       ",
    "#####.       ",
    "#######.     ",
];

// ลูกศรเป็นภาพ 64 x 64 มีความทึบ (0xAARRGGBB) สำหรับการ์ดจอ
fn pointer_picture(cursor: Cursor) -> Vec<u32> {
    let side = virtio_gpu::POINTER_SIZE;
    if let Cursor::Program(id) = cursor {
        return usergfx::pointer_picture(id).map_or_else(|| pointer_picture(Cursor::Arrow), |p| p.pixels.clone());
    }
    let mut picture = vec![0u32; side * side];
    for (y, row) in cursor_bitmap(cursor).0.iter().enumerate() {
        for (x, c) in row.bytes().enumerate() {
            // ไบต์บนสุด = ความทึบ: ที่ว่างรอบลูกศรต้องใส
            picture[y * side + x] = match c {
                b'#' => 0xFF00_0000,
                b'.' => 0xFFFF_FFFF,
                _ => 0,
            };
        }
    }
    picture
}

fn cursor_bitmap(c: Cursor) -> (&'static [&'static str], i32, i32, i32, i32) {
    match c {
        Cursor::Arrow => (&ARROW, ARROW_WIDTH, ARROW_HEIGHT, 0, 0),
        Cursor::Horizontal => (&RESIZE_H, 17, 9, 8, 4),
        Cursor::Vertical => (&RESIZE_V, 9, 17, 4, 8),
        Cursor::DiagonalDown => (&RESIZE_DOWN, 13, 13, 6, 6),
        Cursor::DiagonalUp => (&RESIZE_UP, 13, 13, 6, 6),
        Cursor::Text => (&TEXT_BEAM, 9, 17, 4, 8),
        Cursor::Hand => (&HAND, 14, 17, 5, 1),
        Cursor::Hidden => (&[], 0, 0, 0, 0),
        Cursor::Program(id) => {
            let (x, y) = usergfx::pointer_picture(id).map_or((0, 0), |p| p.hot);
            (&[], virtio_gpu::POINTER_SIZE as i32, virtio_gpu::POINTER_SIZE as i32, x, y)
        }
    }
}

// ล้อเมาส์ → โปรแกรมผู้ใช้ (button = จำนวนบรรทัด บวก = ลง)
fn push_wheel(u: &UserWin, x: i32, y: i32, lines: i32) {
    usergfx::push(u.id, usergfx::Event { kind: usergfx::WHEEL, x, y, button: lines, ..usergfx::Event::default() });
}

// path ในเครื่อง → ที่อยู่แบบ file:// (ตัวที่มีความหมายใน URL ต้องเข้ารหัส)
fn file_url(path: &str) -> String {
    let path = path.replace('%', "%25").replace('#', "%23").replace('?', "%3F").replace(' ', "%20");
    alloc::format!("file:///{}", path)
}
