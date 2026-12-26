// terminal.rs — แอป Terminal: ตารางตัวอักษร + shell ที่รันคำสั่งแบบ Unix
//
// แนวคิด:
// - terminal = ตารางตัวอักษร COLS x ROWS เก็บว่าแต่ละช่องมีตัวอะไร สีอะไร (หลักการเดียวกับ VGA text mode)
//   ตอนวาดค่อยแปลงเป็นพิกเซลด้วยฟอนต์ ทำให้ย้ายหน้าต่างไปไหนก็วาดใหม่ได้
// - shell = โปรแกรมที่อ่านบรรทัดคำสั่ง แยกชื่อคำสั่งกับพารามิเตอร์ แล้วทำงานตามนั้น
// - แก้บรรทัดคำสั่งได้แบบ bash: ลูกศรซ้าย/ขวา, Home/End, Delete, ลูกศรขึ้น/ลง = ประวัติคำสั่ง,
//   Tab = เติมชื่อคำสั่ง/ไฟล์ให้, Ctrl+C = ยกเลิกบรรทัด, Ctrl+L = ล้างจอ
//   ใน Linux shell (เช่น bash) เป็นโปรแกรมแยก แต่ OS เรายังไม่มีโปรเซส shell จึงอยู่ในเคอร์เนลไปก่อน

use crate::jobs;
use crate::net;
use crate::net_jobs;
use crate::spin::SpinLock;
use crate::tasks::{self, AsUser, Exit, Outcome};
use crate::users::{self, Cred, User};
use alloc::sync::Arc;
use crate::fs::FS;
use crate::gfx::{glyph_char, is_combining, next_cluster, prev_char, prev_cluster, str_cells, to_glyph, Canvas, Glyph, Rect, Rgb};

const BLANK: Glyph = b' ' as Glyph; // ช่องว่าง
use crate::font::{GLYPH_HEIGHT, GLYPH_WIDTH};
use crate::keyboard::Key;
use crate::rtc;
use crate::strbuf::StrBuf;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use alloc::collections::VecDeque;
use core::fmt::{self, Write};

// ขนาดเริ่มต้น 72x22 ช่อง ปรับได้เมื่อผู้ใช้ลากขอบหน้าต่าง (resize) สูงสุด MAX_COLS ช่องต่อแถว
pub const COLS: usize = 72;
pub const ROWS: usize = 22;
const MAX_COLS: usize = 240; // จอกว้าง 1920 = 240 ช่อง
pub const PADDING: i32 = 8; // ระยะขอบรอบตัวหนังสือ

// ขนาดพื้นที่ที่ terminal ใช้วาด (พิกเซล) ตอนเปิด
pub const PIXEL_WIDTH: i32 = COLS as i32 * GLYPH_WIDTH as i32 + 2 * PADDING;
pub const PIXEL_HEIGHT: i32 = ROWS as i32 * GLYPH_HEIGHT as i32 + 2 * PADDING;

pub const BACKGROUND: Rgb = Rgb(22, 22, 26);

// สีของช่องหนึ่ง: สีตัวอักษร + สีพื้น
// สีเก็บเป็นเลข 16 บิต: 0-255 = ตารางสีมาตรฐานของเทอร์มินัล (0-7 ปกติ, 8-15 สว่าง, 16-231 ลูกบาศก์ 6x6x6, 232-255 เทา)
//   DEFAULT = สีปกติของเรา, บิตบนสุดเป็น 1 = สีเต็มที่เหลือช่องละ 5 บิต (ตาแยกไม่ออก และเก็บได้ในที่เท่าเดิม)
#[derive(Clone, Copy, PartialEq, Eq)]
struct Color {
    ink: u16,
    paper: u16,
    flip: bool, // สลับตัวอักษรกับพื้น (แถบสถานะของ vi, less)
}

const DEFAULT: u16 = 0x100;

// ชื่อแบบเดียวกับ enum เดิม: ค่าคงที่ใน struct เรียก Color::Red ได้เหมือนกัน
#[allow(non_upper_case_globals)]
impl Color {
    const Normal: Color = Color::text(DEFAULT);
    const Red: Color = Color::text(1);
    const Green: Color = Color::text(2);
    const Yellow: Color = Color::text(3);
    const Blue: Color = Color::text(4);

    const fn text(ink: u16) -> Color {
        Color { ink, paper: DEFAULT, flip: false }
    }

    // (สีตัวอักษร, สีพื้น) ที่ใช้วาดจริง None = พื้นปกติของหน้าต่าง
    fn shown(self) -> (Rgb, Option<Rgb>) {
        let paper = (self.paper != DEFAULT).then(|| shade(self.paper));
        let ink = match self.ink {
            DEFAULT => Rgb(220, 220, 220),
            0 if paper.is_some() || self.flip => BACKGROUND, // ตัวดำบนพื้นสี
            0 => Rgb(110, 110, 120), // ตัวดำบนพื้นดำ: ให้พออ่านออก
            n => shade(n),
        };
        if self.flip { (paper.unwrap_or(BACKGROUND), Some(ink)) } else { (ink, paper) }
    }

    // มีพื้นให้เห็นแม้ไม่มีตัวอักษร
    fn has_paper(self) -> bool {
        self.flip || self.paper != DEFAULT
    }
}

fn shade(n: u16) -> Rgb {
    const BASIC: [Rgb; 16] = [
        Rgb(56, 56, 64), Rgb(240, 100, 90), Rgb(110, 210, 130), Rgb(230, 200, 100),
        Rgb(110, 160, 240), Rgb(220, 130, 220), Rgb(100, 210, 220), Rgb(200, 200, 206),
        Rgb(130, 130, 140), Rgb(255, 140, 130), Rgb(150, 240, 165), Rgb(250, 225, 140),
        Rgb(150, 190, 255), Rgb(245, 165, 245), Rgb(145, 235, 245), Rgb(255, 255, 255),
    ];
    let wide = |v: u16| ((v & 31) * 255 / 31) as u8;
    match n {
        0..=15 => BASIC[n as usize],
        16..=231 => {
            let step = |v: u16| if v == 0 { 0 } else { (55 + 40 * v) as u8 };
            let n = n - 16;
            Rgb(step(n / 36), step(n / 6 % 6), step(n % 6))
        }
        232..=255 => {
            let v = (8 + 10 * (n - 232)) as u8;
            Rgb(v, v, v)
        }
        _ if n & 0x8000 != 0 => Rgb(wide(n >> 10), wide(n >> 5), wide(n)),
        _ => Rgb(220, 220, 220),
    }
}

const HELP: &str = "Commands:
  help              show this list
  clear             clear the screen
  echo TEXT         print TEXT   (echo TEXT > FILE writes, >> appends)
  ls [-l] [-a] [DIR] list a folder (-l sizes, -a hidden too)
  cd DIR, pwd       go into a folder (cd .. = up, cd = top) / show where
  mkdir, rmdir DIR  make a folder / delete an empty folder
  mv OLD NEW        rename, or move into a folder (mv a.txt docs)
  cp [-r] FROM TO   copy a file (-r: a whole folder)
  ln -s TARGET NAME make a shortcut (ln FILE NAME: a second name for the same file)
  trash [empty]     list the trash / empty it (Files app can restore)
  files [DIR]       open the Files app here
  cat FILE...       print files
  touch FILE        create an empty file
  rm [-r] FILE      delete a file (-r: a folder and all inside)
  date              show date and time (from the PC clock)
  uptime            time since the computer started
  free, mem, df     memory use / memory map / disk use
  uname [-a]        show system name
  whoami            who you are
  history           commands you typed before
  exit              close this terminal
  reboot            restart the computer
  poweroff          turn off the computer
  int3, crash       test CPU exceptions (crash stops the OS!)
  edit FILE         open FILE in the text editor
  zip NAME.zip FILES, unzip FILE.zip [-d DIR], unzip -l FILE.zip
  view PICTURE      show a PNG/JPEG/BMP picture (Left/Right = next picture)
  calc [EXPR]       calculate, e.g. calc (2+3)*4/3  (no EXPR = open app)
Background jobs (run while you keep working):
  primes N, sleep N, spin, crashjob, panicjob
  cores             how busy each CPU core is     gfxbench  drawing speed
  gpu               the graphics card
  licenses          the licences of the fonts
  id, users, su NAME, sudo COMMAND, passwd [NAME], adduser, userdel, groupadd
  chmod MODE FILE, chown USER[:GROUP] FILE   who may use a file (ls -l shows it)
  ps, kill PID, top  list tasks / stop one / open Task Manager
  nice [N] COMMAND, renice N PID   who gets the CPU first (19 = last, 0 = normal)
Disks: df, mount (USB/FAT disks are in /mnt, read-only), mount -w NAME (allow writing)
  swapon, swapoff   the part of memory that is on the disk (/swapfile)
  osupdate          is there a newer My Rust OS?  sudo osupdate install | remove
  debian [COMMAND]  real Debian programs: sudo debian get NAME, or sudo apt install NAME
                    get also knows brave-browser and claude-code (then type: claude)
  growdisk (use the free space after the end), cryptdisk (is the disk encrypted?)
  quota, repquota, setquota NAME SIZE [FILES]   how much disk a user may use
Sound: play FILE.wav/.flac/.mp3/.m4a/.mp4, play [NOTES] (play C D E F G:2 - C5), beep [HZ] [MS], volume [0-100|mute]
Bluetooth: bluetooth (list devices), bluetooth search | connect NAME | disconnect NAME | remove NAME
User programs (ring 3, own memory, talk to the kernel by system calls):
  hello, count, segv, loop, chello, threads, paint, tone [HZ] [MS] (C), lua [FILE]  or  ./FILE [ARGS]  (Ctrl+C stops)
