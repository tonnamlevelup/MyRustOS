// debian.rs — ห้อง Debian: ดิสโทร Linux จริงทั้งชุดในโฟลเดอร์ /debian ใช้โปรแกรมของมันบนเคอร์เนลของเรา
//
// แนวคิด OS:
// - "ดิสโทร" = เคอร์เนล + ไลบรารี + โปรแกรมหลายหมื่นตัว + ตัวติดตั้ง (apt) เคอร์เนลเรามีของเราเอง (linux.rs พูดภาษาเดียวกับ
//   Linux ได้) จึงยืมที่เหลือมาใช้ได้ทั้งชุด แนวเดียวกับ WSL รุ่นแรกบน Windows
// - โปรแกรมของ Debian คาดว่า /lib, /etc, /usr เป็นของ Debian จึงให้มันเห็น /debian เป็น / (chroot: ดู fs.rs `add_root`)
//   แต่ /home, /tmp, /mnt เป็นของจริงร่วมกัน ไฟล์ของผู้ใช้จึงเปิดได้จากทั้งสองฝั่ง
// - ผู้ใช้ทั่วไปรันโปรแกรมในห้องนี้ในนามตัวเอง สิทธิ์ไฟล์เหมือนข้างนอกทุกอย่าง ติดตั้งโปรแกรมเพิ่มต้อง sudo
//
// ที่มา: ชุดเริ่มต้นทางการของ Debian (ตัวเดียวกับ image "debian:trixie-slim" ของ Docker) OS ของผู้ใช้โหลดเองจากต้นทาง
// เราไม่ได้แจกโปรแกรมของ Debian ไปกับ OS (หลายตัวเป็น GPL ต้องแจกซอร์สคู่กัน)
// ตรวจ SHA-256 กับที่ต้นทางประกาศผ่าน HTTPS หลังจากนั้น apt ตรวจลายเซ็นของทุกแพ็กเกจเองด้วยกุญแจที่มากับชุดนี้

use crate::fs::{self, FsError, FS};
use crate::tasks::{self, AsUser};
use crate::users::{self, User};
use crate::zip::{self, Source};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};

pub const ROOT: &str = "debian";
const NEW: &str = "debian.new"; // แตกไฟล์ที่นี่ก่อน ครบแล้วค่อยเปลี่ยนชื่อ: ไม่มีวันเห็นห้องที่ติดตั้งครึ่งเดียว
const PACKED: &str = "debian.tar.gz";
const SOURCE: &str = "https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/dist-amd64/trixie/slim/oci/blobs";
const MOST: u64 = 200 << 20;

pub fn is_installed() -> bool {
    let _root = AsUser::root(); // บางโฟลเดอร์ข้างในปิดไว้
    FS.lock().exists("debian/usr/bin/bash")
}

// โปรแกรมชื่อนี้มีในห้อง Debian ไหม
pub fn has(command: &str) -> bool {
    if command.is_empty() || command.contains('/') {
        return false;
    }
    let fs = FS.lock();
    ["usr/local/bin", "usr/bin", "usr/games", "usr/sbin", "usr/local/sbin"].iter().any(|d| fs.exists(&format!("{}/{}/{}", ROOT, d, command)))
}

// ---------- ติดตั้ง ----------

fn text(e: FsError) -> String {
    e.to_string()
}

// source: "" = ต้นทางทางการ, http(s)://... = ที่อื่นที่วางไฟล์แบบเดียวกัน, นอกนั้น = ไฟล์ rootfs.tar.gz ในเครื่อง
pub fn install(source: &str) -> Result<String, String> {
    if is_installed() {
        return Err(String::from("Debian is already installed (sudo debian remove takes it away)"));
    }
    let started = crate::pic::ticks();
    let local = !source.is_empty() && !source.contains("://");
    let packed = if local { String::from(source) } else {
        download(if source.is_empty() { SOURCE } else { source.trim_end_matches('/') })?;
        String::from(PACKED)
    };
    let result = unpack(&packed);
    if !local {
        let _ = fs::remove_any(PACKED);
    }
    let result = result.and_then(|count| {
        settings().map_err(text)?;
        let (from, to) = (NEW, ROOT);
        FS.lock().rename(from, to).map_err(text)?;
        Ok(count)
    });
    match result {
        Ok(count) => {
            fs::sync();
            Ok(format!("Debian is ready: {} files in {} seconds.\nTry:  debian          a Debian shell (exit leaves it)\n      sudo apt update  then  sudo apt install htop", count, (crate::pic::ticks() - started) / crate::pic::TIMER_HZ))
        }
        Err(e) => {
            let _ = fs::remove_tree_any(NEW);
            Err(e)
        }
    }
}

