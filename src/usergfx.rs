// usergfx.rs — หน้าต่างของโปรแกรมผู้ใช้ (ring 3)
//
// แนวคิด OS:
// - โปรแกรม ring 3 แตะหน่วยความจำจอไม่ได้ (ไม่มีบิต U) และไม่ควรได้: ถ้าแตะได้ โปรแกรมเดียวพังก็เขียนทับจอทั้งจอ
//   ทุก OS จึงให้โปรแกรม "ส่งภาพ" ผ่านเคอร์เนล/ตัวจัดการหน้าต่าง (Windows = DWM, Linux = Wayland compositor)
// - เคอร์เนลเก็บภาพของแต่ละหน้าต่างไว้ใน `Surface` โปรแกรมวาดลงหน่วยความจำของตัวเองแล้วเรียก present
//   ให้ก๊อปเฉพาะส่วนที่เปลี่ยนมาไว้ที่นี่ desktop (อีกงานหนึ่ง) หยิบไปวาดบนจอเอง โปรแกรมกับ desktop ไม่ต้องรอกัน
// - เหตุการณ์ (เมาส์ แป้น ปรับขนาด ปิด) ไหลทางกลับ: desktop ใส่คิวของหน้าต่าง โปรแกรมขอทีละอัน (next_event)
//
// system call (เลขต่อจาก process.rs):
//   18 create(w, h, title, title_len) → id     19 present(id, pixels, x|y<<32, w|h<<32)
//   20 next_event(id, event*, timeout_ms) → 1/0  21 close(id)    22 resize(id, w, h)    23 set_title(id, title, len)
//   51 set_menus(id, text, len): เมนูของโปรแกรมบนแถบด้านบน ผู้ใช้เลือก = เหตุการณ์ MENU (key = เลขของรายการ)
//     ข้อความบรรทัดละอย่าง: "#Edit" เริ่มเมนูใหม่, "-" เส้นคั่น, "5\tCopy\tCtrl+C" = เลข ชื่อ แป้นลัด (เลขติดลบ = กดไม่ได้)

use crate::gfx::Rect;
use crate::keyboard::Key;
use crate::spin::SpinLock;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const MAX_SIDE: i32 = 4096;

// เหตุการณ์ที่ส่งให้โปรแกรม (repr(C) = เรียงในหน่วยความจำแบบ struct ของภาษา C ตรงกับ myos.h ทุกไบต์)
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Event {
    pub kind: u32, // 1 ขยับเมาส์ 2 กดปุ่ม 3 ปล่อยปุ่ม 4 ล้อ 5 แป้น 6 ปรับขนาด 7 ปิด 8 เลือกเมนู
    pub x: i32,
    pub y: i32,
    pub button: i32, // 1 ซ้าย 2 ขวา / ล้อ: บรรทัดที่เลื่อน (บวก = ลง)
    pub key: u32,    // Unicode หรือรหัสแป้นพิเศษ (KEY_* ใน myos.h)
    pub mods: u32,   // 1 = Ctrl, 2 = Shift
    pub w: i32,
    pub h: i32,
}

pub const MOVE: u32 = 1;
pub const DOWN: u32 = 2;
pub const UP: u32 = 3;
pub const WHEEL: u32 = 4;
pub const KEY: u32 = 5;
pub const RESIZE: u32 = 6;
pub const CLOSE: u32 = 7;
pub const MENU: u32 = 8;
// เฉพาะหน้าต่างของโปรแกรม Linux (linux_wayland.rs): แป้นดิบ, เมาส์ออกไปแล้ว, ได้/เสียการใช้งาน, สถานะ (ขยายอยู่ไหม)
pub const LEAVE: u32 = 9;
pub const FOCUS: u32 = 10; // x = 1 ได้, 0 เสีย
pub const RAW_KEY: u32 = 11; // key = รหัสแป้นแบบ Linux, x = 1 กด, 0 ปล่อย
pub const STATE: u32 = 12; // x = 1 ขยายเต็ม

// กรอบของหน้าต่าง
#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Framed, // desktop วาดแถบชื่อให้
    Bare,   // โปรแกรมวาดแถบชื่อเองในภาพ (โปรแกรม GNOME)
    // เมนู/ป้ายคำแนะนำ ลอยเหนือหน้าต่าง parent ที่ (x, y) นับจากมุมภาพของมัน
    // inner = ส่วนที่เป็นเมนูจริงในภาพ รอบ ๆ คือเงาที่โปรแกรมวาดมาเอง (ไม่มีรอบ ๆ = desktop วาดเงาให้)
    Popup { parent: u32, x: i32, y: i32, inner: Rect },
}

