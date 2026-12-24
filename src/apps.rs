// apps.rs — แอปที่ติดตั้งเพิ่มได้: รายการในคลัง, ตรวจลายเซ็น, ติดตั้ง, ลบ
//
// แนวคิด:
// - คลังแอป = โฟลเดอร์บนเว็บ มี index.txt (รายชื่อแอป + SHA-256 ของแต่ละไฟล์) และ index.sig (ลายเซ็นของ index.txt)
// - ลายเซ็นดิจิทัล (Ed25519): เจ้าของคลังเซ็นด้วยกุญแจลับ OS ตรวจด้วยกุญแจสาธารณะที่ฝังมาในตัว
//   แก้ index.txt แม้ตัวอักษรเดียว ลายเซ็นไม่ตรงทันที และแก้ไฟล์แอป SHA-256 ก็ไม่ตรงกับใน index
//   จึงไม่ต้องเชื่อเว็บหรือเครือข่ายที่ส่งไฟล์มาเลย เชื่อแค่กุญแจ
// - ติดตั้ง = วางไฟล์ในบ้านของผู้ใช้เอง (.apps/) ไม่ต้องใช้ sudo และไม่กระทบคนอื่น
// - ชุดเครื่องมือ (kind tools) = โปรแกรมแบบข้อความหลายไฟล์ใช้ใน Terminal เช่น Linux Tools อยู่ในโฟลเดอร์ .apps/ชื่อ/
//   ไฟล์ commands บอกว่ามีคำสั่งอะไรบ้าง (บรรทัดละ "โปรแกรม: คำสั่ง คำสั่ง ...")
//     .apps/clock.elf  ตัวโปรแกรม (สิทธิ์ 755)      .apps/clock.app  ข้อมูลของมัน (รูปแบบเดียวกับใน index)

use crate::fs::{self, FS};
use crate::gfx::Rgb;
use crate::spin::SpinLock;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};

const DEFAULT_STORE: &str = "https://raw.githubusercontent.com/tonnamlevelup/MyRustOS/main/store/";
const STORE_CONFIG: &str = "etc/appstore.cfg"; // บรรทัดแรก = ที่อยู่คลังอื่น (เฉพาะ root แก้ได้)
static PUBLIC_KEY: &[u8; 32] = include_bytes!("../store/public.key");
const DIR: &str = ".apps";
pub const LOCAL_BIN: &str = ".local/bin"; // คำสั่งที่ pip ติดตั้งให้ผู้ใช้คนนี้
const MAX_SIZE: usize = 24 * 1024 * 1024; // ไฟล์ที่โหลด
const MAX_UNPACKED: usize = 64 * 1024 * 1024;

pub type Art = [u8; 256]; // รูป 16 x 16: '#' ขาว, 'o' เข้ม, '+' สีเน้น, '.' โปร่งใส

#[derive(Clone, PartialEq)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    pub about: String,
    pub by: String,
    pub version: String,
    pub color: Rgb,
    pub accent: Rgb,
    pub size: usize,
    pub tools: bool, // true = ชุดคำสั่งสำหรับ Terminal ไม่มีหน้าต่าง
    art: Vec<u8>,
    file: String,
    sha256: String,
}

impl AppInfo {
    // โปรแกรม Linux ในรายการแนะนำ: ไม่ได้อยู่ในคลังของเรา ติดตั้งด้วย apt จากผู้ผลิต
    pub fn from_offer(o: &crate::linux_apps::Offer) -> AppInfo {
        AppInfo {
            id: format!("{}{}", crate::appstore::DEBIAN, o.package),
            name: String::from(o.name),
            about: String::from(o.about),
            by: String::from(o.by),
            version: String::from("Linux"),
            color: o.color,
            accent: o.color,
            size: 0,
            tools: false,
            art: alloc::vec![b'.'; 256],
            file: String::new(),
            sha256: String::new(),
        }
    }
}

// ---------- รูปแบบข้อความ ----------

// ชื่อที่จะกลายเป็นชื่อไฟล์: ตัวเล็ก ตัวเลข ขีด เท่านั้น (กัน "../" หนีออกนอกโฟลเดอร์)
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 16 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn color(text: &str) -> Option<Rgb> {
    let mut n = text.split(' ').map(|v| v.parse::<u8>());
    Some(Rgb(n.next()?.ok()?, n.next()?.ok()?, n.next()?.ok()?))
}