Linux programs (64-bit, PIE): ./FILE works too, linuxtest checks the support
Apps: store (App Store), store list | install NAME | remove NAME, tools (commands from Linux Tools), cal [M Y], wallpaper [NAME | PICTURE]
Network: ifconfig, settings [PAGE], ping HOST, nslookup NAME, wget URL [FILE], netsurf [URL or words]
Keys: Up/Down history, Tab completes, Ctrl+C cancels, Ctrl+L clears, PageUp/PageDown or wheel scrolls
Desktop: PrtSc takes a picture of the screen (Alt+PrtSc: one window), Win+L locks it, F11 full size
Thai: press ` (or click ENG on the taskbar) to type Thai (Kedmanee)
";

// ชื่อคำสั่งทั้งหมด (ใช้เติมด้วย Tab) &[&str] = slice: array ที่ไม่ต้องระบุจำนวนใน type
const COMMANDS: &[&str] = &[
    "help", "clear", "echo", "ls", "cd", "mkdir", "rmdir", "mv", "cp", "ln", "zip", "unzip", "trash", "files", "cat", "touch", "rm", "date", "uptime", "free", "mem", "uname", "whoami", "pwd",
    "exit", "reboot", "poweroff", "shutdown", "int3", "crash", "edit", "view", "history", "calc", "run", "hello", "count", "segv", "loop", "chello", "threads", "paint", "lua", "df", "ps", "kill", "nice", "renice", "top", "cores", "gfxbench", "gpu", "licenses", "id", "groups", "users", "su", "sudo", "passwd", "useradd", "adduser", "userdel", "groupadd", "usermod", "chmod", "chown", "chgrp", "netsettings", "settings", "taskmgr", "primes", "sleep", "spin", "beep", "play", "volume", "tone", "linuxtest", "webserver", "bluetooth", "mount", "growdisk", "cryptdisk", "swapon", "swapoff", "quota", "setquota", "repquota", "osupdate", "debian",
    "crashjob", "panicjob", "cal", "calendar", "clock", "calculator", "store", "tools", "wallpaper",
    "ifconfig", "ping", "nslookup", "wget", "browser", "netsurf",
];

// ชื่อไฟล์สำหรับใส่ในบรรทัดคำสั่ง: มีช่องว่างหรืออักขระพิเศษ = ครอบด้วยเครื่องหมายคำพูด
pub fn quoted(name: &str) -> String {
    if name.chars().all(|c| c.is_alphanumeric() || "._-+".contains(c) || !c.is_ascii()) {
        return String::from(name);
    }
    let mark = if name.contains('"') { '\'' } else { '"' };
    alloc::format!("{}{}{}", mark, name, mark)
}

// บรรทัดนี้ต้องให้ shell จริงทำไหม: มีท่อ | (นอกเครื่องหมายคำพูด) หรือใช้ > < && ; กับคำสั่งจากชุดเครื่องมือ
fn needs_shell(line: &str, command: &str) -> bool {
    let mut quote = None;
    let mut special = false;
    let mut escaped = false;
    for c in line.chars() {
        match (quote, c) {
            _ if escaped => escaped = false,
            (None, '\\') => escaped = true,
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '|') => return true,
            (None, '*') => special |= command != "find", // find . -name *.txt: find อยากได้ * เอง
            (None, '>' | '<' | ';' | '&' | '$') => special = true,
            _ => {}
        }
    }
    special && !COMMANDS.contains(&command) && tool(command).is_some()
}

// คำสั่งที่เราไม่มีเอง แต่มีในห้อง Debian
fn only_in_debian(command: &str) -> bool {
    !COMMANDS.contains(&command) && tool(command).is_none() && crate::programs::find(command).is_none() && installed_program(command).is_none() && crate::debian::has(command)
}

// คำสั่งจากชุดเครื่องมือของ App Store → path ของโปรแกรม
fn tool(name: &str) -> Option<String> {
    crate::apps::commands().into_iter().find(|(n, _)| n == name).map(|(_, p)| alloc::format!("/{}", p))
}

// หาโปรแกรมที่ติดตั้งไว้ในโฟลเดอร์มาตรฐานของ Unix
fn installed_program(name: &str) -> Option<String> {
    if name.contains('/') {
        return None;
    }
    let local = crate::fs::join(&users::home(), crate::apps::LOCAL_BIN); // ก่อนขอกุญแจ FS เสมอ
    let fs = FS.lock();
    ["bin", "usr/bin", "sbin", "usr/sbin", local.as_str()].iter().map(|dir| alloc::format!("{}/{}", dir, name)).find(|p| fs.exists(p) && !fs.is_dir(p)).map(|p| alloc::format!("/{}", p))
}

const MAX_LINE: usize = 600;
const MAX_HISTORY: usize = 100;

// สิ่งที่ terminal ขอให้ desktop ทำแทน (terminal เปิดหน้าต่างเองไม่ได้ เพราะอยู่ข้างใน desktop)
pub enum Request {
    Edit(String),
    TaskManager,
    App(String), // เปิดแอปที่ติดตั้งจาก App Store (ไม่มี = พาไปที่ร้าน)
    Store,
    Wallpaper(usize),
    Picture(String), // ใช้รูปนี้เป็นพื้นหลัง
    Browser(Option<String>),
    Settings(crate::settings::Page),
    Files(String), // เปิดแอป Files ที่โฟลเดอร์นี้
    View(String),  // เปิดรูปใน Image Viewer
}

// ขั้นที่กำลังรอรหัสผ่าน (พิมพ์แล้วไม่ขึ้นจอ)
#[derive(Clone)]
enum Ask {
    Sudo(String),                // รหัสของตัวเอง แล้วรันคำสั่งนี้ในนาม root
    Su(User),                    // รหัสของคนที่จะเปลี่ยนไปเป็น
    Old(String),                 // passwd: รหัสเดิมของชื่อนี้
    New(String),                 // passwd: รหัสใหม่
    Again(String, String),       // passwd: รหัสใหม่อีกครั้ง (ชื่อ, รหัสที่พิมพ์ครั้งแรก)
}

// งานเบื้องหลังที่คำนวณรหัสผ่านให้ (ช้าโดยตั้งใจ ไม่ทำใน desktop) ผล: ถูก/ผิด
type Verdict = Arc<SpinLock<Option<bool>>>;

const SUDO_TICKS: u64 = 5 * 60 * 100; // ถามรหัส sudo ครั้งเดียว ใช้ได้ 5 นาที (แบบ Linux)

// แถวที่เลื่อนพ้นจอไปแล้ว เก็บเฉพาะช่องที่มีของ (แถวเต็มยาว 240 ช่อง ส่วนใหญ่ว่าง)
struct Line {
    chars: Vec<Glyph>,
    marks: Vec<[Glyph; 2]>,
    colors: Vec<Color>,
}

const MAX_PAST: usize = 5000; // จำย้อนหลังได้กี่แถว
const BAR_W: i32 = 10; // แถบเลื่อนชิดขวา (กดลากได้)

struct Picture {
    chars: Vec<[Glyph; MAX_COLS]>,
    marks: Vec<[[Glyph; 2]; MAX_COLS]>,
    colors: Vec<[Color; MAX_COLS]>,
    row: usize,
    col: usize,
}

pub struct Terminal {
    shells: Vec<User>,          // ใครใช้อยู่: ตัวท้าย = คนปัจจุบัน (su ซ้อนกันได้ exit = กลับคนก่อน)
    ask: Option<(Ask, String)>, // กำลังรอรหัสผ่าน + ที่พิมพ์ไปแล้ว
    checking: Option<(Ask, Verdict)>,
    sudo_until: u64,
    pub request_cred: Cred,     // คำขอล่าสุด (เช่นเปิด Editor) สั่งในนามใคร
    // ตาราง: Vec ของแถว (จำนวนแถวเปลี่ยนได้) แต่ละแถวเป็น array ยาว MAX_COLS ใช้จริงแค่ cols ช่องแรก
    chars: Vec<[Glyph; MAX_COLS]>,
    marks: Vec<[[Glyph; 2]; MAX_COLS]>, // สระบน/ล่าง วรรณยุกต์ ที่ซ้อนบนช่องนั้น (0 = ไม่มี) สูงสุด 2 ตัว เช่น "นี้"
    colors: Vec<[Color; MAX_COLS]>,
    past: VecDeque<Line>, // แถวเก่าเหนือจอ (ตัวท้าย = ล่าสุด)
    pushed: usize,        // เคยเลื่อนพ้นจอไปแล้วกี่แถว: แถวบนสุดของจอคือแถวที่เท่านี้นับแต่เปิดหน้าต่าง
    view: usize,          // กำลังดูย้อนขึ้นไปกี่แถว (0 = ล่างสุด ตามของใหม่)
    dragging_bar: bool,
    cols: usize,
    rows: usize,
    width: i32, // ขนาดพื้นที่วาด (พิกเซล)
    height: i32,
    row: usize,
    col: usize,
    color: Color,
    line: String,              // บรรทัดที่กำลังพิมพ์ (ยังไม่กด Enter) มีแต่ตัว ASCII จึงนับไบต์ = นับตัวอักษร
    cursor: usize,             // เคอร์เซอร์อยู่ตัวที่เท่าไรในบรรทัด
    input_row: usize,          // ตำแหน่งบนจอที่บรรทัดคำสั่งเริ่ม (ต่อจาก prompt)
    input_col: usize,
    history: Vec<String>,      // คำสั่งที่เคยพิมพ์
    history_pos: usize,        // กำลังดูประวัติตัวที่เท่าไร (= history.len() คือบรรทัดใหม่)
    draft: String,             // บรรทัดที่พิมพ์ค้างไว้ก่อนกดลูกศรขึ้น
    pub wants_close: bool,     // สั่ง exit แล้ว ให้ desktop ปิดหน้าต่างนี้
    pub files_changed: bool,   // มีการแก้ไฟล์ ให้ desktop วาดแอป Files ใหม่
    pub request: Option<Request>,
    jobs: Vec<(u32, String)>,  // งานเบื้องหลังที่สั่งจาก terminal นี้: (pid, คำสั่ง)
    then: Option<(u32, String, crate::users::Cred)>, // งานนี้เสร็จแล้วรันบรรทัดนี้ในห้อง Debian ในนามคนที่สั่ง (debian get)
    select: Option<((usize, usize), (usize, usize))>, // ลากเมาส์เลือกข้อความบนจอ: (จุดเริ่ม, จุดปลาย) แบบ (แถวนับแต่เปิดหน้าต่าง, ช่อง) เลื่อนจอแล้วยังชี้ที่เดิม
    cwd: String,               // โฟลเดอร์ปัจจุบัน (path เต็ม "" = ราก) แต่ละ terminal มีของตัวเอง แบบ shell ของ Unix
    escape: String,          // รหัสควบคุม VT100 ที่ยังมาไม่ครบ (ขึ้นต้นด้วย ESC)
    margin: Option<(usize, usize)>, // โปรแกรมเต็มจอขอให้เลื่อนเฉพาะแถวนี้ถึงแถวนี้ (ESC [ r)
    marked: (usize, usize, Color),  // ตำแหน่งที่โปรแกรมสั่งให้จำ (ESC 7)
    saved: Option<Picture>,  // จอเดิมระหว่างที่ vi ใช้ "จอสำรอง" ออกแล้วเอากลับมา
    hide_cursor: bool,
    wants_mouse: bool, // โปรแกรมขอรับเมาส์เอง (ESC[?1000h): เราส่งให้แค่ล้อ ลากเมาส์ยังเป็นการเลือกข้อความ
    brackets: bool, // โปรแกรมขอให้ใส่กรอบรอบข้อความที่วาง (ESC[?2004h)
    quiet: bool, // โปรแกรมหน้าจอเป็นเครื่องมือ: จบด้วยรหัส 0 ไม่ต้องพิมพ์สรุป
    foreground: Option<(u32, String)>, // โปรแกรมผู้ใช้ (ring 3) ที่กำลังรันอยู่หน้าจอ: (pid, ชื่อ) แป้นพิมพ์ส่งให้มัน
}

impl Terminal {
    pub fn new() -> Terminal {
        let user = users::by_uid(tasks::cred().uid).unwrap_or(User { name: String::from("nobody"), uid: 65534, gid: 65534, home: String::new() });
        Terminal {
            cwd: user.home.clone(), // เริ่มที่บ้าน
            shells: vec![user],
            ask: None,
            checking: None,
            sudo_until: 0,
            request_cred: tasks::cred(),
            // vec![ค่า; n] = Vec ที่มีค่านี้ n ตัว (สร้างบน heap)
            chars: vec![[BLANK; MAX_COLS]; ROWS],
            marks: vec![[[0; 2]; MAX_COLS]; ROWS],
            colors: vec![[Color::Normal; MAX_COLS]; ROWS],
            past: VecDeque::new(),
            pushed: 0,
            view: 0,
            dragging_bar: false,
            cols: COLS,
            rows: ROWS,
            width: PIXEL_WIDTH,
            height: PIXEL_HEIGHT,
            row: 0,
            col: 0,
            color: Color::Normal,
            line: String::new(),
            cursor: 0,
            input_row: 0,
            input_col: 0,
            history: Vec::new(),
            history_pos: 0,
            draft: String::new(),
            wants_close: false,
            files_changed: false,
            request: None,
            jobs: Vec::new(),
            then: None,
            select: None,
            foreground: None,
            escape: String::new(),
            margin: None,
            marked: (0, 0, Color::Normal),
            saved: None,
            hide_cursor: false,
            wants_mouse: false,
            brackets: false,
            quiet: false,
        }
    }

    // ข้อความต้อนรับ + prompt แรก
    pub fn start(&mut self) {
        self.color = Color::Yellow;
        let _ = writeln!(self, "My Rust OS {} - terminal", crate::update::VERSION);
        self.color = Color::Normal;
        let _ = writeln!(self, "Type 'help' to see the commands.\n");
        self.prompt();
    }

    fn user(&self) -> &User {
        self.shells.last().unwrap() // มีอย่างน้อยหนึ่งเสมอ
    }

    // สิทธิ์ของคนปัจจุบัน (อ่านกลุ่มใหม่ทุกครั้ง: เพิ่งถูกเพิ่มเข้ากลุ่มก็มีผลเลย)
    fn cred(&self) -> Cred {
        users::cred_of(self.user())
    }

    // prompt แบบ Linux: tom@myos:~/docs$   (~ = บ้าน, # = กำลังเป็น root)
    fn prompt(&mut self) {
        let user = self.user().clone();
        self.color = if user.uid == 0 { Color::Red } else { Color::Green };
        let _ = write!(self, "{}@myos", user.name);
        self.color = Color::Normal;
        let _ = write!(self, ":");
        self.color = Color::Blue;
        let shown = match self.cwd.strip_prefix(user.home.as_str()) {
            Some(rest) if !user.home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => alloc::format!("~{}", rest),
            _ => alloc::format!("/{}", self.cwd),
        };
        let _ = write!(self, "{}", shown);
        self.color = Color::Normal;
        let _ = write!(self, "{} ", if user.uid == 0 { '#' } else { '$' });
        // จำตำแหน่งเริ่มของบรรทัดคำสั่ง ไว้วาดบรรทัดใหม่เวลาแก้กลางบรรทัด
        self.input_row = self.row;
        self.input_col = self.col;
        self.line.clear();
        self.cursor = 0;
    }

    // ---------- ข้อความจากงานเบื้องหลัง ----------

    // พิมพ์ข้อความแทรก "เหนือ" บรรทัดคำสั่งที่กำลังพิมพ์ค้าง แล้ววาด prompt + บรรทัดเดิมกลับมา (แบบ bash)
    fn notify(&mut self, text: &str, color: Color) {
        let line = core::mem::take(&mut self.line);
        let cursor = self.cursor;
        // ล้างแถวที่บรรทัดคำสั่งเดิมใช้อยู่ (บรรทัดยาวอาจกินหลายแถว)
        let last = (self.input_row + (self.input_col + str_cells(&line)) / self.cols).min(self.rows - 1);
        for row in self.input_row..=last {
            self.chars[row] = [BLANK; MAX_COLS];
            self.marks[row] = [[0; 2]; MAX_COLS];
            self.colors[row] = [Color::Normal; MAX_COLS];
        }
        self.row = self.input_row;
        self.col = 0;
        self.color = color;
        let _ = writeln!(self, "{}", text);
        self.color = Color::Normal;
        self.prompt();
        self.line = line;
        self.cursor = cursor;
        self.redraw_input(0);
    }

    // desktop เรียกเป็นระยะ: งานไหนจบแล้ว แจ้งผล (คืน true ถ้ามีอะไรขึ้นจอ)
    pub fn poll_jobs(&mut self) -> bool {
        let mut printed = self.poll_program() | self.poll_password();
        if self.waiting_password() {
            return printed; // กำลังพิมพ์รหัสอยู่: ข่าวของงานอื่นรอก่อน ไม่งั้นทับบรรทัดที่ถามรหัส
        }
        let mut i = 0;
        while i < self.jobs.len() {
            let (pid, _) = self.jobs[i];
            match tasks::collect(pid) {
                Outcome::Running => i += 1,
                outcome => {
                    let (_, command) = self.jobs.remove(i);
                    if self.then.as_ref().is_some_and(|t| t.0 == pid) {
                        printed = true;
                        self.after_prepare(outcome);
                        continue;
                    }
                    let (text, color) = match outcome {
                        Outcome::Ended { exit: Exit::Finished, result, .. } => {
                            (alloc::format!("[{}] Done     {}: {}", pid, command, result.unwrap_or_default()), Color::Green)
                        }
                        Outcome::Ended { exit: Exit::Stopped, result, .. } => {
                            (alloc::format!("[{}] Stopped  {}: {}", pid, command, result.unwrap_or_default()), Color::Yellow)
                        }
                        Outcome::Ended { exit: Exit::Crashed, note, .. } => (
                            alloc::format!("[{}] Crashed  {}: {} (the rest of the OS is fine)", pid, command, note.as_str()),
                            Color::Red,
                        ),
                        _ => (alloc::format!("[{}] gone   {}", pid, command), Color::Yellow),
                    };
                    self.notify(&text, color);
                    printed = true;
                }
            }
        }
        printed
    }

    // ---------- รหัสผ่าน: sudo, su, passwd ----------

    fn ask(&mut self, ask: Ask) {
        let text = match &ask {
            Ask::Sudo(_) => alloc::format!("[sudo] password for {}: ", self.user().name),
            Ask::Su(user) => alloc::format!("Password for {}: ", user.name),
            Ask::Old(_) => String::from("Current password: "),
            Ask::New(_) => String::from("New password: "),
            Ask::Again(..) => String::from("New password again: "),
        };
        let _ = write!(self, "{}", text);
        self.ask = Some((ask, String::new()));
    }

    fn waiting_password(&self) -> bool {
        self.ask.is_some() || self.checking.is_some()
    }

    fn password_key(&mut self, key: Key) {
        let Some((ask, mut text)) = self.ask.take() else { return }; // กำลังตรวจอยู่: ไม่รับแป้น
        match key {
            Key::Ctrl('c') => {
                let _ = writeln!(self, "^C");
                self.prompt();
                return;
            }
            Key::Char('\n') => {
                self.put_char('\n');
                self.answer(ask, text);
                return;
            }
            Key::Char('\u{8}') => {
                if text.pop().is_some() {
                    self.erase_star();
                }
            }
            Key::Char(c) if !c.is_control() && text.len() + c.len_utf8() <= users::MAX_PASSWORD => {
                text.push(c);
                self.put_char('*'); // เห็นว่าแป้นติด แต่ไม่เห็นว่าพิมพ์ตัวอะไร
            }
            _ => {}
        }
        self.ask = Some((ask, text));
    }

    // ลบ * ตัวท้าย (รหัสยาวอาจล้นขึ้นแถวใหม่ไปแล้ว ตัวท้ายจึงอยู่แถวบน) ช่องที่ไม่ใช่ * ไม่แตะ
    fn erase_star(&mut self) {
        let last = if self.col > 0 {
            Some((self.row, self.col - 1))
        } else if self.row > 0 {
            let row = self.row - 1;
            (0..self.cols).rev().find(|&c| self.chars[row][c] != BLANK).map(|col| (row, col))
        } else {
            None
        };
        if let Some((row, col)) = last.filter(|&(r, c)| self.chars[r][c] == to_glyph('*')) {
            self.chars[row][col] = BLANK;
            self.row = row;
            self.col = col;
        }
    }

    // พิมพ์รหัสเสร็จแล้ว
    fn answer(&mut self, ask: Ask, text: String) {
        match ask {
            Ask::New(name) => self.ask(Ask::Again(name, text)),
            Ask::Again(_, first) if first != text => {
                self.error("passwd: the two passwords are not the same, nothing changed");
                self.prompt();
            }
            Ask::Again(name, _) => {
                let who = name.clone();
                self.check_in_background(Ask::Again(name, String::new()), move || users::set_password(&who, &text).is_ok());
            }
            Ask::Sudo(_) => {
                let name = self.user().name.clone();
                self.check_in_background(ask, move || users::verify(&name, &text));
            }
            Ask::Su(ref user) => {
                let name = user.name.clone();
                self.check_in_background(ask, move || users::verify(&name, &text));
            }
            Ask::Old(ref name) => {
                let name = name.clone();
                self.check_in_background(ask, move || users::verify(&name, &text));
            }
        }
    }

    fn check_in_background(&mut self, ask: Ask, work: impl FnOnce() -> bool + Send + 'static) {
        let verdict: Verdict = Arc::new(SpinLock::new(None));
        let result = verdict.clone();
        let spawned = tasks::spawn("password", false, move || {
            let ok = work();
            *result.lock() = Some(ok);
            String::new()
        });
        match spawned {
            Some(task) => {
                tasks::release(task);
                self.checking = Some((ask, verdict));
            }
            None => {
                self.error("too many tasks running");
                self.prompt();
            }
        }
    }

    // ผลการตรวจมาหรือยัง (desktop เรียกเป็นระยะผ่าน poll_jobs)
    fn poll_password(&mut self) -> bool {
        let Some(ok) = self.checking.as_ref().and_then(|(_, v)| v.lock().take()) else { return false };
        let Some((ask, _)) = self.checking.take() else { return false };
        match (ask, ok) {
            (Ask::Sudo(line), true) => {
                self.sudo_until = crate::pic::ticks() + SUDO_TICKS;
                self.run_as_root(&line);
            }
            (Ask::Su(user), true) => self.enter_shell(user),
            (Ask::Old(name), true) => {
                self.ask(Ask::New(name));
                return true; // ยังไม่ขึ้น prompt
            }
            (Ask::Again(name, _), true) => {
                let _ = writeln!(self, "passwd: password of {} changed", name);
            }
            (Ask::New(_), _) => {} // ขั้นนี้ไม่ผ่านการตรวจ (รอพิมพ์ซ้ำก่อน)
            (Ask::Again(..), false) => self.error("passwd: could not save the new password"),
            (_, false) => self.error("wrong password"),
        }
        if !self.wants_close && self.foreground.is_none() && !self.waiting_password() {
            self.prompt();
        }
        true
    }

    fn enter_shell(&mut self, user: User) {
        self.cwd = user.home.clone();
        self.shells.push(user);
    }

    fn run_as_root(&mut self, line: &str) {
        let _root = AsUser::root(); // กลับเป็นคนเดิมเองตอนจบฟังก์ชัน งานที่เริ่มในนี้เป็นของ root ต่อไป
        self.request_cred = Cred::ROOT;
        self.run(line);
    }

    // sudo COMMAND | sudo -i
    fn sudo(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: sudo COMMAND   or   sudo -i  (a root shell, exit leaves it)");
            return;
        }
        let user = self.user().clone();
        let line = if args == "-i" || args == "-s" { "su" } else { args };
        if tasks::cred().is_root() {
            self.run(line);
        } else if !users::is_admin(&user) {
            self.error(&alloc::format!("{} is not in the sudo group", user.name));
        } else if crate::pic::ticks() < self.sudo_until {
            self.run_as_root(line);
        } else {
            self.ask(Ask::Sudo(String::from(line)));
        }
    }

    // su [NAME]: เปลี่ยนเป็นคนอื่น (ไม่ใส่ชื่อ = root) จนกว่าจะ exit
    fn su(&mut self, args: &str) {
        let name = args.trim_start_matches("- ").trim();
        let name = if name.is_empty() || name == "-" { "root" } else { name };
        match users::find(name) {
            Some(user) if tasks::cred().is_root() => self.enter_shell(user),
            Some(user) => self.ask(Ask::Su(user)),
            None => self.error(&alloc::format!("su: no user {}", name)),
        }
    }

    fn passwd(&mut self, args: &str) {
        let me = self.user().name.clone();
        let root = tasks::cred().is_root();
        let name = if args.is_empty() { me.clone() } else { String::from(args) };
        if users::find(&name).is_none() {
            self.error(&alloc::format!("passwd: no user {}", name));
        } else if root {
            self.ask(Ask::New(name)); // root ตั้งให้ใครก็ได้ ไม่ต้องรู้รหัสเดิม
        } else if name != me {
            self.error("passwd: only root can change other passwords (use sudo)");
        } else if users::has_password(&name) {
            self.ask(Ask::Old(name));
        } else {
            self.ask(Ask::New(name));
        }
    }

    // id [NAME], groups: ฉันคือใคร อยู่กลุ่มไหนบ้าง
    fn id(&mut self, args: &str) {
        let user = if args.is_empty() { users::by_uid(tasks::cred().uid) } else { users::find(args) };
        let Some(user) = user else {
            self.error(&alloc::format!("id: no user {}", args));
            return;
        };
        let groups: Vec<String> = users::groups_of(&user).iter().map(|(n, g)| alloc::format!("{}({})", g, n)).collect();
        let _ = writeln!(self, "uid={}({}) gid={}({}) groups={}", user.uid, user.name, user.gid, users::group_name(user.gid), groups.join(","));
    }

    // useradd [-G sudo] NAME, adduser NAME (ถามรหัสให้เลย), userdel [-r] NAME, groupadd NAME, usermod -aG GROUP NAME
    fn accounts(&mut self, command: &str, args: &str) {
        let words: Vec<&str> = args.split_whitespace().collect();
        let result = match (command, &words[..]) {
            ("useradd" | "adduser", ["-G", "sudo", name]) => users::add_user(name, true).map(|u| u.name),
            ("useradd" | "adduser", [name]) => users::add_user(name, false).map(|u| u.name),
            ("userdel", ["-r", name]) | ("userdel", [name]) => {
                if self.shells.iter().any(|u| u.name == *name) {
                    Err(String::from("that user is logged in here"))
                } else {
                    users::remove_user(name, words[0] == "-r").map(|_| String::new())
                }
            }
            ("groupadd", [name]) => users::add_group(name).map(|_| String::new()),
            ("usermod", ["-aG", group, name]) => users::add_to_group(name, group).map(|_| String::new()),
            ("usermod", _) => Err(String::from("usage: usermod -aG GROUP NAME")),
            ("userdel", _) => Err(String::from("usage: userdel [-r] NAME   (-r also deletes the home folder)")),
            ("groupadd", _) => Err(String::from("usage: groupadd NAME")),
            _ => Err(String::from("usage: useradd [-G sudo] NAME")),
        };
        match result {
            Ok(name) if command == "adduser" => self.ask(Ask::New(name)),
            Ok(name) if command == "useradd" => {
                let _ = writeln!(self, "created {} - set a password with: sudo passwd {}", name, name);
            }
            Ok(_) => {}
            Err(why) => self.error(&alloc::format!("{}: {}", command, why)),
        }
        self.files_changed = true;
    }

    // chmod [-R] MODE FILE...  (MODE = 644, 1777 หรือ u+x, go-rwx, a=r ...)
    // chown [-R] USER[:GROUP] FILE...   chgrp [-R] GROUP FILE...
    fn change_meta(&mut self, command: &str, args: &str) {
        let recursive = args.split_whitespace().any(|w| w == "-R");
        let words: Vec<&str> = args.split_whitespace().filter(|w| *w != "-R").collect();
        if words.len() < 2 {
            self.error(match command {
                "chmod" => "usage: chmod [-R] MODE FILE   (644, +x, u+w, go-r ...)",
                "chown" => "usage: chown [-R] USER[:GROUP] FILE",
                _ => "usage: chgrp [-R] GROUP FILE",
            });
            return;
        }
        // ชื่อ → เลข ให้เสร็จก่อนล็อก FS
        let (user, group) = match command {
            "chmod" => ("", ""),
            "chgrp" => ("", words[0]),
            _ => words[0].split_once(':').unwrap_or((words[0], "")),
        };
        let uid = users::find(user).map(|u| u.uid).or_else(|| user.parse().ok());
        let gid = users::find_group(group).or_else(|| group.parse().ok());
        if (!user.is_empty() && uid.is_none()) || (!group.is_empty() && gid.is_none()) {
            self.error(&alloc::format!("{}: no such user or group: {}", command, words[0]));
            return;
        }
        for name in &words[1..] {
            let path = self.path(name);
            let result = (|| {
                let mut fs = FS.lock();
                let first = fs.stat(&path)?;
                let targets = if recursive && first.is_dir { fs.tree(&path) } else { vec![path.clone()] };
                for t in targets {
                    let e = fs.stat(&t)?;
                    if command == "chmod" {
                        let mode = new_mode(words[0], e.meta.mode, e.is_dir).ok_or(crate::fs::FsError::InvalidName)?;
                        fs.chmod(&t, mode)?;
                    } else {
                        fs.chown(&t, uid.unwrap_or(e.meta.uid), gid.unwrap_or(e.meta.gid))?;
                    }
                }
                Ok(())
            })();
            match result {
                Err(crate::fs::FsError::InvalidName) => self.error(&alloc::format!("chmod: bad mode {}", words[0])),
                Err(e) => self.fs_error(command, name, e),
                Ok(()) => {}
            }
        }
        self.files_changed = true;
    }

    // ---------- โปรแกรมผู้ใช้ (process.rs) ----------

    // ไฟล์โปรแกรม: ต้องมีสิทธิ์รัน (x) ด้วย ไม่ใช่แค่อ่าน
    fn read_program(&self, name: &str) -> Result<Vec<u8>, crate::fs::FsError> {
        let path = self.path(name);
        FS.lock().check(&path, crate::fs::X)?;
        crate::fs::read_any(&path)
    }

    // รันไฟล์ ELF เป็นโปรแกรม ring 3 อยู่หน้าจอ (แบบ shell ของ Unix: รอโปรแกรมจบก่อนค่อยขึ้น prompt)
    fn start_program(&mut self, name: &str, args: &str) {
        let elf = match crate::programs::find(name) {
            Some(bytes) => bytes.to_vec(),
            None => match self.read_program(name) {
                Ok(data) => data,
                Err(crate::fs::FsError::Denied) => {
                    self.error(&alloc::format!("{}: Permission denied (chmod +x lets it run)", name));
                    return;
                }
                Err(_) => {
                    let _ = writeln!(self, "run: {}: no such program (installed: {})", name, crate::programs::names().join(", "));
                    return;
                }
            },
        };
        // สคริปต์ที่บรรทัดแรกบอกโปรแกรมที่ใช้อ่าน: "#!/home/tom/.apps/python/python3" → python3 ไฟล์นี้ ตัวเลือกเดิม...
        if elf.starts_with(b"#!") {
            let first = String::from_utf8_lossy(elf[2..].split(|&b| b == b'\n').next().unwrap_or(&[])).trim().replace("/usr/bin/env ", "");
            let (reader, options) = first.split_once(' ').unwrap_or((first.as_str(), ""));
            let program = if reader.starts_with('/') && FS.lock().exists(reader.trim_start_matches('/')) { Some(String::from(reader)) } else { tool(crate::fs::base_name(reader)) };
            match program {
                Some(program) if !crate::fs::base_name(&program).contains(' ') => {
                    let rest = args.split_once(' ').map_or("", |(_, r)| r);
                    let line = alloc::format!("{} {} /{} {}", crate::fs::base_name(reader), options, self.path(name), rest);
                    // ตัวอ่านต้องเป็นโปรแกรมจริง ไม่ใช่สคริปต์อีกชั้น (กันวนไม่รู้จบ)
                    match self.read_program(&program) {
                        Ok(data) if !data.starts_with(b"#!") => {
                            self.start_program(&program, &line);
                            self.quiet = true; // สคริปต์ก็เป็นเครื่องมือ: สำเร็จแล้วไม่ต้องบอก
                        }
                        _ => self.error(&alloc::format!("{}: can't run {}", name, reader)),
                    }
                }
                _ => self.error(&alloc::format!("{}: needs {}, which is not installed", name, reader)),
            }
            return;
        }
        let cwd = self.cwd.clone();
        let path = String::from(name);
        let task_name = String::from(args.split_whitespace().next().map_or(name, crate::fs::base_name));
        let args = String::from(args);
        let size = (self.rows as u16, self.cols as u16);
        match tasks::spawn(&task_name, true, move || crate::process::run(elf, path, cwd, args, size)) {
            Some(pid) => self.foreground = Some((pid, task_name)),
            None => self.error("too many tasks running, stop one first (ps, kill PID)"),
        }
    }

    // debian [คำสั่ง], debian install [ที่มา], debian remove
    fn debian(&mut self, args: &str) {
        let (first, rest) = args.split_once(' ').unwrap_or((args, ""));
        let root = tasks::cred().is_root();
        match first {
            "install" | "remove" | "get" if !root => self.error(&alloc::format!("debian {}: only the administrator can (use sudo)", first)),
            "install" => {
                let source = if rest.is_empty() || rest.contains("://") { String::from(rest) } else { self.path(rest) };
                if source.is_empty() {
                    let _ = writeln!(self, "Getting Debian 13 from its makers (about 30 MB, 100 MB on the disk)...");
                }
                self.start_job(&alloc::format!("debian {}", args), move || crate::debian::install(&source).unwrap_or_else(|e| alloc::format!("Debian was not installed: {}", e)));
            }
            // debian get NAME: ทุกอย่างในคำสั่งเดียว (สร้างห้องถ้ายังไม่มี, เพิ่มคลังของผู้ผลิต, ติดตั้ง) ปุ่ม Install ใน App Store ใช้ตัวนี้
            "get" if !crate::debian::is_package(rest) => self.error("usage: sudo debian get PACKAGE   e.g. sudo debian get brave-browser"),
            "get" => {
                if !crate::debian::is_installed() {
                    let _ = writeln!(self, "First Debian itself, from its makers (about 30 MB)...");
                }
                let package = String::from(rest);
                self.start_job(&alloc::format!("debian {}", args), move || crate::debian::prepare(&package).unwrap_or_else(|e| alloc::format!("!{}", e)));
                if let Some((pid, _)) = self.jobs.last() {
                    self.then = Some((*pid, crate::debian::get_line(rest), tasks::cred()));
                }
            }
            "remove" if rest != "--yes" => self.error("this deletes Debian and every program installed in it (your files in /home stay): sudo debian remove --yes"),
            "remove" => self.start_job("debian remove", || crate::debian::remove().unwrap_or_else(|e| e)),
            _ => self.in_debian(args),
        }
    }

    // เตรียมเสร็จแล้ว: ติดตั้งต่อในหน้าต่างนี้ (ผู้ใช้อนุญาตด้วย sudo ตอนสั่งแล้ว)
    fn after_prepare(&mut self, outcome: Outcome) {
        let Some((_, line, cred)) = self.then.take() else { return };
        let result = match outcome {
            Outcome::Ended { exit: Exit::Finished, result, .. } => result.unwrap_or_default(),
            _ => String::from("!it was stopped"),
        };
        if let Some(why) = result.strip_prefix('!') {
            self.notify(&alloc::format!("Nothing was installed: {}", why), Color::Red);
            return;
        }
        if self.foreground.is_some() {
            self.notify("Ready to install, but this window is busy: run the same command again", Color::Yellow);
            return;
        }
        let _who = tasks::AsUser::new(cred);
        self.in_debian(&line);
    }

    // รันบรรทัดนี้ในห้อง Debian ("" = เปิด bash)
    fn in_debian(&mut self, line: &str) {
        let (elf, path, args, cwd, root) = match crate::debian::enter(line, &self.cwd) {
            Ok(x) => x,
            Err(why) => return self.error(&why),
        };
        let name = String::from(line.split_whitespace().next().map_or("debian", crate::fs::base_name));
        let size = (self.rows as u16, self.cols as u16);
        // โปรแกรมเห็น /debian เป็น / ตั้งแต่คำสั่งแรก (งานใหม่รับ Cred ต่อจากเรา)
        let mut cred = tasks::cred();
        cred.root = root;
        let _inside = tasks::AsUser::new(cred);
        match tasks::spawn(&name, true, move || crate::process::run(elf, path, cwd, args, size)) {
            Some(pid) => {
                self.foreground = Some((pid, name));
                self.quiet = true;
            }
            None => self.error("too many tasks running, stop one first (ps, kill PID)"),
        }
    }

    // ข้อความจากโปรแกรม: \u{8} = ถอยลบหนึ่งช่อง, ตัวควบคุมอื่นทิ้ง
    fn program_text(&mut self, text: &str) {
        let vt = self.foreground.as_ref().is_some_and(|(pid, _)| crate::process::is_vt(*pid));
        for c in text.chars() {
            if vt && self.vt_char(c) {
                continue;
            }
            if c == '\u{8}' {
                if self.col > 0 {
                    self.col -= 1;
                    self.chars[self.row][self.col] = BLANK;
                    self.marks[self.row][self.col] = [0; 2];
                }
            } else if c == '\t' {
                // Tab = เว้นไปถึงคอลัมน์ถัดไปที่หาร 8 ลงตัว (print ของ Lua คั่นค่าด้วย Tab)
                self.put_char(' ');
                while self.col % 8 != 0 && self.col > 0 {
                    self.put_char(' ');
                }
            } else if c == '\n' && vt {
                self.index(); // ลงหนึ่งแถว ช่องเดิม (กลับต้นบรรทัดเป็นหน้าที่ของ \r ซึ่งเคอร์เนลเติมให้โปรแกรมทั่วไป)
            } else if c == '\n' || !c.is_control() {
                self.put_char(c);
            }
        }
    }

    // ---------- รหัสควบคุมแบบ VT100 (โปรแกรม Linux) ----------
    // terminal ยุคแรกเป็นเครื่องแยกต่างหาก รับทุกอย่างทางสายเดียว คำสั่ง "ย้ายเคอร์เซอร์/ล้างจอ/เปลี่ยนสี" จึงปนมา
    // กับข้อความ โดยขึ้นต้นด้วย ESC เช่น ESC [ 5 ; 1 H = ไปแถว 5 ช่อง 1 ทุกวันนี้โปรแกรมก็ยังใช้ภาษานี้

    // คืน true = ตัวนี้จัดการแล้ว
    fn vt_char(&mut self, c: char) -> bool {
        if self.escape.is_empty() {
            match c {
                '\u{1b}' => self.escape.push(c),
                '\r' => self.col = 0,
                '\u{8}' => self.col = self.col.min(self.cols).saturating_sub(1), // ถอยอย่างเดียว ไม่ลบ
                '\t' => self.col = ((self.col / 8 + 1) * 8).min(self.cols - 1),
                _ => return false,
            }
            return true;
        }
        self.escape.push(c);
        let kind = self.escape.chars().nth(1).unwrap_or(' ');
        let done = match kind {
            '[' => self.escape.len() > 2 && ('@'..='~').contains(&c),
            ']' => c == '\u{7}' || self.escape.ends_with("\u{1b}\\"), // ตั้งชื่อหน้าต่าง: ไม่ใช้
            '(' | ')' | '#' => self.escape.len() > 2,
            _ => true,
        };
        if done || self.escape.len() > 200 {
            let whole = core::mem::take(&mut self.escape);
            match kind {
                '[' => self.control_sequence(&whole[2..whole.len() - 1], c),
                'M' if self.row == self.area().0 => self.insert_lines(1),
                'M' => self.row = self.row.saturating_sub(1),
                'D' => self.index(),
                'E' => self.new_line(),
                '7' => self.marked = (self.row, self.col, self.color),
                '8' => self.back_to_mark(),
                'c' => {
                    (0..self.rows).for_each(|r| self.erase(r, 0, MAX_COLS));
                    (self.row, self.col, self.color, self.margin) = (0, 0, Color::Normal, None);
                }
                _ => {}
            }
        }
        true
    }

    fn control_sequence(&mut self, body: &str, command: char) {
        if !body.is_ascii() {
            return;
        }
        // ขึ้นต้นด้วยเครื่องหมาย = คนละคำสั่งกับตัวที่ลงท้ายเหมือนกัน: ESC[<u เป็นเรื่องคีย์บอร์ด ไม่ใช่ ESC[u (กลับไปที่จำไว้)
        let private = body.starts_with(['?', '<', '=', '>']);
        if private && !matches!((body.as_bytes()[0], command), (b'?', 'h' | 'l' | 'J' | 'K')) {
            return;
        }
        let numbers: Vec<usize> = body.trim_start_matches(|c| "?>=!".contains(c)).split(';').map(|n| n.parse().unwrap_or(0)).collect();
        let first = numbers[0];
        let n = first.clamp(1, 1000); // ไม่ใส่เลข = 1
        let (last_row, last_col) = (self.rows - 1, self.cols - 1);
        self.col = self.col.min(last_col);
        match command {
            'A' => self.row = self.row.saturating_sub(n),
            'B' | 'e' => self.row = (self.row + n).min(last_row),
            'C' | 'a' => self.col = (self.col + n).min(last_col),
            'D' => self.col = self.col.saturating_sub(n),
            'G' | '`' => self.col = (n - 1).min(last_col),
            'd' => self.row = (n - 1).min(last_row),
            'H' | 'f' => {
                self.row = (n - 1).min(last_row);
                self.col = numbers.get(1).map_or(0, |c| c.saturating_sub(1)).min(last_col);
            }
            'J' => {
                let (row, col) = (self.row, self.col);
                match first {
                    0 => {
                        self.erase(row, col, self.cols);
                        (row + 1..self.rows).for_each(|r| self.erase(r, 0, MAX_COLS));
                    }
                    1 => {
                        (0..row).for_each(|r| self.erase(r, 0, MAX_COLS));
                        self.erase(row, 0, col + 1);
                    }
                    _ => (0..self.rows).for_each(|r| self.erase(r, 0, MAX_COLS)),
                }
            }
            'K' => match first {
                0 => self.erase(self.row, self.col, MAX_COLS),
                1 => self.erase(self.row, 0, self.col + 1),
                _ => self.erase(self.row, 0, MAX_COLS),
            },
            'X' => self.erase(self.row, self.col, (self.col + n).min(MAX_COLS)),
            'P' | '@' => {
                // ลบ / แทรกช่องในบรรทัด
                let (row, col, n) = (self.row, self.col, n.min(self.cols - self.col));
                let (from, to) = if command == 'P' { (col + n..self.cols, col) } else { (col..self.cols - n, col + n) };
                self.chars[row].copy_within(from.clone(), to);
                self.marks[row].copy_within(from.clone(), to);
                self.colors[row].copy_within(from, to);
                if command == 'P' { self.erase(row, self.cols - n, self.cols) } else { self.erase(row, col, col + n) }
            }
            'L' => self.insert_lines(n),
            'M' => {
                let bottom = self.area().1.max(self.row);
                self.shift(self.row, bottom, n);
            }
            'S' if !private => {
                let (top, bottom) = self.area();
                self.shift(top, bottom, n);
            }
            'T' if !private => {
                let ((top, _), row) = (self.area(), self.row);
                self.row = top;
                self.insert_lines(n);
                self.row = row;
            }
            'r' if !private => {
                let (top, bottom) = (n - 1, numbers.get(1).copied().filter(|&b| b > 0).unwrap_or(self.rows).min(self.rows) - 1);
                self.margin = Some((top, bottom)).filter(|&(t, b)| t < b && (t, b) != (0, last_row));
                (self.row, self.col) = (0, 0);
            }
            's' if !private => self.marked = (self.row, self.col, self.color),
            'u' if !private => self.back_to_mark(),
            'm' => {
                let mut rest = numbers.iter().copied();
                while let Some(n) = rest.next() {
                    let c = &mut self.color;
                    match n {
                        0 => *c = Color::Normal,
                        7 => c.flip = true,
                        27 => c.flip = false,
                        30..=37 => c.ink = n as u16 - 30,
                        90..=97 => c.ink = n as u16 - 90 + 8,
                        40..=47 => c.paper = n as u16 - 40,
                        100..=107 => c.paper = n as u16 - 100 + 8,
                        39 => c.ink = DEFAULT,
                        49 => c.paper = DEFAULT,
                        // 38;5;N = ตาราง 256 สี, 38;2;R;G;B = สีเต็ม (48 = สีพื้น) เลขข้างหลังไม่ใช่คำสั่ง ต้องกินไปด้วย
                        38 | 48 => {
                            let color = match rest.next() {
                                Some(5) => rest.next().map(|v| v.min(255) as u16),
                                Some(2) => match (rest.next(), rest.next(), rest.next()) {
                                    (Some(r), Some(g), Some(b)) => {
                                        let part = |v: usize| (v.min(255) >> 3) as u16;
                                        Some(0x8000 | part(r) << 10 | part(g) << 5 | part(b))
                                    }
                                    _ => None,
                                },
                                _ => None,
                            };
                            if let Some(color) = color {
                                if n == 38 { c.ink = color } else { c.paper = color }
                            }
                        }
                        _ => {} // ตัวหนา ขีดเส้นใต้: ไม่มี
                    }
                }
            }
            'h' | 'l' if private => {
                let on = command == 'h';
                match first {
                    25 => self.hide_cursor = !on,
                    47 | 1047 | 1049 => self.other_screen(on),
                    2004 => self.brackets = on,
                    1000 | 1002 | 1003 => self.wants_mouse = on,
                    _ => {}
                }
            }
            // โปรแกรมถามว่าเคอร์เซอร์อยู่ไหน: ตอบกลับเหมือนมีคนพิมพ์
            // โปรแกรมถามว่าเป็นเทอร์มินัลแบบไหน: ตอบแบบจอของ Linux (ไม่ตอบ = บางโปรแกรมรอจนหมดเวลาทุกครั้งที่เปิด)
            'c' if first == 0 => {
                if let Some((pid, _)) = &self.foreground {
                    crate::process::send_input(*pid, "\u{1b}[?6c");
                }
            }
            'n' if first == 6 => {
                if let Some((pid, _)) = &self.foreground {
                    crate::process::send_input(*pid, &alloc::format!("\u{1b}[{};{}R", self.row + 1, self.col + 1));
                }
            }
            _ => {}
        }
    }

    fn erase(&mut self, row: usize, from: usize, to: usize) {
        for col in from..to.min(MAX_COLS) {
            self.chars[row][col] = BLANK;
            self.marks[row][col] = [0; 2];
            self.colors[row][col] = Color { paper: self.color.paper, ..Color::Normal }; // ลบ = ทาด้วยสีพื้นที่ใช้อยู่ (จอ Linux ทำแบบนี้)
        }
    }

    // แถวแรกกับแถวสุดท้ายที่เลื่อนได้
    fn area(&self) -> (usize, usize) {
        self.margin.filter(|m| m.1 < self.rows).unwrap_or((0, self.rows - 1))
    }

    // ลงหนึ่งแถว ถึงแถวสุดท้ายแล้ว = เลื่อนขึ้น
    fn index(&mut self) {
        let (top, bottom) = self.area();
        if self.row != bottom {
            self.row = (self.row + 1).min(self.rows - 1);
        } else if (top, bottom) == (0, self.rows - 1) {
            self.scroll();
        } else {
            self.shift(top, bottom, 1);
        }
    }

    // เอาแถวบนของช่วงนี้ออก n แถว ที่เหลือเลื่อนขึ้น แถวว่างเข้ามาข้างล่าง
    fn shift(&mut self, top: usize, bottom: usize, n: usize) {
        for _ in 0..n.min(bottom + 1 - top) {
            self.chars.remove(top);
            self.marks.remove(top);
            self.colors.remove(top);
            self.chars.insert(bottom, [BLANK; MAX_COLS]);
            self.marks.insert(bottom, [[0; 2]; MAX_COLS]);
            self.colors.insert(bottom, [Color::Normal; MAX_COLS]);
        }
    }

    fn back_to_mark(&mut self) {
        let (row, col, color) = self.marked;
        (self.row, self.col, self.color) = (row.min(self.rows - 1), col.min(self.cols - 1), color);
    }

    fn insert_lines(&mut self, n: usize) {
        let bottom = self.area().1.max(self.row);
        for _ in 0..n.min(bottom + 1 - self.row) {
            self.chars.remove(bottom);
            self.marks.remove(bottom);
            self.colors.remove(bottom);
            self.chars.insert(self.row, [BLANK; MAX_COLS]);
            self.marks.insert(self.row, [[0; 2]; MAX_COLS]);
            self.colors.insert(self.row, [Color::Normal; MAX_COLS]);
        }
    }

    fn other_screen(&mut self, on: bool) {
        self.margin = None;
        if on && self.saved.is_none() {
            self.saved = Some(Picture { chars: self.chars.clone(), marks: self.marks.clone(), colors: self.colors.clone(), row: self.row, col: self.col });
            (0..self.rows).for_each(|r| self.erase(r, 0, MAX_COLS));
        } else if !on {
            let Some(mut p) = self.saved.take() else { return };
            // หน้าต่างอาจเปลี่ยนขนาดระหว่างนั้น: ตัดแถวบนออก หรือเติมแถวว่างข้างล่าง
            while p.chars.len() > self.rows {
                p.chars.remove(0);
                p.marks.remove(0);
                p.colors.remove(0);
                p.row = p.row.saturating_sub(1);
            }
            p.chars.resize(self.rows, [BLANK; MAX_COLS]);
            p.marks.resize(self.rows, [[0; 2]; MAX_COLS]);
            p.colors.resize(self.rows, [Color::Normal; MAX_COLS]);
            (self.chars, self.marks, self.colors) = (p.chars, p.marks, p.colors);
            (self.row, self.col) = (p.row, p.col.min(self.cols));
        }
    }

    // ดึงข้อความที่โปรแกรมพิมพ์มาแสดง และเช็กว่าจบหรือยัง (คืน true ถ้ามีอะไรขึ้นจอ)
    fn poll_program(&mut self) -> bool {
        let Some((pid, _)) = self.foreground else { return false };
        crate::process::set_size(pid, self.rows as u16, self.cols as u16);
        let output = crate::process::take_output(pid);
        let mut printed = !output.is_empty();
        self.program_text(&output);
        let outcome = tasks::collect(pid);
        if let Outcome::Running = outcome {
            return printed;
        }
        let rest = crate::process::take_output(pid); // ข้อความที่พิมพ์ก่อนจบพอดี
        self.program_text(&rest);
        crate::process::forget(pid, false);
        let (_, name) = self.foreground.take().unwrap();
        // โปรแกรมอาจจบโดยไม่คืนจอ (พัง ถูกหยุด)
        self.escape.clear();
        self.hide_cursor = false;
        self.brackets = false;
        self.wants_mouse = false;
        self.color = Color::Normal;
        self.other_screen(false);
        if self.col > 0 {
            self.put_char('\n');
        }
        let (color, text) = match outcome {
            Outcome::Ended { exit: Exit::Finished, result, .. } => (Color::Green, alloc::format!("[{}] {} {}", pid, name, result.unwrap_or_default())),
            Outcome::Ended { exit: Exit::Stopped, .. } => (Color::Yellow, alloc::format!("[{}] {} stopped", pid, name)),
            Outcome::Ended { exit: Exit::Crashed, note, .. } => {
                (Color::Red, alloc::format!("[{}] {} crashed: {} (the rest of the OS is fine)", pid, name, note.as_str()))
            }
            _ => (Color::Yellow, alloc::format!("[{}] {} gone", pid, name)),
        };
        if !(core::mem::take(&mut self.quiet) && (text.ends_with(" exit code 0") || text.ends_with(" exit code 130"))) {
            self.color = color;
            let _ = writeln!(self, "{}", text);
            if let (Color::Red, Some(left)) = (color, crate::storage::almost_full()) {
                let _ = writeln!(self, "The disk is almost full ({} left): programs that save files stop. See Settings > Storage", Size(left));
            }
            self.color = Color::Normal;
        }
        self.prompt();
        printed = true;
        printed
    }

    // แป้นที่กดระหว่างโปรแกรมรันอยู่: Ctrl+C = สั่งหยุด, ที่เหลือส่งให้โปรแกรมอ่านด้วย system call read
    fn program_key(&mut self, pid: u32, key: Key) {
        let vt = crate::process::is_vt(pid);
        match key {
            // โปรแกรม Linux ได้เป็น signal (shell อยู่ต่อ จบแค่คำสั่งที่กำลังทำ) โปรแกรมของเราหยุดทันที
            Key::Ctrl('c') if vt && crate::linux::interrupt(pid) => {}
            Key::Ctrl('c') => {
                let _ = tasks::stop(pid);
                let _ = write!(self, "^C");
            }
            Key::Char('\u{8}') if vt => crate::process::send_input(pid, "\u{7f}"),
            Key::Char('\n') if vt && crate::linux::wants_return(pid) => crate::process::send_input(pid, "\r"),
            Key::Char('\t') if vt && crate::keyboard::shift_held() => crate::process::send_input(pid, "\u{1b}[Z"),
            // วาง (แบบ Windows Terminal) ไม่มีอะไรในคลิปบอร์ด = ส่งเป็นแป้น Ctrl+V ธรรมดา
            Key::Ctrl('v') if !crate::clipboard::get().is_empty() => self.paste_to(pid, vt),
            Key::Ctrl(c) if c.is_ascii_alphabetic() => {
                let mut buffer = [0u8; 4];
                crate::process::send_input(pid, ((c as u8 & 0x1F) as char).encode_utf8(&mut buffer));
            }
            _ if vt && !matches!(key, Key::Char(_)) => {
                let code = match key {
                    Key::Up => "\u{1b}[A",
                    Key::Down => "\u{1b}[B",
                    Key::Right => "\u{1b}[C",
                    Key::Left => "\u{1b}[D",
                    Key::Home => "\u{1b}[H",
                    Key::End => "\u{1b}[F",
                    Key::Delete => "\u{1b}[3~",
                    Key::PageUp => "\u{1b}[5~",
                    Key::PageDown => "\u{1b}[6~",
                    Key::Escape => "\u{1b}",
                    Key::F(n @ 1..=12) => ["\u{1b}OP", "\u{1b}OQ", "\u{1b}OR", "\u{1b}OS", "\u{1b}[15~", "\u{1b}[17~", "\u{1b}[18~", "\u{1b}[19~", "\u{1b}[20~", "\u{1b}[21~", "\u{1b}[23~", "\u{1b}[24~"][n as usize - 1],
                    _ => return,
                };
                crate::process::send_input(pid, code);
            }
            Key::Char(c) => {
                let mut buffer = [0u8; 4];
                crate::process::send_input(pid, c.encode_utf8(&mut buffer));
            }
            _ => {}
        }
    }

    // วางข้อความให้โปรแกรมที่ใช้หน้าต่างนี้อยู่ เหมือนมีคนพิมพ์
    fn paste_to(&mut self, pid: u32, vt: bool) {
        let text = crate::clipboard::get();
        if !vt {
            let first = text.lines().next().unwrap_or(""); // โปรแกรมของเราเองอ่านทีละบรรทัด: ผู้ใช้กด Enter เอง
            return crate::process::send_input(pid, &first.replace(|c: char| c.is_control(), ""));
        }
        let enter = if crate::linux::wants_return(pid) { "\r" } else { "\n" };
        // ตัวควบคุมในข้อความต้องทิ้ง: ไม่งั้นข้อความจากเว็บแกล้งเป็นแป้นลัด หรือปิดกรอบ "นี่คือของที่วาง" เองแล้วสั่งงานต่อได้
        let clean = text.replace("\r\n", "\n").replace(|c: char| c.is_control() && c != '\n' && c != '\t', "").replace('\n', enter);
        let (open, close) = if self.brackets { ("\u{1b}[200~", "\u{1b}[201~") } else { ("", "") };
        crate::process::send_input(pid, &alloc::format!("{}{}{}", open, clean, close));
    }

    // เริ่มงานเบื้องหลัง แล้วจำไว้ว่าเป็นของ terminal นี้
    fn start_job(&mut self, command: &str, job: impl FnOnce() -> String + Send + 'static) {
        let name = command.split(' ').next().unwrap_or(command);
        match tasks::spawn(name, true, job) {
            Some(pid) => {
                let _ = writeln!(self, "[{}] {} started in the background (kill {} stops it)", pid, command, pid);
                self.jobs.push((pid, String::from(command)));
            }
            None => self.error("too many tasks running, stop one first (ps, kill PID)"),
        }
    }

    // cal = ปฏิทินเดือนนี้ หรือ cal เดือน ปี (เช่น cal 2 2028)
    fn cal(&mut self, args: &str) {
        let today = rtc::now();
        let mut parts = args.split_whitespace();
        let month = parts.next().map(|m| m.parse::<u8>());
        let year = parts.next().map(|y| y.parse::<u16>());
        let (month, year) = match (month, year) {
            (None, _) => (today.month, today.year),
            (Some(Ok(m)), None) if (1..=12).contains(&m) => (m, today.year),
            (Some(Ok(m)), Some(Ok(y))) if (1..=12).contains(&m) && y >= 1 => (m, y),
            _ => {
                self.error("usage: cal [MONTH [YEAR]]   e.g. cal 2 2028");
                return;
            }
        };
        for line in crate::calendar::month_text(year, month) {
            let _ = writeln!(self, "{}", line);
        }
    }

    // nice [N] COMMAND: เริ่มคำสั่งด้วยความสำคัญ N (ไม่ใส่ = 10 หลีกทางให้คนอื่น)
    fn nice(&mut self, args: &str) {
        let args = args.strip_prefix("-n").map_or(args, str::trim_start);
        let (nice, line) = match args.split_once(' ') {
            Some((n, rest)) if n.parse::<i8>().is_ok() => (n.parse().unwrap_or(10), rest),
            _ => (10, args),
        };
        if line.is_empty() || line.parse::<i8>().is_ok() {
            self.error("usage: nice [N] COMMAND   (19 = after everybody else, 0 = normal, below 0 only with sudo)");
        } else if nice < 0 && !tasks::cred().is_root() {
            self.error("nice: only root can go below 0 (use sudo)");
        } else {
            // งานใหม่ได้ค่าเดียวกับคนสร้าง: เปลี่ยนของ desktop ชั่วคราว (ตัว desktop เองไม่ได้ใช้ค่านี้)
            tasks::set_nice(0, nice);
            self.run(line);
            tasks::set_nice(0, 0);
        }
    }

    fn renice(&mut self, args: &str) {
        let args = args.strip_prefix("-n").map_or(args, str::trim_start);
        let (nice, pid) = args.split_once(' ').unwrap_or((args, ""));
        let (Ok(nice), Ok(pid)) = (nice.parse::<i8>(), pid.trim().trim_start_matches("-p ").parse::<u32>()) else {
            self.error("usage: renice N PID   (N from -20 to 19, ps shows it as NI)");
            return;
        };
        let me = tasks::cred();
        match tasks::nice_of(pid).filter(|_| pid != 0) {
            None => self.error("renice: no such task"),
            Some((_, uid)) if !me.is_root() && (uid != me.uid || nice < 0) => self.error("renice: not allowed (use sudo)"),
            Some((now, _)) => {
                tasks::set_nice(pid, nice);
                let _ = writeln!(self, "{}: {} -> {}", pid, now, nice.clamp(-20, 19));
            }
        }
    }

    // โปรแกรมที่รันอยู่หน้าจอนี้ (0 = ไม่มี)
    pub fn running(&self) -> u32 {
        self.foreground.as_ref().map_or(0, |(pid, _)| *pid)
    }

    fn ps(&mut self) {
        let _ = writeln!(self, "  PID  USER      NAME          STATE     THR   NI  CPU%   TIME  AGE");
        for t in tasks::list() {
            let owner = users::name_of(t.uid);
            let _ = writeln!(
                self,
                "{:5}  {:<8}  {:<12}  {:<9} {:3}  {:3}  {:4}% {:5}s {:4}s",
                t.id,
                owner,
                t.name.as_str(),
                t.state.name(),
                t.threads,
                t.nice,
                t.cpu_percent,
                t.cpu_seconds,
                t.age_seconds
            );
        }
        let _ = writeln!(self, "context switches so far: {}", tasks::switches());
    }

    // ---------- แสดงผลลงตาราง ----------

    fn put_char(&mut self, c: char) {
        if c == '\n' {
            self.new_line();
            return;
        }
        let g = to_glyph(c);
        // สระบน/ล่าง วรรณยุกต์: ซ้อนบนช่องก่อนหน้า ไม่กินช่องใหม่
        if is_combining(g) && self.col > 0 {
            let slots = &mut self.marks[self.row][self.col - 1];
            if slots[0] == 0 {
                slots[0] = g;
            } else {
                slots[1] = g; // ตัวที่สามขึ้นไปทับตัวที่สอง (ภาษาไทยปกติซ้อนไม่เกินสองตัว)
            }
            return;
        }
        if self.col >= self.cols {
            self.new_line();
        }
        self.chars[self.row][self.col] = g;
        self.marks[self.row][self.col] = [0; 2];
        self.colors[self.row][self.col] = self.color;
        self.col += 1;
    }

    fn new_line(&mut self) {
        self.col = 0;
        self.index();
    }

    // เก็บแถวบนสุดก่อนที่จะหายไปจากจอ (จอสำรองของ vi ไม่เก็บ)
    fn keep_top_row(&mut self) {
        if self.saved.is_some() {
            return;
        }
        let used = (0..self.cols).rev().find(|&c| self.chars[0][c] != BLANK || self.colors[0][c].has_paper()).map_or(0, |c| c + 1);
        self.past.push_back(Line { chars: self.chars[0][..used].to_vec(), marks: self.marks[0][..used].to_vec(), colors: self.colors[0][..used].to_vec() });
        self.pushed += 1;
        if self.view > 0 {
            self.view += 1; // กำลังอ่านของเก่าอยู่: ภาพที่เห็นไม่ขยับ
        }
        if self.past.len() > MAX_PAST {
            self.past.pop_front();
        }
        self.view = self.view.min(self.past.len());
    }

    // แถวที่ index นับแต่เปิดหน้าต่าง None = เก่าจนลืมแล้ว
    fn line_at(&self, index: usize) -> Option<(&[Glyph], &[[Glyph; 2]], &[Color])> {
        if index >= self.pushed {
            let r = index - self.pushed;
            return (r < self.rows).then(|| (&self.chars[r][..self.cols], &self.marks[r][..self.cols], &self.colors[r][..self.cols]));
        }
        let l = self.past.get((index + self.past.len()).checked_sub(self.pushed)?)?;
        let n = l.chars.len().min(self.cols);
        Some((&l.chars[..n], &l.marks[..n], &l.colors[..n]))
    }

    // เลื่อนดู: ลบ = ขึ้นไปหาของเก่า, บวก = ลงมาหาของใหม่
    pub fn scroll_view(&mut self, lines: i32) {
        self.view = (self.view as i64 - lines as i64).clamp(0, self.past.len() as i64) as usize;
    }

    pub fn wheel(&mut self, lines: i32) {
        if let Some((pid, _)) = self.foreground.as_ref().filter(|_| self.wants_mouse) {
            // ปุ่ม 64 = ล้อขึ้น 65 = ล้อลง ที่กลางจอ (ภาษา SGR ที่โปรแกรมรุ่นปัจจุบันใช้) desktop นับล้อหนึ่งรอยเป็น 3 บรรทัด
            let report = alloc::format!("\u{1b}[<{};{};{}M", if lines < 0 { 64 } else { 65 }, self.cols / 2, self.rows / 2);
            (0..lines.unsigned_abs().div_ceil(3).min(5)).for_each(|_| crate::process::send_input(*pid, &report));
            return;
        }
        if self.saved.is_some() && self.foreground.is_some() {
            // โปรแกรมใช้ทั้งจอ (vi, less): ไม่มีของเก่าให้ดู ส่งเป็นลูกศรให้โปรแกรมเลื่อนเอง
            for _ in 0..lines.unsigned_abs().min(9) {
                self.key(if lines < 0 { Key::Up } else { Key::Down });
            }
        } else {
            self.scroll_view(lines);
        }
    }

    // แถบเลื่อน: (รางทั้งแถบ, ตัวเลื่อน) พิกัดในหน้าต่าง None = ยังไม่มีของเก่า
    fn bar(&self) -> Option<(Rect, Rect)> {
        if self.past.is_empty() || self.saved.is_some() {
            return None;
        }
        let track = Rect::new(self.width - BAR_W, 2, BAR_W, self.height - 4);
        let total = (self.past.len() + self.rows) as i32;
        let h = (track.h * self.rows as i32 / total).max(28).min(track.h);
        let y = track.y + (track.h - h) * (self.past.len() - self.view) as i32 / self.past.len() as i32;
        Some((track, Rect::new(track.x + 2, y, BAR_W - 4, h)))
    }

    fn drag_bar(&mut self, y: i32) {
        let Some((track, thumb)) = self.bar() else { return };
        let room = (track.h - thumb.h).max(1);
        let at = (y - track.y - thumb.h / 2).clamp(0, room);
        self.view = self.past.len() - (self.past.len() as i64 * at as i64 / room as i64) as usize;
    }

    // เลื่อนทุกแถวขึ้นหนึ่งแถว แล้วล้างแถวล่างสุด
    fn scroll(&mut self) {
        self.keep_top_row();
        // copy_within = ก๊อปข้อมูลภายใน array เดียวกัน จากช่วง 1.. ไปเริ่มที่ 0
        self.chars.copy_within(1.., 0);
        self.marks.copy_within(1.., 0);
        self.colors.copy_within(1.., 0);
        self.chars[self.rows - 1] = [BLANK; MAX_COLS];
        self.marks[self.rows - 1] = [[0; 2]; MAX_COLS];
        self.colors[self.rows - 1] = [Color::Normal; MAX_COLS];
        // จุดเริ่มบรรทัดคำสั่งเลื่อนขึ้นตามไปด้วย
        self.input_row = self.input_row.saturating_sub(1); // saturating_sub = ลบแต่ไม่ต่ำกว่า 0
    }

    fn clear(&mut self) {
        self.chars = vec![[BLANK; MAX_COLS]; self.rows];
        self.marks = vec![[[0; 2]; MAX_COLS]; self.rows];
        self.colors = vec![[Color::Normal; MAX_COLS]; self.rows];
        self.row = 0;
        self.col = 0;
    }

    // วาดบรรทัดคำสั่งใหม่ทั้งบรรทัด (หลังแทรก/ลบกลางบรรทัด) old_len = จำนวนช่องก่อนแก้ ไว้ลบตัวที่เกิน
    fn redraw_input(&mut self, old_len: usize) {
        self.row = self.input_row;
        self.col = self.input_col;
        self.color = Color::Normal;
        // mem::take = เอาค่าออกมาแล้วทิ้งค่าว่างไว้แทน (ยืม self.line ค้างไว้ระหว่างเรียก put_char ไม่ได้)
        let line = core::mem::take(&mut self.line);
        for c in line.chars() {
            self.put_char(c);
        }
        for _ in str_cells(&line)..old_len {
            self.put_char(' ');
        }
        self.line = line;
        self.place_cursor();
    }

    // ย้ายเคอร์เซอร์บนจอไปตรงตำแหน่ง cursor ในบรรทัด (บรรทัดยาวอาจข้ามหลายแถว)
    fn place_cursor(&mut self) {
        let offset = self.input_col + str_cells(&self.line[..self.cursor]); // cursor เป็นเลขไบต์ แปลงเป็นช่อง
        while self.input_row + offset / self.cols >= self.rows {
            self.scroll();
        }
        self.row = self.input_row + offset / self.cols;
        self.col = offset % self.cols;
    }

    // เปลี่ยนบรรทัดทั้งบรรทัด (ใช้กับประวัติคำสั่ง)
    fn replace_line(&mut self, text: String) {
        let old_len = str_cells(&self.line);
        self.line = text;
        self.cursor = self.line.len();
        self.redraw_input(old_len);
    }

    // ---------- รับแป้นพิมพ์ ----------

    // ว่างอยู่ที่บรรทัดคำสั่ง (ไม่มีโปรแกรมรัน ไม่ได้พิมพ์ค้าง ไม่ได้ถามรหัส)
    pub fn is_idle(&self) -> bool {
        self.foreground.is_none() && self.line.is_empty() && self.ask.is_none() && self.checking.is_none() && self.saved.is_none()
    }

    // รันบรรทัดนี้ในโฟลเดอร์นี้เหมือนผู้ใช้พิมพ์เอง (ปุ่ม Run ของ Text Editor): เห็นคำสั่ง อยู่ในประวัติ กดขึ้นเพื่อรันซ้ำได้
    pub fn type_command(&mut self, dir: &str, line: &str) {
        let go = if self.cwd == dir { None } else { Some(alloc::format!("cd /{}", dir)) };
        for text in go.iter().map(|g| g.as_str()).chain([line]) {
            text.chars().for_each(|c| self.key(Key::Char(c)));
            self.key(Key::Char('\n'));
        }
    }

    pub fn key(&mut self, key: Key) {
        // Shift+PageUp/PageDown/Home/End เลื่อนดูของเก่า (ตอนไม่มีโปรแกรมใช้จออยู่ ไม่ต้องกด Shift ก็ได้)
        let shift = crate::keyboard::shift_held();
        if self.saved.is_none() && (shift || self.foreground.is_none()) {
            let page = self.rows as i32 - 1;
            match key {
                Key::PageUp => return self.scroll_view(-page),
                Key::PageDown => return self.scroll_view(page),
                Key::Home if shift => return self.scroll_view(-(MAX_PAST as i32)),
                Key::End if shift => return self.scroll_view(MAX_PAST as i32),
                _ => {}
            }
        }
        let copying = key == Key::Ctrl('c') && self.has_selection();
        if !copying && !matches!(key, Key::LanguageChanged) {
            self.view = 0; // พิมพ์อะไร = กลับมาที่บรรทัดคำสั่ง
        }
        let old_len = str_cells(&self.line);
        // มีข้อความที่เลือกอยู่ + Ctrl+C = คัดลอก (แบบ Windows Terminal) ไม่ใช่ยกเลิกบรรทัด
        if key == Key::Ctrl('c') {
            if let Some(text) = self.selected_text() {
                crate::clipboard::set(&text);
                self.select = None;
                return;
            }
        }
        self.select = None; // แป้นอื่น = เลิกเลือก
        if self.waiting_password() {
            self.password_key(key);
            return;
        }
        if let Some((pid, _)) = self.foreground {
            self.program_key(pid, key);
            return;
        }
        match key {
            Key::Ctrl('v') => {
                // วางจากคลิปบอร์ด: เอาแค่บรรทัดแรก (กันวางหลายบรรทัดแล้วรันคำสั่งที่ไม่ได้ตั้งใจ)
                let text = crate::clipboard::get();
                let first = text.lines().next().unwrap_or("");
                for c in first.chars().filter(|c| !c.is_control()) {
                    if self.line.len() + c.len_utf8() > MAX_LINE {
                        break;
                    }
                    self.line.insert(self.cursor, c);
                    self.cursor += c.len_utf8();
                }
                self.redraw_input(old_len);
            }
            Key::Char('\n') => {
                self.cursor = self.line.len();
                self.place_cursor();
                self.put_char('\n');
                let line = core::mem::take(&mut self.line);
                self.cursor = 0;
                // จำคำสั่งไว้ในประวัติ (ไม่จำบรรทัดว่าง และไม่จำซ้ำกับคำสั่งก่อนหน้า)
                let command = line.trim();
                if !command.is_empty() && self.history.last().map(|s| s.as_str()) != Some(command) {
                    if self.history.len() == MAX_HISTORY {
                        self.history.remove(0);
                    }
                    self.history.push(String::from(command));
                }
                self.history_pos = self.history.len();
                {
                    // ทำคำสั่งในนามของคนปัจจุบันของ terminal นี้ (หลัง su อาจไม่ใช่คนที่ล็อกอิน desktop)
                    let cred = self.cred();
                    let _as = AsUser::new(cred);
                    self.request_cred = cred;
                    self.run(&line);
                }
                if !self.wants_close && self.foreground.is_none() && !self.waiting_password() {
                    self.prompt();
                }
            }
            Key::Char('\u{8}') => {
                // Backspace: ลบตัวก่อนเคอร์เซอร์
                if self.cursor > 0 {
                    // ลบทีละตัว (ไทย: ลบวรรณยุกต์/สระก่อน แล้วค่อยพยัญชนะ)
                    self.cursor = prev_char(&self.line, self.cursor);
                    self.line.remove(self.cursor);
                    self.redraw_input(old_len);
                }
            }
            Key::Delete => {
                // Delete: ลบตัวที่เคอร์เซอร์ทับอยู่
                if self.cursor < self.line.len() {
                    let end = next_cluster(&self.line, self.cursor);
                    self.line.replace_range(self.cursor..end, ""); // ลบทั้งกลุ่ม
                    self.redraw_input(old_len);
                }
            }
            Key::Char('\t') => self.complete(),
            Key::Char(c) if !c.is_control() => {
                // Key::Char(c) if ... = match แบบมีเงื่อนไขเพิ่ม (match guard)
                if self.line.len() < MAX_LINE {
                    self.line.insert(self.cursor, c); // แทรกตรงเคอร์เซอร์ (ไม่จำเป็นต้องอยู่ท้ายบรรทัด)
                    self.cursor += c.len_utf8(); // ไทยกิน 3 ไบต์
                    self.redraw_input(old_len);
                }
            }
            Key::Left => {
                if self.cursor > 0 {
                    self.cursor = prev_cluster(&self.line, self.cursor);
                    self.place_cursor();
                }
            }
            Key::Right => {
                if self.cursor < self.line.len() {
                    self.cursor = next_cluster(&self.line, self.cursor);
                    self.place_cursor();
                }
            }
            Key::Home => {
                self.cursor = 0;
                self.place_cursor();
            }
            Key::End => {
                self.cursor = self.line.len();
                self.place_cursor();
            }
            Key::Up => {
                if self.history_pos > 0 {
                    if self.history_pos == self.history.len() {
                        self.draft = self.line.clone(); // clone = ก๊อปทั้งก้อน (String ก๊อปด้วย = ไม่ได้)
                    }
                    self.history_pos -= 1;
                    let text = self.history[self.history_pos].clone();
                    self.replace_line(text);
                }
            }
            Key::Down => {
                if self.history_pos < self.history.len() {
                    self.history_pos += 1;
                    let text = if self.history_pos == self.history.len() {
                        core::mem::take(&mut self.draft)
                    } else {
                        self.history[self.history_pos].clone()
                    };
                    self.replace_line(text);
                }
            }
            Key::Ctrl('c') => {
                // ยกเลิกบรรทัดนี้ แสดง ^C แล้วขึ้น prompt ใหม่ (แบบ bash)
                self.cursor = self.line.len();
                self.place_cursor();
                let _ = writeln!(self, "^C");
                self.history_pos = self.history.len();
                self.prompt();
            }
            Key::Ctrl('l') => {
                // ล้างจอ แต่เก็บบรรทัดที่พิมพ์ค้างไว้
                let line = core::mem::take(&mut self.line);
                let cursor = self.cursor;
                self.clear();
                self.prompt();
                self.line = line;
                self.cursor = cursor;
                self.redraw_input(0);
            }
            _ => {}
        }
    }

    // Tab: เติมคำที่พิมพ์ค้างให้ครบ คำแรก = ชื่อคำสั่ง, คำถัดไป = ชื่อไฟล์
    // ถ้ามีหลายตัวเลือก เติมส่วนที่เหมือนกันให้ แล้วแสดงตัวเลือกทั้งหมด
    fn complete(&mut self) {
        if self.cursor != self.line.len() {
            return; // เติมได้เฉพาะตอนเคอร์เซอร์อยู่ท้ายบรรทัด
        }
        // rfind = หาจากด้านหลัง: ช่องว่างตัวสุดท้ายอยู่ไหน คำที่กำลังพิมพ์เริ่มถัดจากนั้น
        let start = self.line.rfind(' ').map(|i| i + 1).unwrap_or(0);
        let word = String::from(&self.line[start..]);
        let first_word = self.line[..start].trim().is_empty();
        let candidates: Vec<String> = if first_word {
            let mut all: Vec<String> = COMMANDS.iter().map(|c| String::from(*c)).chain(crate::apps::commands().into_iter().map(|(n, _)| n)).collect();
            all.retain(|c| c.starts_with(word.as_str()));
            all.sort();
            all.dedup(); // บางคำสั่งมีทั้งของ OS และในชุดเครื่องมือ
            all
        } else {
            // เติม path: ส่วนก่อน / ตัวสุดท้าย = โฟลเดอร์ที่จะดู, ส่วนหลัง = ชื่อที่พิมพ์ค้าง
            let (dir_part, prefix) = match word.rfind('/') {
                Some(i) => (&word[..=i], &word[i + 1..]),
                None => ("", word.as_str()),
            };
            let dir = self.path(dir_part);
            let _as = AsUser::new(self.cred());
            FS.lock()
                .list_dir(&dir)
                .into_iter()
                .filter(|e| e.name.starts_with(prefix))
                .map(|e| alloc::format!("{}{}{}", dir_part, e.name, if e.is_dir { "/" } else { "" }))
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        // ส่วนต้นที่ทุกตัวเลือกเหมือนกัน
        let mut common = candidates[0].clone();
        for c in &candidates[1..] {
            let mut same = common.bytes().zip(c.bytes()).take_while(|(a, b)| a == b).count();
            while !common.is_char_boundary(same) {
                same -= 1; // ห้ามตัดกลางตัวไทย (ตัวละ 3 ไบต์)
            }
            common.truncate(same);
        }
        let old_len = str_cells(&self.line);
        if candidates.len() == 1 && !common.ends_with('/') {
            common.push(' '); // โฟลเดอร์ไม่เติมช่องว่าง จะได้กด Tab ต่อเข้าไปข้างในได้
        }
        if common.len() > word.len() && start + common.len() <= MAX_LINE {
            self.line.truncate(start);
            self.line.push_str(&common);
            self.cursor = self.line.len();
            self.redraw_input(old_len);
        } else if candidates.len() > 1 {
            // แสดงตัวเลือก แล้วขึ้น prompt ใหม่พร้อมบรรทัดเดิม
            self.cursor = self.line.len();
            self.place_cursor(); // ไปท้ายบรรทัดก่อน แล้วค่อยขึ้นบรรทัดใหม่
            let line = core::mem::take(&mut self.line);
            self.put_char('\n');
            for c in &candidates {
                let _ = write!(self, "{}  ", c);
            }
            self.put_char('\n');
            self.prompt();
            self.line = line;
            self.cursor = self.line.len();
            self.redraw_input(0);
        }
    }

    // ---------- shell: แยกคำสั่งแล้วทำงาน ----------

    fn run(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        // split_once(' ') = แยกที่ช่องว่างแรก ได้ (ชื่อคำสั่ง, ส่วนที่เหลือ)
        let (command, args) = match line.split_once(' ') {
            Some((c, a)) => (c, a.trim()),
            None => (line, ""),
        };
        // apt ติดตั้งอะไรไว้ในห้อง Debian พิมพ์ชื่อได้เลย ไม่ต้องเข้าห้องเอง (รวม apt เอง)
        // คำสั่งที่มีแต่ในห้อง Debian: ท่อ, > และตัวแปรให้ bash ของห้องนั้นจัดการทั้งบรรทัด
        let real = if command == "sudo" { args.split_whitespace().next().unwrap_or("") } else { command };
        let debian = real == "debian" || only_in_debian(real);
        if debian && command == real && command != "debian" {
            self.in_debian(line);
            return;
        }
        if !debian && needs_shell(line, command) {
            match tool("sh") {
                Some(shell) => {
                    // ส่งทั้งบรรทัดให้ sh เป็นคำเดียว: ครอบด้วย '...' และแปลง ' ข้างในเป็น '\''
                    let script = alloc::format!("sh -c '{}'", line.replace('\'', "'\\''"));
                    self.start_program(&shell, &script);
                    self.quiet = true;
                }
                None => self.error("pipes (|) need Linux Tools: open the App Store (store) and install it"),
            }
            return;
        }

        match command {
            "help" => {
                let _ = write!(self, "{}", HELP);
            }
            "clear" => {
                self.clear();
                // แบบ Linux: clear ลบของเก่าที่เลื่อนดูได้ด้วย (Ctrl+L แค่ล้างจอ)
                self.past.clear();
                self.view = 0;
                self.select = None;
            }
            "echo" => self.echo(args),
            "ls" => self.ls(args),
            "cd" => self.cd(args),
            "mkdir" => self.mkdir(args),
            "rmdir" => self.rmdir(args),
            "mv" => self.mv(args),
            "cp" => self.cp(args),
            "ln" => self.ln(args),
            "zip" => self.zip(args),
            "unzip" => self.unzip(args),
            "trash" => self.trash(args),
            "files" => {
                let dir = self.path(args);
                if FS.lock().is_dir(&dir) {
                    self.request = Some(Request::Files(dir));
                } else {
                    self.error("files: no such folder");
                }
            }
            "cat" => self.cat(args),
            "touch" => self.touch(args),
            "rm" => self.rm(args),
            "date" => {
                let t = rtc::now();
                let _ = writeln!(
                    self,
                    "{} {} {:2} {:02}:{:02}:{:02} {}",
                    t.weekday_name(),
                    t.month_name(),
                    t.day,
                    t.hour,
                    t.minute,
                    t.second,
                    t.year
                );
            }
            // prof = ดูว่าโปรแกรม user ใช้เวลาอยู่ที่ไหน (ที่อยู่คำสั่งที่เจอบ่อยสุด) ส่งออก serial ด้วย, prof reset = เริ่มจดใหม่
            "prof" => {
                if args == "reset" {
                    crate::profile::reset();
                    let _ = writeln!(self, "profile cleared");
                } else {
                    let report = crate::profile::report(25);
                    serial_println!("{}", report);
                    let _ = write!(self, "{}", report);
                }
            }
            "uptime" => {
                // นับจากจำนวนครั้งที่ตัวจับเวลา (PIT) ส่ง interrupt มา: 100 ครั้ง = 1 วินาที
                let ticks = crate::pic::ticks();
                let seconds = ticks / crate::pic::TIMER_HZ;
                let _ = writeln!(
                    self,
                    "up {}:{:02}:{:02}  ({} timer interrupts)",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60,
                    ticks
                );
            }
            "int3" => {
                // int3 = คำสั่ง breakpoint ของ CPU (ที่ debugger ใช้) ทำให้เกิด exception 3
                // handler นับจำนวนแล้วกลับมาทำงานต่อ แสดงว่า exception กลับมาได้โดยไม่พัง
                unsafe { core::arch::asm!("int3") };
                let count = crate::interrupts::BREAKPOINTS.load(core::sync::atomic::Ordering::Relaxed);
                let _ = writeln!(self, "breakpoint handled, came back safely (count {})", count);
            }
            // งานเบื้องหลังที่ใช้ stack จนล้น: ต้องจบแค่งานนั้น ระบบอยู่ต่อ
            "crash" if args == "stack" => {
                #[inline(never)]
                fn deeper(n: u64) -> u64 {
                    let room = core::hint::black_box([n; 64]);
                    if n == u64::MAX { 0 } else { deeper(n + 1) + room[(n % 64) as usize] }
                }
                self.start_job("crash stack", || alloc::format!("{} (should not get here)", deeper(0)));
            }
            "crash" => {
                // อ่าน address ที่ไม่ได้ map ไว้ (เกิน 4 GiB) → page fault (exception 14) → จอแดง
                // read_volatile = บังคับให้อ่านจริง ไม่ให้คอมไพเลอร์ตัดทิ้ง
                let address = 0xDEAD_BEEF_000 as *const u8;
                let value = unsafe { core::ptr::read_volatile(address) };
                let _ = writeln!(self, "read {} (should not get here)", value);
            }
            "free" => self.free(),
            "history" => {
                // แสดงประวัติคำสั่ง มีเลขลำดับนำหน้าแบบ bash
                let lines: Vec<String> =
                    self.history.iter().enumerate().map(|(i, h)| alloc::format!("{:4}  {}", i + 1, h)).collect();
                for line in lines {
                    let _ = writeln!(self, "{}", line);
                }
            }
            "edit" => {
                if args.is_empty() {
                    self.error("usage: edit FILE");
                } else {
                    let path = self.path(args);
                    self.request = Some(Request::Edit(path));
                }
            }
            "view" => {
                if args.is_empty() {
                    self.error("usage: view PICTURE   (PNG, JPEG or BMP)");
                } else if !FS.lock().exists(&self.path(args)) {
                    self.error("view: no such file");
                } else {
                    let path = self.path(args);
                    self.request = Some(Request::View(path));
                }
            }
            "calc" => {
                if args.is_empty() {
                    self.request = Some(Request::App(String::from("calculator")));
                } else {
                    // ใช้ตัวคำนวณเดียวกับแอป Calculator
                    match crate::calc::evaluate(args) {
                        Ok(value) => {
                            let _ = writeln!(self, "{}", crate::calc::format_number(value));
                        }
                        Err(e) => {
                            let message = alloc::format!("calc: {}", e.message());
                            self.error(&message);
                        }
                    }
                }
            }
            "mem" => self.mem(),
            "ps" => self.ps(),
            "calendar" | "clock" | "calculator" => self.request = Some(Request::App(String::from(command))),
            "store" | "appstore" if args.is_empty() => self.request = Some(Request::Store),
            "store" => self.store(args),
            "cal" => self.cal(args),
            "wallpaper" => {
                if args.is_empty() {
                    let current = crate::wallpaper::load();
                    for (i, w) in crate::wallpaper::WALLPAPERS.iter().enumerate() {
                        let mark = if i == current { "*" } else { " " };
                        let _ = writeln!(self, "{} {}", mark, w.name);
                    }
                    if crate::wallpaper::has_copy() {
                        let _ = writeln!(self, "{} custom", if current == crate::wallpaper::CUSTOM { "*" } else { " " });
                    }
                    let _ = writeln!(self, "usage: wallpaper NAME | PICTURE   (saved in settings.cfg)");
                } else {
                    let picture = self.path(args);
                    let known = crate::wallpaper::find(args).filter(|&i| i != crate::wallpaper::CUSTOM || crate::wallpaper::has_copy());
                    match known {
                        None if crate::image::is_image_name(args) && FS.lock().exists(&picture) => self.request = Some(Request::Picture(picture)),
                        Some(index) => {
                            self.request = Some(Request::Wallpaper(index));
                            self.files_changed = true;
                        }
                        None => self.error("wallpaper: no such name or picture (type wallpaper to see the list)"),
                    }
                }
            }
            "top" | "taskmgr" => self.request = Some(Request::TaskManager),
            "netsettings" => self.request = Some(Request::Settings(crate::settings::Page::Network)),
            "settings" => {
                let page = crate::settings::find_page(args).unwrap_or(crate::settings::Page::Personalization);
                self.request = Some(Request::Settings(page));
            }
            "nice" => self.nice(args),
            "renice" => self.renice(args),
            "kill" => match args.parse::<u32>() {
                // parse::<u32>() = แปลงข้อความเป็นตัวเลข ได้ Result (Ok(เลข) หรือ Err ถ้าไม่ใช่ตัวเลข)
                Ok(pid) if !tasks::cred().is_root() && tasks::owner(pid).map_or(false, |uid| uid != tasks::cred().uid) => {
                    self.error(&alloc::format!("kill: {}: not your task (use sudo)", pid));
                }
                Ok(pid) => match tasks::stop(pid) {
                    Ok(()) => {
                        let _ = writeln!(self, "kill: asked task {} to stop", pid);
                    }
                    Err(e) => {
                        let message = alloc::format!("kill: {}: {}", pid, e);
                        self.error(&message);
                    }
                },
                Err(_) => self.error("usage: kill PID   (see ps for the numbers)"),
            },
            "primes" => {
                let limit = if args.is_empty() { Ok(300_000) } else { args.parse::<u64>() };
                match limit {
                    Ok(n) if n >= 2 && n <= 100_000_000 => {
                        let command = alloc::format!("primes {}", n);
                        // move = closure เอา n ไปเป็นของตัวเอง (งานรันทีหลังในอีก task ยืมของจากที่นี่ไม่ได้)
                        self.start_job(&command, move || jobs::primes(n));
                    }
                    _ => self.error("usage: primes N   (N from 2 to 100000000)"),
                }
            }
            "sleep" => match args.parse::<u64>() {
                Ok(n) if n <= 3600 => {
                    let command = alloc::format!("sleep {}", n);
                    self.start_job(&command, move || jobs::sleep(n));
                }
                _ => self.error("usage: sleep SECONDS   (up to 3600)"),
            },
            "gfxbench" => self.start_job("gfxbench", crate::framebuffer::bench_job),
            "spin" => self.start_job("spin", jobs::spin),
            "beep" => {
                // beep [ความถี่ Hz] [นานกี่ ms]
                let mut parts = args.split_whitespace().map(|p| p.parse::<u64>());
                match (parts.next(), parts.next()) {
                    (None, _) => crate::sound::beep(880, 200),
                    (Some(Ok(hz)), None) if (20..=20000).contains(&hz) => crate::sound::beep(hz as u32, 200),
                    (Some(Ok(hz)), Some(Ok(ms))) if (20..=20000).contains(&hz) && ms <= 10_000 => crate::sound::beep(hz as u32, ms),
                    _ => self.error("usage: beep [HZ 20-20000] [MS]   e.g. beep 440 500"),
                }
            }
            "bluetooth" => {
                let s = crate::bluetooth::info();
                let (verb, who) = args.split_once(' ').unwrap_or((args, ""));
                let same = |name: &str, address: &[u8; 6]| !who.is_empty() && (name.eq_ignore_ascii_case(who) || crate::bt_host::text(address).eq_ignore_ascii_case(who));
                let mine = s.mine.iter().find(|m| same(&m.name, &m.address)).map(|m| (m.address, m.le));
                let near = s.devices.iter().find(|d| same(&d.name, &d.address)).map(|d| (d.address, d.le));
                match (verb, mine, near) {
                    ("", ..) => {}
                    ("search", ..) => crate::bluetooth::search(),
                    ("connect", Some((a, le)), _) | ("connect", None, Some((a, le))) => {
                        crate::bluetooth::connect(a, le);
                        let _ = writeln!(self, "connecting; see Settings > Bluetooth (a keyboard asks for a code shown there)");
                        return;
                    }
                    ("disconnect", Some((a, _)), _) => return crate::bluetooth::disconnect(a),
                    ("remove", Some((a, _)), _) => return crate::bluetooth::forget(a),
                    ("connect" | "disconnect" | "remove", ..) => return self.error("bluetooth: no such device"),
                    _ => return self.error("usage: bluetooth [search | connect NAME | disconnect NAME | remove NAME]"),
                }
                let _ = writeln!(self, "{}{}", s.status, if s.searching { "  (searching)" } else { "" });
                for m in &s.mine {
                    let state = match m.power {
                        crate::bluetooth::Power::On => "connected",
                        crate::bluetooth::Power::Connecting => "connecting",
                        crate::bluetooth::Power::Off => "paired",
                    };
                    let _ = writeln!(self, "* {}  {:<10}  {:<10}  {}", crate::bt_host::text(&m.address), state, m.kind.name(), m.name);
                }
                if let Some((_, text)) = &s.message {
                    let _ = writeln!(self, "{}", text);
                }
                for d in &s.devices {
                    let _ = writeln!(self, "  {}  {:>4} dBm  {:<10}  {}", d.address_text(), d.rssi, d.kind.name(), d.title());
                }
            }
            "volume" => {
                match args {
                    "" => {}
                    "mute" => crate::audio::set_muted(!crate::audio::muted()),
                    _ => match args.trim_end_matches('%').parse::<u8>() {
                        Ok(v) if v <= 100 => crate::audio::set_volume(v),
                        _ => {
                            self.error("usage: volume [0-100 | mute]");
                            return;
                        }
                    },
                }
                if !args.is_empty() {
                    crate::audio::save_settings();
                }
                let s = crate::audio::info();
                let card = if s.card.is_empty() { "no sound card" } else { &s.card };
                let _ = writeln!(self, "volume {}%{}  ({})", s.volume, if s.muted { " (muted)" } else { "" }, card);
                let late = crate::audio::LATE.load(core::sync::atomic::Ordering::Relaxed);
                if late > 0 {
                    let _ = writeln!(self, "  sound was interrupted {} time(s) because the computer was too busy", late);
                }
                for (name, plugged, on) in &s.outputs {
                    let state = match plugged { Some(true) => "plugged in", Some(false) => "nothing plugged in", None => "always on" };
                    let _ = writeln!(self, "  {} {} - {}", if *on { "*" } else { " " }, name, state);
                }
            }
            "play" if crate::music::is_music_name(args) || crate::video::is_video_name(args) => {
                let path = self.path(args);
                if crate::fs::FS.lock().exists(&path) {
                    self.request = Some(Request::View(path));
                } else {
                    self.error("play: no such file");
                }
            }
            "play" => {
                // play โน้ต... (ไม่ใส่ = ทำนองตัวอย่าง) เล่นในงานเบื้องหลัง พิมพ์ต่อได้ระหว่างเล่น
                let text = if args.is_empty() { crate::sound::DEMO } else { args };
                match crate::sound::parse_melody(text) {
                    Ok(notes) if !notes.is_empty() => {
                        let command = alloc::format!("play {}", args);
                        self.start_job(command.trim_end(), move || crate::sound::play(&notes, 250));
                    }
                    Ok(_) => self.error("play: no notes"),
                    Err(e) => self.error(&alloc::format!("play: {}", e)),
                }
            }
            "crashjob" => self.start_job("crashjob", jobs::crash),
            "panicjob" => self.start_job("panicjob", jobs::panic_job),
            "ifconfig" => self.ifconfig(),
            "ping" if !args.is_empty() => {
                let host = String::from(args);
                let command = alloc::format!("ping {}", host);
                self.start_job(&command, move || net_jobs::ping(&host));
            }
            "ping" => self.error("usage: ping [-4 | -6] HOST   (e.g. ping 10.0.2.2 or ping example.com)"),
            "nslookup" if !args.is_empty() => {
                let host = String::from(args);
                let command = alloc::format!("nslookup {}", host);
                self.start_job(&command, move || net_jobs::nslookup(&host));
            }
            "browser" | "netsurf" => {
                let address = if args.is_empty() { None } else { Some(String::from(args)) };
                self.request = Some(Request::Browser(address));
            }
            "wget" if !args.is_empty() => {
                let mut words = args.split_whitespace();
                let address = String::from(words.next().unwrap_or("").trim_matches(|c| c == '"' || c == '\''));
                // ไม่ได้บอกชื่อไฟล์ = ตั้งชื่อเองแล้วเก็บในโฟลเดอร์ปัจจุบัน
                let file = words.next().map(|f| self.path(f));
                let dir = self.cwd.clone();
                let command = alloc::format!("wget {}", address);
                self.files_changed = true;
                self.start_job(&command, move || net_jobs::wget(&address, file, &dir));
            }
            "wget" => self.error("usage: wget URL [FILE]   (e.g. wget example.com, wget https://example.com)"),
            "nslookup" => self.error("usage: nslookup NAME   (e.g. nslookup example.com)"),
            "mount" => self.mount(args),
            "swapon" | "swapoff" => self.swap(command),
            "osupdate" => self.os_update(args),
            "growdisk" | "cryptdisk" | "quota" | "setquota" | "repquota" => self.disk_command(command, args),
            "df" => match crate::storage::info() {
                // df = disk free: ใช้ดิสก์ไปเท่าไร
                Some(d) => {
                    let _ = writeln!(self, "disk      {:>10}  ({})", Size(d.disk_bytes as usize), d.place);
                    let _ = writeln!(self, "  size    {:>10}  ext4", Size(d.capacity));
                    let _ = writeln!(self, "  used    {:>10}  {}%", Size(d.used), d.used * 100 / d.capacity.max(1));
                    let _ = writeln!(self, "  free    {:>10}", Size(d.capacity - d.used));
                    let _ = writeln!(self, "  saved {} times since the start", d.generation);
                }
                None if crate::storage::problem().is_some() => {
                    self.error(&alloc::format!("df: {}", crate::storage::problem().unwrap_or("")));
                    self.error("    files are in RAM only and are lost on restart");
                }
                None => self.error("df: no disk - files are in RAM only and are lost on restart"),
            },
            "uname" => {
                if args == "-a" {
                    let _ = writeln!(self, "MyRustOS myos {} x86_64", crate::update::VERSION);
                } else {
                    let _ = writeln!(self, "MyRustOS");
                }
            }
            "licenses" => {
                // สัญญาของฟอนต์กำหนดให้ข้อความนี้ติดไปกับ OS: วางเป็นไฟล์แล้วเปิดใน Editor (ยาวเกินจอ Terminal)
                let path = crate::fs::join(&users::home(), "font-licenses.txt");
                let text = concat!(
                    "Inter (Latin letters)\n\n", include_str!("../third_party/fonts/OFL-Inter.txt"),
                    "\n\n==========\n\nNoto Sans Thai (Thai letters)\n\n", include_str!("../third_party/fonts/OFL-NotoSansThai.txt")
                );
                let there = FS.lock().exists(&path); // มีไฟล์ชื่อนี้แล้ว: ไม่เขียนทับ
                let wrote = if there { Ok(()) } else { FS.lock().write(&path, text.as_bytes(), false) };
                match wrote {
                    Ok(_) => self.request = Some(Request::Edit(path)),
                    Err(e) => {
                        let _ = writeln!(self, "licenses: {}", e);
                    }
                }
            }
            "cores" => {
                for (i, load) in tasks::core_load().into_iter().enumerate() {
                    let bar = "#".repeat(load as usize / 5);
                    let _ = writeln!(self, "core {:2}  {:3}%  {}", i, load, bar);
                }
            }
            // gpu check [วินาที] = รอก่อนค่อยตรวจ (จะได้กางเมนูของโปรแกรมไว้ให้มันตรวจด้วย)
            "gpu" if args.trim().starts_with("check") => {
                let wait = args.trim()[5..].trim().parse::<u64>().unwrap_or(0).min(60);
                self.start_job("gpu check", move || {
                    crate::tasks::sleep(wait * 100);
                    crate::compose::check_job()
                })
            }
            "gpu" if args.trim() == "test" => self.start_job("gpu test", crate::virgl::test),
            "gpu" => {
                for card in crate::gpu::cards() {
                    let _ = writeln!(self, "{}", card.name());
                    for (label, value) in card.details() {
                        let _ = writeln!(self, "  {:<12} {}", label, value);
                    }
                }
                let _ = writeln!(self, "The CPU draws the screen, the card shows it. \"gpu test\" tries the 3D mode of a virtio card.");
            }
            "whoami" => {
                let name = users::name_of(tasks::cred().uid);
                let _ = writeln!(self, "{}", name);
            }
            "id" | "groups" => self.id(args),
            "sudo" => self.sudo(args),
            "su" => self.su(args),
            "passwd" => self.passwd(args),
            "useradd" | "adduser" | "userdel" | "groupadd" | "usermod" => self.accounts(command, args),
            "chmod" | "chown" | "chgrp" => self.change_meta(command, args),
            "users" => {
                for u in users::all() {
                    let admin = if users::is_admin(&u) { "  (sudo)" } else { "" };
                    let _ = writeln!(self, "{:<16} {:5}  /{}{}", u.name, u.uid, u.home, admin);
                }
            }
            "pwd" => {
                let cwd = self.cwd.clone();
                let _ = writeln!(self, "/{}", cwd);
            }
            "exit" if self.shells.len() > 1 => {
                self.shells.pop(); // กลับเป็นคนก่อนหน้า su
                self.cwd = self.user().home.clone();
            }
            "exit" => self.wants_close = true,
            "reboot" => crate::power::restart(), // รอบันทึกไฟล์ก่อน
            "poweroff" | "shutdown" => crate::power::off(),
            "run" if !args.is_empty() => {
                let name = args.split_whitespace().next().unwrap_or("");
                self.start_program(name, args);
            }
            // ชื่อโปรแกรมที่มากับ OS พิมพ์ตรง ๆ ได้ (แบบ /bin ของ Unix)
            _ if crate::programs::find(command).is_some() => self.start_program(command, line),
            _ if installed_program(command).is_some() => {
                // โปรแกรมใน /bin (แบบ PATH ของ Unix)
                let path = installed_program(command).unwrap_or_default();
                self.start_program(&path, line)
            }
            "tools" => {
                let commands = crate::apps::commands();
                if commands.is_empty() {
                    let _ = writeln!(self, "No tools are installed. Open the App Store (store) and install Linux Tools.");
                } else {
                    let names: Vec<&str> = commands.iter().map(|(n, _)| n.as_str()).collect();
                    let _ = writeln!(self, "{}\n{} commands from the App Store. Try:  grep -n word FILE   find . -name '*.txt'   awk --help", names.join(" "), names.len());
                }
            }
            _ if tool(command).is_some() => {
                let path = tool(command).unwrap_or_default();
                // "python3 -m pip: pip" = คำสั่ง pip คือโปรแกรม python3 ที่มีตัวเลือก -m pip นำหน้า
                match path.split_once(' ') {
                    Some((program, options)) => {
                        let rest = line.strip_prefix(command).unwrap_or("");
                        let line = alloc::format!("{} {}{}", crate::fs::base_name(program), options, rest);
                        self.start_program(program, &line);
                    }
                    None => self.start_program(&path, line),
                }
                self.quiet = true; // เครื่องมือแบบ Unix: สำเร็จแล้วไม่ต้องบอก
            }
            "debian" => self.debian(args),
            _ if command.contains('/') => self.start_program(command, line), // ./ไฟล์ หรือ /ที่/อยู่ แบบ Unix
            _ if crate::apps::installed().iter().any(|a| a.id == command) => self.request = Some(Request::App(String::from(command))),
            _ => {
                self.color = Color::Red;
                let _ = writeln!(self, "{}: command not found", command);
                self.color = Color::Normal;
            }
        }
    }

    // ifconfig = ดูการ์ดแลนและที่อยู่ IP ของเรา
    fn ifconfig(&mut self) {
        match (net::status(), net::info()) {
            (net::Status::NoCard, _) => self.error("ifconfig: no network card (start QEMU with .\\run.ps1, it adds one)"),
            (_, None) => self.error("ifconfig: the network is still starting, try again"),
            (status, Some(i)) => {
                let _ = writeln!(self, "eth0  {}  MAC {}  ({})", i.card, i.mac, status.text());
                if status == net::Status::Ready {
                    for ip in &i.v6 {
                        let _ = writeln!(self, "      inet6 {}", ip);
                    }
                    if let Some(router) = i.gateway6 {
                        let _ = writeln!(self, "      gateway {}", router);
                    }
                    if i.ip != net::Ip::ZERO {
                        let _ = writeln!(self, "      inet {}  netmask {}", i.ip, i.netmask);
                    }
                    let dns_note = if i.custom_dns { " (custom)" } else { "" };
                    if i.gateway != net::Ip::ZERO {
                        let _ = writeln!(self, "      gateway {}", i.gateway);
                    }
                    let _ = writeln!(self, "      dns {}{}", i.dns, dns_note);
                }
                let _ = writeln!(self, "      RX {} packets ({} bytes)  TX {} packets ({} bytes)", i.rx_packets, i.rx_bytes, i.tx_packets, i.tx_bytes);
                let _ = writeln!(self, "      open TCP connections: {}", i.sockets);
            }
        }
    }

    fn error(&mut self, message: &str) {
        self.color = Color::Red;
        let _ = writeln!(self, "{}", message);
        self.color = Color::Normal;
    }

    // echo TEXT, echo TEXT > FILE, echo TEXT >> FILE
    fn echo(&mut self, args: &str) {
        let Some(pos) = args.find('>') else {
            // let ... else = ถ้าไม่ตรงรูปแบบ ให้ทำบล็อก else (ซึ่งต้องออกจากฟังก์ชัน)
            let _ = writeln!(self, "{}", args);
            return;
        };
        let text = args[..pos].trim();
        let rest = &args[pos..];
        let (append, name) = match rest.strip_prefix(">>") {
            Some(name) => (true, name.trim()),
            None => (false, rest[1..].trim()),
        };
        let path = self.path(name);
        let name = path.as_str();
        let result = if crate::fs::is_mounted(name) {
            // ดิสก์ FAT: ต่อท้าย = อ่านของเดิมมาต่อ แล้วเขียนทั้งไฟล์ใหม่
            let mut data = if append { crate::fs::read_any(name).unwrap_or_default() } else { Vec::new() };
            data.extend_from_slice(text.as_bytes());
            data.push(b'\n');
            crate::fs::write_any(name, &data)
        } else {
            let mut fs = FS.lock();
            fs.write(name, text.as_bytes(), append).and_then(|_| fs.write(name, b"\n", true))
        }; // ปลดล็อก FS ตรงนี้ ก่อนเขียนข้อความลง terminal
        self.files_changed = true;
        if let Err(e) = result {
            let mut msg: StrBuf<80> = StrBuf::new();
            let _ = write!(msg, "echo: {}: {}", name, e);
            self.error(msg.as_str());
        }
    }

    // แปลงสิ่งที่พิมพ์เป็น path เต็ม (นับจากโฟลเดอร์ปัจจุบัน)
    fn path(&self, input: &str) -> String {
        // ~ = บ้านของคนปัจจุบัน
        match input.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => crate::fs::resolve(&self.user().home, rest.trim_start_matches('/')),
            _ => crate::fs::resolve(&self.cwd, input),
        }
    }

    // แสดง error แบบ "คำสั่ง: ชื่อ: สาเหตุ"
    fn fs_error(&mut self, command: &str, name: &str, e: crate::fs::FsError) {
        let message = alloc::format!("{}: {}: {}", command, name, e);
        self.error(&message);
    }

    // ls [-l] [DIR]: โฟลเดอร์แสดงเป็นสีฟ้ามี / ต่อท้าย (แบบ ls --color ของ Linux)
    fn ls(&mut self, args: &str) {
        let mut long = false;
        let mut all = false;
        let mut target = "";
        for word in args.split_whitespace() {
            match word {
                "-l" => long = true,
                "-a" => all = true,
                "-la" | "-al" => {
                    long = true;
                    all = true;
                }
                _ => target = word,
            }
        }
        let dir = self.path(target);
        let refused = FS.lock().check(&dir, crate::fs::R).err().filter(|e| matches!(e, crate::fs::FsError::Denied));
        if let Some(e) = refused {
            self.fs_error("ls", if target.is_empty() { "." } else { target }, e);
            return;
        }
        // ก๊อปรายชื่อออกมาก่อน แล้วค่อยปลดล็อก FS (ระหว่างถือล็อกห้ามทำงานนาน)
        let entries = {
            let fs = FS.lock();
            if !fs.is_dir(&dir) {
                fs.stat(&dir).ok().filter(|_| !target.is_empty()).map(|e| vec![e]) // ls ไฟล์เดียว
            } else {
                let mut entries = fs.list_dir(&dir);
                if !all {
                    entries.retain(|e| !e.name.starts_with('.')); // ชื่อขึ้นต้นด้วยจุด = ซ่อน (แบบ Unix)
                }
                Some(entries)
            }
        };
        let Some(entries) = entries else {
            self.fs_error("ls", target, crate::fs::FsError::NoFolder);
            return;
        };
        let count = entries.len();
        if long {
            let _ = writeln!(self, "total {}", count);
        }
        for (i, e) in entries.iter().enumerate() {
            let shown = match &e.link {
                Some(target) if long => alloc::format!("{} -> {}", e.name, target),
                Some(_) => alloc::format!("{}@", e.name),
                None if e.is_dir => alloc::format!("{}/", e.name),
                None => e.name.clone(),
            };
            if long {
                let (owner, group) = (users::name_of(e.meta.uid), users::group_name(e.meta.gid));
                let _ = write!(self, "{}{} {:<8} {:<8} {:7} {} ", if e.link.is_some() { 'l' } else if e.is_dir { 'd' } else { '-' }, e.meta.text(), owner, group, e.link.as_ref().map_or(e.size, |t| t.len()), when(e.mtime));
            } else if self.col + str_cells(&shown) + 2 > self.cols && self.col > 0 {
                // หลายชื่อต่อบรรทัด ขึ้นบรรทัดใหม่ถ้าไม่พอ
                self.put_char('\n');
            }
            if e.is_dir {
                self.color = Color::Blue;
            }
            let _ = write!(self, "{}", shown);
            self.color = Color::Normal;
            if long {
                self.put_char('\n');
            } else {
                let _ = write!(self, "  ");
                if i + 1 == count {
                    self.put_char('\n');
                }
            }
        }
    }

    fn cd(&mut self, args: &str) {
        // cd เฉย ๆ = กลับบ้าน
        let dir = if args.is_empty() { self.user().home.clone() } else { self.path(args) };
        let enter = FS.lock().check(&dir, crate::fs::X); // เข้าโฟลเดอร์ = ต้องมีสิทธิ์ x
        if let Err(e @ crate::fs::FsError::Denied) = enter {
            self.fs_error("cd", args, e);
        } else if FS.lock().is_dir(&dir) {
            self.cwd = dir;
        } else {
            self.fs_error("cd", args, crate::fs::FsError::NoFolder);
        }
    }

    fn mkdir(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: mkdir NAME");
            return;
        }
        let path = self.path(args);
        let result = crate::fs::mkdir_any(&path);
        self.files_changed = true;
        if let Err(e) = result {
            self.fs_error("mkdir", args, e);
        }
    }

    fn rmdir(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: rmdir NAME   (the folder must be empty)");
            return;
        }
        let path = self.path(args);
        let result = if crate::fs::is_mounted(&path) { crate::fs::remove_any(&path) } else { FS.lock().rmdir(&path) };
        self.files_changed = true;
        match result {
            Ok(()) => {
                // ลบโฟลเดอร์ที่เราอยู่ข้างใน: ถอยออกมาที่แม่
                if self.cwd == path || self.cwd.starts_with(&alloc::format!("{}/", path)) {
                    self.cwd = String::from(crate::fs::parent(&path));
                }
            }
            Err(e) => self.fs_error("rmdir", args, e),
        }
    }

    // cp [-r] FROM TO: ถ้า TO เป็นโฟลเดอร์ที่มีอยู่ = ก๊อปเข้าไปข้างใน (ชื่อเดิม)
    fn cp(&mut self, args: &str) {
        let recursive = args.split_whitespace().any(|w| w == "-r");
        let names: Vec<&str> = args.split_whitespace().filter(|w| *w != "-r").collect();
        let [from, to] = names[..] else {
            // [a, b] = names[..] : แยก slice ที่มี 2 ตัวพอดี ไม่ใช่ 2 ตัว → else
            self.error("usage: cp [-r] FROM TO   (TO can be a folder)");
            return;
        };
        let old = self.path(from);
        let mut new = self.path(to);
        if crate::fs::is_mounted(&old) || crate::fs::is_mounted(&new) || crate::fs::size_of(&old) > crate::fs::QUICK {
            // ของใหญ่ หรือเกี่ยวกับดิสก์ FAT: อาจนาน ทำในงานเบื้องหลัง พิมพ์คำสั่งอื่นต่อได้
            let (old_dir, new_dir) = { let fs = FS.lock(); (fs.is_dir(&old), fs.is_dir(&new)) };
            if old_dir && !recursive {
                self.error("cp: that is a folder, use cp -r");
                return;
            }
            if new_dir {
                new = crate::fs::join(&new, crate::fs::base_name(&old));
            }
            self.start_job(&alloc::format!("cp {} {}", from, to), move || match crate::fs::copy_any(&old, &new) {
                Ok(n) => alloc::format!("copied {} file(s) to /{}", n, new),
                Err(e) => alloc::format!("cp failed: {}", e),
            });
            return;
        }
        let result = {
            let mut fs = FS.lock();
            if fs.is_dir(&new) {
                new = crate::fs::join(&new, crate::fs::base_name(&old));
            }
            if fs.is_dir(&old) && !recursive {
                Err(crate::fs::FsError::IsFolder)
            } else {
                fs.copy(&old, &new)
            }
        };
        self.files_changed = true;
        match result {
            Err(crate::fs::FsError::IsFolder) => self.error("cp: that is a folder, use cp -r"),
            Err(e) => self.fs_error("cp", from, e),
            Ok(()) => {}
        }
    }

    // zip NAME.zip FILES... = บีบ  unzip FILE.zip [-d DIR] = แตก  unzip -l FILE.zip = ดูรายชื่อ
    fn zip(&mut self, args: &str) {
        let words = crate::linux::split_words(args);
        let [out, files @ ..] = &words[..] else { return self.error("usage: zip NAME.zip FILES...") };
        if files.is_empty() {
            return self.error("usage: zip NAME.zip FILES...");
        }
        let mut out = self.path(out);
        if !crate::archive::is_zip(&out) {
            out.push_str(".zip");
        }
        if FS.lock().exists(&out) {
            return self.error("zip: that file already exists");
        }
        let files: Vec<String> = files.iter().map(|f| self.path(f)).collect();
        if let Some(missing) = files.iter().find(|f| !FS.lock().exists(f)) {
            let missing = missing.clone();
            return self.fs_error("zip", &missing, crate::fs::FsError::NotFound);
        }
        self.files_changed = true;
        self.start_job(&alloc::format!("zip {}", args), move || match crate::archive::create(&files, &out) {
            Ok(n) => alloc::format!("{} files in {}", n, crate::fs::base_name(&out)),
            Err(e) => alloc::format!("zip: {}", e),
        });
    }

    fn unzip(&mut self, args: &str) {
        let mut words = crate::linux::split_words(args);
        let list = words.iter().position(|w| w == "-l").map(|i| words.remove(i)).is_some();
        let dir = match words.iter().position(|w| w == "-d") {
            Some(i) if i + 1 < words.len() => {
                words.remove(i);
                self.path(&words.remove(i))
            }
            _ => self.cwd.clone(),
        };
        let [file] = &words[..] else { return self.error("usage: unzip FILE.zip [-d DIR]   |   unzip -l FILE.zip") };
        let file = self.path(file);
        if !list && !FS.lock().is_dir(&dir) {
            return self.error("unzip: no such folder");
        }
        self.files_changed = true;
        self.start_job(&alloc::format!("unzip {}", args), move || {
            let done = if list { crate::archive::listing(&file) } else { crate::archive::extract(&file, &dir).map(|(to, n)| alloc::format!("{} files in {}", n, crate::fs::base_name(&to))) };
            done.unwrap_or_else(|e| alloc::format!("unzip: {}", e))
        });
    }

    // ln -s TARGET NAME = ทางลัด (จำแค่ path), ln FILE NAME = ชื่อที่สองของไฟล์เดิม (hard link)
    fn ln(&mut self, args: &str) {
        let soft = args.split_whitespace().any(|w| w == "-s");
        let names: Vec<&str> = args.split_whitespace().filter(|w| *w != "-s").collect();
        let [target, name] = names[..] else {
            self.error("usage: ln -s TARGET NAME   (shortcut)   |   ln FILE NAME   (second name)");
            return;
        };
        let mut new = self.path(name);
        if FS.lock().is_dir(&new) {
            new = crate::fs::join(&new, crate::fs::base_name(target));
        }
        let old = self.path(target);
        let result = if soft { FS.lock().symlink(target, &new) } else { FS.lock().link(&old, &new) };
        self.files_changed = true;
        if let Err(e) = result {
            self.fs_error("ln", name, e);
        }
    }

    // trash = ดูของในถังขยะ, trash empty = เทถัง (ลบถาวร)
    fn trash(&mut self, args: &str) {
        if args == "empty" {
            let bin = users::trash_dir();
            FS.lock().empty_trash(&bin);
            self.files_changed = true;
            let _ = writeln!(self, "trash is empty");
            return;
        }
        let entries: Vec<crate::fs::Entry> = {
            let bin = users::trash_dir();
            let fs = FS.lock();
            fs.list_dir(&bin).into_iter().filter(|e| !e.name.starts_with('.')).collect()
        };
        if entries.is_empty() {
            let _ = writeln!(self, "trash is empty");
        }
        for e in &entries {
            let _ = writeln!(self, "{}{}", e.name, if e.is_dir { "/" } else { "" });
        }
    }

    // mv OLD NEW: ถ้า NEW เป็นโฟลเดอร์ที่มีอยู่ = ย้ายเข้าไปข้างใน (ชื่อเดิม) ไม่งั้น = เปลี่ยนชื่อ
    fn mv(&mut self, args: &str) {
        let mut words = args.split_whitespace();
        let (Some(from), Some(to), None) = (words.next(), words.next(), words.next()) else {
            self.error("usage: mv OLD NEW   (NEW can be a folder)");
            return;
        };
        let old = self.path(from);
        let mut new = self.path(to);
        if crate::fs::is_mounted(&old) || crate::fs::is_mounted(&new) {
            if FS.lock().is_dir(&new) {
                new = crate::fs::join(&new, crate::fs::base_name(&old));
            }
            // ดิสก์เดียวกัน = แค่ย้ายรายการในโฟลเดอร์ (เร็ว ข้อมูลไม่ขยับ)
            if !crate::fs::cross_disk(&old, &new) {
                let result = crate::fs::rename_any(&old, &new);
                self.files_changed = true;
                if let Err(e) = result {
                    self.fs_error("mv", from, e);
                }
                return;
            }
            // ข้ามดิสก์ = ก๊อปแล้วลบต้นฉบับ (ก๊อปไม่ครบ = ไม่ลบ)
            self.start_job(&alloc::format!("mv {} {}", from, to), move || {
                match crate::fs::copy_any(&old, &new).and_then(|n| crate::fs::remove_tree_any(&old).map(|_| n)) {
                    Ok(n) => alloc::format!("moved {} file(s) to /{}", n, new),
                    Err(e) => alloc::format!("mv failed: {}", e),
                }
            });
            return;
        }
        let result = {
            let mut fs = FS.lock();
            if fs.is_dir(&new) {
                new = crate::fs::join(&new, crate::fs::base_name(&old));
            }
            fs.rename(&old, &new)
        };
        self.files_changed = true;
        if let Err(e) = result {
            self.fs_error("mv", from, e);
        }
    }

    fn cat(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: cat FILE...");
            return;
        }
        for name in args.split_whitespace() {
            // ก๊อปเนื้อหาออกมาเป็น String ก่อน แล้วค่อยปลดล็อก FS
            // from_utf8_lossy = แปลงไบต์เป็นข้อความ ตัวที่ไม่ใช่ UTF-8 แทนด้วยเครื่องหมาย ? แทนที่จะ error
            let path = self.path(name);
            let result = crate::fs::read_any(&path).map(|data| String::from_utf8_lossy(&data).into_owned());
            match result {
                Ok(content) => {
                    let _ = write!(self, "{}", content.as_str());
                    if !content.as_str().ends_with('\n') && !content.is_empty() {
                        self.put_char('\n');
                    }
                }
                Err(e) => {
                    let mut msg: StrBuf<80> = StrBuf::new();
                    let _ = write!(msg, "cat: {}: {}", name, e);
                    self.error(msg.as_str());
                }
            }
        }
    }

    // คำสั่ง free: ใช้หน่วยความจำ heap ไปเท่าไร (คล้าย free ของ Linux)
    fn free(&mut self) {
        let s = crate::heap::stats();
        let _ = writeln!(self, "heap at {:#x}", s.start);
        let _ = writeln!(self, "  total  {:>10}", Size(s.size));
        let _ = writeln!(self, "  used   {:>10}  in {} blocks (peak {})", Size(s.used), s.allocations, Size(s.peak));
        let _ = writeln!(
            self,
            "  free   {:>10}  in {} pieces (largest {})",
            Size(s.size - s.used),
            s.free_blocks,
            Size(s.largest_free)
        );
        let (count, bytes, cached) = {
            let fs = FS.lock();
            (fs.count(), fs.total_bytes(), fs.cached_bytes())
        };
        let u = crate::vm::usage();
        let system = u.total - u.programs - cached - u.free.min(u.total - u.programs - cached);
        let _ = writeln!(self, "programs {:>10}\nsystem   {:>10}\navailable{:>10}  (free + files that can be read again)", Size(u.programs), Size(system), Size(u.free + cached));
        let (used, total) = crate::swap::usage();
        if total > 0 {
            let _ = writeln!(self, "swap     {:>10}  used of {}", Size(used * 4096), Size(total * 4096));
        }
        let _ = writeln!(self, "files    {:>10}  in {} files, {} of it in memory now", Size(bytes), count, Size(cached));
    }

    // คำสั่ง mem: แผนที่หน่วยความจำที่ GRUB บอกมา
    fn mem(&mut self) {
        let heap = crate::heap::stats();
        let mut lines: Vec<String> = Vec::new();
        let mut usable = 0u64;
        crate::heap::for_each_region(|r| {
            if r.kind == 1 {
                usable += r.length;
            }
            let end = r.base + r.length;
            let mut line = alloc::format!("{:#012x}-{:#012x} {:>10}  {}", r.base, end - 1, Size(r.length as usize), r.kind_name());
            if (heap.start as u64) >= r.base && (heap.start as u64) < end {
                line.push_str(" <- heap");
            }
            lines.push(line);
        });
        for line in &lines {
            let _ = writeln!(self, "{}", line);
        }
        let _ = writeln!(self, "usable RAM: {}", Size(usable as usize));
    }

    // mount = ดูดิสก์ FAT ทั้งหมด, mount -w NAME = อนุญาตให้เขียน, mount -r NAME = กลับเป็นอ่านอย่างเดียว
    fn mount(&mut self, args: &str) {
        let mut words = args.split_whitespace();
        match (words.next(), words.next()) {
            (None, _) => {
                let lines = crate::fat::describe();
                if lines.is_empty() {
                    let _ = writeln!(self, "no FAT disks found (plug in a USB stick formatted as FAT32 or exFAT)");
                }
                for line in lines {
                    let _ = writeln!(self, "{}", line);
                }
            }
            (Some("-w" | "-r"), Some(_)) if !tasks::cred().is_root() => self.error("mount: only root can do that (use sudo)"),
            (Some(flag @ ("-w" | "-r")), Some(name)) => {
                let name = name.trim_start_matches("/mnt/").trim_start_matches("mnt/").trim_end_matches('/');
                match crate::fat::set_writable(name, flag == "-w") {
                    Ok(()) => {
                        let _ = writeln!(self, "/mnt/{} is now {}", name, if flag == "-w" { "read-write" } else { "read-only" });
                    }
                    Err(why) => self.error(&alloc::format!("mount: {}: {}", name, why)),
                }
            }
            _ => self.error("usage: mount | mount -w NAME | mount -r NAME"),
        }
    }

    // swapon = เริ่มใช้ /swapfile, swapoff = เลิกใช้ (ลบไฟล์ได้หลังจากนั้น)
    fn swap(&mut self, command: &str) {
        if !tasks::cred().is_root() {
            return self.error(&alloc::format!("{}: only root can do that (use sudo)", command));
        }
        let on = command == "swapon";
        self.start_job(command, move || String::from(match (on, crate::swap::usage().1 > 0) {
            (true, true) => "swap is on already",
            (true, false) if crate::fs::start_swap() => "swap is on",
            (true, false) => "no swap: it needs a disk of ours with room for it",
            (false, false) => "swap is off already",
            (false, true) if crate::swap::stop() => "swap is off (/swapfile can be deleted now)",
            (false, true) => "not enough memory to take everything back",
        }));
    }

    // store install git / store remove git / store list: เหมือนกดในหน้าต่าง App Store
    fn store(&mut self, args: &str) {
        let (verb, name) = args.split_once(' ').unwrap_or((args, ""));
        let (verb, name) = (String::from(verb), String::from(name.trim()));
        let same = |a: &crate::apps::AppInfo, name: &str| a.id.eq_ignore_ascii_case(name) || a.name.eq_ignore_ascii_case(name);
        match (&*verb, name.is_empty()) {
            ("list", true) => self.start_job("store list", || match crate::apps::catalog() {
                Err(e) => e,
                Ok(all) => {
                    let have = crate::apps::installed();
                    let line = |a: &crate::apps::AppInfo| {
                        let state = match have.iter().find(|h| h.id == a.id) {
                            None => "",
                            Some(h) if crate::apps::newer(&a.version, &h.version) => "  (update available)",
                            Some(_) => "  (installed)",
                        };
                        alloc::format!("  {:<12} {:<11} {}{}", a.id, a.version, a.about, state)
                    };
                    alloc::format!("\n{}", all.iter().map(line).collect::<Vec<_>>().join("\n"))
                }
            }),
            ("install", false) => {
                self.files_changed = true;
                self.start_job(&alloc::format!("store install {}", name), move || {
                    let found = crate::apps::catalog().and_then(|all| all.into_iter().find(|a| same(a, &name)).ok_or_else(|| alloc::format!("there is no \"{}\" in the store (store list)", name)));
                    match found.and_then(|a| crate::apps::install(&a).map(|_| a)) {
                        Ok(a) => alloc::format!("{} {} is installed", a.name, a.version),
                        Err(e) => e,
                    }
                });
            }
            ("remove", false) => match crate::apps::installed().into_iter().find(|a| same(a, &name)) {
                None => self.error("store: that is not installed"),
                Some(a) => match crate::apps::remove(&a.id) {
                    Ok(()) => {
                        self.files_changed = true;
                        let _ = writeln!(self, "{} is removed", a.name);
                    }
                    Err(e) => self.fs_error("store", &a.name, e),
                },
            },
            _ => self.error("usage: store [list | install NAME | remove NAME]"),
        }
    }

    fn os_update(&mut self, args: &str) {
        use crate::update::{self, Stage};
        let _ = writeln!(self, "this is My Rust OS {}", update::VERSION);
        let root = tasks::cred().is_root();
        match args {
            "" => self.start_job("osupdate", || match update::check() {
                Stage::Found(info) => alloc::format!("{}\n  {}\n  sudo osupdate install", update::text(&Stage::Found(info.clone())), info.notes.join("\n  ")),
                stage => update::text(&stage),
            }),
            "install" | "remove" if !root => self.error("osupdate: only root can do that (use sudo)"),
            "install" => self.start_job("osupdate install", || update::text(&update::install())),
            "remove" => match update::remove() {
                Ok(()) => {
                    let _ = writeln!(self, "removed; restart to use the version you boot from");
                }
                Err(e) => self.error(&alloc::format!("osupdate: {}", e)),
            },
            _ => self.error("usage: osupdate [install | remove]"),
        }
    }

    // growdisk, cryptdisk, quota, repquota, setquota NAME SIZE [FILES]
    fn disk_command(&mut self, command: &str, args: &str) {
        use crate::storage::{self, Encrypted};
        let words: Vec<&str> = args.split_whitespace().collect();
        let root = tasks::cred().is_root();
        match (command, &words[..]) {
            ("growdisk", _) if !root => {
                let _ = writeln!(self, "the disk can use {} more", Size(storage::spare() as usize));
                self.error("growdisk: only root can do that (use sudo)");
            }
            ("growdisk", _) => self.start_job("growdisk", || storage::grow().map_or_else(|e| String::from(e), |n| alloc::format!("the disk now has {}", Size(n as usize)))),
            ("cryptdisk", _) => {
                let text = match storage::info().map(|d| d.encrypted) {
                    None => String::from("no disk"),
                    Some(Encrypted::No) => String::from("not encrypted (turn it on in Settings > Storage)"),
                    Some(Encrypted::Yes) => String::from("encrypted: LUKS, AES-256-XTS"),
                    Some(Encrypted::Working { on, percent }) => alloc::format!("{}: {}% done", if on { "encrypting" } else { "decrypting" }, percent),
                };
                let _ = writeln!(self, "{}", text);
            }
            ("setquota", [name, bytes, rest @ ..]) => {
                let result = parse_size(bytes).zip(rest.first().map_or(Some(0), |f| f.parse().ok())).ok_or(String::from("SIZE is like 500M or 2G (0 = no limit)")).and_then(|(b, f)| users::set_quota(name, b, f));
                if let Err(why) = result {
                    self.error(&alloc::format!("setquota: {}", why));
                }
            }
            ("setquota", _) => self.error("usage: sudo setquota NAME SIZE [FILES]   (500M, 2G, 0 = no limit)"),
            _ => {
                let me = self.user().uid;
                let list: Vec<User> = users::all().into_iter().filter(|u| if command == "quota" { u.uid == me } else { u.uid >= 1000 }).collect();
                let _ = writeln!(self, "{:<12} {:>10} {:>10} {:>8} {:>8}", "user", "used", "limit", "files", "limit");
                for u in list {
                    let (used, limit) = FS.lock().usage_of(u.uid);
                    let most = if limit.bytes == 0 { String::from("none") } else { alloc::format!("{}", Size(limit.bytes as usize)) };
                    let files = if limit.files == 0 { String::from("none") } else { alloc::format!("{}", limit.files) };
                    let shown = alloc::format!("{}", Size(used.bytes as usize));
                    let _ = writeln!(self, "{:<12} {:>10} {:>10} {:>8} {:>8}", u.name, shown, most, used.files, files);
                }
            }
        }
    }

    fn touch(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: touch FILE");
            return;
        }
        let path = self.path(args);
        let result = if crate::fs::is_mounted(&path) {
            if FS.lock().exists(&path) { Ok(()) } else { crate::fs::write_any(&path, &[]) }
        } else {
            // มีอยู่แล้ว = เปลี่ยนแค่วันที่แก้เป็นตอนนี้
            let mut fs = FS.lock();
            let now = Some(crate::tls::unix_now() as u32);
            if fs.stat(&path).is_ok() { fs.set_times(&path, now, now, true) } else { fs.create(&path) }
        };
        self.files_changed = true;
        if let Err(e) = result {
            let mut msg: StrBuf<80> = StrBuf::new();
            let _ = write!(msg, "touch: {}: {}", args, e);
            self.error(msg.as_str());
        }
    }

    fn rm(&mut self, args: &str) {
        if args.is_empty() {
            self.error("usage: rm [-r] FILE");
            return;
        }
        let (recursive, name) = match args.strip_prefix("-r ") {
            Some(rest) => (true, rest.trim()),
            None => (false, args),
        };
        let path = self.path(name);
        let result = if crate::fs::is_mounted(&path) {
            if recursive { crate::fs::remove_tree_any(&path).map(|_| ()) } else if FS.lock().is_dir(&path) { Err(crate::fs::FsError::IsFolder) } else { crate::fs::remove_any(&path) }
        } else if recursive && !path.is_empty() {
            FS.lock().remove_tree(&path)
        } else {
            FS.lock().remove(&path)
        };
        self.files_changed = true;
        if !FS.lock().is_dir(&self.cwd) {
            self.cwd = self.user().home.clone(); // ลบโฟลเดอร์ที่ตัวเองอยู่ไปแล้ว: กลับบ้าน
        }
        if let Err(e) = result {
            let mut msg: StrBuf<80> = StrBuf::new();
            let _ = write!(msg, "rm: {}: {}", args, e);
            self.error(msg.as_str());
        }
    }

    // ---------- วาด ----------

    // วาดตารางตัวอักษรลง canvas ที่มุมซ้ายบน (x, y) focused = แสดงเคอร์เซอร์
    fn pixel_size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    // หน้าต่างเปลี่ยนขนาด: คำนวณจำนวนช่องใหม่จากพิกเซล (แบบ Windows Terminal แต่ไม่จัดบรรทัดเก่าใหม่)
    pub fn resize(&mut self, w: i32, h: i32) {
        self.width = w;
        self.height = h;
        self.margin = None; // โปรแกรมได้ SIGWINCH แล้วตั้งใหม่เอง
        let cols = (((w - 2 * PADDING) / GLYPH_WIDTH as i32).max(20) as usize).min(MAX_COLS);
        let rows = ((h - 2 * PADDING) / GLYPH_HEIGHT as i32).max(4) as usize;
        // แถวลดลง: ตัดแถวบนสุดทิ้ง ให้บรรทัดที่กำลังพิมพ์ยังอยู่ในจอ
        while self.rows > rows {
            if self.row + 1 >= self.rows {
                self.keep_top_row();
                self.chars.remove(0);
                self.marks.remove(0);
                self.colors.remove(0);
                self.row = self.row.saturating_sub(1);
                self.input_row = self.input_row.saturating_sub(1);
            } else {
                self.chars.pop();
                self.marks.pop();
                self.colors.pop();
            }
            self.rows -= 1;
        }
        // แถวเพิ่ม: เติมแถวว่างด้านล่าง
        while self.rows < rows {
            self.chars.push([BLANK; MAX_COLS]);
            self.marks.push([[0; 2]; MAX_COLS]);
            self.colors.push([Color::Normal; MAX_COLS]);
            self.rows += 1;
        }
        if cols != self.cols {
            // ช่องที่เกินความกว้างใหม่ (แต่ยังอยู่ใน array) ล้างทิ้ง จะได้ไม่โผล่กลับมาตอนขยาย
            for r in 0..self.rows {
                for c in cols.min(self.cols)..MAX_COLS {
                    self.chars[r][c] = BLANK;
                    self.marks[r][c] = [0; 2];
                }
            }
            self.cols = cols;
            self.col = self.col.min(cols);
            self.input_col = self.input_col.min(cols - 1);
            // โปรแกรมกำลังใช้จออยู่ = ไม่มีบรรทัดคำสั่งให้วาด (เคยวาดแล้วเคอร์เนลล่ม)
            if self.foreground.is_none() && !self.waiting_password() {
                self.redraw_input(0);
            }
        }
    }

    // ---------- เลือกข้อความด้วยเมาส์ ----------

    fn cell_at(&self, x: i32, y: i32) -> (usize, usize) {
        let row = ((y - PADDING).max(0) / GLYPH_HEIGHT as i32) as usize;
        let col = ((x - PADDING).max(0) / GLYPH_WIDTH as i32) as usize;
        (self.pushed - self.view + row.min(self.rows - 1), col.min(self.cols))
    }

    pub fn press(&mut self, x: i32, y: i32) {
        self.dragging_bar = x >= self.width - BAR_W && self.bar().is_some();
        if self.dragging_bar {
            return self.drag_bar(y);
        }
        let p = self.cell_at(x, y);
        self.select = Some((p, p));
    }

    pub fn drag_to(&mut self, x: i32, y: i32) {
        if self.dragging_bar {
            return self.drag_bar(y);
        }
        // ลากเลือกเลยขอบบน/ล่าง = เลื่อนตาม
        if y < 0 {
            self.scroll_view(-1);
        } else if y > self.height {
            self.scroll_view(1);
        }
        let p = self.cell_at(x, y);
        if let Some((start, _)) = self.select {
            self.select = Some((start, p));
        }
    }

    // ช่วงที่เลือก เรียงแล้ว (ต้น, ท้าย) ท้าย = ไม่รวม
    pub fn has_selection(&self) -> bool {
        self.selection().is_some()
    }

    fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = self.select?;
        if a == b {
            return None;
        }
        Some(if a < b { (a, b) } else { (b, a) })
    }

    fn selected(&self, row: usize, col: usize) -> bool {
        self.selection().map_or(false, |(a, b)| (row, col) >= a && (row, col) < b)
    }

    // แปลงช่องบนจอกลับเป็นข้อความ (glyph → ตัวอักษร Unicode)
    fn selected_text(&self) -> Option<String> {
        let ((r1, c1), (r2, c2)) = self.selection()?;
        let mut out = String::new();
        for row in r1..=r2 {
            let from = if row == r1 { c1 } else { 0 };
            let to = if row == r2 { c2 } else { self.cols };
            let mut line = String::new();
            if let Some((chars, marks, _)) = self.line_at(row) {
                for col in from..to.min(chars.len()) {
                    line.push(glyph_char(chars[col]));
                    line.extend(marks[col].iter().filter(|&&m| m != 0).map(|&m| glyph_char(m)));
                }
            }
            out.push_str(line.trim_end()); // ช่องว่างท้ายบรรทัดไม่เอา
            if row != r2 {
                out.push('\n');
            }
        }
        Some(out)
    }

    pub fn draw(&self, canvas: &mut Canvas, x: i32, y: i32, focused: bool) {
        let (w, h) = self.pixel_size();
        canvas.fill_rect(Rect::new(x, y, w, h), BACKGROUND);
        let gw = GLYPH_WIDTH as i32;
        let gh = GLYPH_HEIGHT as i32;
        let top = self.pushed - self.view; // แถวแรกที่เห็น
        if self.selection().is_some() {
            for row in 0..self.rows {
                for col in 0..self.cols {
                    if self.selected(top + row, col) {
                        let px = x + PADDING + col as i32 * gw;
                        let py = y + PADDING + row as i32 * gh;
                        canvas.fill_rect(Rect::new(px, py, gw, gh), Rgb(60, 90, 150));
                    }
                }
            }
        }
        for row in 0..self.rows {
            let Some((chars, marks, colors)) = self.line_at(top + row) else { continue };
            for col in 0..chars.len() {
                let px = x + PADDING + col as i32 * gw;
                let py = y + PADDING + row as i32 * gh;
                let (color, paper) = colors[col].shown();
                if let Some(paper) = paper {
                    canvas.fill_rect(Rect::new(px, py, gw, gh), paper);
                }
                if chars[col] != BLANK {
                    canvas.draw_glyph(px, py, chars[col], color, None);
                }
                for &mark in &marks[col] {
                    if mark != 0 {
                        canvas.draw_glyph(px, py, mark, color, None);
                    }
                }
            }
        }
        if focused && self.col < self.cols && !self.hide_cursor && self.row + self.view < self.rows {
            // เคอร์เซอร์เป็นขีดหนา 2 พิกเซลใต้ตำแหน่งที่จะพิมพ์ตัวถัดไป
            let px = x + PADDING + self.col as i32 * gw;
            let py = y + PADDING + (self.row + self.view) as i32 * gh + gh - 3;
            canvas.fill_rect(Rect::new(px, py, gw, 2), Color::Normal.shown().0);
        }
        if let Some((_, thumb)) = self.bar() {
            let strong = self.view > 0 || self.dragging_bar;
            canvas.blend_round(Rect::new(x + thumb.x, y + thumb.y, thumb.w, thumb.h), 3, Rgb(255, 255, 255), if strong { 120 } else { 50 });
        }
    }
}