// หน้าต่างโต้ตอบ (ถามว่าจะบันทึกไหม, ค้นหา) เป็นของหน้าต่าง id: อยู่เหนือมันเสมอ
#[derive(Clone, Copy, PartialEq)]
pub struct Owner {
    pub id: u32,
    pub modal: bool, // ต้องตอบก่อน ถึงจะกลับไปใช้หน้าต่างแม่ได้
}

// สิ่งที่โปรแกรมขอให้ desktop ทำกับหน้าต่าง (แถบชื่อที่มันวาดเองถูกลาก ปุ่มที่มันวาดเองถูกกด)
#[derive(Clone, Copy, PartialEq)]
pub enum Want {
    Move,
    Resize(u8), // ขอบแบบเดียวกับ desktop.rs: 1 ซ้าย 2 ขวา 4 บน 8 ล่าง
    Maximize(bool),
    Minimize,
}

// ลูกศรเมื่ออยู่เหนือหน้าต่างนี้
#[derive(Clone, Copy, PartialEq)]
pub enum Pointer {
    Arrow,
    Text,
    Hand,
    Edge(u8), // ลูกศรสองหัวของขอบนี้
    Hidden,
    Picture(u32), // รูปที่โปรแกรมส่งมาเอง (pointer_picture)
}

// รูปลูกศรจากโปรแกรม 64 x 64 (0xAARRGGBB สีคูณความทึบมาแล้ว) กับจุดที่ชี้
pub struct PointerPicture {
    pub pixels: Vec<u32>,
    pub hot: (i32, i32),
}

static POINTERS: SpinLock<Vec<(u32, Arc<PointerPicture>)>> = SpinLock::new(Vec::new());

