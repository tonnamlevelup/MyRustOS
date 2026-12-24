// linux_cage.rs — กรงขังโปรแกรม Linux: namespace กับ seccomp (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - เบราว์เซอร์รันโค้ดของคนแปลกหน้า (หน้าเว็บ) ถ้าหน้าเว็บเจาะตัวเบราว์เซอร์ได้ มันจะได้สิทธิ์เท่าผู้ใช้ทั้งหมด
//   Chromium จึงขังแต่ละเว็บไว้ในโปรแกรมลูกที่ทำอะไรแทบไม่ได้ โดยขอให้เคอร์เนลสร้างกำแพงให้สี่ชั้น:
//     user namespace  = "โลกย่อย" ที่ผู้ใช้ธรรมดาเป็นใหญ่ได้ ใช้สร้างกำแพงชั้นอื่นโดยไม่ต้องเป็น root (ข้างนอกไม่ได้สิทธิ์เพิ่ม)
//     รากว่าง         = chroot ไปโฟลเดอร์ที่ไม่มีอะไรเลย เปิดไฟล์ไหนก็ไม่เจอ (VOID)
//     pid namespace   = มีหมายเลขโปรแกรมชุดของตัวเอง มองไม่เห็นและส่ง signal หาโปรแกรมข้างนอกไม่ได้
//     net namespace   = ไม่มีการ์ดเน็ต
//   แล้วปิดท้ายด้วย seccomp: โปรแกรมให้ "ตัวกรอง" (โปรแกรมเล็ก ๆ ภาษา BPF) กับเคอร์เนล เราถามมันก่อนทำทุก system call
//   ใส่แล้วถอดไม่ได้ ลูกได้รับต่อ เพิ่มได้แต่ทำให้แคบลงเท่านั้น
//
// กฎของไฟล์นี้ (ห้ามผ่อน): กำแพงที่ตอบว่าสร้างแล้วต้องกั้นได้จริง ที่ยังไม่มี (mount, ipc, uts, cgroup) ตอบว่าทำไม่ได้
// แผนที่ uid รับเฉพาะ "ตัวเองเป็นตัวเอง" (แบบที่ Chromium ใช้) จึงไม่มีใครเห็นตัวเองเป็น root ปลอม

use super::*;
use alloc::collections::BTreeMap;

pub const VOID: &str = "\u{1}"; // รากว่าง: ชื่อที่ไม่มีวันมีอยู่จริงบนดิสก์

const NEW_USER: u64 = 0x1000_0000;
const NEW_PID: u64 = 0x2000_0000;
const NEW_NET: u64 = 0x4000_0000;
const KNOWN: u64 = NEW_USER | NEW_PID | NEW_NET;
const ALL_SPACES: u64 = 0x7E02_0000;

const EUSERS: i64 = 87;
const MOST_DEEP: u32 = 32; // ซ้อนกันได้กี่ชั้น (เท่า Linux)

pub const SYS_CHROOT: u32 = 18;
pub const SYS_ADMIN: u32 = 21;
const EVERY_CAP: u64 = u64::MAX >> 23; // 0-40

// ---------- โลกย่อย ----------

pub struct UserSpace {
    depth: u32,
    number: u64,
    maps: SpinLock<(bool, bool, bool)>, // เขียนแผนที่ uid แล้ว, gid แล้ว, สั่งห้าม setgroups แล้ว
}

pub struct PidSpace {
    up: Option<Arc<PidSpace>>,
    depth: u32,
    number: u64,
    first: AtomicU32, // โปรแกรมหมายเลข 1 ของที่นี่ (เลขจริง) มันจบ = ทุกคนข้างในจบ
    over: AtomicBool,
    names: SpinLock<Names>,
}

#[derive(Default)]
struct Names {
    next: u32,
    real: BTreeMap<u32, u32>,  // เลขข้างใน → เลขจริง
    shown: BTreeMap<u32, u32>, // กลับกัน
}