// อ่านรายชื่อแอป (แต่ละแอปเริ่มที่บรรทัด "app ...") ข้อมูลไม่ครบ = ข้ามแอปนั้น
fn parse(text: &str) -> Vec<AppInfo> {
    let mut out = Vec::new();
    for block in text.split("\napp ").skip(1) {
        let mut lines = block.lines();
        let id = lines.next().unwrap_or("");
        let fields: Vec<(&str, &str)> = lines.filter_map(|l| l.split_once(' ')).collect();
        let get = |name: &str| fields.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        let app = (|| {
            let info = AppInfo {
                id: String::from(id),
                name: get("name")?.chars().take(24).collect(),
                about: String::from(get("about")?),
                by: String::from(get("by")?),
                version: String::from(get("version")?),
                color: color(get("color")?)?,
                accent: color(get("accent")?)?,
                size: get("size")?.parse().ok()?,
                tools: get("kind") == Some("tools"),
                art: Vec::from(get("art")?.as_bytes()),
                file: String::from(get("file")?),
                sha256: String::from(get("sha256")?),
            };
            (safe_id(id) && info.art.len() == 256 && info.size <= MAX_SIZE && !info.file.contains('/')).then_some(info)
        })();
        out.extend(app);
    }
    out
}

fn to_text(a: &AppInfo) -> String {
    format!(
        "\napp {}\nkind {}\nname {}\nabout {}\nby {}\nversion {}\ncolor {} {} {}\naccent {} {} {}\nart {}\nfile {}\nsize {}\nsha256 {}\n",
        a.id, if a.tools { "tools" } else { "app" }, a.name, a.about, a.by, a.version, a.color.0, a.color.1, a.color.2, a.accent.0, a.accent.1, a.accent.2,
        String::from_utf8_lossy(&a.art), a.file, a.size, a.sha256
    )
}

// "1.10.0" ใหม่กว่า "1.9.2": เทียบทีละตัวเลข ไม่ใช่ทีละตัวอักษร (Vec เทียบกันแบบเรียงพจนานุกรมอยู่แล้ว)
pub fn newer(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u32> { v.split('.').map(|n| n.parse().unwrap_or(0)).collect() };
    parts(a) > parts(b)
}

// ---------- คลังบนเน็ต (เรียกจากงานเบื้องหลังเท่านั้น) ----------

fn store_address() -> String {
    let custom = fs::read_any(STORE_CONFIG).ok().and_then(|d| String::from_utf8(d).ok()).and_then(|t| t.lines().next().map(|l| String::from(l.trim())));
    let mut address = custom.filter(|a| !a.is_empty()).unwrap_or_else(|| String::from(DEFAULT_STORE));
    if !address.ends_with('/') {
        address.push('/');
    }
    address
}

pub fn download(name: &str) -> Result<Vec<u8>, String> {
    let r = crate::http::get_big(&format!("{}{}", store_address(), name), MAX_SIZE)?;
    if r.status != 200 {
        return Err(format!("{} {}", r.status, r.reason));
    }
    if r.truncated {
        return Err(String::from("the download was cut off"));
    }
    Ok(r.body)
}

fn dir() -> String {
    fs::join(&crate::users::home(), DIR)
}

// ข้อความนี้เซ็นด้วยกุญแจของเจ้าของ OS จริงไหม
pub fn signed(text: &[u8], signature: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (ed25519_dalek::VerifyingKey::from_bytes(PUBLIC_KEY), <[u8; 64]>::try_from(signature)) else { return false };
    key.verify_strict(text, &ed25519_dalek::Signature::from_bytes(&signature)).is_ok()
}

// รายชื่อแอปในคลัง ผ่านการตรวจลายเซ็นแล้ว
pub fn catalog() -> Result<Vec<AppInfo>, String> {
    let index = download("index.txt").map_err(|e| format!("Can't reach the store: {}", e))?;
    let signature = download("index.sig").map_err(|e| format!("Can't reach the store: {}", e))?;
    let refused = || String::from("The app list has a wrong signature - not using it");
    if !signed(&index, &signature) {
        return Err(refused());
    }
    let text = String::from_utf8(index).map_err(|_| refused())?;

    // ลายเซ็นของเก่าก็ยังถูกต้อง: คนกลางอาจส่งรายการเก่าที่มีช่องโหว่มาให้ จึงจำเลขรุ่นล่าสุดที่เคยเห็น ไม่รับที่เก่ากว่า
    let serial: u64 = text.lines().find_map(|l| l.strip_prefix("serial ")).and_then(|s| s.parse().ok()).ok_or_else(refused)?;
    let path = fs::join(&dir(), "serial");
    let seen: u64 = fs::read_any(&path).ok().and_then(|d| core::str::from_utf8(&d).ok().and_then(|t| t.trim().parse().ok())).unwrap_or(0);
    if serial < seen {
        return Err(String::from("The app list is older than the last one - not using it"));
    }
    if serial > seen {
        make_dir().map_err(|e| format!("{}", e))?;
        fs::write_any(&path, format!("{}\n", serial).as_bytes()).map_err(|e| format!("{}", e))?;
    }
    Ok(parse(&text))
}