// ให้ write!/writeln! เขียนลง terminal ได้
impl fmt::Write for Terminal {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            self.put_char(c);
        }
        Ok(())
    }
}

// แสดงจำนวนไบต์แบบอ่านง่าย: 512 B, 12 KB, 117 MB
// struct ที่มีแค่ค่าเดียวข้างใน (tuple struct) ใช้ "ห่อ" ตัวเลข เพื่อกำหนดวิธีแสดงผลของมันเองด้วย Display
struct Size(usize);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let b = self.0;
        let text = if b >= 10 << 20 {
            alloc::format!("{} MB", b >> 20)
        } else if b >= 10 << 10 {
            alloc::format!("{} KB", b >> 10)
        } else {
            alloc::format!("{} B", b)
        };
        // f.pad = แสดงโดยเคารพความกว้างที่ขอมา เช่น {:>10} ชิดขวา 10 ช่อง
        f.pad(&text)
    }
}

// Drop = โค้ดที่ทำตอน Terminal ถูกทิ้ง (ปิดหน้าต่าง): งานที่ยังรันอยู่ไม่มีใครรอผลแล้ว ขอให้หยุด
// (เหมือนปิดหน้าต่าง terminal บน Linux แล้วงานเบื้องหลังได้สัญญาณ SIGHUP)
impl Drop for Terminal {
    fn drop(&mut self) {
        for (pid, _) in &self.jobs {
            tasks::detach(*pid);
        }
        if let Some((pid, _)) = self.foreground {
            tasks::detach(pid); // ปิด terminal = หยุดโปรแกรมด้วย
            crate::process::forget(pid, true);
        }
    }
}