// กรงที่โปรแกรมหนึ่งอยู่ (ค่าเริ่มต้น = ไม่ได้อยู่ในกรง)
#[derive(Clone, Default)]
pub struct Cage {
    pub user: Option<Arc<UserSpace>>,
    pub caps: u64, // สิทธิ์พิเศษที่มีผลเฉพาะในโลกย่อยของตัวเอง
    pub pids: Option<Arc<PidSpace>>,
    child_pids: Option<Arc<PidSpace>>, // unshare(CLONE_NEWPID): ตัวเองอยู่ที่เดิม ลูกที่เกิดต่อไปอยู่ที่ใหม่
    pub net: u64, // 0 = เน็ตจริง
    pub no_new_rights: bool,
}

static NUMBERS: AtomicU64 = AtomicU64::new(1); // หมายเลขประจำของโลกย่อยแต่ละใบ

impl Cage {
    // ทำเรื่องของผู้ดูแลในโลกของตัวเองได้ไหม
    pub fn may(&self, cap: u32) -> bool {
        if self.user.is_none() { tasks::cred().is_root() } else { self.caps >> cap & 1 != 0 }
    }

    // มองเห็นโปรแกรมที่อยู่ในกรงนั้นไหม: อยู่ที่เดียวกัน หรืออยู่ลึกกว่าเรา
    pub fn sees(&self, other: &Cage) -> bool {
        let Some(mine) = &self.pids else { return true };
        let mut at = other.pids.as_ref();
        while let Some(p) = at {
            if Arc::ptr_eq(p, mine) {
                return true;
            }
            at = p.up.as_ref();
        }
        false
    }

    // กรงใหม่ตามธงของ clone/unshare
    fn divide(&self, flags: u64) -> Result<Cage, i64> {
        if flags & ALL_SPACES & !KNOWN != 0 {
            return Err(-EPERM); // กำแพงที่ยังไม่มี: ห้ามแกล้งว่ามี
        }
        let mut cage = self.clone();
        if flags & NEW_USER != 0 {
            let depth = self.user.as_ref().map_or(0, |u| u.depth) + 1;
            if depth > MOST_DEEP {
                return Err(-EUSERS);
            }
            cage.user = Some(Arc::new(UserSpace { depth, number: NUMBERS.fetch_add(1, Ordering::Relaxed), maps: SpinLock::new((false, false, false)) }));
            cage.caps = EVERY_CAP;
        }
        if flags & (NEW_PID | NEW_NET) != 0 && !cage.may(SYS_ADMIN) {
            return Err(-EPERM);
        }
        if flags & NEW_NET != 0 {
            cage.net = NUMBERS.fetch_add(1, Ordering::Relaxed);
        }
        Ok(cage)
    }

    fn inner_pids(&self) -> Result<Arc<PidSpace>, i64> {
        let up = self.child_pids.clone().or_else(|| self.pids.clone());
        let depth = up.as_ref().map_or(0, |p| p.depth) + 1;
        if depth > MOST_DEEP {
            return Err(-EUSERS);
        }
        Ok(Arc::new(PidSpace { up, depth, number: NUMBERS.fetch_add(1, Ordering::Relaxed), first: AtomicU32::new(0), over: AtomicBool::new(false), names: SpinLock::new(Names { next: 1, ..Names::default() }) }))
    }
}

// กรงของลูกที่กำลังจะเกิด (clone/fork) คืน (กรง, เปลี่ยนไปจากแม่ไหม)
pub fn for_child(flags: u64) -> Result<(Cage, bool), i64> {
    let mine = state(|s| s.cage.clone());
    let mut cage = mine.divide(flags)?;
    let new = flags & KNOWN != 0;
    if flags & NEW_PID != 0 {
        cage.pids = Some(mine.inner_pids()?);
    } else if let Some(p) = mine.child_pids {
        cage.pids = Some(p);
    }
    cage.child_pids = None;
    if cage.pids.as_ref().is_some_and(|p| p.over.load(Ordering::SeqCst)) {
        return Err(-ENOMEM); // หมายเลข 1 จบไปแล้ว: ที่นี่ปิดถาวร
    }
    Ok((cage, new))
}