// ผู้ผลิตที่มีคลัง apt ของตัวเอง (โปรแกรมของเขาไม่อยู่ในคลังของ Debian)
struct Maker {
    package: &'static str,
    name: &'static str,
    key_from: &'static str, // กุญแจที่เขาเซ็นคลัง: จากเว็บของเขา ผ่าน HTTPS
    key: &'static str,      // วางไว้ที่ไหนในห้อง
    list: &'static str,     // ชื่อไฟล์ใน sources.list.d
    source: &'static str,   // ที่อยู่ ชื่อชุด หมวด
    with: &'static str,     // แพ็กเกจของ Debian ที่ควรมีคู่กัน
}

const MAKERS: [Maker; 2] = [
    Maker {
        package: "brave-browser",
        name: "Brave",
        key_from: "https://brave-browser-apt-release.s3.brave.com/brave-browser-archive-keyring.gpg",
        key: "/usr/share/keyrings/brave-browser-archive-keyring.gpg",
        list: "brave-browser-release.list",
        source: "https://brave-browser-apt-release.s3.brave.com/ stable main",
        with: "",
    },
    // https://code.claude.com/docs/en/setup : ทำงานกับโปรเจกต์ผ่าน git, เปิดหน้าล็อกอินด้วย xdg-open
    Maker {
        package: "claude-code",
        name: "Claude Code",
        key_from: "https://downloads.claude.ai/keys/claude-code.asc",
        key: "/etc/apt/keyrings/claude-code.asc",
        list: "claude-code.list",
        source: "https://downloads.claude.ai/claude-code/apt/stable stable main",
        with: " git xdg-utils",
    },
];

fn maker(package: &str) -> Option<&'static Maker> {
    MAKERS.iter().find(|m| m.package == package)
}

// ชื่อแพ็กเกจที่ปลอดภัยจะใส่ในบรรทัดคำสั่ง
pub fn is_package(name: &str) -> bool {
    !name.is_empty() && name.len() < 80 && !name.starts_with('-') && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+-.".contains(&b))
}

// เตรียมก่อนติดตั้งแพ็กเกจนี้: ยังไม่มีห้อง Debian = สร้างให้, ผู้ผลิตมีคลังของตัวเอง (`MAKERS`) = เพิ่มคลังกับกุญแจของเขา
// กุญแจมาจากเว็บของผู้ผลิตผ่าน HTTPS หลังจากนั้น apt ตรวจลายเซ็นของทุกไฟล์ด้วยกุญแจนี้
pub fn prepare(package: &str) -> Result<String, String> {
    if !is_installed() {
        install("")?;
    }
    if let Some(m) = maker(package) {
        let key = format!("{}{}", ROOT, m.key);
        if !FS.lock().exists(&key) {
            let answer = crate::http::get(m.key_from)?;
            if answer.status != 200 || answer.body.is_empty() || answer.body.len() > 100_000 {
                return Err(format!("the key of {} could not be fetched ({} {})", m.name, answer.status, answer.reason));
            }
            fs::write_any(&key, &answer.body).map_err(text)?;
        }
        let list = format!("deb [signed-by={} arch=amd64] {}\n", m.key, m.source);
        // ยังไม่วางในรายชื่อคลังทันที: ห้องใหม่ยังไม่มีใบรับรอง https จะถามคลังนี้ไม่ได้ (get_line ย้ายไปเองหลังลงใบรับรอง)
        fs::write_any(&format!("{}/etc/apt/{}", ROOT, m.list), list.as_bytes()).map_err(text)?;
    }
    Ok(String::new())
}

