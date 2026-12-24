// linux_wayland.rs — หน้าต่างของโปรแกรม Linux: เราเป็น "Wayland compositor" (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - บน Linux โปรแกรมไม่ได้คุยเรื่องหน้าต่างกับเคอร์เนล แต่คุยกับโปรแกรมจัดการหน้าต่างผ่าน unix socket ด้วยภาษากลางชื่อ
//   Wayland ทุกอย่างเป็น "สิ่งของ" (object) มีหมายเลข โปรแกรมสั่งสิ่งของ (request) เราแจ้งข่าวกลับ (event)
//   ข้อความหนึ่งอัน = หมายเลข 4 ไบต์, (ความยาว << 16 | เลขคำสั่ง) 4 ไบต์, แล้วตามด้วยค่าต่าง ๆ ทีละ 4 ไบต์
// - ภาพไม่ได้ส่งทาง socket: โปรแกรมส่ง fd ของหน่วยความจำร่วมมาครั้งเดียว (wl_shm) วาดลงในนั้น แล้วบอกว่า "commit"
//   เราอ่านจาก RAM ก้อนเดียวกันตรง ๆ
// - ทุกอย่างของหน้าต่างเปลี่ยนพร้อมกันตอน commit เท่านั้น (ขนาดใหม่กับภาพใหม่ไม่มีวันไม่ตรงกัน) จึงไม่มีภาพขาด
// - จังหวะ: โปรแกรมขอ "บอกฉันเมื่อควรวาดเฟรมต่อไป" (frame callback) เราบอกหลัง desktop หยิบภาพไปแล้ว
//   หน้าต่างที่ย่ออยู่ไม่ได้รับ โปรแกรมจึงหยุดวาดเอง ไม่กิน CPU
//
// งานเดียว ("wayland") ดูแลทุกโปรแกรม ไม่มีโปรแกรมแบบนี้เปิดอยู่ = ไม่มีงานนี้ หน้าต่างจริงอยู่ที่ desktop.rs ผ่าน usergfx.rs
//
// ความปลอดภัย: ข้อมูลทุกอย่างมาจากโปรแกรม เชื่อไม่ได้ ผิดกติกา = ตัดสาย โปรแกรมเห็นได้แค่หน้าต่างของตัวเอง
//   ได้แป้นพิมพ์และคลิปบอร์ดเฉพาะตอนที่ผู้ใช้กำลังใช้หน้าต่างของมัน
//
// ยังไม่มี: ลากของข้ามโปรแกรม, ภาพจากการ์ดจอ (dmabuf), จอความละเอียดสูง (scale), ช่องพิมพ์แบบ IME

use super::unix::{Local, Who};
use super::*;
use crate::gfx::Rect;
use crate::usergfx::{self, Pointer, Style, Want};
use alloc::collections::{BTreeMap, VecDeque};
use core::sync::atomic::{AtomicBool, AtomicUsize};

const NO_RECT: Rect = Rect { x: 0, y: 0, w: 0, h: 0 };
const CHUNK: usize = 64 * 1024; // ชิ้นของ page cache (fs.rs)
const SERVER_IDS: u32 = 0xFF00_0000; // หมายเลขที่เราเป็นคนตั้งเริ่มตรงนี้
// เพดานต่อโปรแกรม: ของพวกนี้กินหน่วยความจำของเคอร์เนล โปรแกรมเดียวต้องเอาไปหมดไม่ได้
const MOST_THINGS: usize = 20_000;
const MOST_SURFACES: usize = 4000;
const MOST_WINDOWS: usize = 64;
const MOST_REGIONS: usize = 2000;
const MOST_SOURCES: usize = 200;
const TOO_MANY: &str = "too many of these at once";

// สิ่งที่เรามีให้: (ชื่อ, รุ่นสูงสุดที่รองรับ) ลำดับ + 1 = เลขใน registry
const GLOBALS: [(&str, u32); 12] = [
    ("wl_compositor", 5),
    ("wl_subcompositor", 1),
    ("wl_shm", 1),
    ("wl_seat", 7),
    ("wl_output", 4),
    ("wl_data_device_manager", 3),
    ("xdg_wm_base", 5),
    ("zxdg_decoration_manager_v1", 1),
    ("org_kde_kwin_server_decoration_manager", 1),
    ("wp_cursor_shape_manager_v1", 1),
    ("zwp_primary_selection_device_manager_v1", 1),
    ("xdg_wm_dialog_v1", 1),
];

static RUNNING: AtomicBool = AtomicBool::new(false);
static DOORS: SpinLock<Vec<(u32, Arc<Local>)>> = SpinLock::new(Vec::new()); // ผู้ใช้คนไหน → socket ที่รอรับสาย
static LOG_OUT: AtomicBool = AtomicBool::new(false);
static USER: AtomicU32 = AtomicU32::new(u32::MAX); // ใครล็อกอินอยู่ที่ desktop

// ---------- เปิดประตู ----------

pub const DISPLAY: &str = "wayland-0";

// โฟลเดอร์ส่วนตัวของผู้ใช้สำหรับ socket (XDG_RUNTIME_DIR) อยู่ใน /tmp เพราะห้อง Debian กับข้างนอกใช้ร่วมกัน
pub fn runtime_dir(uid: u32) -> String {
    format!("tmp/.run-{}", uid)
}

// ก่อนเปิดโปรแกรม Linux: ให้มี socket รอรับสายของผู้ใช้คนนี้
pub fn open_door() {
    let cred = tasks::cred();
    let dir = runtime_dir(cred.uid);
    if DOORS.lock().iter().any(|d| d.0 == cred.uid) && FS.lock().exists(&format!("{}/{}", dir, DISPLAY)) {
        return;
    }
    {
        let _root = tasks::AsUser::root();
        let mut fs = FS.lock();
        // ต้องเป็นของผู้ใช้คนนี้จริง: คนอื่นอาจสร้างโฟลเดอร์ชื่อนี้ดักไว้ใน /tmp
        if fs.lstat(&dir).is_ok_and(|e| !e.is_dir || e.link.is_some() || e.meta.uid != cred.uid) {
            drop(fs);
            let _ = fs::remove_tree_any(&dir);
            fs = FS.lock();
        }
        if !fs.exists(&dir) && fs.mkdir(&dir).is_err() {
            return;
        }
        let _ = fs.chown(&dir, cred.uid, cred.gid).and_then(|_| fs.chmod(&dir, 0o700));
    }
    let path = format!("{}/{}", dir, DISPLAY);
    let _ = FS.lock().remove(&path); // ของเก่าจากการเปิดเครื่องครั้งก่อน
    let Ok(id) = FS.lock().make_special(&path, SOCKET_FILE, 0o600) else { return };
    let door = Local::doorway(id);
    let mut doors = DOORS.lock();
    doors.retain(|d| d.0 != cred.uid);
    doors.push((cred.uid, door));
    drop(doors);
    first_settings();
}

// ค่าเริ่มต้นของโปรแกรม GTK ให้เข้ากับ desktop ของเรา: ปุ่มปิด/ย่อ/ขยายอยู่ซ้าย (ผู้ใช้มีไฟล์ของตัวเองแล้ว = ไม่แตะ)
// ไฟล์แรกสำหรับโปรแกรมที่อ่านค่าแบบ GNOME (GSETTINGS_BACKEND=keyfile) สองไฟล์หลังสำหรับที่เหลือ
fn first_settings() {
    let home = crate::users::home();
    let gtk = "[Settings]\ngtk-decoration-layout=close,minimize,maximize:\n";
    for (folder, file, text) in [
        ("glib-2.0/settings", "keyfile", "[org/gnome/desktop/wm/preferences]\nbutton-layout='close,minimize,maximize:'\n"),
        ("gtk-3.0", "settings.ini", gtk),
        ("gtk-4.0", "settings.ini", gtk),
    ] {
        let mut at = format!("{}/.config", home);
        let mut fs = FS.lock();
        for part in core::iter::once("").chain(folder.split('/')) {
            if !part.is_empty() {
                at = format!("{}/{}", at, part);
            }
            if !fs.exists(&at) && fs.mkdir(&at).is_err() {
                return;
            }
        }
        let path = format!("{}/{}", at, file);
        if !fs.exists(&path) {
            let _ = fs.write(&path, text.as_bytes(), false);
        }
    }
}

// ตัวแปรที่บอกโปรแกรมว่ามีหน้าต่างให้ใช้ และเราไม่มีการ์ดจอให้มัน (วาดด้วย CPU)
// GSETTINGS_BACKEND: โปรแกรม GNOME เก็บค่าที่ตั้งไว้ลงไฟล์ตรง ๆ ไม่ต้องมี D-Bus
pub fn environment(uid: u32) -> Vec<String> {
    let mut vars = alloc::vec![format!("XDG_RUNTIME_DIR=/{}", runtime_dir(uid)), format!("WAYLAND_DISPLAY={}", DISPLAY)];
    for v in ["XDG_SESSION_TYPE=wayland", "XDG_CURRENT_DESKTOP=MyRustOS", "GDK_BACKEND=wayland", "QT_QPA_PLATFORM=wayland", "GSK_RENDERER=cairo", "LIBGL_ALWAYS_SOFTWARE=1", "MOZ_ENABLE_WAYLAND=1", "GSETTINGS_BACKEND=keyfile"] {
        vars.push(String::from(v));
    }
    if !crate::theme::light() {
        vars.push(String::from("GTK_THEME=Adwaita:dark"));
        vars.push(String::from("ADW_DEBUG_COLOR_SCHEME=prefer-dark"));
    }
    vars
}

pub fn log_in(uid: u32) {
    USER.store(uid, Ordering::SeqCst);
}

// มีโปรแกรมโทรเข้ามา (unix.rs เรียก)
pub fn wake() {
    if !RUNNING.swap(true, Ordering::SeqCst) {
        let _root = tasks::AsUser::root();
        match tasks::spawn("wayland", false, serve) {
            Some(id) => tasks::release(id),
            None => RUNNING.store(false, Ordering::SeqCst),
        }
    }
    tasks::ring(tasks::DESK);
}

// ผู้ใช้ออกจากระบบ: ตัดทุกสาย
pub fn log_out() {
    USER.store(u32::MAX, Ordering::SeqCst);
    if RUNNING.load(Ordering::SeqCst) {
        LOG_OUT.store(true, Ordering::SeqCst);
        tasks::ring(tasks::DESK);
    }
}

fn serve() -> String {
    tasks::set_nice(0, -5); // ภาพและเมาส์ผ่านที่นี่
    let mut clients: Vec<Client> = Vec::new();
    let mut quiet = ticks();
    let mut screen = usergfx::screen_size();
    loop {
        let seen = tasks::event_count();
        let doors: Vec<Arc<Local>> = DOORS.lock().iter().map(|d| d.1.clone()).collect();
        for door in &doors {
            while let Some((socket, who)) = door.visitor() {
                if clients.len() < 64 && may_enter(who) {
                    clients.push(Client::new(socket, who));
                } else {
                    socket.close();
                }
            }
        }
        if LOG_OUT.swap(false, Ordering::SeqCst) {
            clients.iter_mut().for_each(|c| c.dead = true);
        }
        let new_screen = core::mem::replace(&mut screen, usergfx::screen_size()) != screen;
        for c in clients.iter_mut() {
            if new_screen {
                c.all(|t| matches!(t, Thing::Output)).into_iter().for_each(|o| c.describe_output(o));
            }
            c.listen();
            c.desktop_events();
            c.clipboard();
            c.frames();
            c.flush();
        }
        clients.retain(|c| !c.dead);
        if !clients.is_empty() {
            quiet = ticks();
        } else if ticks() > quiet + 200 {
            RUNNING.store(false, Ordering::SeqCst);
            // มีคนโทรเข้ามาพอดี: กลับไปรับ (ถ้า wake เปิดงานใหม่ไปแล้วก็ให้ตัวนั้นรับ)
            if !doors.iter().any(|d| d.has_visitor()) || RUNNING.swap(true, Ordering::SeqCst) {
                return String::new();
            }
        }
        let soon = clients.iter().any(|c| c.waiting_for_frame());
        let bells = clients.iter().map(|c| c.bells()).chain(doors.iter().map(|d| d.came())).fold(tasks::DESK, tasks::both);
        tasks::wait_on(seen, if soon { ticks() + 1 } else { u64::MAX }, bells);
    }
}