pub fn unshare(flags: u64) -> i64 {
    const NOTHING: u64 = 0x200 | 0x400 | 0x40000; // CLONE_FS, FILES, SYSVSEM: โปรแกรมของเราไม่ได้ใช้ร่วมกับใครอยู่แล้ว
    if flags & !(KNOWN | NOTHING) != 0 {
        return -EPERM;
    }
    if flags & NEW_USER != 0 && tasks::thread_count() > 1 {
        return -EINVAL;
    }
    let mine = state(|s| s.cage.clone());
    let cage = mine.divide(flags).and_then(|mut c| {
        if flags & NEW_PID != 0 {
            c.child_pids = Some(mine.inner_pids()?);
        }
        Ok(c)
    });
    match cage {
        Ok(c) => {
            state(|s| {
                s.cage = c;
                if flags & 0x200 != 0 {
                    s.fs = s.pid;
                }
            });
            if flags & KNOWN != 0 {
                tasks::set_caged();
            }
            0
        }
        Err(e) => e,
    }
}

// ---------- หมายเลขโปรแกรม ----------

// ให้หมายเลขใหม่ในทุกชั้นที่มันอยู่ คืนหมายเลขที่ตัวมันเองเห็น
pub fn name(cage: &Cage, id: u32) -> u32 {
    let mut at = cage.pids.as_ref();
    let mut own = id;
    let mut inner = true;
    while let Some(p) = at {
        let mut names = p.names.lock();
        let n = names.next;
        names.next += 1;
        names.real.insert(n, id);
        names.shown.insert(id, n);
        drop(names);
        if n == 1 {
            p.first.store(id, Ordering::SeqCst);
        }
        if core::mem::take(&mut inner) {
            own = n;
        }
        at = p.up.as_ref();
    }
    own
}

// จบไปแล้วและไม่มีใครถามถึงอีก
pub fn forget(cage: &Cage, id: u32) {
    let mut at = cage.pids.as_ref();
    while let Some(p) = at {
        let mut names = p.names.lock();
        if let Some(n) = names.shown.remove(&id) {
            names.real.remove(&n);
        }
        drop(names);
        at = p.up.as_ref();
    }
}

// หมายเลขจริง → ที่โปรแกรมปัจจุบันเห็น (0 = มองไม่เห็น)
pub fn shown(id: u32) -> u32 {
    if id == 0 || !tasks::caged() {
        return id;
    }
    match state(|s| s.cage.pids.clone()) {
        None => id,
        Some(p) => p.names.lock().shown.get(&id).copied().unwrap_or(0),
    }
}

// เลขเดียวกันในสายตาของกรงนี้ (ใช้ตอนถือตาราง STATES อยู่)
pub fn shown_by(cage: &Cage, id: u32) -> u32 {
    cage.pids.as_ref().map_or(id, |p| p.names.lock().shown.get(&id).copied().unwrap_or(0))
}

// กลับกัน
pub fn real(id: u32) -> Option<u32> {
    if id == 0 || !tasks::caged() {
        return Some(id);
    }
    match state(|s| s.cage.pids.clone()) {
        None => Some(id),
        Some(p) => p.names.lock().real.get(&id).copied(),
    }
}

// โปรแกรม pid จบ: เป็นหมายเลข 1 ของที่ไหนไหม (คนที่ต้องจบตาม = ทุกตัวที่ที่นั่นมองเห็น)
pub fn closing(cage: &Cage, pid: u32) -> Option<Cage> {
    let p = cage.pids.as_ref().filter(|p| p.first.load(Ordering::SeqCst) == pid)?;
    p.over.store(true, Ordering::SeqCst);
    Some(cage.clone())
}