// บรรทัดที่ติดตั้งแพ็กเกจนี้ (รันใน bash ของห้อง) ฟอนต์ไทยไปด้วยเสมอ: ไม่มีแล้วเว็บไทยขึ้นเป็นกล่อง
pub fn get_line(package: &str) -> String {
    let install = "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends";
    let (more, with) = match maker(package) {
        Some(m) => (format!("{} ca-certificates && mv -f /etc/apt/{} /etc/apt/sources.list.d/ && apt-get update && ", install, m.list), m.with),
        None => (String::new(), ""),
    };
    format!("apt-get update && {}{} ca-certificates fonts-tlwg-loma{} {}", more, install, with, package)
}

// ค่าในข้อความ JSON แบบง่าย: "ชื่อ":"ค่า" ตัวสุดท้ายหลังคำว่า after
fn after<'a>(json: &'a str, section: &str, name: &str) -> Option<&'a str> {
    let rest = json.split(section).nth(1)?;
    let rest = rest.split(&format!("\"{}\":", name)).nth(1)?.trim_start();
    Some(rest.trim_start_matches('"').split(|c| matches!(c, '"' | ',' | '}')).next()?.trim())
}

fn download(source: &str) -> Result<(), String> {
    let manifest = crate::http::get(&format!("{}/image-manifest.json", source))?;
    let json = String::from_utf8_lossy(&manifest.body);
    let sum = after(&json, "\"layers\"", "digest").and_then(|d| d.strip_prefix("sha256:")).filter(|d| d.len() == 64);
    let size = after(&json, "\"layers\"", "size").and_then(|s| s.parse::<u64>().ok());
    let (Some(sum), Some(size)) = (sum, size) else { return Err(String::from("the list of files from Debian could not be read")) };
    if size > MOST || !FS.lock().has_room(size as usize) {
        return Err(text(FsError::DiskFull));
    }
    let _ = fs::remove_any(PACKED);
    fs::write_any(PACKED, &[]).map_err(text)?;
    let file = fs::open_handle(PACKED).map_err(text)?;
    let (mut hash, mut got) = (Sha256::new(), 0u64);
    crate::http::stream(&format!("{}/rootfs.tar.gz", source), "", &mut |r, piece| {
        if r.status != 200 {
            return Err(format!("the server says {} {}", r.status, r.reason));
        }
        hash.update(piece);
        file.write(Some(got as usize), piece).map_err(text)?;
        got += piece.len() as u64;
        tasks::set_progress((got * 50 / size.max(1)).min(50) as u8);
        if got > size { Err(String::from("the file is longer than announced")) } else { Ok(()) }
    })?;
    file.flush().map_err(text)?;
    let made: String = hash.finalize().iter().map(|b| format!("{:02x}", b)).collect();
    if got != size || made != sum {
        let _ = fs::remove_any(PACKED);
        return Err(String::from("the download is damaged (its SHA-256 is not the announced one), nothing was installed"));
    }
    Ok(())
}

struct Packed(fs::Handle);

impl Source for Packed {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read(&self, at: u64, out: &mut [u8]) -> Result<(), String> {
        if tasks::should_stop() {
            return Err(String::from("stopped"));
        }
        tasks::set_progress((50 + at * 50 / self.size().max(1)).min(99) as u8);
        let mut got = 0;
        while got < out.len() {
            match self.0.read(at as usize + got, &mut out[got..]).map_err(text)? {
                0 => return Err(String::from("the file ends too early")),
                n => got += n,
            }
        }
        Ok(())
    }
}

// ไฟล์ tar: หัว 512 ไบต์ (ชื่อ สิทธิ์ เจ้าของ ขนาด เวลา ชนิด) ตามด้วยเนื้อที่เติมให้เต็ม 512 ต่อกันไปเรื่อย ๆ
struct Tar {
    head: Vec<u8>,
    entry: Option<Entry>,
    left: u64,  // เนื้อที่ยังไม่มา
    skip: u64,  // ไบต์เติมท้าย
    long_name: Option<String>,
    long_link: Option<String>,
    count: usize,
}