// จำรูปลูกศรไว้ คืนเลข (เก็บเฉพาะรูปล่าสุดไม่กี่รูป)
pub fn add_pointer(picture: PointerPicture) -> u32 {
    let mut all = POINTERS.lock();
    if let Some(same) = all.iter().find(|p| p.1.hot == picture.hot && p.1.pixels == picture.pixels) {
        return same.0;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    if all.len() >= 16 {
        all.remove(0);
    }
    all.push((id, Arc::new(picture)));
    id
}

pub fn pointer_picture(id: u32) -> Option<Arc<PointerPicture>> {
    POINTERS.lock().iter().find(|p| p.0 == id).map(|p| p.1.clone())
}

// เมนูหนึ่งอันที่โปรแกรมส่งมา
pub struct Menu {
    pub title: String,
    pub items: Vec<Option<MenuLine>>, // None = เส้นคั่น
}

pub struct MenuLine {
    pub id: u32,
    pub label: String,
    pub hint: String,
    pub enabled: bool,
}

const MAX_MENUS: usize = 5;
const MAX_LINES: usize = 20;

// ข้อความมาจากโปรแกรม เชื่อไม่ได้: จำกัดจำนวนและความยาว บรรทัดที่อ่านไม่ออกข้ามไป
fn parse_menus(text: &str) -> Vec<Menu> {
    let short = |s: &str, n: usize| s.chars().filter(|c| !c.is_control()).take(n).collect::<String>();
    let mut menus: Vec<Menu> = Vec::new();
    for line in text.lines() {
        if let Some(title) = line.strip_prefix('#') {
            if menus.len() == MAX_MENUS {
                break;
            }
            menus.push(Menu { title: short(title, 16), items: Vec::new() });
            continue;
        }
        let Some(menu) = menus.last_mut().filter(|m| m.items.len() < MAX_LINES) else { continue };
        if line == "-" {
            menu.items.push(None);
            continue;
        }
        let mut parts = line.split('\t');
        let Some(id) = parts.next().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let label = short(parts.next().unwrap_or(""), 32);
        let hint = short(parts.next().unwrap_or(""), 14);
        menu.items.push(Some(MenuLine { id: id.unsigned_abs(), label, hint, enabled: id > 0 }));
    }
    menus.retain(|m| !m.items.is_empty() && !m.title.is_empty());
    menus
}

struct Surface {
    id: u32,
    pid: u32,
    w: i32,
    h: i32,
    pixels: Arc<Vec<u32>>, // desktop ยืมไปวาดได้โดยไม่ต้องถือกุญแจ (หลายคอร์วาดพร้อมกัน โปรแกรมไม่ต้องรอ)
    title: String,
    title_changed: bool,
    app: String, // ชื่อโปรแกรม (Linux) แสดงบนแถบเมนู
    owner: Option<Owner>,
    dirty: Rect, // ส่วนที่เปลี่ยนตั้งแต่ desktop วาดครั้งล่าสุด (พิกัดในหน้าต่าง)
    events: VecDeque<Event>,
    fixed: bool, // ผู้ใช้ปรับขนาดไม่ได้ (เช่นเครื่องคิดเลข)
    shown: bool, // desktop เปิดหน้าต่างให้แล้ว
    unframed: bool, // และปิดกรอบไปแล้ว (รอโปรแกรมจบตาม)
    menus: Arc<Vec<Menu>>,
    menus_changed: bool,
    style: Style,
    raw: bool,         // เป็นของโปรแกรม Linux: อยากได้แป้นดิบ และให้ปลุกงาน wayland เมื่อมีเหตุการณ์
    see_through: bool, // ภาพมีความทึบต่อจุด
    pointer: Pointer,
    wants: Vec<Want>,
    limits: [(i32, i32); 2], // เล็กสุด, ใหญ่สุดที่ปรับได้ (0 = ไม่กำหนด)
    hidden: bool,      // ย่ออยู่
    spare: Option<Arc<Vec<u32>>>, // ภาพก่อนหน้า: ใช้ที่ซ้ำแทนการขอใหม่ทุกเฟรม
    place: Rect,       // ภาพนี้อยู่ตรงไหนของจอ (งาน wayland ใช้วางเมนูลอยไม่ให้ล้นจอ)
}

static SURFACES: SpinLock<Vec<Surface>> = SpinLock::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
const MAX_EVENTS: usize = 256;

// ---------- ฝั่งโปรแกรม (เรียกจาก system call) ----------

pub fn create(pid: u32, w: i32, h: i32, title: &str, fixed: bool) -> i64 {
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return -22;
    }
    let mut surfaces = SURFACES.lock();
    if surfaces.iter().filter(|s| s.pid == pid).count() >= 8 {
        return -24;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    surfaces.push(Surface {
        id,
        pid,
        w,
        h,
        pixels: Arc::new(vec![0xFFFFFF; (w * h) as usize]),
        title: String::from(title),
        title_changed: false,
        app: String::new(),
        owner: None,
        dirty: Rect::new(0, 0, w, h),
        events: VecDeque::new(),
        fixed,
        shown: false,
        unframed: false,
        menus: Arc::new(Vec::new()),
        menus_changed: false,
        style: Style::Framed,
        raw: false,
        see_through: false,
        pointer: Pointer::Arrow,
        wants: Vec::new(),
        limits: [(0, 0); 2],
        hidden: false,
        spare: None,
        place: Rect::new(0, 0, 0, 0),
    });
    id as i64
}

// ---------- ฝั่งงาน wayland (หน้าต่างของโปรแกรม Linux) ----------

pub struct Linux<'a> {
    pub pid: u32,
    pub size: (i32, i32),
    pub title: &'a str,
    pub style: Style,
    pub see_through: bool,
    pub limits: [(i32, i32); 2],
    pub owner: Option<Owner>,
    pub pixels: Vec<u32>,
}

pub fn create_linux(new: Linux) -> Option<u32> {
    let (w, h) = new.size;
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) || new.pixels.len() != (w * h) as usize {
        return None;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    SURFACES.lock().push(Surface {
        id,
        pid: new.pid,
        w,
        h,
        pixels: Arc::new(new.pixels),
        title: new.title.chars().take(80).collect(),
        title_changed: false,
        app: String::new(),
        owner: new.owner,
        dirty: Rect::new(0, 0, w, h),
        events: VecDeque::new(),
        fixed: fixed(new.limits),
        shown: false,
        unframed: false,
        menus: Arc::new(Vec::new()),
        menus_changed: false,
        style: new.style,
        raw: true,
        see_through: new.see_through,
        pointer: Pointer::Arrow,
        wants: Vec::new(),
        limits: new.limits,
        hidden: false,
        spare: None,
        place: Rect::new(0, 0, 0, 0),
    });
    Some(id)
}