// ลูกกำพร้าในกรงไปอยู่กับหมายเลข 1 ของกรงนั้น
pub fn step_parent(cage: &Cage) -> u32 {
    cage.pids.as_ref().filter(|p| !p.over.load(Ordering::SeqCst)).map_or(0, |p| p.first.load(Ordering::SeqCst))
}

// หมายเลขในช่องส่งค่าของ system call: ข้างใน → จริง (ไม่มีหมายเลขนั้นในกรง = ไม่มีโปรแกรมนั้น)
fn numbers_in(number: u64, args: &mut [u64; 6]) -> Result<(), i64> {
    let turn = |v: &mut u64| -> Result<(), i64> {
        let n = *v as i32;
        let new = match n {
            0 | -1 => n,
            1.. => real(n as u32).ok_or(-ESRCH)? as i32,
            _ => -(real(n.unsigned_abs()).ok_or(-ESRCH)? as i32), // กลุ่ม
        };
        *v = new as i64 as u64;
        Ok(())
    };
    match number {
        62 | 61 | 121 | 124 | 142..=148 | 200 | 203 | 204 | 302 | 310 | 311 | 434 => turn(&mut args[0]),
        109 | 234 | 297 => {
            turn(&mut args[0])?;
            turn(&mut args[1])
        }
        140 | 141 if args[0] as u32 <= 1 => turn(&mut args[1]),
        247 if matches!(args[0] as u32, 1 | 2) => turn(&mut args[1]),
        _ => Ok(()),
    }
}

// ผลที่เป็นหมายเลขโปรแกรม: จริง → ข้างใน
fn numbers_out(number: u64, result: i64) -> i64 {
    match number {
        39 | 56 | 57 | 58 | 110 | 111 | 112 | 121 | 124 | 186 | 218 if result > 0 => shown(result as u32) as i64,
        _ => result,
    }
}

// ---------- แผนที่ผู้ใช้ และไฟล์ใน /proc ----------

// ข้อความใน /proc/self/uid_map ฯลฯ
pub fn map_text(cage: &Cage, what: &str, uid: u32, gid: u32) -> String {
    let maps = cage.user.as_ref().map(|u| *u.maps.lock());
    match (what, maps) {
        ("setgroups", Some((_, _, true))) => String::from("deny\n"),
        ("setgroups", _) => String::from("allow\n"),
        (_, None) => String::from("         0          0 4294967295\n"),
        ("uid_map", Some((true, ..))) => format!("{0:>10} {0:>10} {1:>10}\n", uid, 1),
        ("gid_map", Some((_, true, _))) => format!("{0:>10} {0:>10} {1:>10}\n", gid, 1),
        _ => String::new(),
    }
}

// โปรแกรมเขียน /proc/self/uid_map (0) gid_map (1) setgroups (2)
pub fn write_map(which: u8, text: &[u8]) -> i64 {
    let cage = state(|s| s.cage.clone());
    let Some(user) = &cage.user else { return -EPERM };
    let Ok(text) = core::str::from_utf8(text) else { return -EINVAL };
    let cred = tasks::cred();
    let mut maps = user.maps.lock();
    if which == 2 {
        match text.trim() {
            "deny" => maps.2 = true,
            "allow" if !maps.2 => {}
            _ => return -EPERM,
        }
        return text.len() as i64;
    }
    let own = if which == 0 { cred.uid } else { cred.gid };
    let numbers: Vec<u32> = text.split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let done = if which == 0 { &maps.0 } else { &maps.1 };
    // กติกาของ Linux: เขียนได้ครั้งเดียว แผนที่ของกลุ่มต้องห้าม setgroups ก่อน | ของเรา: ตัวเองต้องเป็นตัวเอง
    if *done || numbers != [own, own, 1] || which == 1 && !maps.2 {
        return -EPERM;
    }
    if which == 0 { maps.0 = true } else { maps.1 = true }
    text.len() as i64
}

