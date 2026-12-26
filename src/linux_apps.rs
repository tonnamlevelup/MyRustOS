// linux_apps.rs — โปรแกรม Linux ในหน้าตาของ desktop: ชื่อ ไอคอนจริง เมนูแอป และรายการแนะนำใน App Store
//
// แนวคิด:
// - โปรแกรมที่ apt ติดตั้งวาง "ใบแนะนำตัว" ไว้ที่ /usr/share/applications/ชื่อ.desktop บอกชื่อ คำสั่งที่ใช้เปิด และไอคอน
//   desktop ของ Linux ทุกตัวอ่านโฟลเดอร์นี้มาทำเมนู เราก็อ่านแบบเดียวกัน (ในห้อง Debian)
// - อ่านไฟล์และถอดรูปในงานเบื้องหลังเสมอ รายชื่อไฟล์ในโฟลเดอร์ไม่เปลี่ยน = ไม่ทำอะไร จึงเรียก refresh ถี่แค่ไหนก็ได้
// - หน้าต่างของโปรแกรมบอก app_id มา (เช่น "brave-browser") ตรงกับชื่อไฟล์ .desktop จึงรู้ว่าเป็นโปรแกรมไหน
//
// ข้อความในใบแนะนำตัวมาจากแพ็กเกจ ไม่ใช่ของเรา: ใช้เป็นแค่ชื่อที่แสดงกับคำสั่งที่รันในนามผู้ใช้ในห้อง Debian

use crate::art;
use crate::fs::{self, FS};
use crate::spin::SpinLock;
use crate::{debian, tasks};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const FOLDER: &str = "debian/usr/share/applications";

struct Entry {
    id: String,    // ชื่อไฟล์ไม่มี .desktop
    class: String, // StartupWMClass: อีกชื่อที่หน้าต่างอาจใช้
    name: String,
    index: u16, // ลำดับใน art::program
}

static ENTRIES: SpinLock<Vec<Entry>> = SpinLock::new(Vec::new());
static SEEN: SpinLock<Vec<(String, u64)>> = SpinLock::new(Vec::new());
static BUSY: AtomicBool = AtomicBool::new(false);
static VERSION: AtomicU32 = AtomicU32::new(0);

// เพิ่มทุกครั้งที่รายชื่อเปลี่ยน (desktop วาดเมนูใหม่)
pub fn version() -> u32 {
    VERSION.load(Ordering::Relaxed)
}

// (ชื่อ, ลำดับใน art::program) ของทุกโปรแกรมที่เปิดจากเมนูได้
pub fn list() -> Vec<(&'static str, u16)> {
    ENTRIES.lock().iter().map(|e| (art::program_name(e.index), e.index)).collect()
}

// app_id ของหน้าต่าง → ชื่อที่ผู้ใช้รู้จัก
pub fn name_of(app_id: &str) -> Option<String> {
    ENTRIES.lock().iter().find(|e| e.id.eq_ignore_ascii_case(app_id) || !e.class.is_empty() && e.class.eq_ignore_ascii_case(app_id)).map(|e| e.name.clone())
}

pub fn find(id: &str) -> Option<u16> {
    ENTRIES.lock().iter().find(|e| e.id == id).map(|e| e.index)
}

// ชื่อไฟล์ .desktop ของโปรแกรมนี้ (Dock จำด้วยชื่อนี้: ลำดับเปลี่ยนได้ทุกครั้งที่เปิดเครื่อง)
pub fn id_of(index: u16) -> Option<String> {
    ENTRIES.lock().iter().find(|e| e.index == index && !e.id.chars().any(|c| c.is_control())).map(|e| e.id.clone())
}

// โปรแกรมจากหน้า App Store ที่ติดตั้งอยู่
pub fn from_store() -> Vec<String> {
    ENTRIES.lock().iter().filter(|e| OFFERS.iter().any(|o| o.package == e.id)).map(|e| e.id.clone()).collect()
}

// มีอะไรติดตั้งเพิ่ม/ลบไหม (ดูแค่รายชื่อไฟล์) ถ้ามีไปอ่านในงานเบื้องหลัง
pub fn refresh() {
    let now: Vec<(String, u64)> = {
        let _root = tasks::AsUser::root();
        FS.lock().list_dir(FOLDER).into_iter().filter(|e| e.name.ends_with(".desktop")).map(|e| (e.name, e.mtime as u64)).collect()
    };
    if *SEEN.lock() == now || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    *SEEN.lock() = now.clone();
    let task = tasks::spawn("linux apps", false, move || {
        let _root = tasks::AsUser::root();
        tasks::set_nice(0, 5);
        let mut found: Vec<Entry> = now.iter().filter_map(|(file, _)| read(file)).collect();
        found.sort_by_key(|e| e.name.to_lowercase());
        *ENTRIES.lock() = found;
        VERSION.fetch_add(1, Ordering::Relaxed);
        BUSY.store(false, Ordering::SeqCst);
        String::new()
    });
    match task {
        Some(id) => tasks::release(id),
        None => {
            SEEN.lock().clear();
            BUSY.store(false, Ordering::SeqCst);
        }
    }
}