fn fixed(limits: [(i32, i32); 2]) -> bool {
    limits[0] == limits[1] && limits[0].0 > 0
}

fn with<R>(id: u32, work: impl FnOnce(&mut Surface) -> R) -> Option<R> {
    SURFACES.lock().iter_mut().find(|s| s.id == id).map(work)
}

// แผ่นภาพว่าง None = ใหญ่เกินไปหรือหน่วยความจำไม่พอ (ขอแบบธรรมดาแล้วไม่ได้ = เคอร์เนลล้ม)
pub fn blank(size: (i32, i32)) -> Option<Vec<u32>> {
    let (w, h) = size;
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return None;
    }
    let n = (w * h) as usize;
    let mut pixels: Vec<u32> = Vec::new();
    if crate::heap::free_bytes() < n * 4 + crate::process::KERNEL_RESERVE || pixels.try_reserve_exact(n).is_err() {
        return None;
    }
    pixels.resize(n, 0);
    Some(pixels)
}

// ภาพใหม่ของส่วน area: วาดโดย draw(ภาพทั้งบาน, กว้าง) ขนาดเปลี่ยนได้ quick = draw ทำเสร็จเร็วแน่
// false = หน่วยความจำไม่พอ
pub fn paint(id: u32, size: (i32, i32), area: Rect, quick: bool, draw: impl FnOnce(&mut [u32], usize, Rect)) -> bool {
    let (w, h) = size;
    let whole = Rect::new(0, 0, w, h);
    let Some(old) = with(id, |s| (s.w, s.h)) else { return true };
    let area = if old == size { area.intersect(whole) } else { whole };
    if area.is_empty() {
        return true;
    }
    let mut draw = Some(draw);
    if quick && old == size && area.w * area.h <= 250_000 {
        // ส่วนเล็ก: แก้ในภาพที่ใช้อยู่เลย ถือกุญแจแค่เสี้ยวมิลลิวินาที (ถ้า desktop ไม่ได้กำลังวาดภาพนี้อยู่)
        with(id, |s| {
            let Some(p) = Arc::get_mut(&mut s.pixels) else { return };
            if let Some(draw) = draw.take() {
                draw(p, w as usize, area);
                s.dirty = if s.dirty.is_empty() { area } else { s.dirty.union(area) };
            }
        });
    }
    let Some(draw) = draw else { return true };
    let Some(now) = with(id, |s| s.pixels.clone()) else { return true };
    // ภาพใหญ่ใช้เวลาเป็นมิลลิวินาที: วาดในแผ่นสำรองโดยไม่ถือกุญแจ (desktop ใช้แผ่นเดิมไปก่อน) แล้วสลับกัน
    let spare = with(id, |s| s.spare.take()).flatten().filter(|p| p.len() == (w * h) as usize);
    // desktop ยังวาดแผ่นนั้นไม่เสร็จ = ใช้ซ้ำไม่ได้
    let spare = spare.and_then(|mut p| Arc::get_mut(&mut p).is_some().then_some(p));
    let Some(mut pixels) = spare.or_else(|| blank(size).map(Arc::new)) else { return false };
    if let Some(p) = Arc::get_mut(&mut pixels) {
        if area != whole {
            p.copy_from_slice(&now);
        }
        draw(p, w as usize, area);
    }
    drop(now);
    with(id, |s| {
        s.spare = Some(core::mem::replace(&mut s.pixels, pixels));
        (s.w, s.h) = size;
        s.dirty = if s.dirty.is_empty() || old != size { area } else { s.dirty.union(area) };
    });
    true
}

pub fn set_wish(id: u32, want: Want) {
    with(id, |s| s.wants.push(want));
}

pub fn set_pointer(id: u32, pointer: Pointer) {
    with(id, |s| s.pointer = pointer);
}

pub fn set_linux_title(id: u32, title: &str) {
    with(id, |s| {
        s.title = title.chars().take(80).collect();
        s.title_changed = true;
    });
}