// เปิดหน้าต่างบน desktop นี้ได้ไหม: โปรแกรมที่มาจากหน้าต่าง Terminal ที่ยังเปิดอยู่ หรือของคนที่ล็อกอินอยู่
// (โปรแกรมที่คนก่อนหน้าทิ้งไว้ต้องไม่โผล่มาบนจอของคนใหม่)
fn may_enter(who: Who) -> bool {
    let terminal = STATES.lock().iter().find(|s| s.pid == who.pid).map(|s| s.terminal);
    let open = terminal.is_some_and(|t| TERMINALS.lock().iter().any(|x| x.id == t));
    open || USER.load(Ordering::SeqCst) == who.uid
}

// ---------- ข้อความ ----------

struct Args<'a> {
    b: &'a [u8],
}

type Res<T> = Result<T, &'static str>;
const SHORT: &str = "message too short";

impl<'a> Args<'a> {
    fn u(&mut self) -> Res<u32> {
        let v = u32_at(self.b, 0).ok_or(SHORT)?;
        self.b = &self.b[4..];
        Ok(v)
    }
    fn i(&mut self) -> Res<i32> {
        Ok(self.u()? as i32)
    }
    // ข้อความ: ความยาวรวม \0, เนื้อ, เติมให้หาร 4 ลงตัว
    fn text(&mut self) -> Res<Option<&'a str>> {
        let n = self.u()? as usize;
        if n == 0 {
            return Ok(None);
        }
        let b = self.b.get(..n).ok_or(SHORT)?;
        self.b = self.b.get(n.next_multiple_of(4)..).ok_or(SHORT)?;
        core::str::from_utf8(&b[..n - 1]).map(Some).map_err(|_| "text is not UTF-8")
    }
    fn rect(&mut self) -> Res<Rect> {
        Ok(Rect::new(self.i()?, self.i()?, self.i()?, self.i()?))
    }
}