// สิทธิ์ใหม่จากที่พิมพ์: เลขฐานแปด ("644") หรือแบบตัวอักษร ("u+x", "go-rw", "a=r", "+x" คั่นหลายชุดด้วย ,)
fn new_mode(text: &str, old: u16, is_dir: bool) -> Option<u16> {
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return u16::from_str_radix(text, 8).ok().filter(|m| *m <= 0o1777);
    }
    let mut mode = old;
    for part in text.split(',') {
        let at = part.find(['+', '-', '='])?;
        let who = if at == 0 { "a" } else { &part[..at] };
        let mut mask = 0u16; // บิตของใครบ้าง
        for w in who.chars() {
            mask |= match w {
                'u' => 0o700,
                'g' => 0o070,
                'o' => 0o007,
                'a' => 0o777,
                _ => return None,
            };
        }
        let mut bits = 0u16;
        let mut sticky = 0u16;
        for p in part[at + 1..].chars() {
            match p {
                'r' => bits |= 0o444,
                'w' => bits |= 0o222,
                'x' => bits |= 0o111,
                'X' if is_dir || old & 0o111 != 0 => bits |= 0o111, // X = เฉพาะโฟลเดอร์หรือของที่รันได้อยู่แล้ว
                'X' => {}
                't' => sticky = 0o1000,
                _ => return None,
            }
        }
        match part.as_bytes()[at] {
            b'+' => mode |= bits & mask | sticky,
            b'-' => mode &= !(bits & mask | sticky),
            _ => mode = mode & !mask | bits & mask | sticky,
        }
    }
    Some(mode)
}

// วันที่แบบ ls -l: "Dec 22 14:05" (ปีอื่นบอกปีแทนเวลา)
fn when(seconds: u32) -> String {
    if seconds == 0 {
        return String::from("           -"); // FAT: ยังไม่อ่านวันที่
    }
    let (t, now) = (crate::rtc::from_unix(seconds as u64), crate::rtc::from_unix(crate::tls::unix_now()));
    if t.year == now.year { alloc::format!("{} {:>2} {:02}:{:02}", t.month_name(), t.day, t.hour, t.minute) } else { alloc::format!("{} {:>2}  {}", t.month_name(), t.day, t.year) }
}

// "500M", "2G", "100K", "4096" → ไบต์
fn parse_size(text: &str) -> Option<u64> {
    let upper = text.to_ascii_uppercase();
    let (digits, unit) = match upper.trim_end_matches('B') {
        t if t.ends_with('K') => (&t[..t.len() - 1], 1 << 10),
        t if t.ends_with('M') => (&t[..t.len() - 1], 1 << 20),
        t if t.ends_with('G') => (&t[..t.len() - 1], 1 << 30),
        t => (t, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}