// app_id ของ Wayland เช่น "org.gnome.Calculator", "foot" → ชื่อที่คนอ่าน
pub fn set_app(id: u32, app: &str) {
    let last = app.rsplit('.').next().unwrap_or("");
    let mut letters = last.chars().filter(|c| !c.is_control()).take(24);
    let name: String = letters.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default() + &letters.collect::<String>();
    let name = crate::linux_apps::name_of(app).unwrap_or(name); // ติดตั้งไว้: ใช้ชื่อเต็มของมัน (เช่น "Brave Web Browser")
    with(id, |s| (s.app, s.menus_changed) = (name, true));
}

pub fn app(id: u32) -> Option<String> {
    with(id, |s| s.app.clone()).filter(|a| !a.is_empty())
}

pub fn set_owner(id: u32, owner: Option<Owner>) {
    with(id, |s| s.owner = owner);
}

pub fn set_limits(id: u32, limits: [(i32, i32); 2]) {
    with(id, |s| (s.limits, s.fixed) = (limits, fixed(limits)));
}

// ย้ายเมนูลอย (โปรแกรมเปลี่ยนตำแหน่งหลังเปิดแล้ว)
pub fn set_style(id: u32, style: Style) {
    with(id, |s| s.style = style);
}

pub fn place_of(id: u32) -> Option<Rect> {
    with(id, |s| s.place)
}

// ขนาดจอหลัก, พื้นที่ที่ไม่โดนแถบเมนูและ Dock บัง, จอที่สองถ้ามี (desktop บอกไว้ให้งานอื่นถามได้)
static SCREEN: SpinLock<((i32, i32), Rect, Option<Rect>)> = SpinLock::new(((1920, 1080), Rect { x: 0, y: 0, w: 1920, h: 1080 }, None));

pub fn set_screen(size: (i32, i32), work: Rect, second: Option<Rect>) {
    *SCREEN.lock() = (size, work, second);
}

pub fn screen_size() -> (i32, i32) {
    SCREEN.lock().0
}

// พื้นที่ใช้ได้ของจอที่หน้าต่างนี้อยู่ (นับจากจุดกลาง เหมือน monitor_of ใน desktop.rs)
pub fn work_area(window: Rect) -> Rect {
    let (_, main, second) = *SCREEN.lock();
    second.filter(|s| window.x + window.w / 2 >= s.x).unwrap_or(main)
}

// desktop หยิบภาพล่าสุดไปแล้วและหน้าต่างมองเห็นได้: โปรแกรมวาดเฟรมต่อไปได้ None = หน้าต่างไม่มีแล้ว
pub fn drained(id: u32) -> Option<bool> {
    with(id, |s| s.shown && s.dirty.is_empty() && !s.hidden)
}

pub fn take_events(id: u32) -> Vec<Event> {
    with(id, |s| s.events.drain(..).collect()).unwrap_or_default()
}

pub fn remove(id: u32) {
    take_away(|s| s.id == id);
}

// ก๊อปส่วน (x, y, w, h) จากภาพทั้งหน้าต่างของโปรแกรม (กว้าง surface.w ต่อแถว) มาเก็บ
pub fn present(pid: u32, id: u32, source: &[u32], area: Rect) -> i64 {
    let mut surfaces = SURFACES.lock();
    let Some(s) = surfaces.iter_mut().find(|s| s.id == id && s.pid == pid) else { return -9 };
    if source.len() < (s.w * s.h) as usize {
        return -22;
    }
    let r = area.intersect(Rect::new(0, 0, s.w, s.h));
    if r.is_empty() {
        return 0;
    }
    // make_mut = ขอแก้ของใน Arc: ถ้า desktop กำลังวาดภาพนี้อยู่ ได้สำเนาใหม่แทน (ภาพที่กำลังวาดไม่เปลี่ยนกลางคัน)
    let width = s.w;
    let pixels = Arc::make_mut(&mut s.pixels);
    for y in r.y..r.bottom() {
        let start = (y * width + r.x) as usize;
        let end = start + r.w as usize;
        pixels[start..end].copy_from_slice(&source[start..end]);
    }
    s.dirty = if s.dirty.is_empty() { r } else { s.dirty.union(r) };
    0
}

pub fn size(pid: u32, id: u32) -> Option<(i32, i32)> {
    SURFACES.lock().iter().find(|s| s.id == id && s.pid == pid).map(|s| (s.w, s.h))
}