enum Arg<'a> {
    U(u32),
    I(i32),
    F(f64), // ทศนิยมแบบ 24.8 บิต
    S(&'a str),
    A(&'a [u32]),
}
use Arg::*;

// ---------- สิ่งของของโปรแกรม ----------

enum Thing {
    Display,
    Registry,
    Compositor,
    Subcompositor,
    Shm,
    Pool(Arc<Pool>),
    Buffer(Arc<Buffer>),
    Surface,
    Region(Vec<(bool, Rect)>), // (เพิ่ม/ลบ, กรอบ)
    Sub(u32),                  // ของ surface ไหน
    Seat,
    Pointer(u32), // รุ่น
    Keyboard,
    Touch,
    Output,
    DataManager,
    DataDevice,
    Source(Vec<String>), // ชนิดข้อมูลที่มีให้
    Offer,
    Base(u32),
    Positioner(Positioner),
    Xdg(u32),
    Toplevel(u32),
    Popup(u32),
    Decorations,
    Decoration(u32),
    KdeDecorations,
    KdeDecoration(u32),
    CursorShapes,
    CursorShape,
    PrimaryManager,
    PrimaryDevice,
    PrimarySource,
    Dialogs,
    Dialog(u32),
}

// หน่วยความจำร่วมที่โปรแกรมส่งมา: จำชิ้นของ page cache ไว้ อ่านตรงจาก RAM ก้อนที่โปรแกรมเขียน
struct Pool {
    handle: Arc<fs::Handle>,
    size: AtomicUsize,
}

struct Buffer {
    pool: Arc<Pool>,
    id: u32,
    offset: usize,
    width: i32,
    height: i32,
    stride: usize,
    opaque: bool, // XRGB: ไม่มีความทึบต่อจุด
}

impl Pool {
    // ก๊อปออกมา n จุด เริ่มที่ไบต์ที่ at (โปรแกรมอาจหดไฟล์หรือบอกขนาดเกินจริง: ส่วนที่ไม่มี = ศูนย์)
    // last = ชิ้นล่าสุดที่ใช้ (แถวถัดไปมักอยู่ในชิ้นเดียวกัน) ไม่จำข้ามภาพ: โปรแกรมอาจหดแล้วขยายไฟล์ ได้ชิ้นใหม่
    fn copy(&self, last: &mut Option<(u32, Arc<fs::Pin>)>, mut at: usize, mut out: &mut [u32]) {
        while !out.is_empty() {
            let (index, within) = ((at / CHUNK) as u32, at % CHUNK);
            let n = ((CHUNK - within) / 4).clamp(1, out.len());
            let (part, rest) = out.split_at_mut(n);
            if last.as_ref().is_none_or(|l| l.0 != index) {
                *last = self.handle.pin(index, false).ok().map(|(pin, _)| (index, pin));
            }
            match last.as_ref().map(|l| &l.1).filter(|_| within + n * 4 <= CHUNK) {
                // SAFETY: Pin รับประกันว่าชิ้นยาว 64 KB และอยู่ที่เดิม โปรแกรมเขียนพร้อมกันได้ ผลแย่สุดคือสีเพี้ยน
                Some(pin) => unsafe { core::ptr::copy_nonoverlapping((pin.physical() as *const u8).add(within), part.as_mut_ptr() as *mut u8, n * 4) },
                None => part.fill(0),
            }
            at += n * 4;
            out = rest;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Positioner {
    size: (i32, i32),
    anchor: (i32, i32, i32, i32),
    edge: u32,
    gravity: u32,
    adjust: u32,
    offset: (i32, i32),
}

impl Positioner {
    // จุดมุมซ้ายบนของเมนูลอย นับจากมุมหน้าต่างแม่ screen = พื้นที่ใช้ได้ (พิกัดเดียวกัน) ล้นจอ = พลิกข้าง หรือเลื่อนเข้ามา
    fn place(&self, screen: Rect) -> Rect {
        let (x, w) = Self::axis([3, 5, 6], [4, 7, 8], self, true, screen);
        let (y, h) = Self::axis([1, 5, 7], [2, 6, 8], self, false, screen);
        Rect::new(x, y, w, h)
    }

    // low/high = ค่าของ anchor และ gravity ที่ไปทางซ้าย(บน) / ขวา(ล่าง)
    fn axis(low: [u32; 3], high: [u32; 3], p: &Positioner, across: bool, screen: Rect) -> (i32, i32) {
        let (start, length, size, offset, first, last) = if across {
            (p.anchor.0, p.anchor.2, p.size.0, p.offset.0, screen.x, screen.right())
        } else {
            (p.anchor.1, p.anchor.3, p.size.1, p.offset.1, screen.y, screen.bottom())
        };
        let (slide, flip) = if across { (1, 4) } else { (2, 8) };
        let side = |v: u32| if low.contains(&v) { -1 } else if high.contains(&v) { 1 } else { 0 };
        let at = |edge: i32, gravity: i32, offset: i32| {
            let point = match edge { -1 => start, 1 => start + length, _ => start + length / 2 };
            offset + match gravity { -1 => point - size, 1 => point, _ => point - size / 2 }
        };
        let fits = |v: i32| v >= first && v + size <= last;
        let mut v = at(side(p.edge), side(p.gravity), offset);
        if !fits(v) && p.adjust & flip != 0 {
            let other = at(-side(p.edge), -side(p.gravity), -offset);
            if fits(other) {
                v = other;
            }
        }
        if !fits(v) && p.adjust & slide != 0 {
            v = v.min(last - size).max(first);
        }
        (v, size)
    }
}

// สิ่งที่จะเปลี่ยนตอน commit
#[derive(Default)]
struct Pending {
    buffer: Option<Option<Arc<Buffer>>>, // None = ไม่ได้แนบใหม่, Some(None) = เอาภาพออก
    damage: Rect2,
    frames: Vec<u32>,
    scale: Option<i32>,
    input: Option<Option<Vec<(bool, Rect)>>>,
    geometry: Option<Rect>,
}

// กรอบที่รวมกันได้ (Rect ไม่มี Default)
#[derive(Clone, Copy)]
struct Rect2(Rect);
impl Default for Rect2 {
    fn default() -> Rect2 {
        Rect2(NO_RECT)
    }
}
impl Rect2 {
    fn add(&mut self, r: Rect) {
        // ค่าจากโปรแกรมใหญ่ได้ถึง 2^31: ตัดก่อนกันบวกล้น
        let r = Rect::new(r.x.clamp(-16384, 16384), r.y.clamp(-16384, 16384), r.w.clamp(0, 32768), r.h.clamp(0, 32768));
        if !r.is_empty() {
            self.0 = self.0.union(r);
        }
    }
}

enum Role {
    None,
    Toplevel(Top),
    Popup(Pop),
    Sub { parent: u32, at: (i32, i32), next: (i32, i32), sync: bool, cached: Option<Pending> },
    Cursor,
}

#[derive(Default)]
struct Top {
    id: u32,
    title: String,
    app: String,
    limits: [(i32, i32); 2],
    parent: Option<u32>,      // เป็นหน้าต่างโต้ตอบของ surface ไหน
    modal: bool,
    first_wish: Option<Want>, // ขอไว้ก่อนหน้าต่างเปิด (เปิดมาเต็มจอเลย)
    want: (i32, i32),         // ขนาดที่ desktop อยากได้ (0 = แล้วแต่โปรแกรม)
    maximized: bool,
    fullscreen: bool,
    active: bool,
    sent: Option<((i32, i32), bool, bool, bool)>, // ที่บอกไปครั้งล่าสุด
}

struct Pop {
    id: u32,
    parent: u32, // surface
    rect: Rect,
    grab: bool,
}

struct Surf {
    role: Role,
    pending: Pending,
    buffer: Option<Arc<Buffer>>,
    held: bool, // ยังไม่ได้คืน buffer ให้โปรแกรม
    scale: i32,
    damage: Rect2,       // ที่ยังไม่ได้วาดลงหน้าต่าง
    frames: Vec<u32>,    // รอบอกว่าวาดเฟรมต่อไปได้
    below: Vec<u32>,     // ภาพลูก (subsurface) ข้างใต้ / ข้างบน เรียงจากล่างขึ้นบน
    above: Vec<u32>,
    input: Option<Vec<(bool, Rect)>>, // None = รับเมาส์ทั้งผืน
    geometry: Option<Rect>, // ส่วนที่เป็นหน้าต่างจริง (โปรแกรมที่วาดเงาเองมีขอบโปร่งรอบ ๆ)
    window: Option<u32>, // หน้าต่างใน usergfx
    xdg: u32,            // หมายเลขของ xdg_surface (0 = ยังไม่มี)
    framed: bool,        // ขอให้เราวาดแถบชื่อ
    version: u32,        // รุ่นของ xdg_wm_base
    serial: u32,         // configure ล่าสุดที่ส่งไป
    waiting: bool,       // ยังไม่ตอบ configure ล่าสุด
}

impl Surf {
    fn new() -> Surf {
        Surf { role: Role::None, pending: Pending::default(), buffer: None, held: false, scale: 1, damage: Rect2::default(), frames: Vec::new(), below: Vec::new(), above: Vec::new(), input: None, geometry: None, window: None, xdg: 0, framed: false, version: 1, serial: 0, waiting: false }
    }

    fn size(&self) -> (i32, i32) {
        self.buffer.as_ref().map_or((0, 0), |b| (b.width / self.scale, b.height / self.scale))
    }

    // ส่วนที่เป็นหน้าต่างจริง ไม่รวมเงา (พิกัดของ surface)
    fn body(&self) -> Rect {
        let (w, h) = self.size();
        let whole = Rect::new(0, 0, w, h);
        self.geometry.map(|g| g.intersect(whole)).filter(|g| !g.is_empty()).unwrap_or(whole)
    }

    // ส่วนที่แสดง: หน้าต่างใช้เงาของ desktop จึงตัดเงาของโปรแกรมออก เมนูลอยเอามาทั้งภาพ (เงาเข้ากับรูปทรงของมัน เช่นมีหาง)
    fn shown(&self) -> Rect {
        if let Role::Popup(_) = self.role {
            let (w, h) = self.size();
            return Rect::new(0, 0, w, h);
        }
        self.body()
    }

    // ตัวหน้าต่างจริงอยู่ห่างจากมุมของภาพที่แสดงเท่าไร
    fn inset(&self) -> (i32, i32) {
        let (body, shown) = (self.body(), self.shown());
        (body.x - shown.x, body.y - shown.y)
    }

    fn takes(&self, x: i32, y: i32) -> bool {
        let (w, h) = self.size();
        if !Rect::new(0, 0, w, h).contains(x, y) {
            return false;
        }
        match &self.input {
            None => true,
            Some(parts) => parts.iter().fold(false, |on, (add, r)| if r.contains(x, y) { *add } else { on }),
        }
    }
}

struct Client {
    socket: Arc<Local>,
    who: Who,
    data: Vec<u8>,
    fds: VecDeque<Fd>,
    out: Vec<u8>,
    out_fds: Vec<Fd>,
    things: BTreeMap<u32, Thing>,
    surfaces: BTreeMap<u32, Surf>,
    versions: BTreeMap<u32, u32>, // รุ่นของ seat, output ที่ขอมา
    next_id: u32,
    dead: bool,
    active: Option<u32>,   // หน้าต่าง (surface) ที่ผู้ใช้กำลังใช้อยู่
    typing: Option<u32>,   // surface ที่บอกไปแล้วว่ารับแป้น
    keys: Vec<u32>,
    mods: (u32, u32, u32), // กดค้าง, ล็อก, ภาษา ที่บอกไปล่าสุด
    over: Option<u32>,     // surface ที่เมาส์อยู่
    at: (f64, f64),        // ตรงไหนของมัน
    pressed: u32,          // ปุ่มเมาส์ที่กดค้างกี่ปุ่ม (ระหว่างนั้นเมาส์เป็นของ surface เดิม)
    last_frame: u64,
    selection: Option<u32>, // แหล่งข้อมูลที่โปรแกรมนี้คัดลอกไว้
    reading: Option<(Arc<Pipe>, Vec<u8>)>, // กำลังรับข้อความที่คัดลอก
    offered: u64,           // คลิปบอร์ดรุ่นที่บอกโปรแกรมนี้ไปแล้ว
}

fn milliseconds() -> u32 {
    (crate::pic::nanoseconds() / 1_000_000) as u32
}

fn next_serial() -> u32 {
    static SERIAL: AtomicU32 = AtomicU32::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

impl Client {
    // เรื่องที่งานนี้ต้องตื่นมาดู: โปรแกรมส่งอะไรมา หรือข้อความที่คัดลอกกำลังทยอยมา
    fn bells(&self) -> tasks::Bells {
        tasks::both(self.socket.came(), self.reading.as_ref().map_or([0; 4], |r| r.0.came()))
    }

    fn new(socket: Arc<Local>, who: Who) -> Client {
        Client {
            socket,
            who,
            data: Vec::new(),
            fds: VecDeque::new(),
            out: Vec::new(),
            out_fds: Vec::new(),
            things: BTreeMap::from([(1, Thing::Display)]),
            surfaces: BTreeMap::new(),
            versions: BTreeMap::new(),
            next_id: SERVER_IDS,
            dead: false,
            active: None,
            typing: None,
            keys: Vec::new(),
            mods: (0, 0, 0),
            over: None,
            at: (0.0, 0.0),
            pressed: 0,
            last_frame: 0,
            selection: None,
            reading: None,
            offered: 0,
        }
    }

    // ---------- ส่ง ----------

    fn tell(&mut self, object: u32, event: u32, args: &[Arg]) {
        let start = self.out.len();
        self.out.extend_from_slice(&object.to_le_bytes());
        self.out.extend_from_slice(&[0; 4]);
        for arg in args {
            match arg {
                U(v) => self.out.extend_from_slice(&v.to_le_bytes()),
                I(v) => self.out.extend_from_slice(&v.to_le_bytes()),
                F(v) => self.out.extend_from_slice(&((*v * 256.0) as i32).to_le_bytes()),
                S(s) => {
                    self.out.extend_from_slice(&(s.len() as u32 + 1).to_le_bytes());
                    self.out.extend_from_slice(s.as_bytes());
                    self.out.push(0);
                    while (self.out.len() - start) % 4 != 0 {
                        self.out.push(0);
                    }
                }
                A(list) => {
                    self.out.extend_from_slice(&(list.len() as u32 * 4).to_le_bytes());
                    list.iter().for_each(|v| self.out.extend_from_slice(&v.to_le_bytes()));
                }
            }
        }
        let size = (self.out.len() - start) as u32;
        self.out[start + 4..start + 8].copy_from_slice(&(size << 16 | event).to_le_bytes());
    }

    fn flush(&mut self) {
        if self.out.is_empty() && self.out_fds.is_empty() {
            return;
        }
        let (data, fds) = (core::mem::take(&mut self.out), core::mem::take(&mut self.out_fds));
        if !self.socket.give(data, fds) {
            self.dead = true; // โปรแกรมไปแล้ว หรือไม่ยอมอ่านจนค้างหลาย MB
        }
    }

    fn fail(&mut self, object: u32, why: &str) {
        serial_println!("wayland: program {} broke the rules (object {}): {}", self.who.pid, object, why);
        self.tell(1, 0, &[U(object), U(1), S(why)]);
        self.flush();
        self.dead = true;
    }

    // สิ่งของชนิดนี้ของโปรแกรมทุกชิ้น
    fn all(&self, which: impl Fn(&Thing) -> bool) -> Vec<u32> {
        self.things.iter().filter(|(_, t)| which(t)).map(|(id, _)| *id).collect()
    }

    fn count(&self, which: impl Fn(&Thing) -> bool) -> usize {
        self.things.values().filter(|t| which(t)).count()
    }

    // ---------- รับ ----------

    fn listen(&mut self) {
        let (data, fds, ended) = self.socket.take_all();
        self.data.extend(data);
        self.fds.extend(fds);
        if self.fds.len() > 2000 {
            return self.fail(1, TOO_MANY);
        }
        let data = core::mem::take(&mut self.data);
        let mut at = 0;
        while !self.dead && data.len() - at >= 8 {
            let (object, word) = (u32_at(&data, at).unwrap_or(0), u32_at(&data, at + 4).unwrap_or(0));
            let (size, code) = ((word >> 16) as usize, word & 0xFFFF);
            if size < 8 || size % 4 != 0 {
                self.fail(object, "bad message size");
                break;
            }
            if data.len() - at < size {
                break; // ยังมาไม่ครบ
            }
            if let Err(why) = self.request(object, code, Args { b: &data[at + 8..at + size] }) {
                self.fail(object, why);
            }
            at += size;
        }
        self.data = data[at..].to_vec();
        self.dead |= ended;
    }

    fn add(&mut self, id: u32, thing: Thing) -> Res<()> {
        if id == 0 || id >= SERVER_IDS || self.things.contains_key(&id) || self.things.len() >= MOST_THINGS {
            return Err("invalid new id");
        }
        self.things.insert(id, thing);
        Ok(())
    }

    fn drop_thing(&mut self, id: u32) {
        self.things.remove(&id);
        self.versions.remove(&id);
        if id < SERVER_IDS {
            self.tell(1, 1, &[U(id)]); // delete_id: ใช้เลขนี้ใหม่ได้แล้ว
        }
    }

    fn surface(&mut self, id: u32) -> Res<&mut Surf> {
        self.surfaces.get_mut(&id).ok_or("no such surface")
    }

    fn request(&mut self, id: u32, code: u32, mut a: Args) -> Res<()> {
        const UNKNOWN: &str = "unknown request";
        let Some(thing) = self.things.get_mut(&id) else {
            // สิ่งที่เราเป็นคนลบไป (offer เก่า) โปรแกรมอาจยังไม่รู้: ไม่ใช่ความผิด
            return if id >= SERVER_IDS { Ok(()) } else { Err("no such object") };
        };
        match thing {
            Thing::Display => match code {
                0 => {
                    // sync: "ตอบเมื่อทำถึงตรงนี้แล้ว"
                    let callback = a.u()?;
                    self.tell(callback, 0, &[U(next_serial())]);
                    self.tell(1, 1, &[U(callback)]);
                }
                1 => {
                    let registry = a.u()?;
                    self.add(registry, Thing::Registry)?;
                    for (i, (name, version)) in GLOBALS.iter().enumerate() {
                        self.tell(registry, 0, &[U(i as u32 + 1), S(name), U(*version)]);
                    }
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Registry => {
                let (name, interface, version, new) = (a.u()?, a.text()?.unwrap_or(""), a.u()?, a.u()?);
                let known = GLOBALS.get((name as usize).wrapping_sub(1)).filter(|g| g.0 == interface && version >= 1 && version <= g.1);
                if known.is_none() {
                    return Err("no such global");
                }
                self.bind(name, new, version)?;
            }
            Thing::Compositor => {
                let new = a.u()?;
                match code {
                    0 if self.surfaces.len() >= MOST_SURFACES => return Err(TOO_MANY),
                    1 if self.count(|t| matches!(t, Thing::Region(_))) >= MOST_REGIONS => return Err(TOO_MANY),
                    0 => {
                        self.add(new, Thing::Surface)?;
                        self.surfaces.insert(new, Surf::new());
                    }
                    1 => self.add(new, Thing::Region(Vec::new()))?,
                    _ => return Err(UNKNOWN),
                }
            }
            Thing::Region(parts) => match code {
                0 => self.drop_thing(id),
                1 | 2 if parts.len() >= 1024 => {} // ละเอียดเกินจำเป็น: ใช้เท่าที่มี
                1 | 2 => {
                    let r = a.rect()?;
                    parts.push((code == 1, r));
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Shm => {
                let (new, size) = (a.u()?, a.i()?);
                let fd = self.fds.pop_front().ok_or("no file came with it")?;
                let handle = match &fd.object.0 {
                    Object::File(f) => Some(f.lock().handle.clone()),
                    _ => None,
                };
                close_fd(fd);
                if size <= 0 {
                    return Err("bad pool size");
                }
                let handle = handle.ok_or("that is not memory")?;
                self.add(new, Thing::Pool(Arc::new(Pool { handle, size: (size as usize).into() })))?;
            }
            Thing::Pool(pool) => match code {
                0 => {
                    let pool = pool.clone();
                    let (new, offset, width, height, stride, format) = (a.u()?, a.i()?, a.i()?, a.i()?, a.i()?, a.u()?);
                    let end = offset as i64 + stride as i64 * height as i64;
                    if offset < 0 || !(1..=16384).contains(&width) || !(1..=16384).contains(&height) || (stride as i64) < width as i64 * 4 || end > pool.size.load(Ordering::Relaxed) as i64 {
                        return Err("the picture does not fit in the memory");
                    }
                    if format > 1 {
                        return Err("unknown picture format");
                    }
                    self.add(new, Thing::Buffer(Arc::new(Buffer { pool, id: new, offset: offset as usize, width, height, stride: stride as usize, opaque: format == 1 })))?;
                }
                1 => self.drop_thing(id),
                2 => {
                    let size = a.i()?.max(0) as usize;
                    pool.size.fetch_max(size, Ordering::Relaxed);
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Buffer(_) => self.drop_thing(id),
            Thing::Surface => self.surface_request(id, code, a)?,
            Thing::Subcompositor => match code {
                0 => self.drop_thing(id),
                1 => {
                    let (new, child, parent) = (a.u()?, a.u()?, a.u()?);
                    if child == parent || !self.surfaces.contains_key(&parent) || self.root(parent) == child {
                        return Err("bad parent");
                    }
                    let s = self.surface(child)?;
                    if !matches!(s.role, Role::None) {
                        return Err("the surface has a role already");
                    }
                    s.role = Role::Sub { parent, at: (0, 0), next: (0, 0), sync: true, cached: None };
                    self.surface(parent)?.above.push(child);
                    self.add(new, Thing::Sub(child))?;
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Sub(child) => {
                let child = *child;
                self.sub_request(id, child, code, a)?
            }
            Thing::Seat => {
                match code {
                    0 => {
                        let new = a.u()?;
                        let version = self.versions.get(&id).copied().unwrap_or(1);
                        self.add(new, Thing::Pointer(version))?;
                    }
                    1 => {
                        let new = a.u()?;
                        self.add(new, Thing::Keyboard)?;
                        self.greet_keyboard(new, id);
                    }
                    2 => {
                        let new = a.u()?;
                        self.add(new, Thing::Touch)?
                    }
                    3 => self.drop_thing(id),
                    _ => return Err(UNKNOWN),
                };
            }
            Thing::Pointer(_) => match code {
                0 => {
                    let (_, surface, x, y) = (a.u()?, a.u()?, a.i()?, a.i()?);
                    self.set_cursor(surface, x, y)?;
                }
                1 => self.drop_thing(id),
                _ => return Err(UNKNOWN),
            },
            Thing::Keyboard | Thing::Touch | Thing::Output => self.drop_thing(id),
            Thing::DataManager => {
                let new = a.u()?;
                match code {
                    0 if self.count(|t| matches!(t, Thing::Source(_))) >= MOST_SOURCES => return Err(TOO_MANY),
                    0 => self.add(new, Thing::Source(Vec::new()))?,
                    1 => {
                        self.add(new, Thing::DataDevice)?;
                        self.offered = 0; // บอกของในคลิปบอร์ดให้อันใหม่ด้วย
                    }
                    _ => return Err(UNKNOWN),
                }
            }
            Thing::Source(kinds) => match code {
                0 if kinds.len() < 100 => kinds.push(a.text()?.unwrap_or("").chars().take(100).collect()),
                0 => {}
                1 => {
                    if self.selection == Some(id) {
                        self.selection = None;
                    }
                    self.drop_thing(id);
                }
                2 => {}
                _ => return Err(UNKNOWN),
            },
            Thing::DataDevice => match code {
                // ลากของข้ามโปรแกรม: ยังไม่มี บอกว่ายกเลิก โปรแกรมจะกลับไปทำงานปกติ
                0 => {
                    let source = a.u()?;
                    if source != 0 {
                        self.tell(source, 2, &[]);
                    }
                }
                1 => {
                    let source = a.u()?;
                    self.copied(source);
                }
                2 => self.drop_thing(id),
                _ => return Err(UNKNOWN),
            },
            Thing::Offer => match code {
                1 => {
                    let kind = a.text()?.unwrap_or("");
                    let fd = self.fds.pop_front().ok_or("no file came with it")?;
                    let wanted = kind.starts_with("text/plain") || matches!(kind, "UTF8_STRING" | "STRING" | "TEXT");
                    let allowed = self.typing.is_some() && wanted;
                    paste(fd, if allowed { crate::clipboard::get() } else { String::new() });
                }
                2 => {
                    self.things.remove(&id);
                }
                _ => {}
            },
            Thing::Base(version) => {
                let version = *version;
                match code {
                    0 => self.drop_thing(id),
                    1 => {
                        let new = a.u()?;
                        self.add(new, Thing::Positioner(Positioner::default()))?
                    }
                    2 => {
                        let (new, surface) = (a.u()?, a.u()?);
                        let s = self.surface(surface)?;
                        if s.xdg != 0 || !matches!(s.role, Role::None) {
                            return Err("the surface has a role already");
                        }
                        (s.xdg, s.version) = (new, version);
                        self.add(new, Thing::Xdg(surface))?;
                    }
                    3 => {}
                    _ => return Err(UNKNOWN),
                }
            }
            Thing::Positioner(p) => match code {
                0 => self.drop_thing(id),
                1 => p.size = (a.i()?.clamp(1, usergfx::MAX_SIDE), a.i()?.clamp(1, usergfx::MAX_SIDE)),
                2 => {
                    let r = a.rect()?;
                    let c = |v: i32| v.clamp(-20000, 20000);
                    p.anchor = (c(r.x), c(r.y), c(r.w).max(0), c(r.h).max(0));
                }
                3 => p.edge = a.u()?,
                4 => p.gravity = a.u()?,
                5 => p.adjust = a.u()?,
                6 => p.offset = (a.i()?.clamp(-20000, 20000), a.i()?.clamp(-20000, 20000)),
                7..=9 => {}
                _ => return Err(UNKNOWN),
            },
            Thing::Xdg(surface) => {
                let surface = *surface;
                self.xdg_request(id, surface, code, a)?
            }
            Thing::Toplevel(surface) => {
                let surface = *surface;
                self.top_request(id, surface, code, a)?
            }
            Thing::Popup(surface) => {
                let surface = *surface;
                self.popup_request(id, surface, code, a)?
            }
            Thing::Decorations => match code {
                0 => self.drop_thing(id),
                1 => {
                    let (new, top) = (a.u()?, a.u()?);
                    let Some(Thing::Toplevel(surface)) = self.things.get(&top) else { return Err("not a window") };
                    let surface = *surface;
                    self.add(new, Thing::Decoration(surface))?;
                    self.set_framed(surface, true);
                    self.tell(new, 0, &[U(2)]);
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Decoration(surface) => {
                let surface = *surface;
                match code {
                    0 => self.drop_thing(id),
                    1 | 2 => {
                        let framed = code == 2 || a.u()? == 2;
                        self.set_framed(surface, framed);
                        self.tell(id, 0, &[U(if framed { 2 } else { 1 })]);
                        if matches!(self.surfaces.get(&surface).map(|s| &s.role), Some(Role::Toplevel(t)) if t.sent.is_some()) {
                            self.configure(surface, true);
                        }
                    }
                    _ => return Err(UNKNOWN),
                }
            }
            Thing::KdeDecorations => {
                let (new, surface) = (a.u()?, a.u()?);
                self.add(new, Thing::KdeDecoration(surface))?;
                self.set_framed(surface, true);
                self.tell(new, 0, &[U(2)]);
            }
            Thing::KdeDecoration(surface) => {
                let surface = *surface;
                match code {
                    0 => self.drop_thing(id),
                    1 => {
                        let mode = a.u()?;
                        self.set_framed(surface, mode == 2);
                        self.tell(id, 0, &[U(mode)]);
                    }
                    _ => return Err(UNKNOWN),
                }
            }
            Thing::CursorShapes => match code {
                0 => self.drop_thing(id),
                1 | 2 => {
                    let new = a.u()?;
                    self.add(new, Thing::CursorShape)?
                }
                _ => return Err(UNKNOWN),
            },
            Thing::CursorShape => match code {
                0 => self.drop_thing(id),
                1 => {
                    let (_, shape) = (a.u()?, a.u()?);
                    self.show_pointer(shape_of(shape));
                }
                _ => return Err(UNKNOWN),
            },
            // การเลือกข้อความด้วยเมาส์แล้ววางด้วยปุ่มกลาง (แบบ X11): รับไว้เฉย ๆ ให้โปรแกรมไม่บ่น
            Thing::PrimaryManager => match code {
                0 => {
                    let new = a.u()?;
                    self.add(new, Thing::PrimarySource)?
                }
                1 => {
                    let new = a.u()?;
                    self.add(new, Thing::PrimaryDevice)?
                }
                _ => self.drop_thing(id),
            },
            Thing::Dialogs => match code {
                0 => self.drop_thing(id),
                1 => {
                    let (new, top) = (a.u()?, a.u()?);
                    let Some(Thing::Toplevel(surface)) = self.things.get(&top) else { return Err("not a window") };
                    let surface = *surface;
                    self.add(new, Thing::Dialog(surface))?;
                }
                _ => return Err(UNKNOWN),
            },
            Thing::Dialog(surface) => {
                let surface = *surface;
                if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&surface).map(|s| &mut s.role) {
                    t.modal = code == 1;
                }
                self.tell_owner(surface);
                if code == 0 {
                    self.drop_thing(id);
                }
            }
            Thing::PrimaryDevice => if code == 1 { self.drop_thing(id) },
            Thing::PrimarySource => if code == 1 { self.drop_thing(id) },
        }
        Ok(())
    }

    fn bind(&mut self, name: u32, new: u32, version: u32) -> Res<()> {
        self.versions.insert(new, version);
        match GLOBALS[name as usize - 1].0 {
            "wl_compositor" => self.add(new, Thing::Compositor),
            "wl_subcompositor" => self.add(new, Thing::Subcompositor),
            "wl_shm" => {
                self.add(new, Thing::Shm)?;
                self.tell(new, 0, &[U(0)]);
                self.tell(new, 0, &[U(1)]);
                Ok(())
            }
            "wl_seat" => {
                self.add(new, Thing::Seat)?;
                self.tell(new, 0, &[U(3)]); // เมาส์ + แป้นพิมพ์
                if version >= 2 {
                    self.tell(new, 1, &[S("seat0")]);
                }
                Ok(())
            }
            "wl_output" => {
                self.add(new, Thing::Output)?;
                self.describe_output(new);
                Ok(())
            }
            "wl_data_device_manager" => self.add(new, Thing::DataManager),
            "xdg_wm_base" => self.add(new, Thing::Base(version)),
            "zxdg_decoration_manager_v1" => self.add(new, Thing::Decorations),
            "org_kde_kwin_server_decoration_manager" => {
                self.add(new, Thing::KdeDecorations)?;
                self.tell(new, 0, &[U(2)]); // ปกติเราเป็นคนวาดแถบชื่อ
                Ok(())
            }
            "wp_cursor_shape_manager_v1" => self.add(new, Thing::CursorShapes),
            "xdg_wm_dialog_v1" => self.add(new, Thing::Dialogs),
            _ => self.add(new, Thing::PrimaryManager),
        }
    }

    // จอ: ตำแหน่ง, ขนาดเป็นมิลลิเมตร (คิดว่า 96 จุดต่อนิ้ว), ความละเอียด
    fn describe_output(&mut self, id: u32) {
        let version = self.versions.get(&id).copied().unwrap_or(1);
        let (w, h) = usergfx::screen_size();
        self.tell(id, 0, &[I(0), I(0), I(w * 254 / 960), I(h * 254 / 960), I(0), S("My Rust OS"), S("desktop"), I(0)]);
        self.tell(id, 1, &[U(3), I(w), I(h), I(60_000)]);
        if version >= 2 {
            self.tell(id, 3, &[I(1)]);
        }
        if version >= 4 {
            self.tell(id, 4, &[S("screen-1")]);
            self.tell(id, 5, &[S("My Rust OS desktop")]);
        }
        if version >= 2 {
            self.tell(id, 2, &[]);
        }
    }

    // ---------- surface ----------

    fn surface_request(&mut self, id: u32, code: u32, mut a: Args) -> Res<()> {
        if code == 0 {
            self.destroy_surface(id);
            self.drop_thing(id);
            return Ok(());
        }
        if code == 6 {
            self.commit(id);
            return Ok(());
        }
        let first = a.u()?;
        let buffer = match (code, self.things.get(&first)) {
            (1, Some(Thing::Buffer(b))) => Some(b.clone()),
            (1, _) if first != 0 => return Err("not a buffer"),
            _ => None,
        };
        let region = match (code, self.things.get(&first)) {
            (5, Some(Thing::Region(r))) => Some(r.clone()),
            _ => None,
        };
        let s = self.surface(id)?;
        match code {
            1 => s.pending.buffer = Some(buffer),
            2 | 9 => {
                let mut r = Rect::new(first as i32, a.i()?, a.i()?, a.i()?);
                if code == 9 && s.pending.scale.unwrap_or(s.scale) > 1 {
                    let k = s.pending.scale.unwrap_or(s.scale);
                    r = Rect::new(r.x / k, r.y / k, r.w / k + 1, r.h / k + 1);
                }
                s.pending.damage.add(r);
            }
            3 => {
                if s.pending.frames.len() >= 256 {
                    return Err("too many callbacks");
                }
                s.pending.frames.push(first);
            }
            5 => s.pending.input = Some(region),
            8 => s.pending.scale = Some((first as i32).clamp(1, 8)),
            4 | 7 | 10 => {}
            _ => return Err("unknown request"),
        }
        Ok(())
    }

    fn sub_request(&mut self, id: u32, child: u32, code: u32, mut a: Args) -> Res<()> {
        let Some(Role::Sub { parent, .. }) = self.surfaces.get(&child).map(|s| &s.role) else {
            if code == 0 {
                self.drop_thing(id);
            }
            return Ok(());
        };
        let parent = *parent;
        match code {
            0 => {
                self.unlink(child);
                if let Some(s) = self.surfaces.get_mut(&child) {
                    s.role = Role::None;
                }
                self.drop_thing(id);
                self.repaint(parent);
            }
            1 => {
                let to = (a.i()?.clamp(-20000, 20000), a.i()?.clamp(-20000, 20000));
                if let Role::Sub { next, .. } = &mut self.surface(child)?.role {
                    *next = to;
                }
            }
            2 | 3 => {
                // วางเหนือ/ใต้พี่น้อง (หรือแม่)
                let sibling = a.u()?;
                self.unlink(child);
                let p = self.surface(parent)?;
                let up = code == 2;
                if sibling == parent {
                    if up { p.above.insert(0, child) } else { p.below.push(child) }
                } else if let Some(i) = p.above.iter().position(|&s| s == sibling) {
                    p.above.insert(i + up as usize, child);
                } else if let Some(i) = p.below.iter().position(|&s| s == sibling) {
                    p.below.insert(i + up as usize, child);
                } else {
                    p.above.push(child);
                }
            }
            4 | 5 => {
                if let Role::Sub { sync, .. } = &mut self.surface(child)?.role {
                    *sync = code == 4;
                }
            }
            _ => return Err("unknown request"),
        }
        Ok(())
    }

    fn unlink(&mut self, child: u32) {
        for s in self.surfaces.values_mut() {
            s.above.retain(|&c| c != child);
            s.below.retain(|&c| c != child);
        }
    }

    // ภาพลูก → หน้าต่างที่มันอยู่
    fn root(&self, id: u32) -> u32 {
        let mut at = id;
        for _ in 0..32 {
            match self.surfaces.get(&at).map(|s| &s.role) {
                Some(Role::Sub { parent, .. }) => at = *parent,
                _ => break,
            }
        }
        at
    }

    fn commit(&mut self, id: u32) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let pending = core::mem::take(&mut s.pending);
        // ภาพลูกแบบ sync: เก็บไว้ก่อน เปลี่ยนพร้อมแม่
        let mut at = id;
        let mut wait = false;
        while let Some(Role::Sub { parent, sync, .. }) = self.surfaces.get(&at).map(|s| &s.role) {
            wait |= *sync;
            at = *parent;
        }
        if wait {
            if let Some(Role::Sub { cached, .. }) = self.surfaces.get_mut(&id).map(|s| &mut s.role) {
                match cached {
                    None => *cached = Some(pending),
                    Some(old) => {
                        old.buffer = pending.buffer.or(old.buffer.take());
                        old.damage.add(pending.damage.0);
                        old.frames.extend(pending.frames);
                        old.scale = pending.scale.or(old.scale);
                        old.input = pending.input.or(old.input.take());
                    }
                }
            }
            return;
        }
        self.apply(id, pending);
        self.show(self.root(id));
    }

    fn apply(&mut self, id: u32, pending: Pending) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let before = s.size();
        let mut free = None;
        if let Some(buffer) = pending.buffer {
            let same = matches!((&buffer, &s.buffer), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
            if s.held && !same {
                free = s.buffer.as_ref().map(|b| b.id);
            }
            s.held = buffer.is_some();
            s.buffer = buffer;
        }
        if let Some(scale) = pending.scale {
            s.scale = scale;
        }
        s.damage.add(pending.damage.0);
        s.frames.extend(pending.frames);
        if s.frames.len() > 4096 {
            return self.fail(id, TOO_MANY);
        }
        if let Some(input) = pending.input {
            s.input = input;
        }
        if let Some(g) = pending.geometry {
            if s.geometry != Some(g) {
                s.damage.add(Rect::new(0, 0, 32768, 32768));
            }
            s.geometry = Some(g);
        }
        if s.size() != before {
            s.damage.add(Rect::new(0, 0, 32768, 32768));
        }
        let children: Vec<u32> = s.below.iter().chain(&s.above).copied().collect();
        if let Some(b) = free {
            self.free(b);
        }
        for child in children {
            let mut kept = None;
            let mut moved = false;
            if let Some(Role::Sub { at, next, cached, .. }) = self.surfaces.get_mut(&child).map(|s| &mut s.role) {
                moved = at != next;
                *at = *next;
                kept = cached.take();
            }
            if let Some(p) = kept {
                self.apply(child, p);
            }
            if moved {
                self.repaint(id);
            }
        }
    }

    // คืน buffer ให้โปรแกรมวาดใหม่ได้
    fn free(&mut self, buffer: u32) {
        if matches!(self.things.get(&buffer), Some(Thing::Buffer(_))) {
            self.tell(buffer, 0, &[]);
        }
    }

    // วาดใหม่ทั้งบานรอบหน้า
    fn repaint(&mut self, id: u32) {
        let root = self.root(id);
        if let Some(s) = self.surfaces.get_mut(&root) {
            s.damage.add(Rect::new(0, 0, 32768, 32768));
        }
    }

    // ภาพทั้งหมดของหน้าต่างนี้ เรียงจากล่างขึ้นบน: (surface, ตำแหน่ง)
    fn tree(&self, id: u32, x: i32, y: i32, depth: usize, out: &mut Vec<(u32, i32, i32)>) {
        let Some(s) = self.surfaces.get(&id).filter(|_| depth < 16 && out.len() < 512) else { return };
        let child = |c: &u32| match self.surfaces.get(c).map(|s| &s.role) {
            Some(Role::Sub { at, .. }) => Some((*c, x + at.0, y + at.1)),
            _ => None,
        };
        let (below, above): (Vec<_>, Vec<_>) = (s.below.iter().filter_map(child).collect(), s.above.iter().filter_map(child).collect());
        for (c, x, y) in below {
            self.tree(c, x, y, depth + 1, out);
        }
        out.push((id, x, y));
        for (c, x, y) in above {
            self.tree(c, x, y, depth + 1, out);
        }
    }

    // หน้าต่างนี้ commit แล้ว: เปิด/ปิด/วาดใหม่ตามสถานะ
    fn show(&mut self, id: u32) {
        let Some(s) = self.surfaces.get(&id) else { return };
        let (mapped, has) = (s.window, s.buffer.is_some());
        match &s.role {
            Role::Toplevel(_) | Role::Popup(_) => {}
            Role::Cursor => return self.cursor_changed(id),
            _ => return,
        }
        if !has {
            if mapped.is_some() {
                self.unmap(id);
            } else {
                self.configure(id, true); // commit แรกยังไม่มีภาพ: โปรแกรมถามว่าควรใหญ่เท่าไร
            }
            return;
        }
        let area = s.shown();
        let mut list = Vec::new();
        self.tree(id, 0, 0, 0, &mut list);
        let mut damage = NO_RECT;
        for &(c, x, y) in &list {
            if let Some(s) = self.surfaces.get_mut(&c) {
                let d = core::mem::take(&mut s.damage).0;
                if !d.is_empty() {
                    let (w, h) = s.size();
                    // ใหญ่กว่าตัวมันเอง = "ทั้งบาน" (มีอะไรย้าย/หายไป)
                    let d = if d.w >= 32768 { Rect::new(-16384, -16384, 32768, 32768) } else { d.intersect(Rect::new(0, 0, w, h)) };
                    if !d.is_empty() {
                        damage = damage.union(Rect::new(d.x + x - area.x, d.y + y - area.y, d.w, d.h));
                    }
                }
            }
        }
        let see_through = matches!(self.surfaces.get(&id).map(|s| &s.role), Some(Role::Popup(_)));
        let layers: Vec<(Arc<Buffer>, i32, i32, i32)> = list.iter().filter_map(|&(c, x, y)| self.surfaces.get(&c).and_then(|s| Some((s.buffer.clone()?, x - area.x, y - area.y, s.scale)))).collect();
        let size = (area.w, area.h);
        // โปรแกรมเลือกขนาดเอง (ไม่ได้กำลังตอบคำขอของเรา): จากนี้ขนาดที่อยากได้คือขนาดนั้น
        if let Some(Surf { waiting: false, role: Role::Toplevel(t), .. }) = self.surfaces.get_mut(&id) {
            if t.want != (0, 0) {
                t.want = size;
                if let Some(sent) = &mut t.sent {
                    sent.0 = size;
                }
            }
        }
        match mapped {
            Some(w) => {
                if let Some(style) = self.popup_style(id) {
                    usergfx::set_style(w, style);
                }
                let few = layers.len() <= 4;
                if !usergfx::paint(w, size, damage, few, |pixels, width, part| draw(&layers, pixels, width, part, see_through)) {
                    return self.fail(id, "not enough memory for this window");
                }
            }
            None => {
                let windows = self.surfaces.values().filter(|s| s.window.is_some()).count();
                let pixels = usergfx::blank(size).filter(|_| windows < MOST_WINDOWS);
                let Some(mut pixels) = pixels else { return self.fail(id, "too many or too large windows") };
                draw(&layers, &mut pixels, size.0 as usize, Rect::new(0, 0, size.0, size.1), see_through);
                let framed = self.surfaces.get(&id).is_some_and(|s| s.framed);
                let (style, title, limits) = match self.surfaces.get(&id).map(|s| &s.role) {
                    Some(Role::Toplevel(t)) => (if framed { Style::Framed } else { Style::Bare }, t.title.clone(), t.limits),
                    Some(Role::Popup(_)) => {
                        let Some(style) = self.popup_style(id) else { return };
                        (style, String::new(), [(0, 0); 2])
                    }
                    _ => return,
                };
                let new = usergfx::Linux { pid: self.who.pid, size, title: &title, style, see_through, limits, owner: self.owner(id), pixels };
                let Some(w) = usergfx::create_linux(new) else { return };
                if let Some(s) = self.surfaces.get_mut(&id) {
                    s.window = Some(w);
                    if let Role::Toplevel(t) = &s.role {
                        usergfx::set_app(w, &t.app);
                        if let Some(want) = t.first_wish {
                            usergfx::set_wish(w, want);
                        }
                    }
                }
                for output in self.all(|t| matches!(t, Thing::Output)) {
                    self.tell(id, 0, &[U(output)]);
                }
                self.refocus();
            }
        }
        // ไม่มีภาพลูก: ก๊อปไปแล้ว คืน buffer ได้เลย (มีภาพลูก = ต้องเก็บไว้วาดซ้ำเมื่อลูกขยับ)
        if layers.len() == 1 {
            let mut free = None;
            if let Some(s) = self.surfaces.get_mut(&id).filter(|s| s.held) {
                s.held = false;
                free = s.buffer.as_ref().map(|b| b.id);
            }
            if let Some(b) = free {
                self.free(b);
            }
        }
    }

    fn unmap(&mut self, id: u32) {
        let window = self.surfaces.get_mut(&id).and_then(|s| s.window.take());
        if let Some(w) = window {
            usergfx::remove(w);
        }
        if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&id).map(|s| &mut s.role) {
            t.sent = None;
        }
        if self.over.is_some_and(|o| self.root(o) == id) {
            self.over = None;
            self.pressed = 0;
        }
        if self.active == Some(id) {
            self.active = None;
        }
        self.refocus();
    }

    fn destroy_surface(&mut self, id: u32) {
        let root = self.root(id);
        self.unmap(id);
        self.unlink(id);
        if self.over == Some(id) {
            self.over = None;
        }
        if self.typing == Some(id) {
            self.typing = None;
        }
        if let Some(s) = self.surfaces.remove(&id) {
            if let Some(b) = s.buffer.filter(|_| s.held) {
                self.free(b.id);
            }
            // callback ที่ไม่มีวันถึงเวลา: บอกว่าเลขใช้ใหม่ได้
            for f in s.frames.into_iter().chain(s.pending.frames) {
                self.tell(1, 1, &[U(f)]);
            }
        }
        if root != id {
            self.repaint(root);
            self.show(root);
        }
    }

    // ---------- หน้าต่าง (xdg-shell) ----------

    fn xdg_request(&mut self, id: u32, surface: u32, code: u32, mut a: Args) -> Res<()> {
        match code {
            0 => {
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.xdg = 0;
                }
                self.drop_thing(id);
            }
            1 => {
                let new = a.u()?;
                let s = self.surface(surface)?;
                if !matches!(s.role, Role::None) {
                    return Err("the surface has a role already");
                }
                s.role = Role::Toplevel(Top { id: new, ..Top::default() });
                let version = s.version;
                self.add(new, Thing::Toplevel(surface))?;
                if version >= 5 {
                    self.tell(new, 3, &[A(&[2, 3, 4])]); // ขยาย เต็มจอ ย่อ ทำได้
                }
            }
            2 => {
                let (new, parent, rule) = (a.u()?, a.u()?, a.u()?);
                let Some(Thing::Positioner(rule)) = self.things.get(&rule) else { return Err("not a positioner") };
                let rule = *rule;
                let Some(Thing::Xdg(parent)) = self.things.get(&parent) else { return Err("a popup needs a parent") };
                let parent = *parent;
                let rect = self.place_popup(parent, &rule);
                let s = self.surface(surface)?;
                if !matches!(s.role, Role::None) {
                    return Err("the surface has a role already");
                }
                s.role = Role::Popup(Pop { id: new, parent, rect, grab: false });
                self.add(new, Thing::Popup(surface))?;
            }
            3 => {
                let g = a.rect()?;
                if g.w <= 0 || g.h <= 0 {
                    return Err("bad window size");
                }
                let c = |v: i32| v.clamp(-16384, 16384);
                self.surface(surface)?.pending.geometry = Some(Rect::new(c(g.x), c(g.y), c(g.w), c(g.h)));
            }
            4 => {
                let serial = a.u()?;
                let s = self.surface(surface)?;
                if serial == s.serial {
                    s.waiting = false;
                    self.configure(surface, false); // ระหว่างรอคำตอบ desktop อาจอยากได้ขนาดใหม่แล้ว
                }
            }
            _ => return Err("unknown request"),
        }
        Ok(())
    }

    fn place_popup(&self, parent: u32, rule: &Positioner) -> Rect {
        // พื้นที่ใช้ได้ของจอ นับจากมุมของหน้าต่างแม่
        let place = self.surfaces.get(&parent).and_then(|s| s.window).and_then(usergfx::place_of).unwrap_or(NO_RECT);
        let (x, y) = self.surfaces.get(&parent).map_or((0, 0), |s| s.inset());
        let work = usergfx::work_area(place);
        rule.place(Rect::new(work.x - place.x - x, work.y - place.y - y, work.w, work.h))
    }

    // ภาพของเมนูลอยวางตรงไหนของภาพหน้าต่างแม่
    fn popup_style(&self, id: u32) -> Option<Style> {
        let s = self.surfaces.get(&id)?;
        let Role::Popup(p) = &s.role else { return None };
        let up = self.surfaces.get(&p.parent)?;
        let (from, own) = (up.inset(), s.inset());
        Some(Style::Popup { parent: up.window?, x: p.rect.x + from.0 - own.0, y: p.rect.y + from.1 - own.1, inner: s.body() })
    }

    fn set_framed(&mut self, surface: u32, on: bool) {
        let Some(s) = self.surfaces.get_mut(&surface) else { return };
        s.framed = on;
        if let (Role::Toplevel(_), Some(w)) = (&s.role, s.window) {
            usergfx::set_style(w, if on { Style::Framed } else { Style::Bare });
        }
    }

    fn owner(&self, id: u32) -> Option<usergfx::Owner> {
        let Some(Role::Toplevel(t)) = self.surfaces.get(&id).map(|s| &s.role) else { return None };
        let window = self.surfaces.get(&t.parent?)?.window?;
        Some(usergfx::Owner { id: window, modal: t.modal })
    }

    fn tell_owner(&mut self, id: u32) {
        if let Some(w) = self.surfaces.get(&id).and_then(|s| s.window) {
            usergfx::set_owner(w, self.owner(id));
        }
    }

    // บอกโปรแกรมว่าควรใหญ่เท่าไรและอยู่ในสถานะไหน ครั้งละหนึ่งเรื่อง: รอมันตอบก่อนค่อยส่งอันใหม่
    // (ลากขอบเร็ว ๆ โปรแกรมช้าก็ไม่ต้องไล่วาดทุกขนาดที่ผ่านมา)
    fn configure(&mut self, id: u32, force: bool) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        if s.xdg == 0 || s.waiting && !force {
            return;
        }
        let (xdg, version) = (s.xdg, s.version);
        match &mut s.role {
            Role::Toplevel(t) => {
                let now = (t.want, t.maximized, t.fullscreen, t.active);
                if t.sent == Some(now) && !force {
                    return;
                }
                let first = t.sent.is_none();
                t.sent = Some(now);
                let (top, serial) = (t.id, next_serial());
                let mut states = Vec::new();
                for (on, code) in [(now.1, 1), (now.2, 2), (now.3, 4)] {
                    if on {
                        states.push(code);
                    }
                }
                (s.serial, s.waiting) = (serial, true);
                if first && version >= 4 {
                    let work = usergfx::work_area(NO_RECT);
                    self.tell(top, 2, &[I(work.w), I(work.h)]);
                }
                self.tell(top, 0, &[I(now.0 .0), I(now.0 .1), A(&states)]);
                self.tell(xdg, 0, &[U(serial)]);
            }
            Role::Popup(p) if force => {
                let (popup, r, serial) = (p.id, p.rect, next_serial());
                (s.serial, s.waiting) = (serial, true);
                self.tell(popup, 0, &[I(r.x), I(r.y), I(r.w), I(r.h)]);
                self.tell(xdg, 0, &[U(serial)]);
            }
            _ => {}
        }
    }

    fn top_request(&mut self, id: u32, surface: u32, code: u32, mut a: Args) -> Res<()> {
        if code == 0 {
            self.unmap(surface);
            if let Some(s) = self.surfaces.get_mut(&surface) {
                s.role = Role::None;
            }
            self.drop_thing(id);
            return Ok(());
        }
        let Some(s) = self.surfaces.get_mut(&surface) else { return Ok(()) };
        let window = s.window;
        let Role::Toplevel(t) = &mut s.role else { return Ok(()) };
        let wish = |want: Want| if let Some(w) = window { usergfx::set_wish(w, want) };
        match code {
            1 => {
                let top = a.u()?;
                let parent = match self.things.get(&top) {
                    Some(Thing::Toplevel(p)) if *p != surface => Some(*p),
                    _ => None,
                };
                if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&surface).map(|s| &mut s.role) {
                    t.parent = parent;
                }
                self.tell_owner(surface);
            }
            2 => {
                t.title = a.text()?.unwrap_or("").chars().take(200).collect();
                if let Some(w) = window {
                    usergfx::set_linux_title(w, &t.title);
                }
            }
            3 => {
                t.app = a.text()?.unwrap_or("").chars().take(200).collect();
                if let Some(w) = window {
                    usergfx::set_app(w, &t.app);
                }
            }
            5 => {
                self.pressed = 0;
                wish(Want::Move);
            }
            6 => {
                let (_, _, edges) = (a.u()?, a.u()?, a.u()?);
                self.pressed = 0;
                // Wayland: 1 บน 2 ล่าง 4 ซ้าย 8 ขวา → desktop.rs: 1 ซ้าย 2 ขวา 4 บน 8 ล่าง
                wish(Want::Resize((edges >> 2 & 3 | (edges & 3) << 2) as u8));
            }
            7 | 8 => {
                let size = (a.i()?.max(0), a.i()?.max(0));
                t.limits[(code == 7) as usize] = size;
                if let Some(w) = window {
                    usergfx::set_limits(w, t.limits);
                }
            }
            9 | 10 => {
                t.first_wish = (code == 9).then_some(Want::Maximize(true));
                wish(Want::Maximize(code == 9));
                self.configure(surface, false);
            }
            11 | 12 => {
                t.fullscreen = code == 11;
                t.first_wish = (code == 11).then_some(Want::Maximize(true));
                wish(Want::Maximize(code == 11));
                self.configure(surface, false);
            }
            13 => wish(Want::Minimize),
            _ => {} // เมนูของหน้าต่าง
        }
        Ok(())
    }

    fn popup_request(&mut self, id: u32, surface: u32, code: u32, mut a: Args) -> Res<()> {
        match code {
            0 => {
                self.unmap(surface);
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.role = Role::None;
                }
                self.drop_thing(id);
            }
            1 => {
                if let Some(Role::Popup(p)) = self.surfaces.get_mut(&surface).map(|s| &mut s.role) {
                    p.grab = true;
                }
                self.refocus();
            }
            2 => {
                let (rule, token) = (a.u()?, a.u()?);
                let Some(Thing::Positioner(rule)) = self.things.get(&rule) else { return Err("not a positioner") };
                let rule = *rule;
                let Some(Role::Popup(p)) = self.surfaces.get(&surface).map(|s| &s.role) else { return Ok(()) };
                let rect = self.place_popup(p.parent, &rule);
                let mut window = None;
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    if let Role::Popup(p) = &mut s.role {
                        p.rect = rect;
                    }
                    window = s.window;
                }
                if let Some((w, style)) = window.zip(self.popup_style(surface)) {
                    usergfx::set_style(w, style);
                }
                self.tell(id, 2, &[U(token)]);
                self.configure(surface, true);
            }
            _ => return Err("unknown request"),
        }
        Ok(())
    }

    // ---------- เมาส์และแป้นพิมพ์ ----------

    fn desktop_events(&mut self) {
        let windows: Vec<(u32, u32)> = self.surfaces.iter().filter_map(|(id, s)| Some((*id, s.window?))).collect();
        for (id, window) in windows {
            for e in usergfx::take_events(window) {
                if self.surfaces.get(&id).is_none_or(|s| s.window != Some(window)) {
                    break; // หน้าต่างหายไประหว่างทาง
                }
                self.desktop_event(id, e);
            }
        }
        self.tell_modifiers();
    }

    fn desktop_event(&mut self, id: u32, e: usergfx::Event) {
        match e.kind {
            usergfx::MOVE | usergfx::DOWN | usergfx::UP | usergfx::WHEEL => self.pointer_event(id, e),
            usergfx::LEAVE => {
                self.pressed = 0;
                self.move_pointer(None, 0.0, 0.0);
            }
            usergfx::FOCUS => {
                if e.x == 1 {
                    self.active = Some(id);
                } else if self.active == Some(id) {
                    self.active = None;
                }
                if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&id).map(|s| &mut s.role) {
                    t.active = e.x == 1;
                }
                self.configure(id, false);
                self.refocus();
            }
            usergfx::RAW_KEY => {
                let down = e.x == 1;
                if down {
                    if !self.keys.contains(&e.key) {
                        self.keys.push(e.key);
                    }
                } else {
                    self.keys.retain(|&k| k != e.key);
                }
                let modifier = matches!(e.key, 29 | 42 | 54 | 56 | 58 | 97 | 100);
                if !modifier {
                    self.tell_modifiers(); // ภาษาเพิ่งเปลี่ยน: ต้องรู้ก่อนแป้นนี้
                }
                if self.typing.is_some() {
                    let (serial, time) = (next_serial(), milliseconds());
                    for k in self.all(|t| matches!(t, Thing::Keyboard)) {
                        self.tell(k, 3, &[U(serial), U(time), U(e.key), U(down as u32)]);
                    }
                }
                if modifier {
                    self.tell_modifiers();
                }
            }
            usergfx::RESIZE => {
                if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&id).map(|s| &mut s.role) {
                    t.want = (e.w.max(1), e.h.max(1));
                }
                self.configure(id, false);
            }
            usergfx::STATE => {
                if let Some(Role::Toplevel(t)) = self.surfaces.get_mut(&id).map(|s| &mut s.role) {
                    t.maximized = e.x == 1;
                    t.fullscreen &= t.maximized;
                }
                self.configure(id, false);
            }
            // x = 0: ผู้ใช้ขอให้ปิด, 1: หน้าต่างหายจากจอไปแล้ว
            usergfx::CLOSE => {
                let top = match self.surfaces.get(&id).map(|s| &s.role) {
                    Some(Role::Popup(p)) => Err(p.id),
                    Some(Role::Toplevel(t)) => Ok(t.id),
                    _ => return,
                };
                self.tell(top.unwrap_or_else(|p| p), 1, &[]); // close กับ popup_done เป็นข่าวที่ 1 ทั้งคู่
                if e.x == 1 {
                    self.unmap(id);
                    self.dead |= top.is_ok(); // โปรแกรมไม่ยอมปิดเอง ผู้ใช้จึงสั่งซ้ำ
                }
            }
            _ => {}
        }
    }

    // surface ที่จุดนี้ของหน้าต่าง (ภาพลูกบนสุดที่รับเมาส์) กับพิกัดในตัวมัน
    fn hit(&self, id: u32, x: i32, y: i32) -> Option<(u32, i32, i32)> {
        let area = self.surfaces.get(&id)?.shown();
        let (x, y) = (x + area.x, y + area.y);
        let mut list = Vec::new();
        self.tree(id, 0, 0, 0, &mut list);
        list.iter().rev().find(|(c, cx, cy)| self.surfaces.get(c).is_some_and(|s| s.takes(x - cx, y - cy))).map(|&(c, cx, cy)| (c, x - cx, y - cy))
    }

    fn pointer_event(&mut self, id: u32, e: usergfx::Event) {
        let target = if self.pressed > 0 {
            // กดปุ่มค้าง: เมาส์เป็นของ surface ที่กด แม้ลากออกไปนอกมัน
            self.over.and_then(|over| {
                let root = self.root(over);
                let area = self.surfaces.get(&root)?.shown();
                let mut list = Vec::new();
                self.tree(root, 0, 0, 0, &mut list);
                list.iter().find(|t| t.0 == over).map(|t| (over, e.x + area.x - t.1, e.y + area.y - t.2))
            })
        } else {
            self.hit(id, e.x, e.y)
        };
        match target {
            Some((surface, x, y)) => self.move_pointer(Some(surface), x as f64, y as f64),
            None => self.move_pointer(None, 0.0, 0.0),
        }
        if self.over.is_none() {
            return;
        }
        let time = milliseconds();
        for (p, version) in self.pointers() {
            match e.kind {
                usergfx::DOWN | usergfx::UP => {
                    let button = match e.button { 2 => 0x111, 3 => 0x112, _ => 0x110 };
                    self.tell(p, 3, &[U(next_serial()), U(time), U(button), U((e.kind == usergfx::DOWN) as u32)]);
                }
                usergfx::WHEEL => {
                    if version >= 5 {
                        self.tell(p, 6, &[U(0)]);
                        if e.button / 3 != 0 {
                            self.tell(p, 8, &[U(0), I(e.button / 3)]);
                        }
                    }
                    self.tell(p, 4, &[U(time), U(0), F(e.button as f64 * 5.0)]);
                }
                _ => continue,
            }
            if version >= 5 {
                self.tell(p, 5, &[]);
            }
        }
        match e.kind {
            usergfx::DOWN => self.pressed += 1,
            usergfx::UP => self.pressed = self.pressed.saturating_sub(1),
            _ => {}
        }
    }

    fn pointers(&self) -> Vec<(u32, u32)> {
        self.things.iter().filter_map(|(id, t)| if let Thing::Pointer(v) = t { Some((*id, *v)) } else { None }).collect()
    }

    fn move_pointer(&mut self, to: Option<u32>, x: f64, y: f64) {
        // ไม่ได้ขยับจริง: เงียบไว้ (โปรแกรมคิดว่าขยับแล้วจะขึ้นป้ายคำแนะนำทับเมนู)
        if (self.over, self.at) == (to, (x, y)) {
            return;
        }
        let old = core::mem::replace(&mut self.over, to);
        self.at = (x, y);
        let time = milliseconds();
        for (p, version) in self.pointers() {
            if old == to {
                if to.is_none() {
                    continue;
                }
                self.tell(p, 2, &[U(time), F(x), F(y)]);
            } else {
                if let Some(old) = old.filter(|o| self.surfaces.contains_key(o)) {
                    self.tell(p, 1, &[U(next_serial()), U(old)]);
                }
                if let Some(new) = to {
                    self.tell(p, 0, &[U(next_serial()), U(new), F(x), F(y)]);
                }
            }
            if version >= 5 {
                self.tell(p, 5, &[]);
            }
        }
    }

    // ใครควรได้แป้นพิมพ์: เมนูลอยที่ขอไว้ (อันบนสุด) หรือหน้าต่างที่ใช้อยู่
    fn refocus(&mut self) {
        let target = self.active.map(|top| {
            let mut at = top;
            while let Some(next) = self.surfaces.iter().find(|(_, s)| s.window.is_some() && matches!(&s.role, Role::Popup(p) if p.grab && p.parent == at)) {
                at = *next.0;
            }
            at
        });
        if target == self.typing {
            return;
        }
        let keyboards = self.all(|t| matches!(t, Thing::Keyboard));
        if let Some(old) = self.typing.filter(|o| self.surfaces.contains_key(o)) {
            for &k in &keyboards {
                self.tell(k, 2, &[U(next_serial()), U(old)]);
            }
        }
        if self.active.is_none() {
            self.keys.clear();
        }
        self.typing = target;
        if let Some(new) = target {
            let keys = self.keys.clone();
            for &k in &keyboards {
                self.tell(k, 1, &[U(next_serial()), U(new), A(&keys)]);
            }
            self.mods = modifiers(&self.keys);
            self.send_modifiers();
            self.offered = 0;
        }
    }

    fn send_modifiers(&mut self) {
        let (held, locked, group) = self.mods;
        for k in self.all(|t| matches!(t, Thing::Keyboard)) {
            self.tell(k, 4, &[U(next_serial()), U(held), U(0), U(locked), U(group)]);
        }
    }

    fn tell_modifiers(&mut self) {
        let now = modifiers(&self.keys);
        if self.typing.is_some() && now != self.mods {
            self.mods = now;
            self.send_modifiers();
        }
    }

    // แป้นพิมพ์ใหม่: ส่งผังแป้นไปให้ (เป็นไฟล์ เพราะยาวหลาย KB)
    fn greet_keyboard(&mut self, id: u32, seat: u32) {
        let version = self.versions.get(&seat).copied().unwrap_or(1);
        if let Some((fd, size)) = keymap() {
            self.tell(id, 0, &[U(1), U(size)]);
            self.out_fds.push(fd);
        }
        if version >= 4 {
            self.tell(id, 5, &[I(30), I(400)]); // กดค้าง 0.4 วินาที แล้วซ้ำ 30 ครั้งต่อวินาที
        }
        if let Some(s) = self.typing {
            self.tell(id, 1, &[U(next_serial()), U(s), A(&[])]);
            self.send_modifiers();
        }
    }

    // ---------- รูปลูกศร ----------

    fn show_pointer(&mut self, pointer: Pointer) {
        if let Some(w) = self.over.map(|o| self.root(o)).and_then(|r| self.surfaces.get(&r)).and_then(|s| s.window) {
            usergfx::set_pointer(w, pointer);
        }
    }

    fn set_cursor(&mut self, surface: u32, x: i32, y: i32) -> Res<()> {
        if surface == 0 {
            self.show_pointer(Pointer::Hidden);
            return Ok(());
        }
        let s = self.surface(surface)?;
        match s.role {
            Role::None => s.role = Role::Cursor,
            Role::Cursor => {}
            _ => return Err("the surface has a role already"),
        }
        s.geometry = Some(Rect::new(x.clamp(0, 63), y.clamp(0, 63), 1, 1)); // จุดที่ชี้
        if s.buffer.is_some() {
            self.cursor_changed(surface);
        }
        Ok(())
    }

    fn cursor_changed(&mut self, id: u32) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let (Some(b), hot, scale) = (s.buffer.clone(), s.geometry.unwrap_or(NO_RECT), s.scale) else { return };
        s.held = false;
        s.damage = Rect2::default();
        let side = crate::virtio_gpu::POINTER_SIZE;
        let mut pixels = alloc::vec![0u32; side * side];
        draw(&[(b.clone(), 0, 0, scale)], &mut pixels, side, Rect::new(0, 0, side as i32, side as i32), true);
        let picture = usergfx::add_pointer(usergfx::PointerPicture { pixels, hot: (hot.x, hot.y) });
        self.show_pointer(Pointer::Picture(picture));
        self.free(b.id);
    }

    // ---------- คลิปบอร์ด ----------

    // โปรแกรมบอกว่าผู้ใช้คัดลอกแล้ว: ขอข้อความมาเก็บในคลิปบอร์ดของระบบเลย (โปรแกรมปิดไปแล้วยังวางได้)
    fn copied(&mut self, source: u32) {
        if let Some(old) = self.selection.take().filter(|&o| o != source) {
            self.tell(old, 2, &[]);
        }
        let Some(Thing::Source(kinds)) = self.things.get(&source) else { return };
        if self.typing.is_none() {
            return; // เปลี่ยนคลิปบอร์ดได้เฉพาะโปรแกรมที่ผู้ใช้กำลังใช้
        }
        let kind = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"].into_iter().find(|k| kinds.iter().any(|x| x == k));
        self.selection = Some(source);
        if let Some(kind) = kind {
            let pipe = Arc::new(Pipe::default());
            self.tell(source, 1, &[S(kind)]);
            self.out_fds.push(Fd::new(Object::PipeWrite(pipe.clone()), 1));
            pipe.readers.store(1, Ordering::SeqCst); // เราเป็นคนอ่าน
            self.reading = Some((pipe, Vec::new()));
        }
    }

    fn clipboard(&mut self) {
        if let Some((pipe, text)) = &mut self.reading {
            let part: Vec<u8> = pipe.data.lock().drain(..).collect();
            if !part.is_empty() {
                pipe.drained();
            }
            text.extend(part);
            let done = pipe.writers.load(Ordering::SeqCst) == 0 && pipe.data.lock().is_empty() && self.out_fds.is_empty();
            if done || text.len() > 1 << 20 {
                pipe.readers.store(0, Ordering::SeqCst);
                let text = String::from_utf8_lossy(text).into_owned();
                self.reading = None;
                if !text.is_empty() {
                    crate::clipboard::set(&text);
                    self.offered = crate::clipboard::version(); // เป็นของมันเอง ไม่ต้องบอกกลับ
                }
            }
        }
        let version = crate::clipboard::version();
        if self.typing.is_none() || self.offered == version || self.reading.is_some() {
            return;
        }
        self.offered = version;
        let has = !crate::clipboard::get().is_empty();
        for device in self.all(|t| matches!(t, Thing::DataDevice)) {
            if !has {
                self.tell(device, 5, &[U(0)]);
                continue;
            }
            let offer = self.next_id;
            self.next_id = if offer >= u32::MAX - 1 { SERVER_IDS } else { offer + 1 };
            self.things.insert(offer, Thing::Offer);
            self.tell(device, 0, &[U(offer)]);
            for kind in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"] {
                self.tell(offer, 0, &[S(kind)]);
            }
            self.tell(device, 5, &[U(offer)]);
        }
    }

    // ---------- จังหวะ ----------

    // มี surface ที่บอกได้แล้วว่าวาดเฟรมต่อไปได้ (ที่ desktop ยังไม่หยิบภาพ desktop จะปลุกเอง)
    fn waiting_for_frame(&self) -> bool {
        self.surfaces.iter().any(|(id, s)| !s.frames.is_empty() && self.may_draw(*id))
    }

    fn may_draw(&self, id: u32) -> bool {
        let window = self.surfaces.get(&self.root(id)).and_then(|s| s.window);
        window.is_none_or(|w| usergfx::drained(w) != Some(false))
    }

    fn frames(&mut self) {
        if !self.waiting_for_frame() {
            return;
        }
        let now = ticks();
        if now == self.last_frame {
            return; // ไม่เกินหนึ่งเฟรมต่อ tick (100 ภาพต่อวินาที)
        }
        let waiting: Vec<u32> = self.surfaces.iter().filter(|(_, s)| !s.frames.is_empty()).map(|(id, _)| *id).collect();
        for id in waiting {
            if !self.may_draw(id) {
                continue; // หน้าต่างย่ออยู่ หรือ desktop ยังไม่ได้หยิบภาพล่าสุด: ยังไม่ถึงเวลา
            }
            let frames = self.surfaces.get_mut(&id).map(|s| core::mem::take(&mut s.frames)).unwrap_or_default();
            self.last_frame = now;
            for f in frames {
                self.tell(f, 0, &[U(milliseconds())]);
                self.tell(1, 1, &[U(f)]);
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        for s in self.surfaces.values() {
            if let Some(w) = s.window {
                usergfx::remove(w);
            }
        }
        self.socket.close();
        close_all(core::mem::take(&mut self.fds).into_iter().map(Some).collect());
        close_all(core::mem::take(&mut self.out_fds).into_iter().map(Some).collect());
    }
}

// วางภาพทุกชั้นลงในส่วน part ของหน้าต่าง: (ภาพ, ตำแหน่ง, จุดของภาพต่อหนึ่งจุดของจอ)
fn draw(layers: &[(Arc<Buffer>, i32, i32, i32)], pixels: &mut [u32], width: usize, part: Rect, see_through: bool) {
    let mut line = alloc::vec![0u32; width];
    let mut wide = Vec::new();
    for (i, (b, x, y, scale)) in layers.iter().enumerate() {
        let r = Rect::new(*x, *y, b.width / scale, b.height / scale).intersect(part);
        if i == 0 && r != part {
            // ภาพล่างสุดไม่เต็ม: ที่เหลือว่าง
            for row in part.y..part.bottom() {
                pixels[row as usize * width + part.x as usize..][..part.w as usize].fill(0);
            }
        }
        if r.is_empty() {
            continue;
        }
        let n = r.w as usize;
        let mut last = None;
        for row in r.y..r.bottom() {
            let from = b.offset + ((row - y) * scale) as usize * b.stride + ((r.x - x) * scale) as usize * 4;
            let out = &mut pixels[row as usize * width + r.x as usize..][..n];
            if *scale == 1 && (i == 0 || b.opaque) {
                b.pool.copy(&mut last, from, out);
                if b.opaque && see_through {
                    out.iter_mut().for_each(|p| *p |= 0xFF00_0000);
                }
                continue;
            }
            let line = &mut line[..n];
            if *scale == 1 {
                b.pool.copy(&mut last, from, line);
            } else {
                // ภาพละเอียดกว่าจอ: หยิบจุดเว้นจุด
                wide.resize(n * *scale as usize, 0);
                b.pool.copy(&mut last, from, &mut wide);
                line.iter_mut().zip(wide.iter().step_by(*scale as usize)).for_each(|(d, s)| *d = *s);
            }
            for (d, s) in out.iter_mut().zip(line.iter()) {
                *d = over(*d, if b.opaque { *s | 0xFF00_0000 } else { *s });
            }
        }
    }
}

// จุดโปร่งแสง s (สีคูณความทึบมาแล้ว) ทับบน d
fn over(d: u32, s: u32) -> u32 {
    let a = s >> 24;
    match a {
        255 => s,
        0 => d,
        _ => {
            let k = 255 - a;
            // คิดทีละสองช่องสีพร้อมกัน
            let part = |v: u32| {
                let t = v * k + 0x0080_0080;
                (t + (t >> 8 & 0x00FF_00FF)) >> 8 & 0x00FF_00FF // หาร 255 แบบปัดถูก
            };
            s.wrapping_add(part(d & 0x00FF_00FF) | part(d >> 8 & 0x00FF_00FF) << 8)
        }
    }
}

// ส่งข้อความให้โปรแกรมที่ขอวาง แล้วปิดปลายนี้ (= จบ) ใส่ได้ทีเดียวทั้งก้อน: คลิปบอร์ดไม่เกิน 256 KB
fn paste(fd: Fd, text: String) {
    match &fd.object.0 {
        Object::PipeWrite(p) => {
            p.data.lock().extend(text.as_bytes());
            p.arrived.fetch_add(1, Ordering::Relaxed);
            tasks::ring(p.came());
        }
        Object::Unix(s) => {
            s.give(text.into_bytes(), Vec::new());
        }
        _ => {}
    }
    close_fd(fd);
    tasks::notify_event();
}

// (กดค้าง, ล็อก, ผังภาษา) บิต: 1 Shift 2 Caps Lock 4 Ctrl 8 Alt
fn modifiers(keys: &[u32]) -> (u32, u32, u32) {
    let held = keys.iter().fold(0, |m, k| m | match k { 42 | 54 => 1, 29 | 97 => 4, 56 | 100 => 8, _ => 0 });
    (held, if crate::keyboard::caps_on() { 2 } else { 0 }, crate::keyboard::thai_mode() as u32)
}

// รูปลูกศรมาตรฐาน (wp_cursor_shape_device_v1)
fn shape_of(shape: u32) -> Pointer {
    // ขอบ: 1 ซ้าย 2 ขวา 4 บน 8 ล่าง
    match shape {
        4 | 16 | 17 | 11 => Pointer::Hand,
        9 | 10 => Pointer::Text,
        18 | 25 | 26 | 30 => Pointer::Edge(2),
        19 | 22 | 27 | 31 => Pointer::Edge(4),
        20 | 24 | 28 => Pointer::Edge(6),
        21 | 23 | 29 => Pointer::Edge(5),
        _ => Pointer::Arrow,
    }
}

// ---------- ผังแป้นพิมพ์ ----------

// โปรแกรม Linux แปลรหัสแป้นเป็นตัวอักษรเอง จากผังที่เราส่งให้ (รูปแบบ XKB) สร้างจากตารางเดียวกับที่ทั้ง OS ใช้
// สองภาษา: กลุ่ม 1 อังกฤษ, กลุ่ม 2 ไทยเกษมณี เราบอกว่าอยู่กลุ่มไหนทุกครั้งที่ผู้ใช้สลับ
fn keymap() -> Option<(Fd, u32)> {
    static FILE: SpinLock<Option<(Arc<fs::Handle>, u32)>> = SpinLock::new(None);
    let mut kept = FILE.lock();
    if kept.is_none() {
        let mut text = keymap_text().into_bytes();
        text.push(0);
        let handle = fs::open_nameless().ok()?;
        handle.write(Some(0), &text).ok()?;
        *kept = Some((Arc::new(handle), text.len() as u32));
    }
    let (handle, size) = kept.as_ref()?;
    // ผนึกไว้: โปรแกรมหนึ่งแก้ผังที่อีกโปรแกรมใช้อยู่ไม่ได้
    let seals = Some(Arc::new(AtomicU32::new(more::SEAL_SEAL | more::SEAL_SHRINK | more::SEAL_GROW | more::SEAL_WRITE)));
    let file = File { path: String::from("memfd"), handle: handle.clone(), pos: 0, readable: true, writable: false, append: false, seals };
    Some((Fd::new(Object::File(Arc::new(SpinLock::new(file))), 0), *size))
}

fn keymap_text() -> String {
    const NAMED: [(u32, &str); 46] = [
        (1, "Escape"), (14, "BackSpace"), (15, "Tab"), (28, "Return"), (29, "Control_L"), (42, "Shift_L"), (54, "Shift_R"), (56, "Alt_L"), (58, "Caps_Lock"),
        (59, "F1"), (60, "F2"), (61, "F3"), (62, "F4"), (63, "F5"), (64, "F6"), (65, "F7"), (66, "F8"), (67, "F9"), (68, "F10"), (87, "F11"), (88, "F12"),
        (69, "Num_Lock"), (70, "Scroll_Lock"), (71, "KP_7"), (72, "KP_8"), (73, "KP_9"), (74, "KP_Subtract"), (75, "KP_4"), (76, "KP_5"), (77, "KP_6"), (78, "KP_Add"),
        (79, "KP_1"), (80, "KP_2"), (81, "KP_3"), (82, "KP_0"), (83, "KP_Decimal"), (96, "KP_Enter"), (97, "Control_R"), (98, "KP_Divide"), (100, "Alt_R"), (99, "Print"),
        (102, "Home"), (107, "End"), (110, "Insert"), (111, "Delete"), (127, "Menu"),
    ];
    const ARROWS: [(u32, &str); 6] = [(103, "Up"), (104, "Prior"), (105, "Left"), (106, "Right"), (108, "Down"), (109, "Next")];
    let mut keys: Vec<(u32, String)> = NAMED.iter().chain(&ARROWS).map(|(c, n)| (*c, format!("[ {} ]", n))).collect();
    for code in 2..58u8 {
        if let Some(l) = crate::keyboard::letters(code) {
            let u = |c: char| format!("U{:04X}", c as u32);
            keys.push((code as u32, format!("[ {}, {} ], [ {}, {} ]", u(l[0]), u(l[1]), u(l[2]), u(l[3]))));
        }
    }
    keys.push((86, String::from("[ less, greater ]")));
    let mut out = String::from("xkb_keymap {\nxkb_keycodes \"myos\" {\nminimum = 8;\nmaximum = 255;\n");
    // รหัสของ XKB = รหัสของ Linux + 8 (สืบทอดจาก X11)
    keys.iter().for_each(|(c, _)| out.push_str(&format!("<I{:03}> = {};\n", c + 8, c + 8)));
    out.push_str(
        "};
xkb_types \"myos\" {
virtual_modifiers Alt;
type \"ONE_LEVEL\" { modifiers = none; level_name[Level1] = \"Any\"; };
type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; };
type \"ALPHABETIC\" { modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Caps\"; };
type \"KEYPAD\" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Number\"; };
};
xkb_compatibility \"myos\" {
virtual_modifiers Alt;
interpret.useModMapMods = AnyLevel;
interpret.repeat = False;
interpret Alt_L+AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers=modMapMods,clearLocks); };
interpret Alt_R+AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers=modMapMods,clearLocks); };
interpret Caps_Lock+AnyOfOrNone(all) { action = LockMods(modifiers=Lock); };
interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
};
xkb_symbols \"myos\" {
name[group1] = \"English (US)\";
name[group2] = \"Thai\";
",
    );
    keys.iter().for_each(|(c, s)| out.push_str(&format!("key <I{:03}> {{ {} }};\n", c + 8, s)));
    out.push_str("modifier_map Shift { <I050>, <I062> };\nmodifier_map Lock { <I066> };\nmodifier_map Control { <I037>, <I105> };\nmodifier_map Mod1 { <I064>, <I108> };\n};\n};\n");
    out
}