fn make_dir() -> Result<(), fs::FsError> {
    let dir = dir();
    let mut fs = FS.lock();
    if fs.is_dir(&dir) { Ok(()) } else { fs.mkdir(&dir) }
}

// โหลดและติดตั้ง (หรืออัปเดตทับ)
pub fn install(app: &AppInfo) -> Result<(), String> {
    if let Some(disk) = crate::storage::info() {
        if disk.used + app.size + 1024 > disk.capacity {
            return Err(String::from("Not enough room on the disk"));
        }
    }
    let data = download(&app.file)?;
    let hash: String = Sha256::digest(&data).iter().map(|b| format!("{:02x}", b)).collect();
    if data.len() != app.size || hash != app.sha256 {
        return Err(String::from("The file is not the one that was signed - refused"));
    }
    make_dir().map_err(|e| format!("{}", e))?;
    let (program, info) = paths(&app.id);
    if app.tools {
        let damaged = || String::from("The package is damaged");
        let data = unpacked(data).ok_or_else(damaged)?;
        let files = unpack(&data).ok_or_else(damaged)?;
        if let Some(disk) = crate::storage::info() {
            if disk.used + data.len() > disk.capacity {
                return Err(format!("Needs {} MB of disk space, {} MB is free", data.len() / 1_000_000 + 1, disk.capacity.saturating_sub(disk.used) / 1_000_000));
            }
        }
        let folder = fs::join(&dir(), &app.id);
        let mut fs = FS.lock();
        let result = (|| {
            if fs.is_dir(&folder) {
                fs.remove_tree(&folder)?; // อัปเดต: ไฟล์ของรุ่นเก่าไม่เหลือค้าง
            }
            fs.mkdir(&folder)?;
            for (name, body) in files {
                let path = fs::join(&folder, name);
                // "lib/python3.14/x.so": สร้างโฟลเดอร์ข้างบนทีละชั้นถ้ายังไม่มี
                for (i, _) in name.match_indices('/') {
                    let parent = fs::join(&folder, &name[..i]);
                    if !fs.is_dir(&parent) {
                        fs.mkdir(&parent)?;
                    }
                }
                fs.write(&path, body, false)?;
                if body.starts_with(b"\x7fELF") {
                    fs.chmod(&path, 0o755)?;
                }
            }
            fs.write(&info, to_text(app).as_bytes(), false)
        })();
        return result.map_err(|e: fs::FsError| format!("{}", e));
    }
    let mut fs = FS.lock();
    let result = fs
        .write(&program, &data, false)
        .and_then(|_| fs.chmod(&program, 0o755))
        .and_then(|_| fs.write(&info, to_text(app).as_bytes(), false)); // ข้อมูลเขียนท้ายสุด: มีไฟล์นี้ = ติดตั้งครบแล้ว
    result.map_err(|e| format!("{}", e))
}

const PACKED: &[u8] = b"MYPKG2\n"; // ตามด้วยแพ็กเกจแบบ MYPKG1 ที่บีบอัดด้วย zlib (ของใหญ่ โหลดเร็วขึ้นครึ่งหนึ่ง)

pub fn unpacked(data: Vec<u8>) -> Option<Vec<u8>> {
    if data.starts_with(PACKED) { crate::image::inflate_zlib(&data[PACKED.len()..], MAX_UNPACKED).ok() } else { Some(data) }
}