// เหตุการณ์ถัดไป (ไม่มี = None) โปรแกรมรอเองได้ผ่าน process.rs ที่หลับทีละ tick
pub fn next_event(pid: u32, id: u32) -> Result<Option<Event>, ()> {
    let mut surfaces = SURFACES.lock();
    let Some(s) = surfaces.iter_mut().find(|s| s.id == id && s.pid == pid) else { return Err(()) };
    Ok(s.events.pop_front())
}

pub fn resize(pid: u32, id: u32, w: i32, h: i32) -> i64 {
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return -22;
    }
    let mut surfaces = SURFACES.lock();
    let Some(s) = surfaces.iter_mut().find(|s| s.id == id && s.pid == pid) else { return -9 };
    if (w, h) != (s.w, s.h) {
        // ภาพเดิมคงไว้ตรงมุมซ้ายบน ส่วนใหม่เป็นสีขาวจนโปรแกรมวาด
        let mut pixels = vec![0xFFFFFF; (w * h) as usize];
        for y in 0..h.min(s.h) {
            let n = w.min(s.w) as usize;
            let (dst, src) = ((y * w) as usize, (y * s.w) as usize);
            pixels[dst..dst + n].copy_from_slice(&s.pixels[src..src + n]);
        }
        s.pixels = Arc::new(pixels);
        s.w = w;
        s.h = h;
        s.dirty = Rect::new(0, 0, w, h);
    }
    0
}

pub fn set_title(pid: u32, id: u32, title: &str) -> i64 {
    let mut surfaces = SURFACES.lock();
    let Some(s) = surfaces.iter_mut().find(|s| s.id == id && s.pid == pid) else { return -9 };
    s.title = title.chars().take(80).collect();
    s.title_changed = true;
    0
}

pub fn set_menus(pid: u32, id: u32, text: &str) -> i64 {
    let menus = Arc::new(parse_menus(text));
    let mut surfaces = SURFACES.lock();
    let Some(s) = surfaces.iter_mut().find(|s| s.id == id && s.pid == pid) else { return -9 };
    s.menus = menus;
    s.menus_changed = true;
    0
}

// เมนูของหน้าต่างนี้ (Arc = ยืมกันโดยไม่ก๊อป แถบเมนูถามบ่อย)
pub fn menus(id: u32) -> Arc<Vec<Menu>> {
    SURFACES.lock().iter().find(|s| s.id == id).map(|s| s.menus.clone()).unwrap_or_default()
}

pub fn close(pid: u32, id: u32) -> i64 {
    take_away(|s| s.id == id && s.pid == pid);
    0
}

// โปรแกรมจบ: หน้าต่างทั้งหมดของมันหายไป (desktop เห็นใน tick ถัดไปแล้วปิดกรอบ)
pub fn forget(pid: u32) {
    take_away(|s| s.pid == pid);
}

// ภาพสุดท้ายของหน้าต่างที่โปรแกรมเพิ่งปิดไปเอง: กรอบบน desktop ยังอยู่อีกครู่ และต้องใช้ภาพนี้ทำแอนิเมชันตอนปิด
// (ไม่งั้นเห็นเป็นหน้าต่างขาว) UserWin ลบทิ้งตอนที่กรอบหายไป
static LAST: SpinLock<Vec<LastPicture>> = SpinLock::new(Vec::new());

struct LastPicture {
    id: u32,
    size: (i32, i32),
    pixels: Arc<Vec<u32>>,
    see_through: bool,
}

fn take_away(which: impl Fn(&Surface) -> bool) {
    let mut surfaces = SURFACES.lock();
    let framed = surfaces.iter().filter(|s| which(s) && s.shown && !s.unframed);
    let last: Vec<LastPicture> = framed.map(|s| LastPicture { id: s.id, size: (s.w, s.h), pixels: s.pixels.clone(), see_through: s.see_through }).collect();
    LAST.lock().extend(last);
    surfaces.retain(|s| !which(s));
}

// ---------- ฝั่ง desktop ----------

// หน้าต่างที่โปรแกรมสร้างแต่ desktop ยังไม่ได้เปิด
pub struct NewWindow {
    pub id: u32,
    pub pid: u32,
    pub w: i32,
    pub h: i32,
    pub title: String,
    pub fixed: bool,
    pub style: Style,
    pub raw: bool,
    pub see_through: bool,
    pub owner: Option<Owner>,
}