// /proc/PID/ns/...: เลขประจำโลกย่อย เท่ากัน = ที่เดียวกัน
pub fn space_link(cage: &Cage, what: &str) -> Option<String> {
    const FIRST: u64 = 0xF000_0000; // ของระบบหลัก
    let number = match what {
        "user" => cage.user.as_ref().map_or(0, |u| u.number),
        "pid" => cage.pids.as_ref().map_or(0, |p| p.number),
        "pid_for_children" => cage.child_pids.as_ref().or(cage.pids.as_ref()).map_or(0, |p| p.number),
        "net" => cage.net,
        _ => return None,
    };
    Some(format!("{}:[{}]", if what == "pid_for_children" { "pid" } else { what }, FIRST + number))
}

// ---------- seccomp ----------

// ตัวกรองหนึ่งตัว (ห้ามแก้หลังใส่) ชี้ไปตัวที่ใส่ก่อนหน้า: ต้องผ่านทุกตัว
pub struct Filter {
    program: Vec<Step>,
    before: Option<Arc<Filter>>,
    total: usize,
}

// ตัวกรองยาวเป็นสาย: คืนทีละข้อ ไม่ให้ Drop เรียกซ้อนกันจน stack ของเคอร์เนลเต็ม
impl Drop for Filter {
    fn drop(&mut self) {
        let mut next = self.before.take();
        while let Some(f) = next {
            next = Arc::try_unwrap(f).ok().and_then(|mut f| f.before.take());
        }
    }
}

// คำสั่งของ BPF รุ่นคลาสสิก: code, ข้ามไปกี่ข้อเมื่อจริง/เท็จ, ค่าคงที่
#[derive(Clone, Copy)]
struct Step {
    code: u16,
    yes: u8,
    no: u8,
    k: u32,
}

const KILL_PROCESS: u32 = 0x8000_0000;
const KILL_THREAD: u32 = 0;
const TRAP: u32 = 0x0003_0000;
const ERRNO: u32 = 0x0005_0000;
const TRACE: u32 = 0x7FF0_0000;
const LOG: u32 = 0x7FFC_0000;
const ALLOW: u32 = 0x7FFF_0000;
const ARCH: u32 = 0xC000_003E; // x86-64

// อ่านและตรวจตัวกรอง: เดินหน้าอย่างเดียว (จึงจบเสมอ) ไม่ออกนอกตัวเอง ปิดท้ายด้วยคำตอบ
fn read_filter(address: u64) -> Result<Vec<Step>, i64> {
    let head = user_slice(address, 16).ok_or(-EFAULT)?;
    let (count, at) = (u16_at(&head, 0).unwrap_or(0) as usize, u64_at(&head, 8).unwrap_or(0));
    drop(head);
    if !(1..=4096).contains(&count) {
        return Err(-EINVAL);
    }
    let raw = user_slice(at, count as u64 * 8).ok_or(-EFAULT)?;
    let steps: Vec<Step> = raw.chunks_exact(8).map(|b| Step { code: u16::from_le_bytes([b[0], b[1]]), yes: b[2], no: b[3], k: u32::from_le_bytes([b[4], b[5], b[6], b[7]]) }).collect();
    for (i, s) in steps.iter().enumerate() {
        let inside = |skip: usize| i + 1 + skip < count;
        let good = match s.code {
            0x20 => s.k % 4 == 0 && s.k < 64,                     // อ่านจากข้อมูลของ system call
            0x00 | 0x01 | 0x80 | 0x81 => true,                    // ค่าคงที่ / ความยาวข้อมูล
            0x60 | 0x61 | 0x02 | 0x03 => s.k < 16,                // ช่องจำ 16 ช่อง
            0x34 => s.k != 0,                                     // หารด้วยค่าคงที่
            0x64 | 0x74 => s.k < 32,
            0x04 | 0x14 | 0x24 | 0x44 | 0x54 | 0xA4 | 0x84 => true,
            0x0C | 0x1C | 0x2C | 0x3C | 0x4C | 0x5C | 0x6C | 0x7C | 0xAC => true,
            0x05 => inside(s.k as usize),
            0x15 | 0x1D | 0x25 | 0x2D | 0x35 | 0x3D | 0x45 | 0x4D => inside(s.yes as usize) && inside(s.no as usize),
            0x06 | 0x16 | 0x07 | 0x87 => true,
            _ => false,
        };
        if !good {
            return Err(-EINVAL);
        }
    }
    if !matches!(steps[count - 1].code, 0x06 | 0x16) {
        return Err(-EINVAL);
    }
    Ok(steps)
}