// แพ็กเกจหลายไฟล์: "MYPKG1" แล้วบรรทัดละ "ขนาด ชื่อ" จบด้วยบรรทัดว่าง ตามด้วยเนื้อไฟล์ต่อกัน
pub fn unpack(data: &[u8]) -> Option<Vec<(&str, &[u8])>> {
    let end = data.windows(2).take(32 * 1024).position(|w| w == b"\n\n")?;
    let mut lines = core::str::from_utf8(&data[..end]).ok()?.lines();
    let mut at = end + 2;
    let mut out = Vec::new();
    if lines.next()? != "MYPKG1" {
        return None;
    }
    for line in lines {
        let (size, name) = line.split_once(' ')?;
        // ทุกท่อนของ path เป็นชื่อธรรมดา: ห้ามว่าง ห้ามขึ้นต้นด้วยจุด (กัน ../ เขียนออกนอกโฟลเดอร์)
        let plain = |part: &str| !part.is_empty() && !part.starts_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !name.split('/').all(plain) {
            return None;
        }
        let next = at.checked_add(size.parse().ok()?)?;
        out.push((name, data.get(at..next)?));
        at = next;
    }
    (at == data.len()).then_some(out)
}

// คำสั่งทั้งหมดจากชุดเครื่องมือที่ผู้ใช้คนนี้ติดตั้ง: (คำสั่ง, path ของโปรแกรม)
pub fn commands() -> Vec<(String, String)> {
    let dir = dir();
    let mut out = Vec::new();
    for app in installed().iter().filter(|a| a.tools) {
        let folder = fs::join(&dir, &app.id);
        let fs = FS.lock();
        let Ok(list) = fs.read(&fs::join(&folder, "commands")) else { continue };
        for line in String::from_utf8_lossy(&list).lines() {
            let Some((program, names)) = line.split_once(": ") else { continue };
            out.extend(names.split(' ').map(|n| (String::from(n), fs::join(&folder, program))));
        }
    }
    out
}

// ตัวแปรแวดล้อมที่ชุดเครื่องมือขอ (บรรทัด "env ชื่อ=ค่า" ในไฟล์ commands, $HERE = โฟลเดอร์ของชุดนั้น, $HOME = บ้าน)
// และโฟลเดอร์ทั้งหมดสำหรับ PATH ให้ sh เรียกโปรแกรมของชุดอื่นได้
pub fn environment() -> (Vec<String>, Vec<String>) {
    let dir = dir();
    let home = format!("/{}", crate::users::home());
    let (mut vars, mut folders) = (Vec::new(), Vec::new());
    for app in installed().iter().filter(|a| a.tools) {
        let folder = fs::join(&dir, &app.id);
        let fs = FS.lock();
        let Ok(list) = fs.read(&fs::join(&folder, "commands")) else { continue };
        let here = format!("/{}", folder);
        for var in String::from_utf8_lossy(&list).lines().filter_map(|l| l.strip_prefix("env ")).map(|v| v.replace("$HERE", &here).replace("$HOME", &home)) {
            let Some((name, value)) = var.split_once('=') else { continue };
            // สองชุดตั้งชื่อเดียวกัน (LD_LIBRARY_PATH): ต่อกันด้วย : แบบ PATH ไม่ใช่ทับกัน
            match vars.iter_mut().find(|v: &&mut String| v.split_once('=').is_some_and(|(n, _)| n == name)) {
                Some(old) if name.ends_with("_PATH") => *old = format!("{}:{}", old, value),
                Some(_) => {}
                None => vars.push(var),
            }
        }
        folders.push(here);
    }
    folders.push(format!("{}/{}", home, LOCAL_BIN));
    (vars, folders)
}

fn paths(id: &str) -> (String, String) {
    let base = fs::join(&dir(), id);
    (format!("{}.elf", base), format!("{}.app", base))
}

pub fn remove(id: &str) -> Result<(), fs::FsError> {
    let (program, info) = paths(id);
    let folder = fs::join(&dir(), id); // ก่อนขอกุญแจ FS เสมอ: dir() ต้องอ่าน /etc/passwd ซึ่งขอกุญแจเดียวกัน
    let mut fs = FS.lock();
    fs.remove(&info)?;
    if fs.is_dir(&folder) { fs.remove_tree(&folder) } else { fs.remove(&program) }
}

// แอปที่ผู้ใช้คนนี้ติดตั้งไว้ (เรียงตามชื่อ)
pub fn installed() -> Vec<AppInfo> {
    let dir = dir();
    let fs = FS.lock();
    if !fs.is_dir(&dir) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for e in fs.list_dir(&dir).iter().filter(|e| e.name.ends_with(".app")) {
        if let Ok(data) = fs.read(&fs::join(&dir, &e.name)) {
            out.extend(parse(&String::from_utf8_lossy(&data)));
        }
    }
    out.sort_by(|a: &AppInfo, b: &AppInfo| a.name.cmp(&b.name));
    out
}