pub fn take_new() -> Vec<NewWindow> {
    let mut out = Vec::new();
    for s in SURFACES.lock().iter_mut().filter(|s| !s.shown) {
        s.shown = true;
        out.push(NewWindow { id: s.id, pid: s.pid, w: s.w, h: s.h, title: s.title.clone(), fixed: s.fixed, style: s.style, raw: s.raw, see_through: s.see_through, owner: s.owner });
    }
    out
}

// สิ่งที่เปลี่ยนตั้งแต่ถามครั้งก่อน
pub struct Change {
    pub area: Rect, // ส่วนที่ต้องวาดใหม่ (ว่าง = ไม่มี)
    pub title: Option<String>,
    pub menus: bool,
    pub size: (i32, i32), // ขนาดภาพของโปรแกรมตอนนี้
    pub style: Style,
    pub fixed: bool,
    pub owner: Option<Owner>,
    pub wants: Vec<Want>,
}

// None = โปรแกรมปิดหน้าต่าง/จบไปแล้ว  hidden = ย่ออยู่ (โปรแกรมไม่ต้องรีบวาด)  place = ภาพอยู่ตรงไหนของจอ
pub fn take_change(id: u32, hidden: bool, place: Rect) -> Option<Change> {
    let mut wake = false;
    let change = with(id, |s| {
        s.place = place;
        wake = s.raw && !hidden && (!s.dirty.is_empty() || s.hidden); // โปรแกรมรอเฟรมต่อไปอยู่
        s.hidden = hidden;
        Change {
            area: core::mem::replace(&mut s.dirty, Rect::new(0, 0, 0, 0)),
            title: core::mem::take(&mut s.title_changed).then(|| s.title.clone()),
            menus: core::mem::take(&mut s.menus_changed),
            size: (s.w, s.h),
            style: s.style,
            fixed: s.fixed,
            owner: s.owner,
            wants: core::mem::take(&mut s.wants),
        }
    });
    if wake {
        crate::tasks::ring(crate::tasks::DESK);
    }
    change
}

pub fn pointer(id: u32) -> Pointer {
    with(id, |s| s.pointer).unwrap_or(Pointer::Arrow)
}

// ขนาดที่ใกล้ที่สุดที่โปรแกรมยอม
pub fn within_limits(id: u32, w: i32, h: i32) -> (i32, i32) {
    let [least, most] = with(id, |s| s.limits).unwrap_or_default();
    let fit = |v: i32, low: i32, high: i32| if high > 0 { v.min(high) } else { v }.max(low);
    (fit(w, least.0, most.0), fit(h, least.1, most.1))
}

pub fn push(id: u32, event: Event) {
    if with(id, |s| {
        add_event(s, event);
        s.raw
    }) == Some(true) {
        crate::tasks::ring(crate::tasks::DESK); // งาน wayland หลับรออยู่
    }
}

fn add_event(s: &mut Surface, event: Event) {
    // ขยับเมาส์ติดกันหลายครั้ง = เก็บแค่ตำแหน่งล่าสุด (โปรแกรมช้าก็ไม่ค้างคิว)
    if event.kind == MOVE {
        if let Some(last) = s.events.back_mut() {
            if last.kind == MOVE && last.button == event.button {
                *last = event;
                return;
            }
        }
    }
    if s.events.len() < MAX_EVENTS {
        s.events.push_back(event);
    }
}

// วาดภาพของหน้าต่างลงจอที่ (x, y) ไม่เกินกรอบ limit (ส่วนในของหน้าต่าง)
// layer = วาดลงภาพของชั้นนี้เอง การ์ดผสมให้ทีหลัง (ภาพโปร่งแสงต้องคงความทึบไว้)
pub fn draw(id: u32, c: &mut crate::gfx::Canvas, x: i32, y: i32, limit: Rect, layer: bool) {
    let found = SURFACES.lock().iter().find(|s| s.id == id).map(|s| (s.w, s.h, s.pixels.clone(), s.see_through));
    let found = found.or_else(|| LAST.lock().iter().find(|l| l.id == id).map(|l| (l.size.0, l.size.1, l.pixels.clone(), l.see_through)));
    match found {
        Some((w, h, pixels, true)) if !layer => c.blend(x, y, w, h, &pixels, limit),
        Some((w, h, pixels, _)) => {
            c.blit(x, y, w, h, &pixels, limit);
            // หน้าต่างใหญ่กว่าภาพ (เพิ่งขยาย โปรแกรมยังวาดไม่ทัน): ส่วนที่เหลือเป็นสีขาว
            let right = Rect::new(x + w, y, limit.right() - (x + w), limit.h);
            let below = Rect::new(x, y + h, limit.w, limit.bottom() - (y + h));
            for r in [right, below] {
                if r.w > 0 && r.h > 0 {
                    c.fill_rect(r, crate::gfx::Rgb(255, 255, 255));
                }
            }
        }
        None => c.fill_rect(limit, crate::gfx::Rgb(255, 255, 255)),
    }
}