fn run(steps: &[Step], data: &[u32; 16]) -> u32 {
    let (mut a, mut x, mut memory, mut at) = (0u32, 0u32, [0u32; 16], 0usize);
    // read_filter รับรองแล้วว่าไม่ออกนอกตัวกรอง (ถ้าพลาด = ตัดสินให้ฆ่า ไม่ใช่ปล่อยผ่าน)
    while let Some(s) = steps.get(at) {
        at += 1;
        let other = if s.code & 0x08 != 0 { x } else { s.k };
        match s.code {
            0x20 => a = data[s.k as usize / 4],
            0x00 => a = s.k,
            0x01 => x = s.k,
            0x80 => a = 64,
            0x81 => x = 64,
            0x60 => a = memory[s.k as usize],
            0x61 => x = memory[s.k as usize],
            0x02 => memory[s.k as usize] = a,
            0x03 => memory[s.k as usize] = x,
            0x04 | 0x0C => a = a.wrapping_add(other),
            0x14 | 0x1C => a = a.wrapping_sub(other),
            0x24 | 0x2C => a = a.wrapping_mul(other),
            0x34 | 0x3C => match a.checked_div(other) {
                Some(v) => a = v,
                None => return KILL_THREAD,
            },
            0x44 | 0x4C => a |= other,
            0x54 | 0x5C => a &= other,
            0x64 | 0x6C => a = a.checked_shl(other).unwrap_or(0),
            0x74 | 0x7C => a = a.checked_shr(other).unwrap_or(0),
            0xA4 | 0xAC => a ^= other,
            0x84 => a = a.wrapping_neg(),
            0x05 => at += s.k as usize,
            0x15 | 0x1D => at += if a == other { s.yes } else { s.no } as usize,
            0x25 | 0x2D => at += if a > other { s.yes } else { s.no } as usize,
            0x35 | 0x3D => at += if a >= other { s.yes } else { s.no } as usize,
            0x45 | 0x4D => at += if a & other != 0 { s.yes } else { s.no } as usize,
            0x06 => return s.k,
            0x16 => return a,
            0x07 => x = a,
            0x87 => a = x,
            _ => return KILL_PROCESS,
        }
    }
    KILL_PROCESS
}