// ตัวโปรแกรม พร้อมรัน (ตรวจสิทธิ์ x เหมือนรันไฟล์ทั่วไป)
pub fn program(id: &str) -> Result<Vec<u8>, fs::FsError> {
    let (program, _) = paths(id);
    FS.lock().check(&program, fs::X)?;
    fs::read_any(&program)
}

// ---------- หน้าตาของแอป (ชื่อ + ไอคอน) ให้ Dock, แถบชื่อ, Task Manager ใช้ ----------
// ชนิดหน้าต่าง (AppKind) ต้องก๊อปได้ง่าย จึงเก็บแค่ "ลำดับในตารางนี้" ตารางมีแต่เพิ่ม ลำดับจึงใช้ได้ตลอด

#[derive(Clone, Copy)]
pub struct Look {
    pub id: &'static str,
    pub name: &'static str,
    pub color: Rgb,
    accent: Rgb,
    art: &'static Art,
}

static LOOKS: SpinLock<Vec<Look>> = SpinLock::new(Vec::new());
// ไอคอนทั่วไปคือ (สี, ตัวอักษร) แอปที่ติดตั้งใช้ "ตัวอักษร" ในช่วงที่ Unicode เว้นไว้ให้ใช้เอง = ลำดับในตาราง
const ICON_BASE: u32 = 0xE000;

pub fn register(app: &AppInfo) -> u16 {
    let mut looks = LOOKS.lock();
    if let Some(i) = looks.iter().position(|l| {
        l.id == app.id && l.name == app.name && l.color == app.color && l.accent == app.accent && l.art[..] == app.art[..]
    }) {
        return i as u16;
    }
    // leak = อยู่ตลอดไป (แอปละไม่กี่ร้อยไบต์ และเพิ่มเฉพาะตอนหน้าตาเปลี่ยน)
    let keep = |s: &str| -> &'static str { Box::leak(String::from(s).into_boxed_str()) };
    let mut art = [b'.'; 256];
    art.copy_from_slice(&app.art); // parse รับรองแล้วว่ายาว 256
    looks.push(Look { id: keep(&app.id), name: keep(&app.name), color: app.color, accent: app.accent, art: Box::leak(Box::new(art)) });
    (looks.len() - 1) as u16
}

pub fn look(index: u16) -> Look {
    LOOKS.lock()[index as usize]
}

pub fn icon(index: u16) -> (Rgb, char) {
    let look = look(index);
    // แอปของเราเองมีไอคอนภาพใน art.rs แอปอื่นใช้ภาพพิกเซลจากร้าน
    use crate::art::Icon;
    match look.id {
        "calculator" => return Icon::Calculator.look(),
        "calendar" => return Icon::Calendar.look(),
        "clock" => return Icon::Clock.look(),
        "linux-tools" => return Icon::Terminal.look(),
        _ => {}
    }
    (look.color, char::from_u32(ICON_BASE + index as u32).unwrap_or('?'))
}

// ไอคอนของงานชื่อนี้ (Task Manager: ชื่องานของแอป = id)
pub fn icon_of(id: &str) -> Option<(Rgb, char)> {
    let at = LOOKS.lock().iter().rposition(|l| l.id == id)?;
    Some(icon(at as u16))
}

// ถ้าไอคอนนี้มีรูป วาดรูปลงกลางกรอบ คืน false = เป็นตัวอักษรธรรมดา
pub fn draw_art(c: &mut crate::gfx::Canvas, x: i32, y: i32, size: i32, letter: char) -> bool {
    let index = (letter as u32).wrapping_sub(ICON_BASE);
    let Some(look) = (index < 0x1000).then(|| LOOKS.lock().get(index as usize).copied()).flatten() else { return false };
    let scale = (size / 16).max(1);
    let (ox, oy) = (x + (size - 16 * scale) / 2, y + (size - 16 * scale) / 2);
    for (i, &p) in look.art.iter().enumerate() {
        let color = match p {
            b'#' => Rgb(255, 255, 255),
            b'o' => Rgb(34, 36, 48),
            b'+' => look.accent,
            _ => continue,
        };
        let (px, py) = (i as i32 % 16, i as i32 / 16);
        c.fill_rect(crate::gfx::Rect::new(ox + px * scale, oy + py * scale, scale, scale), color);
    }
    true
}