struct Entry {
    kind: u8,
    path: Option<String>, // None = ไม่เอา
    link: String,
    mode: u16,
    uid: u32,
    gid: u32,
    time: u32,
    size: u64,
    data: Vec<u8>, // ไฟล์เล็กเก็บไว้เขียนทีเดียว
    file: Option<fs::Handle>,
    at: usize,
}

const WHOLE: u64 = 1 << 20; // ใหญ่กว่านี้เขียนทีละส่วน

fn field(head: &[u8], at: usize, len: usize) -> String {
    let raw = &head[at..at + len];
    String::from_utf8_lossy(&raw[..raw.iter().position(|&b| b == 0).unwrap_or(len)]).into_owned()
}

fn octal(head: &[u8], at: usize, len: usize) -> u64 {
    if head[at] & 0x80 != 0 {
        // ตัวเลขใหญ่แบบ GNU: ไบต์ดิบ
        return head[at + 1..at + len].iter().fold(0u64, |v, &b| v << 8 | b as u64);
    }
    field(head, at, len).trim().bytes().filter(|b| (b'0'..=b'7').contains(b)).fold(0, |v, b| v << 3 | (b - b'0') as u64)
}

impl Tar {
    fn feed(&mut self, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(data.len() as u64) as usize;
                self.skip -= n as u64;
                data = &data[n..];
            } else if self.left > 0 {
                let n = self.left.min(data.len() as u64) as usize;
                self.body(&data[..n])?;
                self.left -= n as u64;
                data = &data[n..];
                if self.left == 0 {
                    self.finish()?;
                }
            } else {
                let n = (512 - self.head.len()).min(data.len());
                self.head.extend_from_slice(&data[..n]);
                data = &data[n..];
                if self.head.len() == 512 {
                    let head = core::mem::take(&mut self.head);
                    if head.iter().any(|&b| b != 0) {
                        self.start(&head)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn start(&mut self, h: &[u8]) -> Result<(), String> {
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u64 }).sum();
        if sum != octal(h, 148, 8) {
            return Err(String::from("the archive is damaged"));
        }
        let kind = h[156];
        let size = if matches!(kind, b'0' | 0 | b'7' | b'x' | b'g' | b'L' | b'K') { octal(h, 124, 12) } else { 0 };
        let prefix = if &h[257..262] == b"ustar" && h[263] == b'0' { field(h, 345, 155) } else { String::new() };
        let short = if prefix.is_empty() { field(h, 0, 100) } else { format!("{}/{}", prefix, field(h, 0, 100)) };
        let special = matches!(kind, b'x' | b'g' | b'L' | b'K'); // ชื่อยาวของรายการถัดไป
        let name = if special { short } else { self.long_name.take().unwrap_or(short) };
        let link = if special { String::new() } else { self.long_link.take().unwrap_or_else(|| field(h, 157, 100)) };
        // ชื่อต้องไม่พาออกนอกโฟลเดอร์, การตั้งค่าเน็ตเคอร์เนลแต่งให้เอง
        let path = zip::safe_name(&name).filter(|n| n != "etc/resolv.conf").map(|n| format!("{}/{}", NEW, n));
        self.entry = Some(Entry {
            kind,
            path,
            link,
            mode: octal(h, 100, 8) as u16 & 0o7777,
            uid: octal(h, 108, 8) as u32,
            gid: octal(h, 116, 8) as u32,
            time: octal(h, 136, 12) as u32,
            size,
            data: Vec::new(),
            file: None,
            at: 0,
        });
        self.left = size;
        self.skip = 0;
        if size == 0 { self.finish() } else { Ok(()) }
    }

    fn body(&mut self, data: &[u8]) -> Result<(), String> {
        let Some(e) = &mut self.entry else { return Ok(()) };
        if e.size <= WHOLE || e.path.is_none() {
            e.data.extend_from_slice(data);
            return Ok(());
        }
        if e.file.is_none() {
            let path = e.path.as_deref().unwrap_or("");
            fs::write_any(path, &[]).map_err(text)?;
            e.file = Some(fs::open_handle(path).map_err(text)?);
        }
        if let Some(f) = &e.file {
            f.write(Some(e.at), data).map_err(text)?;
            e.at += data.len();
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        let Some(mut e) = self.entry.take() else { return Ok(()) };
        self.skip = e.size.next_multiple_of(512) - e.size;
        match e.kind {
            b'L' => self.long_name = Some(String::from_utf8_lossy(&e.data).trim_end_matches('\0').into()),
            b'K' => self.long_link = Some(String::from_utf8_lossy(&e.data).trim_end_matches('\0').into()),
            b'x' => {
                // บรรทัดละ "ยาว ชื่อ=ค่า"
                for line in String::from_utf8_lossy(&e.data).lines() {
                    match line.split_once(' ').and_then(|(_, r)| r.split_once('=')) {
                        Some(("path", v)) => self.long_name = Some(v.into()),
                        Some(("linkpath", v)) => self.long_link = Some(v.into()),
                        _ => {}
                    }
                }
            }
            _ => {
                let Some(path) = e.path.take() else { return Ok(()) };
                let made = |r: Result<(), FsError>| r.map_err(|why| format!("{}: {}", path, why));
                match e.kind {
                    b'5' => if !FS.lock().is_dir(&path) { made(FS.lock().mkdir(&path))? },
                    b'2' => {
                        made(FS.lock().symlink(&e.link, &path))?;
                        return Ok(());
                    }
                    b'1' => {
                        let old = zip::safe_name(&e.link).ok_or("the archive is damaged")?;
                        made(FS.lock().link(&format!("{}/{}", NEW, old), &path))?;
                        return Ok(());
                    }
                    b'0' | 0 | b'7' => {
                        match e.file.take() {
                            Some(f) => made(f.flush())?,
                            None => made(fs::store_any(&path, Arc::new(core::mem::take(&mut e.data))))?,
                        }
                        self.count += 1;
                    }
                    _ => return Ok(()), // ไฟล์อุปกรณ์ ฯลฯ: /dev เป็นของเคอร์เนล
                }
                let mut fs = FS.lock();
                if (e.uid, e.gid) != (0, 0) {
                    made(fs.chown(&path, e.uid, e.gid))?;
                }
                made(fs.chmod(&path, e.mode))?;
                made(fs.set_times(&path, Some(e.time), Some(e.time), true))?;
            }
        }
        Ok(())
    }
}

fn unpack(packed: &str) -> Result<usize, String> {
    let _ = fs::remove_tree_any(NEW);
    {
        let mut fs = FS.lock();
        fs.mkdir(NEW).and_then(|_| fs.chmod(NEW, 0o755)).map_err(text)?;
        fs.add_root(NEW); // ทางลัดข้างในที่ขึ้นต้นด้วย / หมายถึงรากของห้องนี้
    }
    let source = Packed(fs::open_handle(packed).map_err(|e| format!("{}: {}", packed, e))?);
    let mut tar = Tar { head: Vec::new(), entry: None, left: 0, skip: 0, long_name: None, long_link: None, count: 0 };
    zip::gunzip(&source, &mut |data| tar.feed(data))?;
    if tar.left > 0 || !tar.head.is_empty() || tar.count == 0 {
        return Err(String::from("the archive ends too early"));
    }
    Ok(tar.count)
}

// ปรับห้องให้เข้ากับบ้านนี้
fn settings() -> Result<(), FsError> {
    let write = |name: &str, content: &str| fs::write_any(&format!("{}/{}", NEW, name), content.as_bytes());
    write("etc/debian_chroot", "debian\n")?; // prompt ของ bash ขึ้นว่าอยู่ในห้อง Debian
    // ในห้องนี้เป็น root ด้วย sudo ไม่ได้ (เราไม่มี setuid): บอกว่าต้องทำอย่างไรแทน
    write("usr/local/bin/sudo", "#!/bin/sh\necho \"Leave this room first (type exit), then:  sudo debian $*\" >&2\nexit 1\n")?;
    FS.lock().chmod(&format!("{}/usr/local/bin/sudo", NEW), 0o755)?;
    write("etc/hostname", "myos\n")
}

pub fn remove() -> Result<String, String> {
    if !FS.lock().is_dir(ROOT) {
        return Err(String::from("Debian is not installed"));
    }
    fs::remove_tree_any(ROOT).map_err(text)?;
    Ok(String::from("Debian is gone. Your own files in /home were not touched."))
}

// ---------- เข้าห้อง ----------

// ผู้ใช้ของเราต้องมีชื่อในห้องด้วย ไม่งั้น whoami, ssh, git บอกว่าไม่รู้จัก (หมายเลขเดียวกัน = เจ้าของไฟล์ตรงกัน)
fn introduce(user: &User) {
    if user.uid == 0 {
        return;
    }
    let _root = AsUser::root();
    let add = |name: &str, line: String| {
        let path = format!("{}/etc/{}", ROOT, name);
        let Ok(old) = fs::read_any(&path) else { return };
        let old = String::from_utf8_lossy(&old).into_owned();
        let id = |l: &str| l.split(':').nth(2).and_then(|n| n.parse::<u32>().ok());
        if old.lines().any(|l| id(l) == id(&line) || l.split(':').next() == line.split(':').next()) {
            return;
        }
        let _ = fs::write_any(&path, format!("{}\n{}\n", old.trim_end(), line).trim_start().as_bytes());
    };
    add("passwd", format!("{0}:x:{1}:{2}:{0}:/{3}:/bin/bash", user.name, user.uid, user.gid, user.home));
    add("group", format!("{}:x:{}:", users::group_name(user.gid), user.gid));
}

// fastfetch ขึ้นชื่อ โลโก้ และเคอร์เนลของ OS เรา (ผู้ใช้ขอ 2026-12-26)
// ทำผ่านไฟล์ตั้งค่าของมันเอง ไม่ได้แก้ /etc/os-release หรือชื่อที่ uname ตอบ: สองอย่างนั้นโปรแกรมติดตั้งใช้ตัดสินใจว่าจะลงอะไร
// (ข้างในห้องเป็น Debian จริง และ WSL กับ FreeBSD ก็ตอบ "Linux" ด้วยเหตุผลเดียวกัน)
fn name_tag() {
    const MARK: &str = "// Made by My Rust OS";
    // หน้าต่าง Terminal ตอนเปิดกว้าง 72 ตัว โลโก้กินไป 27: บรรทัดที่ยาวกว่า 45 ตัวจะตัดลงมาทับโลโก้
    let version = crate::update::VERSION;
    let text = format!(r#"{MARK} {version}. Take this line out to keep your own changes.
{{
  "logo": {{ "type": "file-raw", "source": "/etc/xdg/fastfetch/myrustos.txt", "width": {side}, "height": {rows}, "padding": {{ "top": 2, "left": 1, "right": 2 }} }},
  "display": {{ "color": {{ "keys": "blue", "title": "yellow" }} }},
  "modules": [
    "title", "separator",
    {{ "type": "os", "format": "My Rust OS {version} {{arch}}" }},
    "host",
    {{ "type": "kernel", "format": "MyRustOS {version}, runs Linux 5.15" }},
    "uptime", "packages", "shell", {{ "type": "display", "key": "Display" }}, "de", "wm", "wmtheme", "theme", "icons", "font", "cursor", "terminal", "terminalfont",
    "cpu", "gpu", "memory", "swap", "disk", "localip", "battery", "poweradapter", "locale", "break", "colors"
  ]
}}
"#, side = LOGO_SIDE, rows = LOGO_SIDE / 2);
    let _root = AsUser::root();
    let folder = format!("{}/etc/xdg/fastfetch", ROOT);
    let path = format!("{}/config.jsonc", folder);
    if let Ok(old) = fs::read_any(&path) {
        // ของเราเองรุ่นนี้แล้ว หรือผู้ใช้แก้เป็นของตัวเอง: ไม่แตะ
        if old == text.as_bytes() || !old.starts_with(MARK.as_bytes()) {
            return;
        }
    }
    for folder in [format!("{}/etc/xdg", ROOT), folder.clone()] {
        let mut fs = FS.lock();
        if !fs.exists(&folder) && fs.mkdir(&folder).is_err() {
            return;
        }
    }
    let _ = fs::write_any(&format!("{}/myrustos.txt", folder), logo().as_bytes());
    let _ = fs::write_any(&path, text.as_bytes());
}

const LOGO_SIDE: usize = 24; // กว้าง 24 ตัวอักษร สูง 12 แถว (หนึ่งตัวอักษร = สองจุดบนล่าง)

// โลโก้ของ OS: สี่เหลี่ยมมุมมนสี่อันเรียงเป็นรูปเพชร (รูปเดียวกับไอคอนเมนูแอป) เป็นตัวอักษร ▀ ▄ กับรหัสสี
fn logo() -> String {
    let dot = |x: usize, y: usize| -> Option<(u8, u8, u8)> {
        let middle = LOGO_SIDE as f32 / 2.0 - 0.5;
        let (dx, dy) = (x as f32 - middle, y as f32 - middle);
        // หมุน 45 องศา: รูปเพชรกลายเป็นตาราง 2 x 2 ธรรมดา
        let (u, v) = ((dx + dy) * 0.7071, (dy - dx) * 0.7071);
        let (a, b) = (u.max(-u), v.max(-v));
        let (near, far, round) = (1.1, 9.3, 2.8);
        // ห่างจากกลางมุมโค้งเท่าไร (อยู่ในช่วงขอบตรง = 0)
        let over = |t: f32| (near + round - t).max(t - (far - round)).max(0.0);
        if over(a) * over(a) + over(b) * over(b) > round * round {
            return None;
        }
        Some(match (u < 0.0, v < 0.0) {
            (true, true) => (255, 138, 76),    // บน
            (false, true) => (92, 192, 255),   // ขวา
            (true, false) => (111, 220, 124),  // ซ้าย
            (false, false) => (199, 155, 255), // ล่าง
        })
    };
    let mut out = String::new();
    for row in 0..LOGO_SIDE / 2 {
        for x in 0..LOGO_SIDE {
            let paint = |layer: u8, (r, g, b): (u8, u8, u8)| format!("\u{1b}[{};2;{};{};{}m", layer, r, g, b);
            match (dot(x, row * 2), dot(x, row * 2 + 1)) {
                (None, None) => out.push(' '),
                (Some(top), None) => out.push_str(&(paint(38, top) + "▀\u{1b}[0m")),
                (None, Some(low)) => out.push_str(&(paint(38, low) + "▄\u{1b}[0m")),
                (Some(top), Some(low)) => out.push_str(&(paint(38, top) + &paint(48, low) + "▀\u{1b}[0m")),
            }
        }
        out.push('\n');
    }
    out
}

// เตรียมเปิดคำสั่งในห้อง: (เนื้อโปรแกรม bash, path ของมัน, บรรทัดคำสั่ง, โฟลเดอร์เริ่ม, หมายเลขราก)
pub fn enter(command: &str, cwd: &str) -> Result<(Vec<u8>, String, String, String, u8), String> {
    if !is_installed() {
        return Err(String::from("Debian is not installed yet: sudo debian install  (downloads about 30 MB)"));
    }
    let user = users::by_uid(tasks::cred().uid).ok_or("no such user")?;
    introduce(&user);
    name_tag();
    let number = FS.lock().add_root(ROOT).ok_or("too many separate roots")?;
    let path = format!("{}/usr/bin/bash", ROOT);
    let elf = fs::read_any(&path).map_err(text)?;
    // คำสั่งทั้งบรรทัดเป็นคำเดียวของ bash: ใส่ \ หน้าตัวที่ตัวแยกคำของเราตีความ
    let quoted: String = command.chars().flat_map(|c| if c.is_whitespace() || matches!(c, '"' | '\'' | '\\') { [Some('\\'), Some(c)] } else { [None, Some(c)] }).flatten().collect();
    let line = if command.is_empty() { String::from("bash") } else { format!("bash -c {}", quoted) };
    let home = if user.uid == 0 { format!("{}/root", ROOT) } else { user.home.clone() };
    let inside = cwd == ROOT || cwd.starts_with("debian/");
    let cwd = if !cwd.is_empty() && (fs::is_shared(cwd) || inside) { String::from(cwd) } else { home };
    Ok((elf, path, line, cwd, number))
}