// แป้นของ desktop → รหัสที่โปรแกรมเข้าใจ (ตรงกับ KEY_* ใน myos.h)
pub fn key_event(key: Key, shift: bool) -> Option<Event> {
    let (code, ctrl) = match key {
        Key::Char('\n') => (13, false),
        Key::Char(c) => (c as u32, false),
        Key::Ctrl(c) => (c as u32, true),
        Key::Escape => (27, false),
        Key::Delete => (127, false),
        Key::Left => (0x1001, false),
        Key::Right => (0x1002, false),
        Key::Up => (0x1003, false),
        Key::Down => (0x1004, false),
        Key::Home => (0x1005, false),
        Key::End => (0x1006, false),
        Key::PageUp => (0x1007, false),
        Key::PageDown => (0x1008, false),
        _ => return None,
    };
    Some(Event { kind: KEY, key: code, mods: (ctrl as u32) | ((shift as u32) << 1), ..Event::default() })
}

// ---------- หน้าต่างบน desktop ----------

// สิ่งที่ desktop ถือไว้ในหน้าต่าง: แค่เลขของ surface (ภาพจริงอยู่ใน SURFACES)
pub struct UserWin {
    pub id: u32,
    pub pid: u32,
    pub raw: bool, // โปรแกรม Linux: แป้นไปทาง raw_key ไม่ใช่ key
    pub see_through: bool,
    width: i32,
    height: i32,
}

impl UserWin {
    pub fn new(id: u32, pid: u32, width: i32, height: i32) -> UserWin {
        UserWin { id, pid, raw: false, see_through: false, width, height }
    }

    // โปรแกรมเปลี่ยนขนาดเอง และ desktop ปรับกรอบตามแล้ว: ไม่ต้องบอกกลับไป
    pub fn follow(&mut self, w: i32, h: i32) {
        (self.width, self.height) = (w, h);
    }

    pub fn tell(&self, kind: u32, x: i32) {
        push(self.id, Event { kind, x, ..Event::default() });
    }

    // ผู้ใช้ลากขอบหน้าต่าง: บอกโปรแกรม (โปรแกรมเรียก resize แล้ววาดใหม่ตามขนาดใหม่)
    pub fn resize(&mut self, w: i32, h: i32) {
        if (w, h) != (self.width, self.height) {
            self.width = w;
            self.height = h;
            push(self.id, Event { kind: RESIZE, w, h, ..Event::default() });
        }
    }

    pub fn mouse(&self, kind: u32, x: i32, y: i32, button: i32) {
        push(self.id, Event { kind, x, y, button, mods: (crate::keyboard::ctrl_held() as u32) | ((crate::keyboard::shift_held() as u32) << 1), ..Event::default() });
    }

    pub fn menu(&self, item: u32) {
        push(self.id, Event { kind: MENU, key: item, ..Event::default() });
    }

    pub fn key(&self, key: Key) {
        if self.raw {
            return;
        }
        if let Some(event) = key_event(key, crate::keyboard::shift_held()) {
            push(self.id, event);
        }
    }

    pub fn draw(&self, c: &mut crate::gfx::Canvas, x: i32, y: i32, layer: bool) {
        draw(self.id, c, x, y, Rect::new(x, y, self.width, self.height), layer);
    }
}

impl Drop for UserWin {
    // ผู้ใช้กด ✕: บอกโปรแกรมให้ปิดตัวเอง (หน้าต่างหายจากจอทันที โปรแกรมจบเองตามมา)
    fn drop(&mut self) {
        push(self.id, Event { kind: CLOSE, x: 1, ..Event::default() }); // x = 1: หน้าต่างไม่อยู่แล้ว (0 = แค่ขอให้ปิด)
        with(self.id, |s| s.unframed = true);
        LAST.lock().retain(|l| l.id != self.id);
    }
}