// ใส่ตัวกรองให้ thread นี้ (together = ทุก thread ของโปรแกรม)
pub fn add_filter(address: u64, together: bool) -> i64 {
    if address == 0 {
        return -EFAULT; // โปรแกรมใช้วิธีนี้ถามว่าเคอร์เนลมี seccomp ไหม
    }
    let program = match read_filter(address) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let allowed = state(|s| s.cage.no_new_rights) || state(|s| s.cage.clone()).may(SYS_ADMIN);
    if !allowed {
        return -EACCES;
    }
    let me = tasks::current_id();
    let result = state(|s| {
        let mine = s.threads.iter().find(|t| t.id == me).and_then(|t| t.filter.clone());
        let total = mine.as_ref().map_or(0, |f| f.total) + program.len() + 4;
        if total > 32768 {
            return Err(-ENOMEM);
        }
        // ตัวกรองของ thread อื่นต้องเป็นต้นสายของเรา ไม่งั้นการใส่ให้ทุกตัว = ถอดของที่มันมีอยู่
        let older = |theirs: &Option<Arc<Filter>>| match theirs {
            None => true,
            Some(f) => {
                let mut at = mine.as_ref();
                while let Some(m) = at {
                    if Arc::ptr_eq(m, f) {
                        return true;
                    }
                    at = m.before.as_ref();
                }
                false
            }
        };
        if let Some(t) = s.threads.iter().find(|t| together && t.id != me && !older(&t.filter)) {
            return Ok(t.id as i64);
        }
        let filter = Arc::new(Filter { program, before: mine.clone(), total });
        for t in s.threads.iter_mut().filter(|t| together || t.id == me) {
            t.filter = Some(filter.clone());
        }
        Ok(0)
    });
    match result {
        Ok(0) => {
            tasks::set_caged();
            0
        }
        Ok(id) => shown(id as u32) as i64,
        Err(e) => e,
    }
}

// seccomp(2)
pub fn seccomp(operation: u64, flags: u64, address: u64) -> i64 {
    match operation {
        // SECCOMP_SET_MODE_FILTER: ธง 1 = ทุก thread, 2 = จดบันทึก, 4 = ไม่ต้องกัน speculation
        1 if flags & !7 == 0 => add_filter(address, flags & 1 != 0),
        // SECCOMP_GET_ACTION_AVAIL
        2 if flags == 0 => match user_slice(address, 4).and_then(|b| u32_at(&b, 0)) {
            Some(KILL_PROCESS | KILL_THREAD | TRAP | ERRNO | TRACE | LOG | ALLOW) => 0,
            Some(_) => -95,
            None => -EFAULT,
        },
        _ => -EINVAL,
    }
}

// ---------- ด่านหน้าของทุก system call จากคนในกรง ----------

pub enum Verdict {
    Go([u64; 6]), // ทำได้ (หมายเลขโปรแกรมแปลงเป็นเลขจริงแล้ว)
    Answer(i64),  // ไม่ทำ ตอบแบบนี้เลย
    Trap(u32),    // ให้โปรแกรมตัดสินเองผ่าน SIGSYS
    Kill,
}

pub fn check(number: u64, args: [u64; 6], rip: u64) -> Verdict {
    if let Some(filter) = thread(|t| t.filter.clone()) {
        let mut data = [0u32; 16];
        (data[0], data[1], data[2], data[3]) = (number as u32, ARCH, rip as u32, (rip >> 32) as u32);
        for (i, a) in args.iter().enumerate() {
            (data[4 + i * 2], data[5 + i * 2]) = (*a as u32, (*a >> 32) as u32);
        }
        // ถามทุกตัว เอาคำตอบที่เข้มที่สุด (ค่าน้อยสุดเมื่อมองเป็นเลขมีเครื่องหมาย)
        let mut answer = ALLOW;
        let mut at = Some(&filter);
        while let Some(f) = at {
            let one = run(&f.program, &data);
            if ((one & 0xFFFF_0000) as i32) < (answer & 0xFFFF_0000) as i32 {
                answer = one;
            }
            at = f.before.as_ref();
        }
        match answer & 0xFFFF_0000 {
            ALLOW | LOG => {}
            ERRNO => return Verdict::Answer(-((answer & 0xFFFF).min(4095) as i64)),
            TRAP => return Verdict::Trap(answer & 0xFFFF),
            TRACE => return Verdict::Answer(-ENOSYS), // ไม่มีคนเฝ้า (ptrace)
            _ => return Verdict::Kill,
        }
    }
    let mut args = args;
    match numbers_in(number, &mut args) {
        Ok(()) => Verdict::Go(args),
        Err(e) => Verdict::Answer(e),
    }
}

pub fn after(number: u64, result: i64) -> i64 {
    numbers_out(number, result)
}