fn read(file: &str) -> Option<Entry> {
    let data = fs::read_any(&format!("{}/{}", FOLDER, file)).ok().filter(|d| d.len() < 1 << 20)?;
    let text = String::from_utf8_lossy(&data);
    let mut fields: Vec<(&str, &str)> = Vec::new();
    let mut inside = false;
    for line in text.lines().map(|l| l.trim()) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]"; // หมวดอื่นเป็นคำสั่งเสริมของโปรแกรมเดียวกัน
        } else if let (true, Some((key, value))) = (inside, line.split_once('=')) {
            fields.push((key.trim(), value.trim()));
        }
    }
    let get = |key: &str| fields.iter().find(|f| f.0 == key).map(|f| f.1);
    let yes = |key: &str| get(key) == Some("true");
    // ที่ไม่ใช่ของสำหรับเมนู, ที่ต้องมีเทอร์มินัล และที่บอกว่ามีไว้สำหรับ desktop อื่นเท่านั้น
    if get("Type").is_some_and(|t| t != "Application") || yes("NoDisplay") || yes("Hidden") || yes("Terminal") || get("OnlyShowIn").is_some() {
        return None;
    }
    let name: String = get("Name")?.chars().filter(|c| !c.is_control()).take(24).collect();
    let command = clean(get("Exec")?);
    if name.is_empty() || command.is_empty() {
        return None;
    }
    let picture = get("Icon").and_then(icon);
    let index = art::adopt(&name, picture, &command)?;
    Some(Entry { id: String::from(file.strip_suffix(".desktop")?), class: String::from(get("StartupWMClass").unwrap_or("")), name, index })
}

// คำสั่งใน Exec มีช่องให้ใส่ชื่อไฟล์ (%U %f ...): เปิดเปล่า ๆ จึงตัดออก
fn clean(exec: &str) -> String {
    let mut out = String::new();
    let mut letters = exec.chars();
    while let Some(c) = letters.next() {
        match c {
            '%' => if letters.next() == Some('%') { out.push('%') },
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    String::from(out.trim())
}

// ไอคอนของโปรแกรม: ไฟล์ PNG ขนาดใหญ่พอ (SVG เรายังไม่ถอดในเคอร์เนล = ใช้ตัวอักษรแทน)
fn icon(name: &str) -> Option<crate::image::Image> {
    let paths: Vec<String> = if let Some(full) = name.strip_prefix('/') {
        alloc::vec![format!("{}/{}", debian::ROOT, full)]
    } else if name.contains('/') || name.contains("..") {
        return None;
    } else {
        let sizes = ["128x128", "256x256", "96x96", "64x64", "48x48", "32x32"];
        sizes.iter().map(|s| format!("{}/usr/share/icons/hicolor/{}/apps/{}.png", debian::ROOT, s, name)).chain([format!("{}/usr/share/pixmaps/{}.png", debian::ROOT, name)]).collect()
    };
    paths.iter().find_map(|p| {
        let data = fs::read_any(p).ok().filter(|d| d.len() < 2 << 20)?;
        crate::image::decode_as(&data, true).ok()
    })
}

// ---------- รายการแนะนำใน App Store ----------
// โปรแกรมที่ลองแล้วว่าใช้ได้ ไฟล์มาจากคลังทางการของแต่ละเจ้าโดยตรง (apt ตรวจลายเซ็น) เราไม่ได้แจกเอง

pub struct Offer {
    pub package: &'static str, // = ชื่อไฟล์ .desktop
    pub name: &'static str,
    pub about: &'static str,
    pub by: &'static str,
    pub color: crate::gfx::Rgb,
}

pub const OFFERS: [Offer; 4] = [
    Offer { package: "brave-browser", name: "Brave", about: "Web browser that blocks ads", by: "Brave Software", color: crate::gfx::Rgb(250, 92, 36) },
    Offer { package: "chromium", name: "Chromium", about: "The open web browser", by: "Debian", color: crate::gfx::Rgb(66, 133, 244) },
    Offer { package: "org.gnome.Calculator", name: "GNOME Calculator", about: "Calculator with units", by: "Debian", color: crate::gfx::Rgb(94, 92, 100) },
    Offer { package: "org.xfce.mousepad", name: "Mousepad", about: "Simple text editor", by: "Debian", color: crate::gfx::Rgb(52, 152, 180) },
];

impl Offer {
    // ชื่อแพ็กเกจของ apt (ต่างจากชื่อไฟล์ .desktop ได้)
    pub fn apt_name(&self) -> &'static str {
        match self.package {
            "org.gnome.Calculator" => "gnome-calculator",
            "org.xfce.mousepad" => "mousepad",
            same => same,
        }
    }

    pub fn is_installed(&self) -> bool {
        let _root = tasks::AsUser::root();
        FS.lock().exists(&format!("{}/{}.desktop", FOLDER, self.package))
    }
}
